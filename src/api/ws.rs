// whimslink/src/api/ws.rs
use crate::AppState;
use axum::{
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        State,
    },
    http::{HeaderMap, StatusCode},
    response::Response,
};
use serde_json::json;
use std::sync::Arc;
use tokio::sync::mpsc;
use tracing::info;
use uuid::Uuid;

use futures_util::StreamExt;

/// GET /v4/websocket
/// The bot connects here first. We hand it a sessionId and later push events through this socket.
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

    Ok(ws.on_upgrade(move |socket| run_socket(socket, state, user_id, client_name)))
}

async fn run_socket(
    mut socket: WebSocket,
    state: Arc<AppState>,
    user_id: String,
    client_name: String,
) {
    let session_id: String = Uuid::new_v4()
        .simple()
        .to_string()
        .chars()
        .take(16)
        .collect();
    info!(
        tag = "ws",
        "Client connected: {client_name} (user {user_id}, session {session_id})."
    );

    // Register the session before sending "ready": clients act on ready
    // immediately (session PATCH, player updates), and those REST calls must
    // already find the session instead of racing the registration below.
    let (tx, mut rx) = mpsc::unbounded_channel::<Message>();
    state.sessions.register(&session_id, &user_id, tx);

    let ready = json!({ "op": "ready", "resumed": false, "sessionId": session_id }).to_string();
    if socket.send(Message::Text(ready)).await.is_err() {
        state.sessions.unregister(&session_id);
        return;
    }

    // Drive the socket and the playback event channel in one task: incoming
    // frames from the client are ignored (heartbeats answered), while anything
    // playback pushes is sent back. The whole socket lives here, so no splitting
    // is needed.
    loop {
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

    // A session owns its players. Release them, its voice connections, and its
    // playback tracks when the socket closes — the client never has to delete
    // every guild explicitly.
    let removed_players = state.players.remove_session(&session_id);
    let removed_voice = state.voice.remove_lavalink_session(&session_id);
    state.playback.remove_session(&session_id);
    state.sessions.unregister(&session_id);
    drop(rx);
    info!(
        tag = "ws",
        "Client disconnected (session {session_id}); removed {removed_players} player(s), {removed_voice} voice connection(s)."
    );
}
