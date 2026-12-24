//! In-process change notifications. Receivers re-read the store; events carry only identifiers.

use tokio::sync::broadcast;

#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// An inbox item was stored.
    Item { owner: String, cursor: i64, handle: String, kind: String },
    /// A conversation changed status.
    Conversation { handle: String },
    /// A credential was revoked or its rights changed.
    Access { agent: String },
    /// Block settings changed: the server rebuilds the application on the same listener.
    Reload,
    /// Something else the console shows changed: `projects`, `routes`, `memory`, `tokens`, `connections`, ...
    Changed { topic: &'static str },
}

pub struct Bus {
    tx: broadcast::Sender<Event>,
}

impl Default for Bus {
    fn default() -> Self {
        Self { tx: broadcast::channel(1024).0 }
    }
}

impl Bus {
    pub fn emit(&self, event: Event) {
        let _ = self.tx.send(event);
    }
    /// A lagged receiver must re-read the store rather than fail.
    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.tx.subscribe()
    }
}
