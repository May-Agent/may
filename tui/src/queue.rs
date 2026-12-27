//! Message queue for handling user input while agent is processing.

use std::collections::VecDeque;
use std::path::PathBuf;

use jiff::Timestamp;

use may_protocol::session_runtime::PendingUserMessageMode;
use may_protocol::xml::XmlBlock;

/// An attachment to a message.
#[derive(Debug, Clone)]
pub enum Attachment {
    /// Pasted image (saved to session `files/images/`)
    Image {
        /// Path the image was saved to.
        path: PathBuf,
        /// Encoded image bytes.
        data: Vec<u8>,
    },
    /// File reference (@file mention)
    FileReference {
        /// Referenced file path.
        path: PathBuf,
    },
    /// Pasted text (may be saved to file if large)
    PastedText {
        /// Full text content
        content: String,
        /// Path to saved file (for large pastes)
        saved_path: Option<PathBuf>,
    },
}

impl Attachment {
    /// Stable key under which this attachment's image bytes live in the
    /// terminal image cache. `None` for non-image attachments.
    #[must_use]
    pub fn image_cache_key(&self) -> Option<String> {
        match self {
            Self::Image { path, .. } => Some(path.display().to_string()),
            Self::FileReference { .. } | Self::PastedText { .. } => None,
        }
    }
}

/// A pending message in the queue.
#[derive(Debug, Clone)]
pub struct PendingMessage {
    /// Persisted queue entry id assigned by the daemon, when known.
    pub id: Option<i64>,
    /// Message content
    pub content: String,
    /// Structured hidden context injected as a system message for the next run.
    pub hidden_context_xml: Option<XmlBlock>,
    /// Attachments
    pub attachments: Vec<Attachment>,
    /// When the message was queued
    pub queued_at: Timestamp,
    /// Whether this should steer the running agent or wait in the queue.
    pub delivery_mode: PendingUserMessageMode,
    /// ID of an existing chat element already rendering this message (a
    /// bash-mode terminal block); `start_processing` then skips the user
    /// bubble. Transient — not persisted with the queue.
    pub display: Option<String>,
}

impl PendingMessage {
    /// A daemon-reported queued message as a display row: the preview
    /// renders content and delivery mode; its attachments stay server-side
    /// until the turn it starts writes them to history.
    #[must_use]
    pub fn from_wire(msg: &may_protocol::session_runtime::PendingUserMessage) -> Self {
        Self {
            id: msg.id,
            content: msg.content.clone(),
            hidden_context_xml: msg.hidden_context_xml.clone(),
            attachments: Vec::new(),
            queued_at: msg.created_at.parse().unwrap_or_else(|_| Timestamp::now()),
            delivery_mode: msg.delivery_mode,
            display: None,
        }
    }

    /// Whether this pending message is a visible user-authored prompt rather
    /// than a hidden system reminder.
    #[must_use]
    pub fn is_user_visible(&self) -> bool {
        self.hidden_context_xml.is_none()
            && (!self.content.trim().is_empty() || !self.attachments.is_empty())
    }
}

/// Message queue for concurrent user input.
#[derive(Debug, Default)]
pub struct MessageQueue {
    pending_immediate: Option<PendingMessage>,
    queued: VecDeque<PendingMessage>,
}

impl MessageQueue {
    /// Create a new message queue.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Replace the full queue state from a persisted runtime snapshot.
    pub fn replace(
        &mut self,
        pending_immediate: Option<PendingMessage>,
        queued: Vec<PendingMessage>,
    ) {
        self.pending_immediate = pending_immediate;
        self.queued = queued.into_iter().collect();
    }

    /// Enqueue a message using its delivery mode.
    pub fn enqueue(&mut self, msg: PendingMessage) {
        match msg.delivery_mode {
            PendingUserMessageMode::Steer => {
                if let Some(previous) = self.pending_immediate.replace(msg) {
                    self.queued.push_front(previous);
                }
            }
            PendingUserMessageMode::Queue => {
                self.queued.push_back(msg);
            }
        }
    }

    /// Dequeue the next message.
    pub fn dequeue(&mut self) -> Option<PendingMessage> {
        if let Some(message) = self.pending_immediate.take() {
            return Some(message);
        }
        self.queued.pop_front()
    }

    /// Check if queue is empty.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.pending_immediate.is_none() && self.queued.is_empty()
    }

    /// Get number of pending messages.
    #[must_use]
    pub fn len(&self) -> usize {
        usize::from(self.pending_immediate.is_some()) + self.queued.len()
    }

    /// Iterate over pending messages without dequeuing.
    pub fn iter(&self) -> impl Iterator<Item = &PendingMessage> {
        self.pending_immediate.iter().chain(self.queued.iter())
    }

    /// The visible user-authored `steer` message waiting to be injected on the
    /// next tool call / turn boundary, if any.
    #[must_use]
    pub fn pending_steer(&self) -> Option<&PendingMessage> {
        self.pending_immediate
            .as_ref()
            .filter(|msg| msg.is_user_visible())
    }

    /// Remove and return the visible pending `steer` message, if any.
    pub fn take_pending_steer(&mut self) -> Option<PendingMessage> {
        if self
            .pending_immediate
            .as_ref()
            .is_some_and(PendingMessage::is_user_visible)
        {
            self.pending_immediate.take()
        } else {
            None
        }
    }

    /// Iterate over non-immediate queued messages without dequeuing.
    pub fn queued_iter(&self) -> impl Iterator<Item = &PendingMessage> {
        self.queued.iter()
    }
}

#[cfg(test)]
mod tests {
    use super::{MessageQueue, PendingMessage};
    use jiff::Timestamp;
    use may_protocol::session_runtime::PendingUserMessageMode;

    fn message(content: &str, mode: PendingUserMessageMode) -> PendingMessage {
        PendingMessage {
            id: None,
            content: content.to_string(),
            hidden_context_xml: None,
            attachments: Vec::new(),
            queued_at: Timestamp::now(),
            delivery_mode: mode,
            display: None,
        }
    }

    #[test]
    fn steer_message_preempts_queue() {
        let mut queue = MessageQueue::new();
        queue.enqueue(message("queued", PendingUserMessageMode::Queue));
        queue.enqueue(message("steer", PendingUserMessageMode::Steer));

        let first = queue.dequeue().expect("first message");
        let second = queue.dequeue().expect("second message");

        assert_eq!(first.content, "steer");
        assert_eq!(second.content, "queued");
    }

    #[test]
    fn newer_steer_overflows_previous_one() {
        let mut queue = MessageQueue::new();
        queue.enqueue(message("first", PendingUserMessageMode::Steer));
        queue.enqueue(message("second", PendingUserMessageMode::Steer));

        let first = queue.dequeue().expect("first steer");
        let second = queue.dequeue().expect("overflow steer");

        assert_eq!(first.content, "second");
        assert_eq!(second.content, "first");
    }
}
