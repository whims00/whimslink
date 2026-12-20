// whimslink/src/api/ws.rs
use crate::AppState;
use axum::{
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        State,
    },
    http::{HeaderMap, HeaderValue, StatusCode},
    response::Response,
};
use futures_util::StreamExt;
use serde_json::json;
use std::sync::Arc;
use tokio::sync::mpsc;
use tracing::info;
use uuid::Uuid;

/// GET /v4/websocket
///
/// The bot connects here first and gets a sessionId. Events are pushed back
/// through this socket later. If the bot sends a `Session-Id` header for a
/// session that asked for resuming and is still waiting, that session is
/// picked up again instead of a new one being made.
pub async fn handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Result<Response, StatusCode> {
    // Lavalink v4 clients must send these. Authorization was already checked by the auth layer.
    let user_id = headers
        .get("user-id")
        .and_then(|v| v.to_str().ok())
        .ok_or(StatusCode::BAD_REQUEST)?
        .to_string();
    let client_name = headers
        .get("client-name")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("unknown")
        .to_string();
    let requested_session = headers
        .get("session-id")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_string);

    let will_resume = requested_session
        .as_deref()
        .is_some_and(|id| state.sessions.can_resume(id, &user_id));

    let mut response = ws.on_upgrade(move |socket| {
        run_socket(socket, state, user_id, client_name, requested_session)
    });
    response.headers_mut().insert(
        "session-resumed",
        HeaderValue::from_static(if will_resume { "true" } else { "false" }),
    );
    Ok(response)
}

fn new_session_id() -> String {
    Uuid::new_v4()
        .simple()
        .to_string()
        .chars()
        .take(16)
        .collect()
}

async fn run_socket(
    mut socket: WebSocket,
    state: Arc<AppState>,
    user_id: String,
    client_name: String,
    requested_session: Option<String>,
) {
    let (tx, mut rx) = mpsc::unbounded_channel::<Message>();

    let resumed = requested_session.as_deref().and_then(|id| {
        state
            .sessions
            .resume(id, &user_id, tx.clone())
            .map(|resumed| (id.to_string(), resumed))
    });
    let (session_id, epoch, replay, is_resumed) = match resumed {
        Some((id, resumed)) => (id, resumed.epoch, resumed.replay, true),
        None => {
            let id = new_session_id();
            let epoch = state.sessions.create(&id, &user_id, tx);
            (id, epoch, Vec::new(), false)
        }
    };
    if is_resumed {
        info!(
            tag = "ws",
            "Client resumed: {client_name} (user {user_id}, session {session_id}), replaying {} event(s).",
            replay.len()
        );
    } else {
        info!(
            tag = "ws",
            "Client connected: {client_name} (user {user_id}, session {session_id})."
        );
    }

    let ready =
        json!({ "op": "ready", "resumed": is_resumed, "sessionId": session_id }).to_string();
    let mut alive = socket.send(Message::Text(ready)).await.is_ok();
    if alive {
        // Events that happened while the client was away come right after ready.
        for event in replay {
            if socket.send(Message::Text(event)).await.is_err() {
                alive = false;
                break;
            }
        }
    }

    // One task drives both directions: incoming frames are ignored (pings are
    // answered), and anything playback pushes goes back to the client.
    while alive {
        tokio::select! {
            incoming = socket.next() => {
                match incoming {
                    Some(Ok(Message::Close(_))) => break,
                    Some(Ok(Message::Ping(payload))) => {
                        let _ = socket.send(Message::Pong(payload)).await;
                    }
                    Some(Ok(_)) => {}
                    Some(Err(_)) | None => break,
                }
            }
            outgoing = rx.recv() => {
                let Some(outgoing) = outgoing else { break };
                if socket.send(outgoing).await.is_err() {
                    break;
                }
            }
        }
    }

    // A session that asked for resuming keeps its players and waits for the
    // client. Any other session releases everything it owns now.
    drop(rx);
    match state.sessions.detach(&session_id, epoch) {
        crate::sessions::Detached::Kept { timeout_secs } => info!(
            tag = "ws",
            "Client disconnected (session {session_id}). Keeping it for {timeout_secs}s so it can resume."
        ),
        crate::sessions::Detached::Removed => info!(
            tag = "ws",
            "Client disconnected (session {session_id}); session released."
        ),
        crate::sessions::Detached::Stale => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::Config, lyrics, metrics, playback, players, sessions, sources, sponsorblock, voice,
    };
    use serde_json::Value;
    use std::time::{Duration, Instant};
    use tokio_tungstenite::{
        connect_async, tungstenite::client::IntoClientRequest,
        tungstenite::Message as ClientMessage,
    };

    fn test_state() -> Arc<AppState> {
        let config = Config::default();
        let spotify = sources::spotify::SpotifySource::new(
            &config.sources.spotify,
            &config.resolve,
            &config.cache,
        )
        .expect("spotify source");
        let youtube = sources::youtube::YoutubeSource::new(false, &config.resolve, &config.cache);
        let state = Arc::new(AppState {
            spotify,
            youtube,
            sources: sources::ExtraSources::new(&config.sources),
            players: Arc::new(players::Players::default()),
            voice: voice::VoiceManager::default(),
            playback: playback::PlaybackManager::default(),
            sponsorblock: sponsorblock::SponsorBlock::new(config.sponsorblock.clone()),
            lyrics: lyrics::Lyrics::new(&config.lyrics.providers),
            sessions: sessions::Sessions::default(),
            metrics: metrics::SystemMetrics::new().expect("metrics"),
            network: crate::network::NetworkMetrics::new(),
            network_traffic: crate::network::NetworkTrafficMetrics::new(),
            started_at: Instant::now(),
            config,
        });
        crate::install_session_cleanup(&state);
        state
    }

    async fn serve(state: Arc<AppState>) -> std::net::SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = crate::api::router(state);
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        addr
    }

    type Client = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;

    /// Connects like a Lavalink client does, returning the socket, the
    /// `Session-Resumed` header and the `ready` message.
    async fn connect(
        addr: std::net::SocketAddr,
        password: &str,
        session: Option<&str>,
    ) -> (Client, String, Value) {
        let mut request = format!("ws://{addr}/v4/websocket")
            .into_client_request()
            .unwrap();
        let headers = request.headers_mut();
        headers.insert("Authorization", password.parse().unwrap());
        headers.insert("User-Id", "42".parse().unwrap());
        headers.insert("Client-Name", "test/1.0".parse().unwrap());
        if let Some(session) = session {
            headers.insert("Session-Id", session.parse().unwrap());
        }
        let (mut socket, response) = connect_async(request).await.expect("websocket handshake");
        let resumed_header = response
            .headers()
            .get("session-resumed")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("missing")
            .to_string();
        let ready = next_json(&mut socket).await;
        (socket, resumed_header, ready)
    }

    async fn next_json(socket: &mut Client) -> Value {
        loop {
            let message = tokio::time::timeout(Duration::from_secs(3), socket.next())
                .await
                .expect("a message within 3s")
                .expect("socket still open")
                .expect("valid frame");
            if let ClientMessage::Text(text) = message {
                return serde_json::from_str(&text).unwrap();
            }
        }
    }

    async fn configure(
        addr: std::net::SocketAddr,
        password: &str,
        session: &str,
        resuming: bool,
        timeout: u64,
    ) {
        let response = reqwest::Client::new()
            .patch(format!("http://{addr}/v4/sessions/{session}"))
            .header("Authorization", password)
            .json(&json!({"resuming": resuming, "timeout": timeout}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let body: Value = response.json().await.unwrap();
        assert_eq!(body, json!({"resuming": resuming, "timeout": timeout}));
    }

    async fn wait_until(what: &str, mut condition: impl FnMut() -> bool) {
        for _ in 0..60 {
            if condition() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("timed out waiting for: {what}");
    }

    #[tokio::test]
    async fn a_client_that_dropped_resumes_its_session_and_gets_the_events_it_missed() {
        let state = test_state();
        let addr = serve(state.clone()).await;
        let password = state.config.server.password.clone();

        let (socket, header, ready) = connect(addr, &password, None).await;
        assert_eq!(header, "false");
        assert_eq!(ready["op"], "ready");
        assert_eq!(ready["resumed"], false);
        let session = ready["sessionId"].as_str().unwrap().to_string();

        configure(addr, &password, &session, true, 30).await;

        // The connection drops without a goodbye, like a network blip.
        drop(socket);
        wait_until("the session to be marked as waiting", || {
            state.sessions.can_resume(&session, "42")
        })
        .await;
        assert_eq!(
            state.sessions.len(),
            1,
            "the session must survive the disconnect"
        );

        // Things that happen while the client is away.
        state.sessions.send(
            &session,
            json!({"op": "event", "type": "TrackEndEvent", "guildId": "1"}),
        );
        state
            .sessions
            .send(&session, json!({"op": "playerUpdate", "guildId": "1"}));
        state.sessions.send(
            &session,
            json!({"op": "event", "type": "TrackStartEvent", "guildId": "1"}),
        );

        let (mut socket, header, ready) = connect(addr, &password, Some(&session)).await;
        assert_eq!(header, "true");
        assert_eq!(ready["resumed"], true);
        assert_eq!(ready["sessionId"], json!(session));
        assert_eq!(next_json(&mut socket).await["type"], "TrackEndEvent");
        assert_eq!(next_json(&mut socket).await["type"], "TrackStartEvent");

        // And it is a live session again.
        state
            .sessions
            .send(&session, json!({"op": "event", "type": "LiveEvent"}));
        assert_eq!(next_json(&mut socket).await["type"], "LiveEvent");

        // Closing it politely this time still keeps the session for resuming.
        socket.close(None).await.ok();
        wait_until("the session to wait again", || {
            state.sessions.can_resume(&session, "42")
        })
        .await;
    }

    #[tokio::test]
    async fn a_session_that_did_not_ask_to_resume_is_gone_after_a_disconnect() {
        let state = test_state();
        let addr = serve(state.clone()).await;
        let password = state.config.server.password.clone();

        let (socket, _, ready) = connect(addr, &password, None).await;
        let session = ready["sessionId"].as_str().unwrap().to_string();
        drop(socket);
        wait_until("the session to be released", || state.sessions.len() == 0).await;

        // Asking to resume it anyway just starts a fresh session.
        let (_socket, header, ready) = connect(addr, &password, Some(&session)).await;
        assert_eq!(header, "false");
        assert_eq!(ready["resumed"], false);
        assert_ne!(ready["sessionId"], json!(session));
    }

    #[tokio::test]
    async fn a_session_nobody_comes_back_for_is_released_when_the_timeout_ends() {
        let state = test_state();
        let addr = serve(state.clone()).await;
        let password = state.config.server.password.clone();

        let (socket, _, ready) = connect(addr, &password, None).await;
        let session = ready["sessionId"].as_str().unwrap().to_string();
        configure(addr, &password, &session, true, 1).await;
        drop(socket);
        wait_until("the session to start waiting", || {
            state.sessions.can_resume(&session, "42")
        })
        .await;
        tokio::time::sleep(Duration::from_millis(1_400)).await;
        assert_eq!(state.sessions.len(), 0);

        let (_socket, header, ready) = connect(addr, &password, Some(&session)).await;
        assert_eq!(header, "false");
        assert_eq!(ready["resumed"], false);
    }

    #[tokio::test]
    async fn the_session_routes_report_settings_and_reject_unknown_sessions() {
        let state = test_state();
        let addr = serve(state.clone()).await;
        let password = state.config.server.password.clone();
        let client = reqwest::Client::new();

        let (_socket, _, ready) = connect(addr, &password, None).await;
        let session = ready["sessionId"].as_str().unwrap().to_string();
        let body: Value = client
            .get(format!("http://{addr}/v4/sessions/{session}"))
            .header("Authorization", &password)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(body, json!({"resuming": false, "timeout": 60}));

        let missing = client
            .patch(format!("http://{addr}/v4/sessions/doesnotexist"))
            .header("Authorization", &password)
            .json(&json!({"resuming": true}))
            .send()
            .await
            .unwrap();
        assert_eq!(missing.status(), 404);
    }
}
