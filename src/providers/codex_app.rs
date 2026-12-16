//! A small client for the Codex App Server's control socket.
//!
//! Interactive `codex` runs its threads inside a shared local daemon unless
//! it is given `--no-daemon`. The daemon listens on
//! `$CODEX_HOME/app-server-control/app-server-control.sock`, a symlink into a
//! private temporary directory. agnt connects there to read thread state and
//! to interrupt a turn. The protocol is labelled experimental by Codex, so
//! every failure below degrades to "state unconfirmed" rather than an error
//! on the list.
//!
//! # Framing
//!
//! The socket carries WebSocket (RFC 6455), not the newline-delimited JSON of
//! `codex app-server` over stdio: an HTTP/1.1 upgrade first, then one
//! JSON-RPC message per text frame, without a `"jsonrpc"` field. Checked
//! against codex-rs at `rust-v0.174.0`: the daemon accepts each connection
//! with tokio-tungstenite in `app-server-transport/src/transport/unix_socket.rs`,
//! and Codex's own clients upgrade to `ws://localhost/rpc`
//! (`app-server-remote-client/src/remote.rs`). The handful of WebSocket
//! frames agnt needs are written here instead of pulling in a WebSocket
//! stack; the tests run them against tokio-tungstenite.
//!
//! # What agnt does and does not do
//!
//! - It never starts, stops or restarts the daemon. A missing socket, or one
//!   nobody answers, is [`AppServerError::NoDaemon`]. It never requests the
//!   daemon's `/daemon/shutdown` path.
//! - It declares `experimentalApi: false` and uses stable-tier methods only:
//!   `initialize`, `thread/loaded/list`, `thread/read`, `thread/turns/list`,
//!   `turn/interrupt`, and, to reply from the list, `turn/start` and
//!   `turn/steer`.
//! - It never answers a server-initiated request. Approval requests belong
//!   to the client that owns the turn. Notifications are ignored too.
//! - It opens one connection per operation and closes it after. A
//!   long-lived connection fed by `thread/status/changed` would make the
//!   list update without polling; that is a possible later step.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::time::Instant;

use crate::model::RuntimeState;

/// Where a Codex home's daemon listens.
pub fn socket_path(codex_home: &Path) -> PathBuf {
    codex_home
        .join("app-server-control")
        .join("app-server-control.sock")
}

/// JSON-RPC "method not found": the daemon is older or newer than agnt
/// expects.
pub const METHOD_NOT_FOUND: i64 = -32601;

/// How long agnt waits on the daemon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// Socket connect plus the WebSocket upgrade.
    pub connect: Duration,
    /// Each request, `initialize` included.
    pub request: Duration,
    /// The whole connection, from connect to close: one deadline that every
    /// step above is also held to, so a daemon that accepts but stalls costs
    /// at most this, however many requests an operation makes.
    pub total: Duration,
}

impl Limits {
    pub const DEFAULT: Limits = Limits {
        connect: Duration::from_secs(2),
        request: Duration::from_secs(3),
        total: Duration::from_secs(3),
    };
}

#[derive(Debug, thiserror::Error)]
pub enum AppServerError {
    /// Nothing to talk to: no socket, nobody listening, or a daemon that
    /// serves another Codex home. agnt treats all of these as "no daemon".
    #[error("no Codex daemon: {0}")]
    NoDaemon(String),
    /// The daemon answers but cannot do what agnt asks.
    #[error("{0}")]
    Unsupported(String),
    #[error("`{method}` got no answer from the Codex daemon within {} ms", .limit.as_millis())]
    Timeout { method: String, limit: Duration },
    #[error("`{method}` failed ({code}): {message}")]
    Rpc {
        method: String,
        code: i64,
        message: String,
    },
    #[error("the Codex daemon closed the connection")]
    Closed,
    #[error("unexpected reply from the Codex daemon: {0}")]
    Protocol(String),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

// ----- WebSocket frames ----------------------------------------------------

const OP_CONTINUATION: u8 = 0x0;
const OP_TEXT: u8 = 0x1;
const OP_BINARY: u8 = 0x2;
const OP_CLOSE: u8 = 0x8;
const OP_PING: u8 = 0x9;
const OP_PONG: u8 = 0xA;

/// The largest message agnt accepts. The replies it asks for are a few
/// kilobytes; this only bounds what a misbehaving peer can make it buffer.
const MAX_MESSAGE: usize = 16 * 1024 * 1024;
/// The largest upgrade response header.
const MAX_HEADER: usize = 16 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Frame {
    pub fin: bool,
    pub opcode: u8,
    pub payload: Vec<u8>,
}

/// One frame from client to server. RFC 6455 requires a client to mask
/// every frame it sends.
pub(crate) fn encode_frame(opcode: u8, payload: &[u8], mask: [u8; 4]) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len() + 14);
    out.push(0x80 | (opcode & 0x0F));
    let len = payload.len();
    if len < 126 {
        out.push(0x80 | len as u8);
    } else if len <= u16::MAX as usize {
        out.push(0x80 | 126);
        out.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        out.push(0x80 | 127);
        out.extend_from_slice(&(len as u64).to_be_bytes());
    }
    out.extend_from_slice(&mask);
    out.extend(payload.iter().enumerate().map(|(i, b)| b ^ mask[i % 4]));
    out
}

/// Decode the frame at the front of `buf`: the frame and how many bytes it
/// took, or `None` when `buf` does not hold a whole frame yet. A server's
/// frames are unmasked, but a masked one is read too.
pub(crate) fn decode_frame(buf: &[u8]) -> Result<Option<(Frame, usize)>, AppServerError> {
    if buf.len() < 2 {
        return Ok(None);
    }
    let fin = buf[0] & 0x80 != 0;
    if buf[0] & 0x70 != 0 {
        return Err(AppServerError::Protocol(
            "a WebSocket extension agnt did not ask for".into(),
        ));
    }
    let opcode = buf[0] & 0x0F;
    let masked = buf[1] & 0x80 != 0;
    let (len, mut at) = match buf[1] & 0x7F {
        126 => {
            let Some(b) = buf.get(2..4) else {
                return Ok(None);
            };
            (u16::from_be_bytes([b[0], b[1]]) as u64, 4)
        }
        127 => {
            let Some(b) = buf.get(2..10) else {
                return Ok(None);
            };
            (u64::from_be_bytes(b.try_into().expect("eight bytes")), 10)
        }
        n => (n as u64, 2),
    };
    if len > MAX_MESSAGE as u64 {
        return Err(AppServerError::Protocol(format!("a {len}-byte frame")));
    }
    let len = len as usize;
    let mask = if masked {
        let Some(m) = buf.get(at..at + 4) else {
            return Ok(None);
        };
        at += 4;
        Some([m[0], m[1], m[2], m[3]])
    } else {
        None
    };
    let Some(body) = buf.get(at..at + len) else {
        return Ok(None);
    };
    let payload = match mask {
        Some(m) => body.iter().enumerate().map(|(i, b)| b ^ m[i % 4]).collect(),
        None => body.to_vec(),
    };
    Ok(Some((Frame { fin, opcode, payload }, at + len)))
}

/// Bytes that only have to differ between frames and connections: masking
/// keys and the upgrade's nonce. Neither guards a secret on a socket only
/// this user can open.
fn noise() -> u64 {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or_default();
    let mut x = now
        ^ (u64::from(std::process::id()) << 32)
        ^ COUNTER.fetch_add(0x9E37_79B9_7F4A_7C15, Ordering::Relaxed);
    // splitmix64
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

/// 16 bytes for the upgrade's `Sec-WebSocket-Key`, from the system's
/// random source, or from `noise` where there is none.
fn nonce() -> [u8; 16] {
    use std::io::Read;
    let mut nonce = [0u8; 16];
    let read = std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut nonce));
    if read.is_err() {
        nonce[..8].copy_from_slice(&noise().to_le_bytes());
        nonce[8..].copy_from_slice(&noise().to_le_bytes());
    }
    nonce
}

/// SHA-1 (FIPS 180-4). Only for the WebSocket handshake check below, which
/// RFC 6455 defines with it; nothing here relies on it for secrecy.
fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [0x6745_2301, 0xEFCD_AB89, 0x98BA_DCFE, 0x1032_5476, 0xC3D2_E1F0];
    let mut msg = data.to_vec();
    let bits = (data.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bits.to_be_bytes());
    for block in msg.chunks(64) {
        let mut w = [0u32; 80];
        for (i, word) in block.chunks(4).enumerate() {
            w[i] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = h;
        for (i, wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | (!b & d), 0x5A82_7999),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let t = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(*wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = t;
        }
        for (x, y) in h.iter_mut().zip([a, b, c, d, e]) {
            *x = x.wrapping_add(y);
        }
    }
    let mut out = [0u8; 20];
    for (i, x) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&x.to_be_bytes());
    }
    out
}

/// The `Sec-WebSocket-Accept` a server must answer `key` with (RFC 6455
/// section 4.2.2).
pub(crate) fn accept_for(key: &str) -> String {
    base64(&sha1(
        format!("{key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11").as_bytes(),
    ))
}

fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let n = (u32::from(chunk[0]) << 16)
            | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8)
            | u32::from(*chunk.get(2).unwrap_or(&0));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(ALPHABET[(n >> (18 - 6 * i) & 0x3F) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// The upgrade request. The path is the one Codex's own clients use; the
/// daemon treats every path but `/daemon/shutdown` as a JSON-RPC connection.
fn upgrade_request(key: &str) -> String {
    format!(
        "GET /rpc HTTP/1.1\r\nHost: localhost\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
         Sec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n"
    )
}

// ----- JSON-RPC over the socket -------------------------------------------

/// An open, initialized connection to a daemon.
pub struct Connection<S> {
    stream: S,
    /// Bytes read past the last whole frame.
    buf: Vec<u8>,
    next_id: i64,
    limits: Limits,
    /// When the whole connection must be done; see `Limits::total`.
    deadline: Instant,
    /// What `initialize` answered.
    pub user_agent: Option<String>,
}

impl<S: AsyncRead + AsyncWrite + Unpin> Connection<S> {
    /// Upgrade `stream` to a WebSocket. Does not initialize. Requests made
    /// on the connection end by `deadline`.
    pub(crate) async fn upgrade(
        mut stream: S,
        limits: Limits,
        deadline: Instant,
    ) -> Result<Self, AppServerError> {
        let key = base64(&nonce());
        stream.write_all(upgrade_request(&key).as_bytes()).await?;
        let mut buf = Vec::new();
        let end = loop {
            if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break i + 4;
            }
            if buf.len() > MAX_HEADER {
                return Err(AppServerError::Protocol("an endless upgrade response".into()));
            }
            let mut chunk = [0u8; 1024];
            let n = stream.read(&mut chunk).await?;
            if n == 0 {
                return Err(AppServerError::Closed);
            }
            buf.extend_from_slice(&chunk[..n]);
        };
        let head = String::from_utf8_lossy(&buf[..end]);
        let status = head.lines().next().unwrap_or_default();
        if status.split_whitespace().nth(1) != Some("101") {
            return Err(AppServerError::Unsupported(format!(
                "the Codex daemon refused the WebSocket upgrade: {status}"
            )));
        }
        // The server proves it read this upgrade, not some other one.
        let accept = head.lines().find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.trim()
                .eq_ignore_ascii_case("sec-websocket-accept")
                .then(|| value.trim().to_string())
        });
        if accept.as_deref() != Some(accept_for(&key).as_str()) {
            return Err(AppServerError::Protocol(
                "the WebSocket upgrade answered with the wrong Sec-WebSocket-Accept".into(),
            ));
        }
        Ok(Self {
            stream,
            buf: buf[end..].to_vec(),
            next_id: 1,
            limits,
            deadline,
            user_agent: None,
        })
    }

    async fn send(&mut self, opcode: u8, payload: &[u8]) -> Result<(), AppServerError> {
        let frame = encode_frame(
            opcode,
            payload,
            noise().to_le_bytes()[..4].try_into().expect("four"),
        );
        self.stream.write_all(&frame).await?;
        self.stream.flush().await?;
        Ok(())
    }

    async fn send_json(&mut self, value: &Value) -> Result<(), AppServerError> {
        self.send(OP_TEXT, value.to_string().as_bytes()).await
    }

    async fn next_frame(&mut self) -> Result<Frame, AppServerError> {
        loop {
            if let Some((frame, used)) = decode_frame(&self.buf)? {
                self.buf.drain(..used);
                return Ok(frame);
            }
            let mut chunk = [0u8; 8192];
            let n = self.stream.read(&mut chunk).await?;
            if n == 0 {
                return Err(AppServerError::Closed);
            }
            self.buf.extend_from_slice(&chunk[..n]);
        }
    }

    /// The next whole text message. Pings are answered, as WebSocket
    /// requires; binary messages, which the daemon only sends to clients
    /// that asked for compression, are skipped.
    async fn next_message(&mut self) -> Result<String, AppServerError> {
        let mut message: Option<(u8, Vec<u8>)> = None;
        loop {
            let frame = self.next_frame().await?;
            match frame.opcode {
                OP_PING => self.send(OP_PONG, &frame.payload).await?,
                OP_PONG => {}
                OP_CLOSE => return Err(AppServerError::Closed),
                OP_TEXT | OP_BINARY => {
                    message = Some((frame.opcode, frame.payload));
                }
                OP_CONTINUATION => match message.as_mut() {
                    Some((_, body)) => body.extend_from_slice(&frame.payload),
                    None => return Err(AppServerError::Protocol("a continuation of nothing".into())),
                },
                other => return Err(AppServerError::Protocol(format!("WebSocket opcode {other}"))),
            }
            if matches!(message.as_ref(), Some((_, body)) if body.len() > MAX_MESSAGE) {
                return Err(AppServerError::Protocol("an oversized message".into()));
            }
            if frame.fin
                && matches!(frame.opcode, OP_TEXT | OP_BINARY | OP_CONTINUATION)
                && let Some((opcode, body)) = message.take()
                && opcode == OP_TEXT
            {
                return String::from_utf8(body)
                    .map_err(|_| AppServerError::Protocol("a text message that is not UTF-8".into()));
            }
        }
    }

    /// Send a request and wait for its response, skipping everything else
    /// the daemon sends meanwhile. A server-initiated request is never
    /// answered: it is the turn owner's to answer.
    pub async fn request(&mut self, method: &str, params: Value) -> Result<Value, AppServerError> {
        let id = self.next_id;
        self.next_id += 1;
        let started = Instant::now();
        let until = (started + self.limits.request).min(self.deadline);
        let call = async {
            self.send_json(&json!({ "id": id, "method": method, "params": params }))
                .await?;
            loop {
                let text = self.next_message().await?;
                let Ok(value) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };
                if let Some(reply) = response_to(&value, id) {
                    return reply.map_err(|(code, message)| match code {
                        METHOD_NOT_FOUND => AppServerError::Unsupported(format!(
                            "the Codex daemon does not offer `{method}`: {message}"
                        )),
                        code => AppServerError::Rpc {
                            method: method.to_string(),
                            code,
                            message,
                        },
                    });
                }
            }
        };
        tokio::time::timeout_at(until, call)
            .await
            .map_err(|_| AppServerError::Timeout {
                method: method.to_string(),
                limit: until - started,
            })?
    }

    async fn notify(&mut self, method: &str) -> Result<(), AppServerError> {
        let started = Instant::now();
        let deadline = self.deadline;
        tokio::time::timeout_at(deadline, self.send_json(&json!({ "method": method })))
            .await
            .map_err(|_| AppServerError::Timeout {
                method: method.to_string(),
                limit: deadline.saturating_duration_since(started),
            })?
    }

    /// `initialize`, then the `initialized` notification Codex's own clients
    /// send. A daemon serving another Codex home is reported as no daemon,
    /// so its threads are never shown as this home's.
    pub(crate) async fn initialize(&mut self, home: &Path) -> Result<(), AppServerError> {
        let params = json!({
            "clientInfo": {
                "name": "agnt",
                "title": null,
                "version": env!("CARGO_PKG_VERSION"),
            },
            "capabilities": {
                "experimentalApi": false,
                "requestAttestation": false,
            },
        });
        let reply = match self.request("initialize", params).await {
            Ok(reply) => reply,
            Err(AppServerError::Rpc { message, .. }) => {
                return Err(AppServerError::Unsupported(format!(
                    "the Codex daemon refused initialize: {message}"
                )));
            }
            Err(e) => return Err(e),
        };
        if let Some(theirs) = reply.get("codexHome").and_then(Value::as_str)
            && !same_path(Path::new(theirs), home)
        {
            return Err(AppServerError::NoDaemon(format!(
                "the daemon on this socket serves {theirs}, not {}",
                home.display()
            )));
        }
        self.user_agent = reply.get("userAgent").and_then(Value::as_str).map(str::to_string);
        self.notify("initialized").await
    }

    /// The ids of every thread loaded in the daemon's memory.
    pub async fn loaded_threads(&mut self) -> Result<BTreeSet<String>, AppServerError> {
        let mut ids = BTreeSet::new();
        let mut cursor: Option<String> = None;
        // The daemon returns everything in one page unless asked for less;
        // the bound only stops a cursor that never ends.
        for _ in 0..64 {
            let reply = self
                .request("thread/loaded/list", json!({ "cursor": cursor }))
                .await?;
            let data = reply
                .get("data")
                .and_then(Value::as_array)
                .ok_or_else(|| AppServerError::Protocol("thread/loaded/list without data".into()))?;
            ids.extend(data.iter().filter_map(Value::as_str).map(str::to_string));
            cursor = reply
                .get("nextCursor")
                .and_then(Value::as_str)
                .map(str::to_string);
            if cursor.is_none() {
                break;
            }
        }
        Ok(ids)
    }

    /// A thread's status and directory, from `thread/read` without its turns.
    pub async fn read_thread(&mut self, thread_id: &str) -> Result<ThreadView, AppServerError> {
        let reply = self
            .request(
                "thread/read",
                json!({ "threadId": thread_id, "includeTurns": false }),
            )
            .await?;
        let status = reply
            .pointer("/thread/status")
            .ok_or_else(|| AppServerError::Protocol("thread/read without thread.status".into()))?;
        Ok(ThreadView {
            status: ThreadStatus::parse(status),
            cwd: reply
                .pointer("/thread/cwd")
                .and_then(Value::as_str)
                .filter(|c| !c.is_empty())
                .map(PathBuf::from),
        })
    }

    /// The turn in progress, if any. `Thread` carries no current turn id,
    /// so the newest turn is listed; the daemon merges the running turn into
    /// that list before it is written to disk.
    pub async fn active_turn(&mut self, thread_id: &str) -> Result<Option<String>, AppServerError> {
        let reply = self
            .request(
                "thread/turns/list",
                json!({
                    "threadId": thread_id,
                    "limit": 1,
                    "sortDirection": "desc",
                    "itemsView": "notLoaded",
                }),
            )
            .await?;
        let newest = reply
            .get("data")
            .and_then(Value::as_array)
            .and_then(|d| d.first());
        Ok(newest
            .filter(|t| t.get("status").and_then(Value::as_str) == Some("inProgress"))
            .and_then(|t| t.get("id"))
            .and_then(Value::as_str)
            .map(str::to_string))
    }

    /// Interrupt `turn_id`. The daemon answers once the turn has ended.
    pub async fn interrupt(&mut self, thread_id: &str, turn_id: &str) -> Result<(), AppServerError> {
        self.request(
            "turn/interrupt",
            json!({ "threadId": thread_id, "turnId": turn_id }),
        )
        .await
        .map(|_| ())
    }

    /// Start a new turn on an idle thread with `text` as the user's message.
    pub async fn start_turn(&mut self, thread_id: &str, text: &str) -> Result<(), AppServerError> {
        self.request(
            "turn/start",
            json!({ "threadId": thread_id, "input": user_text(text) }),
        )
        .await
        .map(|_| ())
    }

    /// Add `text` to `turn_id`, the turn in progress. The daemon refuses
    /// when another turn is running by then.
    pub async fn steer(&mut self, thread_id: &str, turn_id: &str, text: &str) -> Result<(), AppServerError> {
        self.request(
            "turn/steer",
            json!({ "threadId": thread_id, "expectedTurnId": turn_id, "input": user_text(text) }),
        )
        .await
        .map(|_| ())
    }

    /// Close politely, within the connection's deadline. Errors are
    /// ignored: the connection is done with, and dropping it closes it.
    pub async fn close(mut self) {
        let deadline = self.deadline;
        let _ = tokio::time::timeout_at(deadline, async {
            let _ = self.send(OP_CLOSE, &1000u16.to_be_bytes()).await;
            let _ = self.stream.shutdown().await;
        })
        .await;
    }
}

/// The `input` of a turn: the user's text, with no UI spans in it.
fn user_text(text: &str) -> Value {
    json!([{ "type": "text", "text": text, "text_elements": [] }])
}

/// `Some` when `value` is the response to request `id`: its result, or the
/// error's code and message. A message that has a `method` is a notification
/// or the server's own request, whatever its id, and is not ours.
fn response_to(value: &Value, id: i64) -> Option<Result<Value, (i64, String)>> {
    if value.get("method").is_some() || value.get("id").and_then(Value::as_i64) != Some(id) {
        return None;
    }
    Some(match value.get("error") {
        Some(err) => Err((
            err.get("code").and_then(Value::as_i64).unwrap_or_default(),
            err.get("message")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
        )),
        None => Ok(value.get("result").cloned().unwrap_or(Value::Null)),
    })
}

fn same_path(a: &Path, b: &Path) -> bool {
    a == b
        || match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
            (Ok(a), Ok(b)) => a == b,
            _ => false,
        }
}

/// Connect to `socket`, upgrade, and initialize as a client of `home`'s
/// daemon. Everything done on the returned connection, closing included,
/// ends by `limits.total` from now. A missing socket, or one nobody
/// listens on, is `NoDaemon`:
/// the daemon starts lazily and is often absent, and agnt never starts it.
pub async fn connect(
    socket: &Path,
    home: &Path,
    limits: Limits,
) -> Result<Connection<tokio::net::UnixStream>, AppServerError> {
    use std::io::ErrorKind;
    let started = Instant::now();
    let deadline = started + limits.total;
    let opened = async {
        let stream = match tokio::net::UnixStream::connect(socket).await {
            Ok(stream) => stream,
            Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::ConnectionRefused) => {
                return Err(AppServerError::NoDaemon(format!(
                    "nothing listens at {}",
                    socket.display()
                )));
            }
            Err(e) => return Err(e.into()),
        };
        Connection::upgrade(stream, limits, deadline).await
    };
    let until = (started + limits.connect).min(deadline);
    let mut conn = tokio::time::timeout_at(until, opened)
        .await
        .map_err(|_| AppServerError::Timeout {
            method: "connect".into(),
            limit: until - started,
        })??;
    conn.initialize(home).await?;
    Ok(conn)
}

// ----- thread status -------------------------------------------------------

/// What agnt reads of a `Thread`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadView {
    pub status: ThreadStatus,
    pub cwd: Option<PathBuf>,
}

/// `Thread.status` as the daemon reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ThreadStatus {
    NotLoaded,
    Idle,
    SystemError,
    Active {
        waiting_on_approval: bool,
        waiting_on_user_input: bool,
    },
    /// A status this version of agnt does not know.
    Other(String),
}

impl ThreadStatus {
    pub fn parse(value: &Value) -> Self {
        let kind = value.get("type").and_then(Value::as_str).unwrap_or_default();
        match kind {
            "notLoaded" => ThreadStatus::NotLoaded,
            "idle" => ThreadStatus::Idle,
            "systemError" => ThreadStatus::SystemError,
            "active" => {
                let flags: Vec<&str> = value
                    .get("activeFlags")
                    .and_then(Value::as_array)
                    .map(|a| a.iter().filter_map(Value::as_str).collect())
                    .unwrap_or_default();
                ThreadStatus::Active {
                    waiting_on_approval: flags.contains(&"waitingOnApproval"),
                    waiting_on_user_input: flags.contains(&"waitingOnUserInput"),
                }
            }
            other => ThreadStatus::Other(other.to_string()),
        }
    }

    /// The runtime state this status asserts. `None` asserts nothing: a
    /// thread the daemon has not loaded may still run in a `--no-daemon`
    /// terminal, so it is not reported as stopped.
    pub fn runtime_state(&self) -> Option<RuntimeState> {
        match self {
            ThreadStatus::Idle => Some(RuntimeState::Idle),
            ThreadStatus::SystemError => Some(RuntimeState::Error),
            ThreadStatus::Active {
                waiting_on_approval: true,
                ..
            } => Some(RuntimeState::WaitingApproval),
            ThreadStatus::Active {
                waiting_on_user_input: true,
                ..
            } => Some(RuntimeState::WaitingInput),
            ThreadStatus::Active { .. } => Some(RuntimeState::Running),
            ThreadStatus::NotLoaded | ThreadStatus::Other(_) => None,
        }
    }

    /// The status as the daemon spelled it, for a row's evidence.
    pub fn describe(&self) -> String {
        match self {
            ThreadStatus::NotLoaded => "notLoaded".into(),
            ThreadStatus::Idle => "idle".into(),
            ThreadStatus::SystemError => "systemError".into(),
            ThreadStatus::Active {
                waiting_on_approval,
                waiting_on_user_input,
            } => {
                let mut flags = Vec::new();
                if *waiting_on_approval {
                    flags.push("waitingOnApproval");
                }
                if *waiting_on_user_input {
                    flags.push("waitingOnUserInput");
                }
                format!("active [{}]", flags.join(", "))
            }
            ThreadStatus::Other(kind) => format!("{kind} (unknown to agnt)"),
        }
    }
}

#[cfg(test)]
pub(crate) mod fake {
    //! A stand-in daemon for tests: a real WebSocket server
    //! (tokio-tungstenite, as Codex uses) on a Unix socket in a tempdir.
    //! The real socket is never touched.

    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};

    use futures_util::{SinkExt, StreamExt};
    use serde_json::{Value, json};
    use tokio_tungstenite::tungstenite::Message;
    use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};

    /// Replies to one message from agnt: what to send back, in order.
    pub type Script = dyn Fn(&Value) -> Vec<Value> + Send + Sync;

    pub struct FakeDaemon {
        /// Every JSON message agnt sent, across connections.
        pub received: Arc<Mutex<Vec<Value>>>,
        /// The upgrade paths agnt asked for.
        pub paths: Arc<Mutex<Vec<String>>>,
        pub socket: PathBuf,
        task: tokio::task::JoinHandle<()>,
    }

    impl Drop for FakeDaemon {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    impl FakeDaemon {
        /// Wait until `n` messages have arrived, for one sent without a
        /// reply to wait on.
        pub async fn wait_for(&self, n: usize) {
            for _ in 0..200 {
                if self.received.lock().unwrap().len() >= n {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        }

        pub fn methods(&self) -> Vec<String> {
            self.received
                .lock()
                .unwrap()
                .iter()
                .filter_map(|v| v.get("method").and_then(Value::as_str).map(str::to_string))
                .collect()
        }
    }

    /// The `initialize` answer for `home`.
    pub fn initialized(id: &Value, home: &Path) -> Value {
        json!({
            "id": id,
            "result": {
                "userAgent": "codex_cli_rs/0.174.0 (fake)",
                "codexHome": home.display().to_string(),
                "platformFamily": "unix",
                "platformOs": "macos",
            }
        })
    }

    /// Listen at `home`'s socket path. `script` answers everything but
    /// `initialize`, which reports `serves` as the daemon's home.
    pub fn serve(home: &Path, serves: &Path, script: Arc<Script>) -> FakeDaemon {
        let socket = super::socket_path(home);
        std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let received = Arc::new(Mutex::new(Vec::new()));
        let paths = Arc::new(Mutex::new(Vec::new()));
        let serves = serves.to_path_buf();
        let (r, p) = (received.clone(), paths.clone());
        let task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                let (received, paths, script, serves) =
                    (r.clone(), p.clone(), script.clone(), serves.clone());
                tokio::spawn(async move {
                    let record = paths.clone();
                    let callback = move |req: &Request, resp: Response| {
                        record.lock().unwrap().push(req.uri().path().to_string());
                        Ok(resp)
                    };
                    let Ok(mut ws) = tokio_tungstenite::accept_hdr_async(stream, callback).await else {
                        return;
                    };
                    while let Some(Ok(msg)) = ws.next().await {
                        let Message::Text(text) = msg else {
                            continue;
                        };
                        let value: Value = serde_json::from_str(&text).unwrap();
                        received.lock().unwrap().push(value.clone());
                        let replies = match value.get("method").and_then(Value::as_str) {
                            Some("initialize") => vec![initialized(&value["id"], &serves)],
                            _ => script(&value),
                        };
                        for reply in replies {
                            if ws.send(Message::text(reply.to_string())).await.is_err() {
                                return;
                            }
                        }
                    }
                });
            }
        });
        FakeDaemon {
            received,
            paths,
            socket,
            task,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fake::{FakeDaemon, serve};
    use super::*;
    use std::sync::Arc;

    const QUICK: Limits = Limits {
        connect: Duration::from_millis(500),
        request: Duration::from_millis(300),
        total: Duration::from_millis(800),
    };

    fn soon() -> Instant {
        Instant::now() + QUICK.total
    }

    /// Read a hand-made client's upgrade request and answer it, with the
    /// right `Sec-WebSocket-Accept` unless `accept` overrides it.
    async fn answer_upgrade(server: &mut tokio::io::DuplexStream, accept: Option<&str>) {
        let mut buf = vec![0u8; 4096];
        let n = server.read(&mut buf).await.unwrap();
        let request = String::from_utf8_lossy(&buf[..n]).to_string();
        assert!(request.starts_with("GET /rpc HTTP/1.1"), "{request}");
        let key = request
            .lines()
            .find_map(|l| l.strip_prefix("Sec-WebSocket-Key: "))
            .unwrap()
            .trim()
            .to_string();
        let accept = accept.map(str::to_string).unwrap_or_else(|| accept_for(&key));
        let reply = format!(
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
        );
        server.write_all(reply.as_bytes()).await.unwrap();
    }

    #[test]
    fn sha1_and_the_accept_key_match_their_standards() {
        let hex = |b: [u8; 20]| b.iter().map(|x| format!("{x:02x}")).collect::<String>();
        // FIPS 180 examples.
        assert_eq!(hex(sha1(b"abc")), "a9993e364706816aba3e25717850c26c9cd0d89d");
        assert_eq!(hex(sha1(b"")), "da39a3ee5e6b4b0d3255bfef95601890afd80709");
        assert_eq!(
            hex(sha1(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq")),
            "84983e441c3bd26ebaae4aa1f95129e5e54670f1"
        );
        // RFC 6455 section 1.3.
        assert_eq!(
            accept_for("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
    }

    #[test]
    fn each_upgrade_uses_a_fresh_key() {
        assert_ne!(nonce(), nonce());
    }

    #[tokio::test]
    async fn an_upgrade_with_the_wrong_accept_is_refused() {
        let (client, mut server) = tokio::io::duplex(64 * 1024);
        let task = tokio::spawn(async move {
            answer_upgrade(&mut server, Some("s3pPLMBiTxaQ9kYGzzhZRbK+xOo=")).await;
            server
        });
        let err = Connection::upgrade(client, QUICK, soon()).await.err().unwrap();
        assert!(
            matches!(err, AppServerError::Protocol(ref m) if m.contains("Accept")),
            "{err}"
        );
        drop(task.await);
    }

    /// One deadline for the whole connection: a daemon that answers every
    /// page slowly, each within the per-request limit, still cannot hold an
    /// operation past `total`.
    // Multi-threaded: the fake's script blocks its worker while it waits.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_whole_connection_shares_one_deadline() {
        let home = home();
        let fake = daemon(home.path(), |req| {
            std::thread::sleep(Duration::from_millis(150));
            vec![json!({"id": req["id"], "result": {"data": ["x"], "nextCursor": "x"}})]
        });
        let started = std::time::Instant::now();
        let mut conn = connect(&fake.socket, home.path(), QUICK).await.unwrap();
        let err = conn.loaded_threads().await.unwrap_err();
        assert!(matches!(err, AppServerError::Timeout { .. }), "{err}");
        conn.close().await;
        let took = started.elapsed();
        assert!(took < QUICK.total + Duration::from_millis(400), "{took:?}");
    }

    fn method(v: &Value) -> &str {
        v.get("method").and_then(Value::as_str).unwrap_or_default()
    }

    #[test]
    fn frames_round_trip_at_every_length_encoding() {
        for len in [0usize, 5, 125, 126, 300, 65_535, 65_536, 70_000] {
            let payload: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
            let wire = encode_frame(OP_TEXT, &payload, [1, 2, 3, 4]);
            // Client frames are masked: the bytes on the wire are not the payload.
            assert_ne!(wire[1] & 0x80, 0);
            let (frame, used) = decode_frame(&wire).unwrap().expect("whole frame");
            assert_eq!(used, wire.len());
            assert!(frame.fin);
            assert_eq!(frame.opcode, OP_TEXT);
            assert_eq!(frame.payload, payload, "len {len}");
            // Any prefix is incomplete, not an error.
            for cut in [0, 1, wire.len() / 2, wire.len() - 1] {
                if cut < wire.len() {
                    assert!(decode_frame(&wire[..cut]).unwrap().is_none());
                }
            }
        }
    }

    #[test]
    fn an_unmasked_server_frame_decodes() {
        let wire = [0x81, 0x02, b'h', b'i', 0x89, 0x00];
        let (frame, used) = decode_frame(&wire).unwrap().unwrap();
        assert_eq!(
            (frame.opcode, frame.payload.as_slice(), used),
            (OP_TEXT, &b"hi"[..], 4)
        );
        let (ping, _) = decode_frame(&wire[used..]).unwrap().unwrap();
        assert_eq!(ping.opcode, OP_PING);
    }

    #[test]
    fn base64_matches_the_rfc_examples() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"foobar"), "Zm9vYmFy");
        assert_eq!(base64(&[0u8; 16]).len(), 24);
    }

    #[test]
    fn only_a_reply_to_our_id_without_a_method_is_ours() {
        assert_eq!(
            response_to(&json!({"id": 3, "result": {"a": 1}}), 3),
            Some(Ok(json!({"a": 1})))
        );
        assert_eq!(
            response_to(&json!({"id": 3, "error": {"code": -32601, "message": "nope"}}), 3),
            Some(Err((-32601, "nope".into())))
        );
        assert_eq!(response_to(&json!({"id": 4, "result": {}}), 3), None);
        // A server request reusing our id is still the server's.
        assert_eq!(
            response_to(
                &json!({"id": 3, "method": "item/commandExecution/requestApproval", "params": {}}),
                3
            ),
            None
        );
        assert_eq!(response_to(&json!({"method": "thread/status/changed"}), 3), None);
    }

    #[test]
    fn status_maps_to_runtime_state() {
        let cases = [
            (json!({"type": "idle"}), Some(RuntimeState::Idle)),
            (
                json!({"type": "active", "activeFlags": []}),
                Some(RuntimeState::Running),
            ),
            (
                json!({"type": "active", "activeFlags": ["waitingOnApproval"]}),
                Some(RuntimeState::WaitingApproval),
            ),
            (
                json!({"type": "active", "activeFlags": ["waitingOnUserInput"]}),
                Some(RuntimeState::WaitingInput),
            ),
            // Approval wins when both are set.
            (
                json!({"type": "active", "activeFlags": ["waitingOnUserInput", "waitingOnApproval"]}),
                Some(RuntimeState::WaitingApproval),
            ),
            (json!({"type": "systemError"}), Some(RuntimeState::Error)),
            // Not loaded is not stopped: a --no-daemon terminal may run it.
            (json!({"type": "notLoaded"}), None),
            (json!({"type": "somethingNew"}), None),
            (json!({}), None),
        ];
        for (status, want) in cases {
            assert_eq!(ThreadStatus::parse(&status).runtime_state(), want, "{status}");
        }
    }

    fn home() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    fn daemon(home: &Path, script: impl Fn(&Value) -> Vec<Value> + Send + Sync + 'static) -> FakeDaemon {
        serve(home, home, Arc::new(script))
    }

    #[tokio::test]
    async fn initialize_declares_no_experimental_api_and_a_generic_client() {
        let home = home();
        let fake = daemon(home.path(), |_| vec![]);
        let conn = connect(&fake.socket, home.path(), QUICK).await.unwrap();
        conn.close().await;
        fake.wait_for(2).await;
        let received = fake.received.lock().unwrap().clone();
        let init = &received[0];
        assert_eq!(method(init), "initialize");
        assert_eq!(init["params"]["clientInfo"]["name"], "agnt");
        assert_eq!(init["params"]["clientInfo"]["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(init["params"]["capabilities"]["experimentalApi"], false);
        assert!(init.get("jsonrpc").is_none());
        // Then the notification Codex's own clients send.
        assert_eq!(method(&received[1]), "initialized");
        assert!(received[1].get("id").is_none());
        // Never the shutdown path.
        assert_eq!(fake.paths.lock().unwrap().as_slice(), ["/rpc"]);
    }

    #[tokio::test]
    async fn a_response_is_matched_by_id_past_notifications_and_server_requests() {
        let home = home();
        let fake = daemon(home.path(), |req| {
            vec![
                json!({"method": "thread/status/changed", "params": {"threadId": "t"}}),
                // A server request reusing the client's id: never answered.
                json!({"id": req["id"], "method": "item/commandExecution/requestApproval", "params": {}}),
                json!({"id": 999, "result": {"data": ["wrong"]}}),
                json!({"id": req["id"], "result": {"data": ["t1", "t2"], "nextCursor": null}}),
            ]
        });
        let mut conn = connect(&fake.socket, home.path(), QUICK).await.unwrap();
        let loaded = conn.loaded_threads().await.unwrap();
        assert_eq!(loaded.into_iter().collect::<Vec<_>>(), ["t1", "t2"]);
        conn.close().await;
        // agnt sent initialize, initialized and its request: no reply to the
        // server's request.
        assert_eq!(
            fake.methods(),
            ["initialize", "initialized", "thread/loaded/list"]
        );
        assert!(
            fake.received
                .lock()
                .unwrap()
                .iter()
                .all(|v| v.get("result").is_none() && v.get("error").is_none())
        );
    }

    #[tokio::test]
    async fn loaded_threads_follow_the_cursor() {
        let home = home();
        let fake = daemon(home.path(), |req| {
            let page = match req["params"]["cursor"].as_str() {
                None => json!({"data": ["a"], "nextCursor": "a"}),
                Some(_) => json!({"data": ["b"], "nextCursor": null}),
            };
            vec![json!({"id": req["id"], "result": page})]
        });
        let mut conn = connect(&fake.socket, home.path(), QUICK).await.unwrap();
        assert_eq!(conn.loaded_threads().await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn a_request_with_no_answer_times_out() {
        let home = home();
        let fake = daemon(home.path(), |_| vec![json!({"method": "noise"})]);
        let mut conn = connect(&fake.socket, home.path(), QUICK).await.unwrap();
        let started = std::time::Instant::now();
        let err = conn.request("thread/read", json!({})).await.unwrap_err();
        assert!(
            matches!(err, AppServerError::Timeout { ref method, .. } if method == "thread/read"),
            "{err}"
        );
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[tokio::test]
    async fn a_silent_socket_times_out_on_connect() {
        let home = home();
        let socket = socket_path(home.path());
        std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
        // Accepts, never upgrades.
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let _held = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((s, _)) = listener.accept().await {
                held.push(s);
            }
        });
        let err = connect(&socket, home.path(), QUICK).await.err().unwrap();
        assert!(matches!(err, AppServerError::Timeout { .. }), "{err}");
    }

    #[tokio::test]
    async fn no_socket_is_no_daemon() {
        let home = home();
        let err = connect(&socket_path(home.path()), home.path(), QUICK)
            .await
            .err()
            .unwrap();
        assert!(matches!(err, AppServerError::NoDaemon(_)), "{err}");
    }

    #[tokio::test]
    async fn a_dead_socket_is_no_daemon() {
        let home = home();
        let socket = socket_path(home.path());
        std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
        // Bound, then dropped: the file stays and refuses connections.
        drop(std::os::unix::net::UnixListener::bind(&socket).unwrap());
        let err = connect(&socket, home.path(), QUICK).await.err().unwrap();
        assert!(matches!(err, AppServerError::NoDaemon(_)), "{err}");
    }

    #[tokio::test]
    async fn a_daemon_for_another_home_is_no_daemon() {
        let home = home();
        let other = tempfile::tempdir().unwrap();
        let fake = serve(home.path(), other.path(), Arc::new(|_: &Value| vec![]));
        let err = connect(&fake.socket, home.path(), QUICK).await.err().unwrap();
        assert!(
            matches!(err, AppServerError::NoDaemon(ref m) if m.contains("serves")),
            "{err}"
        );
        // It asked nothing past initialize.
        assert_eq!(fake.methods(), ["initialize"]);
    }

    #[tokio::test]
    async fn method_not_found_is_unsupported() {
        let home = home();
        let fake = daemon(home.path(), |req| {
            vec![json!({"id": req["id"], "error": {"code": -32601, "message": "unknown method"}})]
        });
        let mut conn = connect(&fake.socket, home.path(), QUICK).await.unwrap();
        let err = conn.loaded_threads().await.unwrap_err();
        assert!(matches!(err, AppServerError::Unsupported(_)), "{err}");
    }

    #[tokio::test]
    async fn a_refused_initialize_is_unsupported() {
        let home = home();
        let socket = socket_path(home.path());
        std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let _task = tokio::spawn(async move {
            use futures_util::{SinkExt, StreamExt};
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            if let Some(Ok(tokio_tungstenite::tungstenite::Message::Text(t))) = ws.next().await {
                let v: Value = serde_json::from_str(&t).unwrap();
                let reply =
                    json!({"id": v["id"], "error": {"code": -32600, "message": "Already initialized"}});
                ws.send(tokio_tungstenite::tungstenite::Message::text(reply.to_string()))
                    .await
                    .unwrap();
            }
            let _ = ws.next().await;
        });
        let err = connect(&socket, home.path(), QUICK).await.err().unwrap();
        assert!(
            matches!(err, AppServerError::Unsupported(ref m) if m.contains("initialize")),
            "{err}"
        );
    }

    #[tokio::test]
    async fn active_turn_is_the_newest_turn_in_progress() {
        let home = home();
        let fake = daemon(home.path(), |req| {
            let status = if req["params"]["threadId"] == "busy" {
                "inProgress"
            } else {
                "completed"
            };
            vec![json!({"id": req["id"], "result": {
                "data": [{"id": "turn-9", "status": status, "items": [], "itemsView": "notLoaded"}],
                "nextCursor": null, "backwardsCursor": null
            }})]
        });
        let mut conn = connect(&fake.socket, home.path(), QUICK).await.unwrap();
        assert_eq!(conn.active_turn("busy").await.unwrap().as_deref(), Some("turn-9"));
        assert_eq!(conn.active_turn("done").await.unwrap(), None);
        let asked = fake.received.lock().unwrap().last().cloned().unwrap();
        assert_eq!(asked["params"]["limit"], 1);
        assert_eq!(asked["params"]["sortDirection"], "desc");
    }

    #[tokio::test]
    async fn a_fragmented_message_and_a_ping_are_handled() {
        // Hand-written frames, since tungstenite will not fragment on request.
        let (client, mut server) = tokio::io::duplex(64 * 1024);
        let server_task = tokio::spawn(async move {
            answer_upgrade(&mut server, None).await;
            let mut buf = vec![0u8; 4096];
            // Wait for the request, then answer in two fragments around a ping.
            let n = server.read(&mut buf).await.unwrap();
            let (req, _) = decode_frame(&buf[..n]).unwrap().unwrap();
            let req: Value = serde_json::from_slice(&req.payload).unwrap();
            let body = json!({"id": req["id"], "result": {"ok": true}}).to_string();
            let (a, b) = body.as_bytes().split_at(5);
            let mut out = vec![OP_TEXT, a.len() as u8];
            out.extend_from_slice(a);
            out.extend_from_slice(&[0x80 | OP_PING, 1, b'p']);
            out.extend_from_slice(&[0x80 | OP_CONTINUATION, b.len() as u8]);
            out.extend_from_slice(b);
            server.write_all(&out).await.unwrap();
            // The pong comes back masked with the ping's payload.
            let n = server.read(&mut buf).await.unwrap();
            let (pong, _) = decode_frame(&buf[..n]).unwrap().unwrap();
            assert_eq!((pong.opcode, pong.payload), (OP_PONG, b"p".to_vec()));
        });
        let mut conn = Connection::upgrade(client, QUICK, soon()).await.unwrap();
        let reply = conn.request("x", json!({})).await.unwrap();
        assert_eq!(reply, json!({"ok": true}));
        server_task.await.unwrap();
    }
}
