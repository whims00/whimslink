// whimslink/src/sessions.rs
//
// Lavalink sessions are WebSocket connections owned by a client. The socket is
// how player events get back to the client, so playback and voice tasks look
// the session up here when they need to emit.
//
// A client can ask for resuming (`PATCH /v4/sessions/{id}` with
// `{"resuming": true, "timeout": 60}`). When such a session's socket drops,
// the session is kept for `timeout` seconds with its players still playing,
// events are held back, and a new socket that connects with the same
// `Session-Id` header picks it up again and gets the held events replayed.
// If nobody comes back in time the session and everything it owns is released.

use axum::extract::ws::Message;
use serde_json::Value;
use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::mpsc::UnboundedSender;
use tracing::{debug, info, warn};

/// Events held for a client that is away. The oldest are dropped past this.
const MAX_BUFFERED_EVENTS: usize = 1_000;
pub const DEFAULT_TIMEOUT_SECS: u64 = 60;
const MAX_TIMEOUT_SECS: u64 = 86_400;

struct Session {
    user_id: String,
    tx: Option<UnboundedSender<Message>>,
    resuming: bool,
    timeout: Duration,
    /// Events that could not be delivered, replayed on resume.
    buffer: VecDeque<String>,
    /// Counts sockets that attached, so a late close of an old socket cannot
    /// detach the one that replaced it.
    epoch: u64,
    /// Identifies one detach, so only the matching expiry timer may fire.
    detach_seq: u64,
}

/// What happened when a socket closed.
#[derive(Debug, PartialEq, Eq)]
pub enum Detached {
    /// The session stays for this many seconds, waiting for the client.
    Kept { timeout_secs: u64 },
    /// The session did not ask for resuming and is gone.
    Removed,
    /// A newer socket already took the session over, nothing to do.
    Stale,
}

pub struct Resumed {
    pub epoch: u64,
    pub replay: Vec<String>,
}

type Cleanup = Arc<dyn Fn(&str) + Send + Sync>;

#[derive(Clone, Default)]
pub struct Sessions {
    inner: Arc<Mutex<HashMap<String, Session>>>,
    cleanup: Arc<Mutex<Option<Cleanup>>>,
}

impl Sessions {
    /// Called with a session id when the session is gone for good, to release
    /// its players, voice connections and playback tasks.
    pub fn set_cleanup(&self, cleanup: Cleanup) {
        *self.cleanup.lock().unwrap_or_else(|e| e.into_inner()) = Some(cleanup);
    }

    fn run_cleanup(&self, session_id: &str) {
        let cleanup = self
            .cleanup
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(cleanup) = cleanup {
            cleanup(session_id);
        }
    }

    /// Registers a new session and returns the epoch of its first socket.
    pub fn create(&self, session_id: &str, user_id: &str, tx: UnboundedSender<Message>) -> u64 {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).insert(
            session_id.to_string(),
            Session {
                user_id: user_id.to_string(),
                tx: Some(tx),
                resuming: false,
                timeout: Duration::from_secs(DEFAULT_TIMEOUT_SECS),
                buffer: VecDeque::new(),
                epoch: 1,
                detach_seq: 0,
            },
        );
        1
    }

    /// True while the session exists, connected or waiting to resume. REST
    /// updates naming a session outside this set belong to a session this
    /// node has never seen (or that is already gone for good).
    pub fn contains(&self, session_id: &str) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(session_id)
    }

    /// Whether `resume` would succeed right now.
    pub fn can_resume(&self, session_id: &str, user_id: &str) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(session_id)
            .is_some_and(|session| session.tx.is_none() && session.user_id == user_id)
    }

    /// Attaches a new socket to a session that is waiting for its client.
    pub fn resume(
        &self,
        session_id: &str,
        user_id: &str,
        tx: UnboundedSender<Message>,
    ) -> Option<Resumed> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let session = inner.get_mut(session_id)?;
        if session.tx.is_some() || session.user_id != user_id {
            return None;
        }
        session.tx = Some(tx);
        session.epoch += 1;
        // Invalidates the pending expiry timer.
        session.detach_seq += 1;
        Some(Resumed {
            epoch: session.epoch,
            replay: session.buffer.drain(..).collect(),
        })
    }

    /// Sets resuming and the timeout (seconds). `None` fields stay as they
    /// are. Returns the settings now in effect, or `None` for an unknown session.
    pub fn configure(
        &self,
        session_id: &str,
        resuming: Option<bool>,
        timeout_secs: Option<u64>,
    ) -> Option<(bool, u64)> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let session = inner.get_mut(session_id)?;
        if let Some(resuming) = resuming {
            session.resuming = resuming;
        }
        if let Some(timeout) = timeout_secs {
            session.timeout = Duration::from_secs(timeout.min(MAX_TIMEOUT_SECS));
        }
        Some((session.resuming, session.timeout.as_secs()))
    }

    pub fn settings(&self, session_id: &str) -> Option<(bool, u64)> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(session_id)
            .map(|session| (session.resuming, session.timeout.as_secs()))
    }

    /// The socket with this epoch closed. A resumable session waits for its
    /// client, anything else is released right away.
    pub fn detach(&self, session_id: &str, epoch: u64) -> Detached {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some(session) = inner.get_mut(session_id) else {
            return Detached::Stale;
        };
        if session.epoch != epoch {
            return Detached::Stale;
        }
        if session.resuming && !session.timeout.is_zero() {
            session.tx = None;
            session.detach_seq += 1;
            let seq = session.detach_seq;
            let timeout = session.timeout;
            drop(inner);
            let this = self.clone();
            let id = session_id.to_string();
            tokio::spawn(async move {
                tokio::time::sleep(timeout).await;
                this.expire(&id, seq);
            });
            return Detached::Kept {
                timeout_secs: timeout.as_secs(),
            };
        }
        inner.remove(session_id);
        drop(inner);
        self.run_cleanup(session_id);
        Detached::Removed
    }

    /// The resume window ran out: release the session if nobody came back.
    fn expire(&self, session_id: &str, seq: u64) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let still_waiting = inner
            .get(session_id)
            .is_some_and(|session| session.tx.is_none() && session.detach_seq == seq);
        if !still_waiting {
            return;
        }
        inner.remove(session_id);
        drop(inner);
        info!(
            tag = "ws",
            "Session {session_id} was not resumed in time and has been released."
        );
        self.run_cleanup(session_id);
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

    /// Sends one JSON payload to the session's client. While the client is
    /// away, events are held for it (if the session asked for resuming) and
    /// frequent updates like `playerUpdate` are simply skipped.
    pub fn send(&self, session_id: &str, payload: Value) {
        let kind = payload["type"].as_str().unwrap_or("message").to_string();
        let is_event = payload["op"].as_str() == Some("event");
        let text = payload.to_string();
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some(session) = inner.get_mut(session_id) else {
            if is_event {
                warn!(
                    tag = "ws",
                    "Dropped {kind}: session {session_id} no longer exists."
                );
            } else {
                debug!(
                    tag = "ws",
                    "Dropping {kind} for unknown session {session_id}."
                );
            }
            return;
        };
        if let Some(tx) = &session.tx {
            if tx.send(Message::Text(text.clone())).is_ok() {
                return;
            }
            // The socket is closing and its handler has not detached yet.
        }
        if !is_event {
            return;
        }
        if session.resuming {
            session.buffer.push_back(text);
            while session.buffer.len() > MAX_BUFFERED_EVENTS {
                session.buffer.pop_front();
            }
            debug!(
                tag = "ws",
                "Held {kind} for session {session_id} until it resumes."
            );
        } else {
            warn!(
                tag = "ws",
                "Dropped {kind}: session {session_id} is not connected and does not resume."
            );
        }
    }

    pub fn len(&self) -> usize {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::mpsc::unbounded_channel;

    fn text(message: Message) -> Value {
        match message {
            Message::Text(text) => serde_json::from_str(&text).unwrap(),
            other => panic!("unexpected message {other:?}"),
        }
    }

    fn with_cleanup(sessions: &Sessions) -> Arc<AtomicUsize> {
        let count = Arc::new(AtomicUsize::new(0));
        let seen = count.clone();
        sessions.set_cleanup(Arc::new(move |_| {
            seen.fetch_add(1, Ordering::SeqCst);
        }));
        count
    }

    #[tokio::test]
    async fn a_session_without_resuming_is_released_when_its_socket_closes() {
        let sessions = Sessions::default();
        let cleaned = with_cleanup(&sessions);
        let (tx, mut rx) = unbounded_channel();
        let epoch = sessions.create("s1", "42", tx);
        assert_eq!(sessions.user_id("s1").as_deref(), Some("42"));
        sessions.send("s1", json!({"op": "event", "type": "X"}));
        assert_eq!(text(rx.try_recv().unwrap())["type"], "X");
        assert_eq!(sessions.detach("s1", epoch), Detached::Removed);
        assert_eq!(sessions.len(), 0);
        assert_eq!(cleaned.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_resuming_session_holds_events_and_replays_them_in_order() {
        let sessions = Sessions::default();
        let cleaned = with_cleanup(&sessions);
        let (tx, rx) = unbounded_channel();
        let epoch = sessions.create("s1", "42", tx);
        assert_eq!(
            sessions.configure("s1", Some(true), Some(30)),
            Some((true, 30))
        );

        drop(rx);
        assert_eq!(
            sessions.detach("s1", epoch),
            Detached::Kept { timeout_secs: 30 }
        );
        assert_eq!(
            cleaned.load(Ordering::SeqCst),
            0,
            "players must keep playing"
        );

        sessions.send("s1", json!({"op": "event", "type": "A"}));
        sessions.send("s1", json!({"op": "playerUpdate"}));
        sessions.send("s1", json!({"op": "event", "type": "B"}));

        let (tx2, mut rx2) = unbounded_channel();
        assert!(sessions.can_resume("s1", "42"));
        let resumed = sessions.resume("s1", "42", tx2).expect("resumable");
        let types: Vec<String> = resumed
            .replay
            .iter()
            .map(|m| {
                serde_json::from_str::<Value>(m).unwrap()["type"]
                    .as_str()
                    .unwrap()
                    .to_string()
            })
            .collect();
        assert_eq!(
            types,
            ["A", "B"],
            "events replay in order, updates are not held"
        );

        // New events go straight to the new socket.
        sessions.send("s1", json!({"op": "event", "type": "C"}));
        assert_eq!(text(rx2.try_recv().unwrap())["type"], "C");
    }

    #[tokio::test]
    async fn only_the_same_user_can_take_a_waiting_session_over() {
        let sessions = Sessions::default();
        let (tx, rx) = unbounded_channel();
        let epoch = sessions.create("s1", "42", tx);
        sessions.configure("s1", Some(true), None);
        // Still attached: not resumable.
        let (probe, _) = unbounded_channel();
        assert!(sessions.resume("s1", "42", probe).is_none());
        drop(rx);
        sessions.detach("s1", epoch);
        let (other, _) = unbounded_channel();
        assert!(sessions.resume("s1", "someone else", other).is_none());
        assert!(!sessions.can_resume("s1", "someone else"));
        assert!(sessions
            .resume("nope", "42", unbounded_channel().0)
            .is_none());
    }

    #[tokio::test]
    async fn a_late_close_of_an_old_socket_cannot_detach_the_new_one() {
        let sessions = Sessions::default();
        let cleaned = with_cleanup(&sessions);
        let (tx, rx) = unbounded_channel();
        let old_epoch = sessions.create("s1", "42", tx);
        sessions.configure("s1", Some(true), None);
        drop(rx);
        sessions.detach("s1", old_epoch);
        let resumed = sessions.resume("s1", "42", unbounded_channel().0).unwrap();
        // The old socket's handler reports its close again, late.
        assert_eq!(sessions.detach("s1", old_epoch), Detached::Stale);
        assert_eq!(sessions.len(), 1);
        assert_ne!(resumed.epoch, old_epoch);
        assert_eq!(cleaned.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn an_unclaimed_session_is_released_after_its_timeout() {
        let sessions = Sessions::default();
        let cleaned = with_cleanup(&sessions);
        let (tx, rx) = unbounded_channel();
        let epoch = sessions.create("s1", "42", tx);
        sessions.configure("s1", Some(true), Some(1));
        drop(rx);
        sessions.detach("s1", epoch);
        assert_eq!(sessions.len(), 1);
        tokio::time::sleep(Duration::from_millis(1_300)).await;
        assert_eq!(sessions.len(), 0);
        assert_eq!(cleaned.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn resuming_in_time_cancels_the_expiry() {
        let sessions = Sessions::default();
        let cleaned = with_cleanup(&sessions);
        let (tx, rx) = unbounded_channel();
        let epoch = sessions.create("s1", "42", tx);
        sessions.configure("s1", Some(true), Some(1));
        drop(rx);
        sessions.detach("s1", epoch);
        let (tx2, _rx2) = unbounded_channel();
        sessions.resume("s1", "42", tx2).unwrap();
        tokio::time::sleep(Duration::from_millis(1_300)).await;
        assert_eq!(
            sessions.len(),
            1,
            "the old timer must not kill a resumed session"
        );
        assert_eq!(cleaned.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn the_held_events_are_capped() {
        let sessions = Sessions::default();
        let (tx, rx) = unbounded_channel();
        let epoch = sessions.create("s1", "42", tx);
        sessions.configure("s1", Some(true), None);
        drop(rx);
        sessions.detach("s1", epoch);
        for index in 0..(MAX_BUFFERED_EVENTS + 5) {
            sessions.send("s1", json!({"op": "event", "type": "E", "n": index}));
        }
        let resumed = sessions.resume("s1", "42", unbounded_channel().0).unwrap();
        assert_eq!(resumed.replay.len(), MAX_BUFFERED_EVENTS);
        let first: Value = serde_json::from_str(&resumed.replay[0]).unwrap();
        assert_eq!(first["n"], 5, "the oldest events are the ones dropped");
    }

    #[test]
    fn settings_are_clamped_and_partial_updates_keep_the_rest() {
        let sessions = Sessions::default();
        sessions.create("s1", "42", unbounded_channel().0);
        assert_eq!(sessions.settings("s1"), Some((false, DEFAULT_TIMEOUT_SECS)));
        assert_eq!(sessions.configure("s1", None, Some(5)), Some((false, 5)));
        assert_eq!(sessions.configure("s1", Some(true), None), Some((true, 5)));
        assert_eq!(
            sessions.configure("s1", None, Some(u64::MAX)),
            Some((true, MAX_TIMEOUT_SECS))
        );
        assert!(sessions.configure("missing", Some(true), None).is_none());
    }
}
