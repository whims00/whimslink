// whimslink/src/sessions.rs
//
// Lavalink sessions are WebSocket connections owned by a client. The socket is
// the only way to send player events back, so the handler registers a sender
// here and playback/voice tasks look the session up when they need to emit.

use axum::extract::ws::Message;
use serde_json::Value;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};
use tokio::sync::mpsc::UnboundedSender;
use tracing::debug;

#[derive(Clone)]
struct Session {
    user_id: String,
    tx: UnboundedSender<Message>,
}

#[derive(Clone, Default)]
pub struct Sessions {
    inner: Arc<Mutex<HashMap<String, Session>>>,
}

impl Sessions {
    pub fn register(&self, session_id: &str, user_id: &str, tx: UnboundedSender<Message>) {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).insert(
            session_id.to_string(),
            Session {
                user_id: user_id.to_string(),
                tx,
            },
        );
    }

    /// True while a WebSocket for this session is connected. REST updates
    /// naming a session outside this set belong to a dead connection (for
    /// example the node restarted and the client kept the old session id).
    pub fn contains(&self, session_id: &str) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(session_id)
    }

    pub fn unregister(&self, session_id: &str) {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(session_id);
    }

    /// The Discord user id the client identified with when it opened the
    /// socket. Voice identify needs the bot's own user id.
    pub fn user_id(&self, session_id: &str) -> Option<String> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(session_id)
            .map(|session| session.user_id.clone())
    }

    /// Sends one JSON payload on the session's socket. A missing session means
    /// the client already disconnected, so the event is simply dropped.
    pub fn send(&self, session_id: &str, payload: Value) {
        let text = payload.to_string();
        let sender = self
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(session_id)
            .map(|session| session.tx.clone());
        let Some(sender) = sender else {
            debug!(
                tag = "ws",
                "Dropping event for closed session {session_id}."
            );
            return;
        };
        let _ = sender.send(Message::Text(text));
    }

    pub fn len(&self) -> usize {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_closed_session_stops_receiving_events() {
        let sessions = Sessions::default();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        sessions.register("s1", "42", tx);
        assert!(sessions.contains("s1"));
        assert!(!sessions.contains("nope"));
        assert_eq!(sessions.user_id("s1").as_deref(), Some("42"));
        sessions.send("s1", serde_json::json!({"op": "event"}));
        assert!(rx.try_recv().is_ok());
        sessions.unregister("s1");
        assert!(!sessions.contains("s1"));
        assert_eq!(sessions.len(), 0);
        assert!(sessions.user_id("s1").is_none());
        sessions.send("s1", serde_json::json!({"op": "event"}));
        assert!(rx.try_recv().is_err());
    }
}
