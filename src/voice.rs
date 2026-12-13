// whimslink/src/voice.rs
//
// A Discord voice connection, implemented directly from the voice gateway
// protocol (v8). The client hands us the voice server token/endpoint in the
// player update, exactly like Lavalink. We then:
//
//   1. open the voice WebSocket and identify,
//   2. discover our public UDP address,
//   3. select a transport encryption mode and receive the secret key,
//   4. negotiate DAVE end-to-end encryption (required by Discord),
//   5. encrypt and send Opus frames produced by `playback`.
//
// Nothing here logs the voice token.

use crate::sessions::Sessions;
use chacha20poly1305::{
    aead::{Aead, KeyInit, Payload},
    XChaCha20Poly1305, XNonce,
};
use davey::{DaveSession, ProposalsOperationType, OPUS_SILENCE_PACKET};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::{
    borrow::Cow,
    collections::HashMap,
    num::NonZeroU16,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::{
    net::UdpSocket,
    sync::{mpsc, watch},
    time::{interval, timeout, MissedTickBehavior},
};
use tokio_tungstenite::{
    connect_async,
    tungstenite::{protocol::CloseFrame, Error as WebSocketError, Message},
};
use tracing::{debug, info, warn};

const XCHACHA_MODE: &str = "aead_xchacha20_poly1305_rtpsize";

/// How many times in a row a connection may fail before WhimsLink stops
/// retrying with the same credentials. After that it waits for the client to
/// send a fresh voice state, like Lavalink does.
const MAX_RECONNECTS: u32 = 5;

/// Voice gateway close codes where retrying with the same token can never
/// work (bad auth, session gone, kicked from the channel, call ended...).
fn is_fatal_close(code: u16) -> bool {
    matches!(
        code,
        4003 | 4004 | 4005 | 4006 | 4009 | 4011 | 4012 | 4014 | 4016 | 4020 | 4022
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VoiceCredentials {
    pub guild_id: String,
    /// The Lavalink session that owns this player.
    pub lavalink_session: String,
    /// The Discord voice session id from the voice state update.
    pub voice_session: String,
    pub channel_id: String,
    pub user_id: String,
    pub token: String,
    /// Voice server endpoint, e.g. `c-nyc1-1234.discord.media:20443`.
    pub endpoint: String,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VoiceStatus {
    pub connected: bool,
    pub ready: bool,
    pub ping: u32,
}

#[derive(Clone)]
pub struct VoiceHandle {
    pub session_id: String,
    audio: mpsc::Sender<VoiceCommand>,
    status: watch::Receiver<VoiceStatus>,
}

enum VoiceCommand {
    Opus(Vec<u8>),
    /// Five Opus silence frames, then clear the speaking flag.
    Silence,
}

impl VoiceHandle {
    pub fn send_opus(&self, frame: Vec<u8>) -> bool {
        self.audio.try_send(VoiceCommand::Opus(frame)).is_ok()
    }

    pub fn send_silence(&self) {
        let _ = self.audio.try_send(VoiceCommand::Silence);
    }

    pub fn status(&self) -> VoiceStatus {
        *self.status.borrow()
    }

    /// Waits until transport encryption and DAVE are both ready.
    pub async fn wait_ready(&self, wait: Duration) -> Result<VoiceStatus, String> {
        if self.status.borrow().ready {
            return Ok(*self.status.borrow());
        }
        let mut status = self.status.clone();
        let waited = timeout(wait, async {
            loop {
                if status.changed().await.is_err() {
                    return Err("the voice connection was shut down".to_string());
                }
                if status.borrow().ready {
                    return Ok(*status.borrow());
                }
            }
        })
        .await;
        match waited {
            Ok(result) => result,
            Err(_) => Err(format!(
                "the voice connection was not ready within {}s",
                wait.as_secs()
            )),
        }
    }
}

struct VoiceEntry {
    credentials: VoiceCredentials,
    credentials_tx: watch::Sender<Option<VoiceCredentials>>,
    shutdown: watch::Sender<bool>,
    handle: VoiceHandle,
}

#[derive(Clone, Default)]
pub struct VoiceManager {
    inner: Arc<Mutex<HashMap<String, VoiceEntry>>>,
}

impl VoiceManager {
    /// Creates or updates the voice connection for a guild. Player updates are
    /// full snapshots, so an unchanged voice block must not reconnect.
    pub fn ensure(&self, mut credentials: VoiceCredentials, sessions: &Sessions) -> VoiceHandle {
        let guild = credentials.guild_id.clone();
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        // Some clients resend voice credentials without channelId/userId
        // (the standard Lavalink voice object only carries token, sessionId
        // and endpoint). DAVE needs the real snowflakes for its MLS group id,
        // so reuse the ones already known for this guild instead of
        // overwriting them with "".
        if let Some(existing) = inner.get(&guild).map(|entry| entry.credentials.clone()) {
            if credentials.channel_id.parse::<u64>().is_err()
                && existing.channel_id.parse::<u64>().is_ok()
            {
                credentials.channel_id = existing.channel_id;
            }
            if credentials.user_id.parse::<u64>().is_err()
                && existing.user_id.parse::<u64>().is_ok()
            {
                credentials.user_id = existing.user_id;
            }
        }
        if let Some(entry) = inner.get_mut(&guild) {
            if entry.credentials == credentials {
                return entry.handle.clone();
            }
            entry.credentials = credentials.clone();
            let _ = entry.credentials_tx.send(Some(credentials));
            return entry.handle.clone();
        }

        let (audio_tx, audio_rx) = mpsc::channel(256);
        let (status_tx, status_rx) = watch::channel(VoiceStatus::default());
        let (credentials_tx, credentials_rx) = watch::channel(Some(credentials.clone()));
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let handle = VoiceHandle {
            session_id: credentials.lavalink_session.clone(),
            audio: audio_tx,
            status: status_rx,
        };
        tokio::spawn(run_voice(
            credentials_rx,
            audio_rx,
            status_tx,
            shutdown_rx,
            sessions.clone(),
        ));
        inner.insert(
            guild,
            VoiceEntry {
                credentials,
                credentials_tx,
                shutdown: shutdown_tx,
                handle: handle.clone(),
            },
        );
        handle
    }

    pub fn remove_session(&self, session_id: &str) -> usize {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let before = inner.len();
        inner.retain(|_, entry| {
            if entry.credentials.lavalink_session == session_id {
                let _ = entry.shutdown.send(true);
                false
            } else {
                true
            }
        });
        before - inner.len()
    }

    pub fn remove_guild(&self, guild_id: &str) {
        if let Some(entry) = self
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(guild_id)
        {
            let _ = entry.shutdown.send(true);
        }
    }

    /// Tears down one guild's voice connection, but only when the given
    /// Lavalink session owns it. Used by `DELETE .../players/{guildId}`.
    pub fn remove_guild_for_session(&self, guild_id: &str, session_id: &str) -> bool {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let owned = inner
            .get(guild_id)
            .is_some_and(|entry| entry.credentials.lavalink_session == session_id);
        if !owned {
            return false;
        }
        if let Some(entry) = inner.remove(guild_id) {
            let _ = entry.shutdown.send(true);
        }
        true
    }

    pub fn remove_lavalink_session(&self, session_id: &str) -> usize {
        self.remove_session(session_id)
    }

    pub fn len(&self) -> usize {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    pub fn ready_len(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .filter(|entry| entry.handle.status.borrow().ready)
            .count()
    }
}

enum SessionEnd {
    Shutdown,
    Reload,
    /// Worth retrying with the same credentials.
    Closed(String),
    /// Discord closed the socket with a code no retry can fix.
    Fatal {
        code: u16,
        reason: String,
    },
}

fn close_end(frame: Option<CloseFrame<'static>>) -> SessionEnd {
    match frame {
        Some(frame) => {
            let code: u16 = frame.code.into();
            let reason = frame.reason.to_string();
            if is_fatal_close(code) {
                SessionEnd::Fatal { code, reason }
            } else {
                SessionEnd::Closed(format!(
                    "voice websocket closed with code {code} ({reason})"
                ))
            }
        }
        None => SessionEnd::Closed("voice websocket closed without a close code".into()),
    }
}

fn websocket_connect_error(error: WebSocketError) -> String {
    match error {
        WebSocketError::Http(response) => {
            let headers = response.headers();
            let header = |name| {
                headers
                    .get(name)
                    .and_then(|value| value.to_str().ok())
                    .unwrap_or("unavailable")
            };
            let body = response.body().as_deref().map(|body| {
                String::from_utf8_lossy(body)
                    .chars()
                    .take(512)
                    .collect::<String>()
            });
            format!(
                "websocket handshake rejected with HTTP {}; server={}, content-type={}, cf-ray={}, response body (up to 512 chars)={body:?}",
                response.status(),
                header("server"),
                header("content-type"),
                header("cf-ray"),
            )
        }
        error => format!("websocket connect failed: {error}"),
    }
}

fn voice_gateway_url(endpoint: &str) -> String {
    let endpoint = endpoint.trim();
    let (authority_and_path, query) = endpoint.split_once('?').unwrap_or((endpoint, ""));
    let scheme_end = authority_and_path.find("://").map_or(0, |index| index + 3);
    let has_path = authority_and_path[scheme_end..].contains('/');
    let base = if has_path {
        authority_and_path.to_string()
    } else {
        format!("{authority_and_path}/")
    };
    let query = query
        .split('&')
        .filter(|parameter| !parameter.is_empty() && !parameter.starts_with("v="))
        .chain(std::iter::once("v=8"))
        .collect::<Vec<_>>()
        .join("&");
    format!("{base}?{query}")
}

/// Waits until the client hands over new voice credentials. Returns false when
/// the connection was shut down instead.
async fn wait_for_new_credentials(
    credentials_rx: &mut watch::Receiver<Option<VoiceCredentials>>,
    shutdown: &mut watch::Receiver<bool>,
) -> bool {
    tokio::select! {
        changed = credentials_rx.changed() => changed.is_ok() && !*shutdown.borrow(),
        _ = shutdown.changed() => false,
    }
}

/// Which required snowflake field is missing/invalid in these credentials,
/// if any. DAVE cannot start without both, and retrying the same
/// credentials will always fail the same way.
fn invalid_credential_field(credentials: &VoiceCredentials) -> Option<&'static str> {
    if credentials.channel_id.parse::<u64>().is_err() {
        Some("channelId")
    } else if credentials.user_id.parse::<u64>().is_err() {
        Some("user id")
    } else {
        None
    }
}

fn emit_closed(sessions: &Sessions, credentials: &VoiceCredentials, code: u16, reason: &str) {
    sessions.send(
        &credentials.lavalink_session,
        json!({
            "op": "event",
            "type": "WebSocketClosedEvent",
            "guildId": credentials.guild_id,
            "code": code,
            "reason": reason,
            "byRemote": true,
        }),
    );
}

async fn run_voice(
    mut credentials_rx: watch::Receiver<Option<VoiceCredentials>>,
    mut audio_rx: mpsc::Receiver<VoiceCommand>,
    status: watch::Sender<VoiceStatus>,
    mut shutdown: watch::Receiver<bool>,
    sessions: Sessions,
) {
    let mut backoff = 1u64;
    let mut failures = 0u32;
    loop {
        if *shutdown.borrow() {
            break;
        }
        let Some(credentials) = credentials_rx.borrow().clone() else {
            break;
        };
        // Bad credentials are deterministic: connecting would only fail at
        // DAVE init, over and over. Skip the retry loop and wait for the
        // client to hand over a corrected voice update instead.
        if let Some(field) = invalid_credential_field(&credentials) {
            warn!(
                tag = "voice",
                "Voice connection for guild {} not started: credentials are missing a valid {field}. The client must send voice.channelId (the standard Lavalink voice object omits it, but DAVE needs the real channel snowflake). Waiting for new voice credentials.",
                credentials.guild_id
            );
            emit_closed(
                &sessions,
                &credentials,
                1006,
                &format!("missing valid {field}"),
            );
            if !wait_for_new_credentials(&mut credentials_rx, &mut shutdown).await {
                break;
            }
            backoff = 1;
            failures = 0;
            continue;
        }
        let result = voice_session(
            &credentials,
            &mut audio_rx,
            &mut credentials_rx,
            &status,
            &mut shutdown,
        )
        .await;
        let was_ready = status.borrow().ready;
        let _ = status.send(VoiceStatus::default());
        match result {
            SessionEnd::Shutdown => break,
            SessionEnd::Reload => {
                backoff = 1;
                failures = 0;
                continue;
            }
            SessionEnd::Fatal { code, reason } => {
                warn!(
                    tag = "voice",
                    "Voice connection for guild {} was closed by Discord (code {code}, {reason}). Waiting for new voice credentials.",
                    credentials.guild_id
                );
                emit_closed(&sessions, &credentials, code, &reason);
                if !wait_for_new_credentials(&mut credentials_rx, &mut shutdown).await {
                    break;
                }
                backoff = 1;
                failures = 0;
            }
            SessionEnd::Closed(reason) => {
                if was_ready {
                    // It worked for a while, so this is a fresh drop.
                    failures = 0;
                    backoff = 1;
                }
                failures += 1;
                if failures > MAX_RECONNECTS {
                    warn!(
                        tag = "voice",
                        "Voice connection for guild {} closed: {reason}. Giving up after {MAX_RECONNECTS} attempts; waiting for new voice credentials.",
                        credentials.guild_id
                    );
                    emit_closed(&sessions, &credentials, 1006, &reason);
                    if !wait_for_new_credentials(&mut credentials_rx, &mut shutdown).await {
                        break;
                    }
                    backoff = 1;
                    failures = 0;
                    continue;
                }
                warn!(
                    tag = "voice",
                    "Voice connection for guild {} closed: {reason}. Reconnecting in {backoff}s (attempt {failures}/{MAX_RECONNECTS}).",
                    credentials.guild_id
                );
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_secs(backoff)) => {}
                    _ = credentials_rx.changed() => {}
                    _ = shutdown.changed() => {}
                }
                backoff = (backoff * 2).min(15);
            }
        }
    }
    let _ = status.send(VoiceStatus::default());
    tokio::time::sleep(Duration::from_millis(50)).await;
    while audio_rx.try_recv().is_ok() {}
}

async fn voice_session(
    credentials: &VoiceCredentials,
    audio_rx: &mut mpsc::Receiver<VoiceCommand>,
    credentials_rx: &mut watch::Receiver<Option<VoiceCredentials>>,
    status: &watch::Sender<VoiceStatus>,
    shutdown: &mut watch::Receiver<bool>,
) -> SessionEnd {
    let raw_endpoint = credentials.endpoint.trim();
    if raw_endpoint.is_empty() {
        return SessionEnd::Closed("empty voice endpoint".into());
    }
    let endpoint_url = if raw_endpoint.starts_with("wss://") || raw_endpoint.starts_with("ws://") {
        raw_endpoint.to_string()
    } else {
        format!("wss://{raw_endpoint}")
    };
    let url = voice_gateway_url(&endpoint_url);

    let socket = match timeout(Duration::from_secs(15), connect_async(&url)).await {
        Ok(Ok((socket, _response))) => socket,
        Ok(Err(error)) => {
            let has_scheme =
                raw_endpoint.starts_with("wss://") || raw_endpoint.starts_with("ws://");
            let has_query = raw_endpoint.contains('?');
            let has_path = raw_endpoint
                .trim_start_matches("wss://")
                .trim_start_matches("ws://")
                .contains('/');
            return SessionEnd::Closed(format!(
                "{} (endpoint_has_scheme={has_scheme}, endpoint_has_path={has_path}, endpoint_has_query={has_query}, voice_session_present={}, token_present={})",
                websocket_connect_error(error),
                !credentials.voice_session.is_empty(),
                !credentials.token.is_empty(),
            ));
        }
        Err(_) => return SessionEnd::Closed("websocket connect timed out".into()),
    };
    let (mut write, mut read) = socket.split();

    // Wait for Hello so the heartbeat interval is known. Discord sends it
    // immediately after the socket opens.
    let heartbeat_ms = loop {
        let message = tokio::select! {
            message = read.next() => message,
            _ = shutdown.changed() => return SessionEnd::Shutdown,
        };
        match message {
            Some(Ok(Message::Text(text))) => {
                if let Ok(value) = serde_json::from_str::<Value>(&text) {
                    if value["op"].as_u64() == Some(8) {
                        break value["d"]["heartbeat_interval"].as_u64().unwrap_or(41_250);
                    }
                }
            }
            Some(Ok(Message::Ping(payload))) => {
                let _ = write.send(Message::Pong(payload)).await;
            }
            Some(Ok(Message::Close(frame))) => return close_end(frame),
            Some(Err(error)) => {
                return SessionEnd::Closed(format!("websocket error during hello: {error}"));
            }
            None => return SessionEnd::Closed("websocket ended during hello".into()),
            _ => {}
        }
    };

    let identify = json!({
        "op": 0,
        "d": {
            "server_id": credentials.guild_id,
            "user_id": credentials.user_id,
            "session_id": credentials.voice_session,
            "token": credentials.token,
            "max_dave_protocol_version": 1,
        }
    });
    if send_json(&mut write, identify).await.is_err() {
        return SessionEnd::Closed("could not send identify".into());
    }

    let mut heartbeat = interval(Duration::from_millis(heartbeat_ms.clamp(5_000, 120_000)));
    heartbeat.set_missed_tick_behavior(MissedTickBehavior::Delay);
    heartbeat.tick().await;

    let mut transport: Option<Transport> = None;
    let mut dave: Option<DaveState> = None;
    let mut udp: Option<UdpSocket> = None;
    let mut ssrc: Option<u32> = None;
    let mut last_seq: i64 = -1;
    let mut speaking = false;
    let mut was_ready = false;
    let mut ping = 0u32;
    let mut pending_ping: Option<Instant> = None;
    let mut dropped_frames = 0u32;
    // The external sender can in theory arrive before we have a DAVE session.
    let mut early_external_sender: Option<Vec<u8>> = None;

    loop {
        tokio::select! {
            message = read.next() => {
                match message {
                    Some(Ok(Message::Text(text))) => {
                        let Ok(value) = serde_json::from_str::<Value>(&text) else { continue };
                        if let Some(seq) = value["seq"].as_i64() {
                            last_seq = seq;
                        }
                        let op = value["op"].as_u64().unwrap_or(u64::MAX);
                        match op {
                            2 => {
                                let Some(ip) = value["d"]["ip"].as_str() else {
                                    return SessionEnd::Closed("ready without an IP".into());
                                };
                                let Some(port) = value["d"]["port"].as_u64() else {
                                    return SessionEnd::Closed("ready without a port".into());
                                };
                                let Some(voice_ssrc) = value["d"]["ssrc"].as_u64() else {
                                    return SessionEnd::Closed("ready without an SSRC".into());
                                };
                                ssrc = Some(voice_ssrc as u32);
                                let modes: Vec<String> = value["d"]["modes"]
                                    .as_array()
                                    .map(|list| list.iter().filter_map(Value::as_str).map(str::to_string).collect())
                                    .unwrap_or_default();
                                if !modes.iter().any(|mode| mode == XCHACHA_MODE) {
                                    return SessionEnd::Closed(format!(
                                        "voice server did not offer {XCHACHA_MODE} (offered: {modes:?})"
                                    ));
                                }
                                match udp_handshake(ip, port as u16, voice_ssrc as u32).await {
                                    Ok((socket, address, local_port)) => {
                                        let select = json!({
                                            "op": 1,
                                            "d": {
                                                "protocol": "udp",
                                                "data": {
                                                    "address": address,
                                                    "port": local_port,
                                                    "mode": XCHACHA_MODE,
                                                }
                                            }
                                        });
                                        if send_json(&mut write, select).await.is_err() {
                                            return SessionEnd::Closed("could not select protocol".into());
                                        }
                                        udp = Some(socket);
                                    }
                                    Err(error) => return SessionEnd::Closed(format!("UDP handshake failed: {error}")),
                                }
                            }
                            4 => {
                                let mode = value["d"]["mode"].as_str().unwrap_or_default();
                                if mode != XCHACHA_MODE {
                                    return SessionEnd::Closed(format!(
                                        "voice server selected unsupported mode {mode:?}"
                                    ));
                                }
                                let Some(key) = value["d"]["secret_key"].as_array() else {
                                    return SessionEnd::Closed("session description without a key".into());
                                };
                                let key: Vec<u8> = key.iter().filter_map(Value::as_u64).map(|v| v as u8).collect();
                                if key.len() != 32 {
                                    return SessionEnd::Closed("session description had a bad key".into());
                                }
                                let mut secret = [0u8; 32];
                                secret.copy_from_slice(&key);
                                let version = value["d"]["dave_protocol_version"].as_u64().unwrap_or(0) as u16;
                                if version > 0 {
                                    match DaveState::new(version, credentials) {
                                        Ok(mut state) => {
                                            match state.key_package() {
                                                Ok(package) => {
                                                    if send_binary(&mut write, 26, &package).await.is_err() {
                                                        return SessionEnd::Closed("could not send the MLS key package".into());
                                                    }
                                                }
                                                Err(error) => warn!(tag = "voice", "Could not create the MLS key package: {error}."),
                                            }
                                            if let Some(payload) = early_external_sender.take() {
                                                if let Err(error) = state.set_external_sender(&payload) {
                                                    warn!(tag = "voice", "Could not set the MLS external sender: {error}.");
                                                }
                                            }
                                            dave = Some(state);
                                        }
                                        Err(error) => return SessionEnd::Closed(format!("DAVE init failed: {error}")),
                                    }
                                }
                                transport = Some(Transport::new(secret, ssrc.unwrap_or(0)));
                                info!(
                                    tag = "voice",
                                    "Voice transport ready for guild {} (DAVE v{version}).",
                                    credentials.guild_id
                                );
                            }
                            5 => {}
                            6 => {
                                ping = pending_ping.take().map(|sent| sent.elapsed().as_millis() as u32).unwrap_or(ping);
                            }
                            // 11 = clients connected, 13 = a client left. Both describe
                            // other people in the channel, not our own connection.
                            11 | 13 => {}
                            21 => {
                                let Some(state) = dave.as_mut() else { continue };
                                let transition = value["d"]["transition_id"].as_u64().unwrap_or(0) as u16;
                                let version = value["d"]["protocol_version"].as_u64().unwrap_or(0) as u16;
                                if state.prepare_transition(transition, version) && transition != 0 {
                                    let ready = json!({"op": 23, "d": {"transition_id": transition}});
                                    let _ = send_json(&mut write, ready).await;
                                }
                            }
                            22 => {
                                let Some(state) = dave.as_mut() else { continue };
                                let transition = value["d"]["transition_id"].as_u64().unwrap_or(0) as u16;
                                state.execute_transition(transition);
                            }
                            24 => {
                                let Some(state) = dave.as_mut() else { continue };
                                let epoch = value["d"]["epoch"].as_u64().unwrap_or(0);
                                let version = value["d"]["protocol_version"].as_u64().unwrap_or(0) as u16;
                                if let Some(package) = state.prepare_epoch(epoch, version) {
                                    let _ = send_binary(&mut write, 26, &package).await;
                                }
                            }
                            _ => {}
                        }
                    }
                    Some(Ok(Message::Binary(bytes))) => {
                        if bytes.len() < 3 {
                            continue;
                        }
                        last_seq = u16::from_be_bytes([bytes[0], bytes[1]]) as i64;
                        let op = bytes[2];
                        let payload = &bytes[3..];
                        let Some(state) = dave.as_mut() else {
                            if op == 25 {
                                early_external_sender = Some(payload.to_vec());
                            }
                            continue;
                        };
                        match op {
                            25 => {
                                // The key package already went out when the session
                                // was created. Only record the external sender here;
                                // a second key package would replace the first one
                                // the server is about to use for our Welcome.
                                match state.set_external_sender(payload) {
                                    Ok(()) => debug!(tag = "voice", "Set the MLS external sender."),
                                    Err(error) => warn!(tag = "voice", "Could not set the MLS external sender: {error}."),
                                }
                            }
                            27 => match state.proposals(payload) {
                                Ok(Some(reply)) => {
                                    let _ = send_binary(&mut write, 28, &reply).await;
                                }
                                Ok(None) => {}
                                Err(error) => warn!(tag = "voice", "Could not process MLS proposals: {error}."),
                            },
                            29 | 30 => {
                                if payload.len() < 2 {
                                    warn!(tag = "voice", "Ignoring a truncated MLS message (opcode {op}).");
                                    continue;
                                }
                                let transition = u16::from_be_bytes([payload[0], payload[1]]);
                                let body = &payload[2..];
                                let outcome = if op == 29 {
                                    state.commit(transition, body)
                                } else {
                                    state.welcome(transition, body).map(|()| true)
                                };
                                match outcome {
                                    Ok(true) => {
                                        info!(
                                            tag = "voice",
                                            "Processed an MLS {} for guild {} (transition {transition}).",
                                            if op == 29 { "commit" } else { "welcome" },
                                            credentials.guild_id
                                        );
                                        if transition != 0 {
                                            let ready = json!({"op": 23, "d": {"transition_id": transition}});
                                            let _ = send_json(&mut write, ready).await;
                                        }
                                    }
                                    Ok(false) => {}
                                    Err(error) => {
                                        warn!(
                                            tag = "voice",
                                            "Could not process an MLS {}: {error}. Re-joining the DAVE group.",
                                            if op == 29 { "commit" } else { "welcome" }
                                        );
                                        let _ = send_json(&mut write, json!({
                                            "op": 31,
                                            "d": {"transition_id": transition}
                                        })).await;
                                        match state.recover() {
                                            Ok(package) => {
                                                let _ = send_binary(&mut write, 26, &package).await;
                                            }
                                            Err(error) => warn!(tag = "voice", "Could not re-initialize DAVE: {error}."),
                                        }
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        let _ = write.send(Message::Pong(payload)).await;
                    }
                    Some(Ok(Message::Close(frame))) => return close_end(frame),
                    Some(Err(error)) => return SessionEnd::Closed(format!("voice websocket error: {error}")),
                    None => return SessionEnd::Closed("voice websocket ended".into()),
                    _ => {}
                }
            }
            _ = heartbeat.tick() => {
                pending_ping = Some(Instant::now());
                let beat = json!({
                    "op": 3,
                    "d": { "t": now_ms(), "seq_ack": last_seq }
                });
                if send_json(&mut write, beat).await.is_err() {
                    return SessionEnd::Closed("could not send heartbeat".into());
                }
            }
            command = audio_rx.recv(), if transport.is_some() && dave.as_ref().is_none_or(DaveState::can_encrypt) => {
                let Some(command) = command else { continue };
                let Some(current_transport) = transport.as_mut() else { continue };
                if !speaking {
                    let _ = send_json(&mut write, json!({
                        "op": 5,
                        "d": { "speaking": 1, "delay": 0, "ssrc": ssrc.unwrap_or(0) }
                    })).await;
                    speaking = true;
                }
                match command {
                    VoiceCommand::Opus(frame) => {
                        if let Err(error) = send_frame(&mut write, udp.as_ref(), current_transport, dave.as_mut(), &frame, false).await {
                            dropped_frames += 1;
                            if dropped_frames == 1 || dropped_frames % 250 == 0 {
                                warn!(
                                    tag = "voice",
                                    "Dropped {dropped_frames} voice frame(s) in guild {} so far: {error}.",
                                    credentials.guild_id
                                );
                            }
                        }
                    }
                    VoiceCommand::Silence => {
                        for _ in 0..5 {
                            if let Err(error) = send_frame(&mut write, udp.as_ref(), current_transport, dave.as_mut(), &OPUS_SILENCE_PACKET, true).await {
                                debug!(tag = "voice", "Could not send silence: {error}.");
                                break;
                            }
                            tokio::time::sleep(Duration::from_millis(20)).await;
                        }
                        if speaking {
                            let _ = send_json(&mut write, json!({
                                "op": 5,
                                "d": { "speaking": 0, "delay": 0, "ssrc": ssrc.unwrap_or(0) }
                            })).await;
                            speaking = false;
                        }
                    }
                }
            }
            changed = credentials_rx.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    return SessionEnd::Shutdown;
                }
                return SessionEnd::Reload;
            }
            _ = shutdown.changed() => {
                if *shutdown.borrow() {
                    if speaking {
                        let _ = send_json(&mut write, json!({
                            "op": 5,
                            "d": { "speaking": 0, "delay": 0, "ssrc": ssrc.unwrap_or(0) }
                        })).await;
                    }
                    return SessionEnd::Shutdown;
                }
            }
        }

        let ready = transport.is_some() && dave.as_ref().is_none_or(DaveState::can_encrypt);
        if ready != was_ready {
            was_ready = ready;
            let _ = status.send(VoiceStatus {
                connected: transport.is_some(),
                ready,
                ping,
            });
            if ready {
                info!(
                    tag = "voice",
                    "Voice connection ready for guild {}.", credentials.guild_id
                );
            }
        } else if ready && ping != status.borrow().ping {
            let _ = status.send(VoiceStatus {
                connected: true,
                ready: true,
                ping,
            });
        }
    }
}

async fn send_frame(
    write: &mut futures_util::stream::SplitSink<
        tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
        Message,
    >,
    udp: Option<&UdpSocket>,
    transport: &mut Transport,
    dave: Option<&mut DaveState>,
    opus: &[u8],
    silence: bool,
) -> Result<(), String> {
    let Some(udp) = udp else {
        return Err("no UDP socket".into());
    };
    if !silence && dave.as_ref().is_some_and(|state| !state.can_encrypt()) {
        return Err("DAVE is not ready".into());
    }
    // DAVE protocol version 0 means the channel dropped back to plain
    // transport encryption (someone without DAVE support is in it).
    // The frame length for the RTP timestamp has to come from the plain Opus
    // packet. After DAVE the payload is ciphertext, and reading an Opus header
    // out of that gives random durations (and a wobbling, distorted sound).
    let duration_ms = opus_duration_ms(opus);
    let packet: Cow<'_, [u8]> = match dave {
        Some(state) if state.protocol_version != 0 => state
            .session
            .encrypt_opus(opus)
            .map_err(|error| format!("DAVE encrypt failed: {error}"))?,
        _ => Cow::Borrowed(opus),
    };
    let encrypted = transport.encrypt(&packet, duration_ms)?;
    udp.send(&encrypted)
        .await
        .map_err(|error| format!("UDP send failed: {error}"))?;
    let _ = write; // the sink is used by the caller for speaking updates
    Ok(())
}

async fn send_json<S>(sink: &mut S, value: Value) -> Result<(), ()>
where
    S: SinkExt<Message> + Unpin,
{
    sink.send(Message::Text(value.to_string()))
        .await
        .map_err(|_| ())
}

async fn send_binary<S>(sink: &mut S, opcode: u8, payload: &[u8]) -> Result<(), ()>
where
    S: SinkExt<Message> + Unpin,
{
    let mut message = Vec::with_capacity(payload.len() + 1);
    message.push(opcode);
    message.extend_from_slice(payload);
    sink.send(Message::Binary(message)).await.map_err(|_| ())
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

async fn udp_handshake(ip: &str, port: u16, ssrc: u32) -> Result<(UdpSocket, String, u16), String> {
    let socket = UdpSocket::bind("0.0.0.0:0")
        .await
        .map_err(|error| format!("could not bind UDP: {error}"))?;
    socket
        .connect((ip, port))
        .await
        .map_err(|error| format!("could not connect UDP to {ip}:{port}: {error}"))?;

    let mut request = [0u8; 74];
    request[0] = 0;
    request[1] = 1;
    request[2] = 0;
    request[3] = 70;
    request[4..8].copy_from_slice(&ssrc.to_be_bytes());

    let mut response = [0u8; 74];
    for _ in 0..3 {
        socket
            .send(&request)
            .await
            .map_err(|error| format!("could not send IP discovery: {error}"))?;
        match timeout(Duration::from_secs(5), socket.recv(&mut response)).await {
            Ok(Ok(size)) if size >= 74 => {
                let address = String::from_utf8_lossy(&response[8..72])
                    .trim_end_matches('\0')
                    .to_string();
                let local_port = u16::from_be_bytes([response[72], response[73]]);
                if address.is_empty() {
                    return Err("IP discovery returned an empty address".into());
                }
                return Ok((socket, address, local_port));
            }
            Ok(Ok(size)) => return Err(format!("IP discovery returned only {size} bytes")),
            Ok(Err(error)) => return Err(format!("IP discovery failed: {error}")),
            Err(_) => continue,
        }
    }
    Err("IP discovery timed out".into())
}

struct Transport {
    key: [u8; 32],
    sequence: u16,
    timestamp: u32,
    nonce: u32,
    ssrc: u32,
}

impl Transport {
    fn new(key: [u8; 32], ssrc: u32) -> Self {
        let random = uuid::Uuid::new_v4();
        let bytes = random.as_bytes();
        Self {
            key,
            sequence: u16::from_be_bytes([bytes[0], bytes[1]]),
            timestamp: u32::from_be_bytes([bytes[2], bytes[3], bytes[4], bytes[5]]),
            nonce: 0,
            ssrc,
        }
    }

    /// `duration_ms` is the playback length of the packet, taken from the
    /// plain Opus data before any DAVE encryption.
    fn encrypt(&mut self, opus: &[u8], duration: f32) -> Result<Vec<u8>, String> {
        let header = self.header();
        let mut nonce_bytes = [0u8; 24];
        nonce_bytes[..4].copy_from_slice(&self.nonce.to_be_bytes());
        let cipher = XChaCha20Poly1305::new((&self.key).into());
        let nonce = XNonce::from(nonce_bytes);
        let encrypted = cipher
            .encrypt(
                &nonce,
                Payload {
                    msg: opus,
                    aad: &header,
                },
            )
            .map_err(|_| "transport encryption failed".to_string())?;

        self.sequence = self.sequence.wrapping_add(1);
        self.timestamp = self
            .timestamp
            .wrapping_add((duration * 48.0).round() as u32);
        self.nonce = self.nonce.wrapping_add(1);

        let mut packet = Vec::with_capacity(header.len() + encrypted.len() + 4);
        packet.extend_from_slice(&header);
        packet.extend_from_slice(&encrypted);
        packet.extend_from_slice(&nonce_bytes[..4]);
        Ok(packet)
    }

    fn header(&self) -> [u8; 12] {
        let mut header = [0u8; 12];
        header[0] = 0x80;
        header[1] = 0x78;
        header[2..4].copy_from_slice(&self.sequence.to_be_bytes());
        header[4..8].copy_from_slice(&self.timestamp.to_be_bytes());
        header[8..12].copy_from_slice(&self.ssrc.to_be_bytes());
        header
    }
}

/// Duration of an Opus packet in milliseconds, from the TOC byte (RFC 6716).
pub fn opus_duration_ms(packet: &[u8]) -> f32 {
    if packet.is_empty() {
        return 20.0;
    }
    let config = packet[0] >> 3;
    let frame_ms = match config {
        0..=3 => [10.0, 20.0, 40.0, 60.0][(config & 0b11) as usize],
        4..=7 => [10.0, 20.0, 40.0, 60.0][(config & 0b11) as usize],
        8..=11 => [10.0, 20.0, 40.0, 60.0][(config & 0b11) as usize],
        12..=13 => [10.0, 20.0][(config & 0b1) as usize],
        14..=15 => [10.0, 20.0][(config & 0b1) as usize],
        16..=19 => [2.5, 5.0, 10.0, 20.0][(config & 0b11) as usize],
        20..=23 => [2.5, 5.0, 10.0, 20.0][(config & 0b11) as usize],
        24..=27 => [2.5, 5.0, 10.0, 20.0][(config & 0b11) as usize],
        _ => [2.5, 5.0, 10.0, 20.0][(config & 0b11) as usize],
    };
    let frames = match packet[0] & 0b11 {
        0 => 1,
        1 | 2 => 2,
        _ => packet.get(1).map(|value| value & 0x3F).unwrap_or(1) as u32,
    };
    frame_ms * frames as f32
}

struct DaveState {
    session: DaveSession,
    protocol_version: u16,
    pending: HashMap<u16, u16>,
    user_id: u64,
    channel_id: u64,
}

impl DaveState {
    fn new(version: u16, credentials: &VoiceCredentials) -> Result<Self, String> {
        let version = NonZeroU16::new(version).ok_or("DAVE version 0")?;
        let user_id = credentials
            .user_id
            .parse::<u64>()
            .map_err(|_| "the bot user id is missing or not a snowflake".to_string())?;
        let channel_id = credentials
            .channel_id
            .parse::<u64>()
            .map_err(|_| "voice credentials have no valid channelId (client must send voice.channelId)".to_string())?;
        let session = DaveSession::new(version, user_id, channel_id, None)
            .map_err(|error| format!("{error}"))?;
        Ok(Self {
            session,
            protocol_version: version.get(),
            pending: HashMap::new(),
            user_id,
            channel_id,
        })
    }

    fn can_encrypt(&self) -> bool {
        self.protocol_version == 0 || self.session.can_encrypt()
    }

    fn key_package(&mut self) -> Result<Vec<u8>, String> {
        self.session
            .create_key_package()
            .map_err(|error| format!("{error}"))
    }

    fn set_external_sender(&mut self, payload: &[u8]) -> Result<(), String> {
        self.session
            .set_external_sender(payload)
            .map_err(|error| format!("{error}"))
    }

    /// Starts over after a commit or welcome we could not process, and returns
    /// the fresh key package to send to the server.
    fn recover(&mut self) -> Result<Vec<u8>, String> {
        let version = NonZeroU16::new(self.protocol_version).ok_or("DAVE is not active")?;
        self.session
            .reinit(version, self.user_id, self.channel_id, None)
            .map_err(|error| format!("{error}"))?;
        self.pending.clear();
        self.key_package()
    }

    /// Marks the transition announced by a commit or welcome as prepared. The
    /// keys switch right away for transition 0, otherwise on opcode 22.
    fn prepare_mls_transition(&mut self, transition: u16) -> Result<(), String> {
        self.session
            .prepare_transition(transition, self.protocol_version)
            .map_err(|error| format!("{error}"))?;
        if transition != 0 {
            self.pending.insert(transition, self.protocol_version);
        }
        Ok(())
    }

    fn proposals(&mut self, payload: &[u8]) -> Result<Option<Vec<u8>>, String> {
        let Some((&operation, proposals)) = payload.split_first() else {
            return Err("empty proposals payload".into());
        };
        let operation = match operation {
            0 => ProposalsOperationType::APPEND,
            1 => ProposalsOperationType::REVOKE,
            other => return Err(format!("unknown proposals operation {other}")),
        };
        let result = self
            .session
            .process_proposals(operation, proposals, None)
            .map_err(|error| format!("{error}"))?;
        Ok(result.map(|result| {
            let mut reply = result.commit;
            if let Some(welcome) = result.welcome {
                reply.extend_from_slice(&welcome);
            }
            reply
        }))
    }

    fn commit(&mut self, transition: u16, commit: &[u8]) -> Result<bool, String> {
        let processed = self
            .session
            .process_commit(commit)
            .map_err(|error| format!("{error}"))?;
        if processed {
            self.prepare_mls_transition(transition)?;
        }
        Ok(processed)
    }

    fn welcome(&mut self, transition: u16, welcome: &[u8]) -> Result<(), String> {
        self.session
            .process_welcome(welcome, None)
            .map_err(|error| format!("{error}"))?;
        self.prepare_mls_transition(transition)
    }

    fn prepare_transition(&mut self, transition: u16, version: u16) -> bool {
        self.pending.insert(transition, version);
        if let Err(error) = self.session.prepare_transition(transition, version) {
            warn!(
                tag = "voice",
                "Could not prepare DAVE transition {transition}: {error}."
            );
            self.pending.remove(&transition);
            return false;
        }
        if transition == 0 {
            self.protocol_version = version;
            false
        } else {
            true
        }
    }

    fn execute_transition(&mut self, transition: u16) {
        match self.session.execute_transition(transition) {
            Ok(true) => {
                if let Some(version) = self.pending.remove(&transition) {
                    self.protocol_version = version;
                    if version == 0 {
                        self.session.set_passthrough_mode(true, None);
                    }
                }
            }
            Ok(false) => {
                debug!(
                    tag = "voice",
                    "DAVE transition {transition} was not pending."
                );
            }
            Err(error) => warn!(
                tag = "voice",
                "Could not execute DAVE transition {transition}: {error}."
            ),
        }
    }

    fn prepare_epoch(&mut self, epoch: u64, version: u16) -> Option<Vec<u8>> {
        if epoch != 1 || version == 0 {
            return None;
        }
        if let Err(error) = self.session.reinit(
            NonZeroU16::new(version).unwrap(),
            self.user_id,
            self.channel_id,
            None,
        ) {
            warn!(
                tag = "voice",
                "Could not re-initialize DAVE for the new epoch: {error}."
            );
            return None;
        }
        self.protocol_version = version;
        self.pending.clear();
        match self.key_package() {
            Ok(package) => Some(package),
            Err(error) => {
                warn!(
                    tag = "voice",
                    "Could not create a key package for the new epoch: {error}."
                );
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opus_durations_match_the_toc() {
        // TOC config byte selects the frame size; frame count selects repeats.
        // config=28 falls into the 2.5/5/10/20ms table, one frame => 2.5 ms.
        assert_eq!(opus_duration_ms(&[0b1110_0000, 0x01]), 2.5);
        // Same config, two frames => 5.0 ms.
        assert_eq!(opus_duration_ms(&[0b1110_0001, 0x01]), 5.0);
        // config=14 => 10 ms frame, one frame.
        assert_eq!(opus_duration_ms(&[0b0111_0000, 0x01]), 10.0);
        // Empty packets are treated as 20 ms.
        assert_eq!(opus_duration_ms(&[]), 20.0);
    }

    #[test]
    fn missing_snowflakes_are_reported_as_invalid_credentials() {
        let credentials = |channel_id: &str, user_id: &str| VoiceCredentials {
            guild_id: "1".into(),
            lavalink_session: "s".into(),
            voice_session: "vs".into(),
            channel_id: channel_id.into(),
            user_id: user_id.into(),
            token: "t".into(),
            endpoint: "e".into(),
        };
        // The standard Lavalink voice object has no channelId: after a node
        // restart a resend built from it reaches us with "".
        assert_eq!(
            invalid_credential_field(&credentials("", "42")),
            Some("channelId")
        );
        assert_eq!(
            invalid_credential_field(&credentials("123", "")),
            Some("user id")
        );
        assert_eq!(invalid_credential_field(&credentials("123", "42")), None);
    }

    #[test]
    fn only_unrecoverable_close_codes_are_fatal() {
        // 4014: kicked or channel deleted, 4006: session no longer valid.
        assert!(is_fatal_close(4014));
        assert!(is_fatal_close(4006));
        assert!(is_fatal_close(4004));
        // 4015: the voice server crashed, a reconnect is exactly right.
        assert!(!is_fatal_close(4015));
        assert!(!is_fatal_close(4021));
        assert!(!is_fatal_close(1006));
    }

    #[test]
    fn voice_gateway_url_uses_root_path_when_endpoint_has_no_path() {
        assert_eq!(
            voice_gateway_url("wss://c-syd01.discord.media:2053"),
            "wss://c-syd01.discord.media:2053/?v=8"
        );
    }

    #[test]
    fn voice_gateway_url_preserves_endpoint_path_and_replaces_version() {
        assert_eq!(
            voice_gateway_url("seas.discord.media:443/1549548948367212697?v=4"),
            "seas.discord.media:443/1549548948367212697?v=8"
        );
    }

    #[test]
    fn timestamp_step_ignores_the_payload_bytes() {
        // A DAVE-encrypted payload starts with arbitrary bytes. The timestamp
        // must still advance by exactly one 20 ms frame (960 samples).
        let mut transport = Transport::new([1u8; 32], 7);
        let start = transport.timestamp;
        transport.encrypt(&[0x07, 0x13, 0x37, 0x42], 20.0).unwrap();
        transport.encrypt(&[0xFC, 0xAA, 0xBB], 20.0).unwrap();
        assert_eq!(transport.timestamp.wrapping_sub(start), 1920);
    }

    #[test]
    fn rtp_header_has_the_expected_shape_and_sequence_wraps() {
        let mut transport = Transport::new([7u8; 32], 1234);
        let header = transport.header();
        assert_eq!(&header[..2], &[0x80, 0x78]);
        assert_eq!(&header[8..12], &1234u32.to_be_bytes());
        transport.sequence = u16::MAX;
        assert!(transport.encrypt(&[0xF8, 0xFF, 0xFE], 20.0).is_ok());
        assert_eq!(transport.sequence, 0);
    }

    #[test]
    fn transport_round_trips_an_opus_packet() {
        let key = [9u8; 32];
        let mut transport = Transport::new(key, 42);
        let opus = [0xF8, 0xFF, 0xFE];
        let packet = transport.encrypt(&opus, opus_duration_ms(&opus)).unwrap();
        // The header used for encryption is the state before transport.encrypt
        // incremented sequence/timestamp.
        let used_seq = transport.sequence.wrapping_sub(1);
        let used_ts = transport
            .timestamp
            .wrapping_sub((opus_duration_ms(&opus) * 48.0).round() as u32);
        let mut used = [0u8; 12];
        used[0] = 0x80;
        used[1] = 0x78;
        used[2..4].copy_from_slice(&used_seq.to_be_bytes());
        used[4..8].copy_from_slice(&used_ts.to_be_bytes());
        used[8..12].copy_from_slice(&transport.header()[8..12]);
        assert_eq!(&packet[..12], &used[..]);
        let nonce = u32::from_be_bytes(packet[packet.len() - 4..].try_into().unwrap());
        let mut nonce_bytes = [0u8; 24];
        nonce_bytes[..4].copy_from_slice(&nonce.to_be_bytes());
        let cipher = XChaCha20Poly1305::new((&key).into());
        let decrypted = cipher
            .decrypt(
                &XNonce::from(nonce_bytes),
                Payload {
                    msg: &packet[12..packet.len() - 4],
                    aad: &packet[..12],
                },
            )
            .unwrap();
        assert_eq!(decrypted, opus);
        assert_eq!(packet.len(), 12 + opus.len() + 16 + 4);
    }
}
