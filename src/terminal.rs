//! Terminal ownership: entering/leaving the TUI, restoring the terminal on
//! panic, and handing the terminal to an official CLI and taking it back.

use std::io::{self, Stdout};
use std::process::ExitStatus;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Once};
use std::time::Duration;

use crossterm::event::{
    self, DisableBracketedPaste, DisableFocusChange, DisableMouseCapture, EnableBracketedPaste,
    EnableFocusChange, EnableMouseCapture, Event, KeyboardEnhancementFlags, PopKeyboardEnhancementFlags,
    PushKeyboardEnhancementFlags,
};
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
    supports_keyboard_enhancement,
};
use crossterm::{cursor, execute};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use tokio::sync::mpsc;

use crate::providers::AttachPlan;

pub type Tui = Terminal<CrosstermBackend<Stdout>>;

static PANIC_HOOK: Once = Once::new();

/// Whether the terminal speaks the kitty keyboard protocol, asked once.
static KEYBOARD_ENHANCED: Once = Once::new();
static ENHANCED: AtomicBool = AtomicBool::new(false);
/// Whether agnt's flags are currently pushed, so `restore` pops only its own.
static PUSHED: AtomicBool = AtomicBool::new(false);

/// Ask the terminal to report modifiers on keys that legacy encoding folds
/// together. Without it Shift+Enter arrives as a plain Enter, and the prompt
/// cannot tell "new line" from "start". Terminals that do not support the
/// protocol are left alone; Alt+Enter and Ctrl+J still break lines there.
fn enhance_keyboard() -> io::Result<()> {
    KEYBOARD_ENHANCED.call_once(|| {
        ENHANCED.store(supports_keyboard_enhancement().unwrap_or(false), Ordering::SeqCst);
    });
    if ENHANCED.load(Ordering::SeqCst) && !PUSHED.swap(true, Ordering::SeqCst) {
        execute!(
            io::stdout(),
            PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
        )?;
    }
    Ok(())
}

/// Leave the alternate screen and raw mode. Safe to call more than once.
///
/// The keyboard flags are popped first, so a CLI given the terminal, or the
/// user's shell after agnt exits, gets the keyboard the way it was.
pub fn restore() -> io::Result<()> {
    if PUSHED.swap(false, Ordering::SeqCst) {
        execute!(io::stdout(), PopKeyboardEnhancementFlags)?;
    }
    disable_raw_mode()?;
    execute!(
        io::stdout(),
        DisableMouseCapture,
        DisableFocusChange,
        DisableBracketedPaste,
        LeaveAlternateScreen,
        cursor::Show
    )
}

fn install_panic_hook() {
    PANIC_HOOK.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let _ = restore();
            previous(info);
        }));
    });
}

/// Owns the terminal while the list is shown; restores it on drop.
pub struct TerminalGuard {
    terminal: Tui,
    active: bool,
}

impl TerminalGuard {
    pub fn enter() -> io::Result<Self> {
        install_panic_hook();
        enable_raw_mode()?;
        // Bracketed paste makes a paste one event instead of a keystroke per
        // character: a large paste no longer redraws the list thousands of
        // times, and its line breaks no longer arrive as Enter. Mouse capture
        // lets a click select a session.
        execute!(
            io::stdout(),
            EnterAlternateScreen,
            EnableBracketedPaste,
            EnableMouseCapture,
            EnableFocusChange
        )?;
        enhance_keyboard()?;
        let terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
        Ok(Self {
            terminal,
            active: true,
        })
    }

    pub fn terminal(&mut self) -> &mut Tui {
        &mut self.terminal
    }

    /// Give the terminal to a child: normal screen, cooked mode, cursor shown.
    pub fn release(&mut self) -> io::Result<()> {
        if self.active {
            restore()?;
            self.active = false;
        }
        Ok(())
    }

    /// Take the terminal back after a child exits and force a full redraw.
    pub fn reacquire(&mut self) -> io::Result<()> {
        if !self.active {
            enable_raw_mode()?;
            execute!(
                io::stdout(),
                EnterAlternateScreen,
                EnableBracketedPaste,
                EnableMouseCapture,
                EnableFocusChange
            )?;
            enhance_keyboard()?;
            self.active = true;
        }
        self.terminal.clear()
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        if self.active {
            let _ = restore();
        }
    }
}

/// Pauses the stdin reader while a child owns the terminal, so agnt does not
/// steal the child's keystrokes.
#[derive(Debug, Default)]
pub struct InputGate {
    paused: AtomicBool,
    /// Held by the reader for the duration of each poll/read; `pause` takes
    /// it once to be sure no read is in flight.
    io: Mutex<()>,
}

impl InputGate {
    pub fn pause(&self) {
        self.paused.store(true, Ordering::SeqCst);
        drop(self.io.lock().unwrap_or_else(|e| e.into_inner()));
    }

    pub fn resume(&self) {
        self.paused.store(false, Ordering::SeqCst);
    }

    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::SeqCst)
    }
}

/// Blocking stdin reader on its own thread. Exits when the receiver is gone.
pub fn spawn_input_reader(gate: Arc<InputGate>, tx: mpsc::Sender<Event>) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name("agnt-input".into())
        .spawn(move || {
            loop {
                if tx.is_closed() {
                    return;
                }
                if gate.is_paused() {
                    std::thread::sleep(Duration::from_millis(50));
                    continue;
                }
                let _held = gate.io.lock().unwrap_or_else(|e| e.into_inner());
                if gate.is_paused() {
                    continue;
                }
                match event::poll(Duration::from_millis(100)) {
                    Ok(true) => match event::read() {
                        Ok(ev) => {
                            if tx.blocking_send(ev).is_err() {
                                return;
                            }
                        }
                        Err(_) => return,
                    },
                    Ok(false) => {}
                    Err(_) => return,
                }
            }
        })
        .expect("spawn input reader thread")
}

/// Run an attach/resume plan with the terminal handed over, then take it
/// back. The guard is restored even when the child fails to spawn.
pub async fn handoff(
    guard: &mut TerminalGuard,
    gate: &InputGate,
    plan: &AttachPlan,
) -> io::Result<ExitStatus> {
    // Checked before the terminal is handed over, so a failure is shown in
    // the list rather than flashing past on the normal screen.
    let mut cmd = command(plan)?;
    gate.pause();
    guard.release()?;
    // The list is gone once the terminal is released, so a note set in the
    // TUI would never be seen. Print it on the normal screen instead.
    print_note(&plan.note);

    let result = cmd.status().await;

    let back = guard.reacquire();
    gate.resume();
    back?;
    result
}

fn print_note(note: &str) {
    if !note.is_empty() {
        eprintln!("agnt: {note}");
    }
}

/// Run a plan without a TUI (CLI subcommands): inherit stdio, wait, return status.
pub async fn run_plan(plan: &AttachPlan) -> io::Result<ExitStatus> {
    command(plan)?.status().await
}

/// The plan as a command. A directory that is gone is named as such: left
/// to the spawn, it fails as a bare "No such file or directory", which reads
/// as if the agent's CLI were missing.
fn command(plan: &AttachPlan) -> io::Result<tokio::process::Command> {
    let mut cmd = tokio::process::Command::new(&plan.program);
    cmd.args(&plan.args);
    if let Some(dir) = &plan.cwd {
        if !dir.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("the session's directory {} no longer exists", dir.display()),
            ));
        }
        cmd.current_dir(dir);
    }
    Ok(cmd)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_plan_whose_directory_is_gone_says_so() {
        let plan = AttachPlan {
            program: "/usr/bin/true".into(),
            args: vec![],
            cwd: Some("/nonexistent/agnt-test-dir".into()),
            note: String::new(),
        };
        let err = command(&plan).unwrap_err();
        assert!(
            err.to_string()
                .contains("/nonexistent/agnt-test-dir no longer exists")
        );
    }

    #[test]
    fn gate_pause_waits_for_reader_to_leave_io() {
        let gate = Arc::new(InputGate::default());
        let held = gate.clone();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let reader = std::thread::spawn(move || {
            let _g = held.io.lock().unwrap();
            started_tx.send(()).unwrap();
            std::thread::sleep(Duration::from_millis(150));
        });
        started_rx.recv().unwrap();
        let t = std::time::Instant::now();
        gate.pause();
        assert!(t.elapsed() >= Duration::from_millis(100));
        assert!(gate.is_paused());
        gate.resume();
        assert!(!gate.is_paused());
        reader.join().unwrap();
    }
}
