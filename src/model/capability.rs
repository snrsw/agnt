use serde::{Deserialize, Serialize};

/// Adapter operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Operation {
    Discover,
    Observe,
    Preview,
    Start,
    Attach,
    Resume,
    Reply,
    Stop,
    Delete,
}

impl Operation {
    pub const ALL: [Operation; 9] = [
        Operation::Discover,
        Operation::Observe,
        Operation::Preview,
        Operation::Start,
        Operation::Attach,
        Operation::Resume,
        Operation::Reply,
        Operation::Stop,
        Operation::Delete,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Operation::Discover => "discover",
            Operation::Observe => "observe",
            Operation::Preview => "preview",
            Operation::Start => "start",
            Operation::Attach => "attach",
            Operation::Resume => "resume",
            Operation::Reply => "reply",
            Operation::Stop => "stop",
            Operation::Delete => "delete",
        }
    }
}

/// Whether the running provider version supports an operation.
/// Unsupported operations carry a reason so `doctor` and the UI can show it;
/// they are never reported as success. A supported operation that means
/// something narrower than its name carries a note saying what.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "support", rename_all = "snake_case")]
pub enum Support {
    Supported,
    /// Supported, with what it does here, such as Codex's stop only
    /// interrupting the current turn.
    SupportedAs {
        note: String,
    },
    Unsupported {
        reason: String,
    },
}

impl Support {
    pub fn supported_as(note: impl Into<String>) -> Self {
        Support::SupportedAs { note: note.into() }
    }

    pub fn unsupported(reason: impl Into<String>) -> Self {
        Support::Unsupported {
            reason: reason.into(),
        }
    }

    pub fn is_supported(&self) -> bool {
        matches!(self, Support::Supported | Support::SupportedAs { .. })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capabilities {
    pub discover: Support,
    pub observe: Support,
    pub preview: Support,
    pub start: Support,
    pub attach: Support,
    pub resume: Support,
    /// Send the user's text into a session from the list, without taking
    /// the terminal.
    pub reply: Support,
    pub stop: Support,
    pub delete: Support,
}

impl Capabilities {
    /// Every operation unsupported for the same reason (e.g. CLI missing).
    pub fn none(reason: impl Into<String>) -> Self {
        let reason = reason.into();
        Self {
            discover: Support::unsupported(reason.clone()),
            observe: Support::unsupported(reason.clone()),
            preview: Support::unsupported(reason.clone()),
            start: Support::unsupported(reason.clone()),
            attach: Support::unsupported(reason.clone()),
            resume: Support::unsupported(reason.clone()),
            reply: Support::unsupported(reason.clone()),
            stop: Support::unsupported(reason.clone()),
            delete: Support::unsupported(reason),
        }
    }

    pub fn get(&self, op: Operation) -> &Support {
        match op {
            Operation::Discover => &self.discover,
            Operation::Observe => &self.observe,
            Operation::Preview => &self.preview,
            Operation::Start => &self.start,
            Operation::Attach => &self.attach,
            Operation::Resume => &self.resume,
            Operation::Reply => &self.reply,
            Operation::Stop => &self.stop,
            Operation::Delete => &self.delete,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn supported_with_a_note_is_still_supported() {
        let stop = Support::supported_as("interrupts the current turn");
        assert!(stop.is_supported());
        assert!(!Support::unsupported("no").is_supported());
        let json = serde_json::to_value(&stop).unwrap();
        assert_eq!(json["support"], "supported_as");
        assert_eq!(serde_json::from_value::<Support>(json).unwrap(), stop);
    }
}
