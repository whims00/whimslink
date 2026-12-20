// whimslink/src/api/rest.rs
use crate::{
    cache::CacheStats,
    playback::{PlaybackContext, PlaybackRequest},
    players::{self, Player},
    sources::{spotify::is_spotify_identifier, track::Track},
    voice::VoiceCredentials,
    AppState,
};
use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    response::Html,
    Json,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{collections::HashMap, sync::Arc};
use tracing::{debug, info, warn};

/// Lavalink-style error body for a session id this node has no live
/// WebSocket for (node restarted, or the client kept a pre-restart id).
fn unknown_session(session_id: &str, guild_id: Option<&str>) -> (StatusCode, Json<Value>) {
    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let target = match guild_id {
        Some(guild) => format!("player update for guild {guild}"),
        None => "session update".to_string(),
    };
    warn!(
        tag = "player",
        "Rejecting {target} on unknown session {session_id}. The node has no live connection for it (restarted, or a stale session id): the client must use the sessionId from the latest \"ready\" op and resend voice credentials for guilds it is still connected to."
    );
    (
        StatusCode::NOT_FOUND,
        Json(json!({
            "timestamp": timestamp,
            "status": 404,
            "error": "Session not found",
            "message": format!("No live session {session_id}; reconnected clients get a new sessionId from the ready op and must resend voice credentials."),
            "path": "/v4/sessions/"
        })),
    )
}

pub async fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

pub async fn info(State(state): State<Arc<AppState>>) -> Json<Value> {
    // Claims Lavalink v4 protocol. If a client complains about the version, this is the place to tweak.
    Json(json!({
        "version": { "semver": "4.0.0", "major": 4, "minor": 0, "patch": 0, "preRelease": null },
        "buildTime": 0,
        "git": { "branch": "main", "commit": "whimslink", "commitTime": 0 },
        "jvm": "n/a (rust)",
        "lavaplayer": "n/a (whimslink)",
        "sourceManagers": source_managers(&state),
        "filters": [],
        "plugins": []
    }))
}

pub async fn dashboard() -> Html<&'static str> {
    Html(include_str!("../dashboard.html"))
}

fn cache_json(stats: &CacheStats) -> Value {
    json!({
        "entries": stats.entries,
        "hits": stats.hits,
        "misses": stats.misses,
        "evictions": stats.evictions,
        "hitRate": stats.hit_rate()
    })
}

fn source_managers(state: &AppState) -> Vec<&'static str> {
    let mut names = vec!["youtube", "spotify"];
    names.extend(state.sources.names());
    names
}

pub async fn stats(State(state): State<Arc<AppState>>) -> Json<Value> {
    let players = state.players.len();
    let playing_players = state.players.playing_len();
    let resources = state.metrics.snapshot();
    let metadata = state.spotify.metadata_cache_stats();
    let isrc = state.spotify.isrc_cache_stats();
    let tracks = state.youtube.cache_stats();
    let misses = state.youtube.miss_stats();
    let (resolved, failed, slots) = state.youtube.resolution_stats();
    let network_entries = state.network.snapshot();
    let network_history: Vec<Value> = network_entries
        .iter()
        .map(|entry| {
            json!({
                "timestamp": entry.timestamp_ms,
                "downloadMbps": entry.download_mbps,
                "uploadMbps": entry.upload_mbps,
                "latencyMs": entry.latency_ms,
                "rating": entry.rating,
                "error": entry.error
            })
        })
        .collect();
    let latest_network = network_entries.last();
    let traffic_entries = state.network_traffic.snapshot();
    let traffic_history: Vec<Value> = traffic_entries
        .iter()
        .map(|entry| {
            json!({
                "timestamp": entry.timestamp_ms,
                "downloadMbps": entry.download_mbps,
                "uploadMbps": entry.upload_mbps
            })
        })
        .collect();
    let latest_traffic = traffic_entries.last();
    Json(json!({
        "players": players,
        "playingPlayers": playing_players,
        "uptime": state.started_at.elapsed().as_millis() as u64,
        "memory": {
            "free": resources.system_memory_available,
            "used": resources.process_resident_memory,
            "allocated": resources.process_virtual_memory,
            "reservable": resources.system_memory_total,
            "systemTotal": resources.system_memory_total,
            "systemUsed": resources.system_memory_used,
            "systemAvailable": resources.system_memory_available,
            "processResident": resources.process_resident_memory,
            "processVirtual": resources.process_virtual_memory
        },
        "cpu": {
            "sampledAt": resources.sampled_at_ms,
            "cores": resources.cpu_cores,
            "systemLoad": resources.system_cpu_usage as f64 / 100.0,
            "lavalinkLoad": if resources.cpu_cores == 0 { 0.0 } else {
                resources.process_cpu_usage as f64 / (resources.cpu_cores as f64 * 100.0)
            },
            "systemPercent": resources.system_cpu_usage,
            "processPercent": resources.process_cpu_usage
        },
        "frameStats": null,
        "cache": {
            "metadata": cache_json(&metadata),
            "isrc": cache_json(&isrc),
            "tracks": cache_json(&tracks),
            "misses": cache_json(&misses)
        },
        "resolve": {
            "mode": state.spotify.mode().label(),
            "resolved": resolved,
            "failed": failed,
            "freeSlots": slots,
            "breakerOpen": state.youtube.breaker_open()
        },
        "network": {
            "downloadMbps": latest_network.and_then(|entry| entry.download_mbps),
            "uploadMbps": latest_network.and_then(|entry| entry.upload_mbps),
            "latencyMs": latest_network.and_then(|entry| entry.latency_ms),
            "rating": latest_network.map(|entry| entry.rating).unwrap_or("pending"),
            "error": latest_network.and_then(|entry| entry.error.as_deref()),
            "history": network_history
        },
        "traffic": {
            "downloadMbps": latest_traffic.map(|entry| entry.download_mbps),
            "uploadMbps": latest_traffic.map(|entry| entry.upload_mbps),
            "history": traffic_history
        }
    }))
}

pub async fn get_players(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
) -> Json<Value> {
    Json(Value::Array(state.players.for_session(&session_id)))
}

/// PATCH /v4/sessions/{sessionId}/players/{guildId}
///
/// The node does not stream audio yet, but it does mirror NodeLink's playback
/// behaviour: a Spotify track is resolved to YouTube audio when it is played,
/// not when the collection is loaded. Resolution happens in the background and
/// is cached, so the next request for the same track is instant.
pub async fn update_player(
    State(state): State<Arc<AppState>>,
    Path((session_id, guild_id)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    // A session this node has never seen (or that already disconnected):
    // accepting the update would create an orphan player whose events go
    // nowhere and that has no voice credentials, failing far away from the
    // actual mistake. Lavalink answers 404 here too.
    if !state.sessions.contains(&session_id) {
        return Err(unknown_session(&session_id, Some(&guild_id)));
    }
    let mut parts: Vec<String> = Vec::new();

    let explicit_track = matches!(body.pointer("/track/encoded"), Some(Value::String(_)));
    let raw_encoded = body
        .pointer("/track/encoded")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let raw_user_data = body
        .pointer("/track/userData")
        .filter(|value| value.is_object())
        .cloned();
    let decoded = match body.pointer("/track/encoded") {
        Some(Value::Null) => {
            parts.push("stop track".into());
            Some(None)
        }
        Some(Value::String(encoded)) => {
            parts.push("play encoded track".into());
            Some(Track::decode(encoded).ok())
        }
        _ => None,
    };
    if let Some(id) = body.pointer("/track/identifier").and_then(Value::as_str) {
        parts.push(format!("play {id}"));
    }
    if let Some(v) = body.get("position").and_then(Value::as_u64) {
        parts.push(format!("seek {v}ms"));
    }
    if let Some(v) = body.get("volume").and_then(Value::as_u64) {
        parts.push(format!("volume {v}"));
    }
    if let Some(v) = body.get("paused").and_then(Value::as_bool) {
        parts.push(if v { "pause".into() } else { "resume".into() });
    }
    // Never log voice.token, it is a credential for the user's voice session.
    let voice_endpoint = body
        .pointer("/voice/endpoint")
        .and_then(Value::as_str)
        .map(str::to_string);
    if let Some(ep) = voice_endpoint.as_deref() {
        parts.push(format!("voice {ep}"));
    }
    let what = if parts.is_empty() {
        "no changes".to_string()
    } else {
        parts.join(", ")
    };
    info!(
        tag = "player",
        "Update for guild {guild_id} (session {session_id}): {what}."
    );

    let existing = state.players.get(&players::key(&session_id, &guild_id));
    let track = match decoded {
        Some(track) => track,
        None => existing.as_ref().and_then(|player| player.track.clone()),
    };
    let wants_audio = track.as_ref().is_some_and(|track| {
        matches!(track.source_name.as_str(), "spotify" | "deezer") && !is_resolved_audio(track)
    });

    let player = Player {
        session_id: session_id.clone(),
        guild_id: guild_id.clone(),
        track: track.clone(),
        // A new track brings its own encoded string and userData. Otherwise the
        // ones stored for the track that is already playing stay.
        encoded: if explicit_track {
            raw_encoded.clone()
        } else {
            existing.as_ref().and_then(|player| player.encoded.clone())
        },
        user_data: if explicit_track {
            raw_user_data.clone().unwrap_or_else(|| json!({}))
        } else {
            existing
                .as_ref()
                .map(|player| player.user_data.clone())
                .unwrap_or_else(|| json!({}))
        },
        volume: body
            .get("volume")
            .and_then(Value::as_u64)
            .or_else(|| existing.as_ref().map(|player| player.volume))
            .unwrap_or(100),
        paused: body
            .get("paused")
            .and_then(Value::as_bool)
            .or_else(|| existing.as_ref().map(|player| player.paused))
            .unwrap_or(false),
        voice_endpoint: voice_endpoint.clone().or_else(|| {
            existing
                .as_ref()
                .and_then(|player| player.voice_endpoint.clone())
        }),
        position_ms: body
            .get("position")
            .and_then(Value::as_u64)
            .or_else(|| existing.as_ref().map(|player| player.position_ms))
            .unwrap_or(0),
        connected: voice_endpoint.is_some(),
        updated_at: std::time::Instant::now(),
    };
    let key = players::key(&session_id, &guild_id);
    state
        .players
        .update(player.clone(), state.config.player.max_players);

    let voice = voice_endpoint
        .clone()
        .as_deref()
        .filter(|ep| !ep.is_empty())
        .and_then(|_| {
            Some(VoiceCredentials {
                guild_id: guild_id.clone(),
                lavalink_session: session_id.clone(),
                voice_session: body
                    .pointer("/voice/sessionId")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                channel_id: body
                    .pointer("/voice/channelId")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                user_id: state.sessions.user_id(&session_id).unwrap_or_default(),
                token: body
                    .pointer("/voice/token")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                endpoint: voice_endpoint.clone()?,
            })
        });

    // Only an explicit `position` in this request is a seek. Anything else
    // (pause, volume, shuffle, loop, ...) must leave the playhead alone.
    let position_ms = body.get("position").and_then(Value::as_u64);
    let context = PlaybackContext {
        youtube: state.youtube.clone(),
        sessions: state.sessions.clone(),
        voice: state.voice.clone(),
        players: state.players.clone(),
        audio: state.config.audio.clone(),
        sponsorblock: state.sponsorblock.clone(),
        lyrics: state.lyrics.clone(),
        sources: state.sources.clone(),
    };
    state.playback.update(
        &session_id,
        &guild_id,
        context,
        PlaybackRequest {
            track: player.track.clone(),
            encoded: player.encoded.clone(),
            user_data: player.user_data.clone(),
            explicit_track,
            position_ms,
            volume: player.volume,
            paused: player.paused,
            voice,
        },
    );

    if wants_audio {
        if let Some(track) = player.track.clone() {
            let state = state.clone();
            let guild = guild_id.clone();
            tokio::spawn(async move {
                match state.youtube.resolve_spotify_track(&track).await {
                    Ok(resolved) => {
                        info!(
                            tag = "player",
                            "Resolved guild {guild} track \"{}\" to YouTube ({}).",
                            track.title,
                            resolved.identifier
                        );
                        state.players.resolve(&key, (*resolved).clone());
                    }
                    Err(error) => {
                        debug!(
                            tag = "player",
                            "Could not resolve guild {guild} track: {error}"
                        )
                    }
                }
            });
        }
    }

    Ok(Json(player.to_json()))
}

fn is_resolved_audio(track: &Track) -> bool {
    track
        .uri
        .as_deref()
        .is_some_and(|uri| uri.contains("youtube.com") || uri.contains("youtu.be"))
}

pub async fn destroy_player(
    State(state): State<Arc<AppState>>,
    Path((session_id, guild_id)): Path<(String, String)>,
) -> StatusCode {
    info!(
        tag = "player",
        "Destroy for guild {guild_id} (session {session_id})."
    );
    state.players.remove(&session_id, &guild_id);
    // Stop the track and close the voice connection too. Without this the
    // voice task keeps running with dead credentials and reconnects forever.
    state.playback.shutdown(&session_id, &guild_id);
    state
        .sponsorblock
        .remove(&players::key(&session_id, &guild_id));
    state
        .lyrics
        .unsubscribe(&players::key(&session_id, &guild_id));
    state.voice.remove_guild_for_session(&guild_id, &session_id);
    StatusCode::NO_CONTENT
}

#[derive(Deserialize)]
pub struct SessionUpdate {
    resuming: Option<bool>,
    timeout: Option<u64>,
}

/// PATCH /v4/sessions/{sessionId}
/// Shoukaku sends this right after "ready" to configure session resuming:
/// whether the session survives a dropped socket, and for how long.
pub async fn update_session(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    Json(body): Json<SessionUpdate>,
) -> Result<Json<Value>, ApiError> {
    let (resuming, timeout) = state
        .sessions
        .configure(&session_id, body.resuming, body.timeout)
        .ok_or_else(|| session_not_found(&session_id))?;
    info!(
        tag = "ws",
        "Session {session_id} configured: resuming {resuming}, timeout {timeout}s."
    );
    Ok(Json(json!({ "resuming": resuming, "timeout": timeout })))
}

/// GET /v4/sessions/{sessionId}
pub async fn get_session(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let (resuming, timeout) = state
        .sessions
        .settings(&session_id)
        .ok_or_else(|| session_not_found(&session_id))?;
    Ok(Json(json!({ "resuming": resuming, "timeout": timeout })))
}

fn session_not_found(session_id: &str) -> ApiError {
    api_error(
        StatusCode::NOT_FOUND,
        "Not Found",
        "The provided sessionId doesn't exist.",
        &format!("/v4/sessions/{session_id}"),
    )
}

fn flag(map: &HashMap<String, String>, name: &str) -> bool {
    map.get(name)
        .map(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on" | "audio" | "eager"
            )
        })
        .unwrap_or(false)
}

/// GET /v4/loadtracks?identifier=...
///
/// Spotify collections are answered from metadata unless `?resolve=audio` is
/// given (or `resolve.mode = "eager"` is configured), which keeps large
/// playlists as fast to load as NodeLink.
///
/// Besides `identifier` it understands `limit` and `offset`, so a client can
/// start playing the first track of a big playlist right away and fetch the
/// rest while it plays. Playlist results say how many tracks there are in
/// total (`pluginInfo.totalTracks`) and where the next window starts
/// (`pluginInfo.nextOffset`).
pub async fn load_tracks(
    State(state): State<Arc<AppState>>,
    Query(q): Query<HashMap<String, String>>,
) -> Json<Value> {
    let offset = q
        .get("offset")
        .and_then(|value| value.trim().parse::<usize>().ok())
        .unwrap_or(0)
        .min(state.config.resolve.max_limit);
    let limit = q
        .get("limit")
        .and_then(|value| value.trim().parse::<usize>().ok())
        .map(|value| value.clamp(1, state.config.resolve.max_limit.max(1)));
    let Json(result) = load_tracks_inner(state, q).await;
    Json(window_result(result, offset, limit))
}

/// Keeps `limit` tracks starting at `offset` and annotates playlists with
/// what is left.
fn window_result(mut result: Value, offset: usize, limit: Option<usize>) -> Value {
    if offset == 0 && limit.is_none() {
        return result;
    }
    let take = limit.unwrap_or(usize::MAX);
    let window = |list: &mut Vec<Value>| {
        let end = offset.saturating_add(take).min(list.len());
        let start = offset.min(end);
        *list = list.drain(start..end).collect();
    };
    match result["loadType"].as_str() {
        Some("playlist") => {
            let fetched = result["data"]["tracks"].as_array().map_or(0, Vec::len);
            if let Some(list) = result["data"]["tracks"].as_array_mut().map(std::mem::take) {
                let mut list = list;
                window(&mut list);
                let returned = list.len();
                let known_total = result["data"]["pluginInfo"]["totalTracks"]
                    .as_u64()
                    .map(|n| n as usize);
                let total = known_total.unwrap_or(fetched).max(offset + returned);
                result["data"]["tracks"] = Value::Array(list);
                let info = &mut result["data"]["pluginInfo"];
                if !info.is_object() {
                    *info = json!({});
                }
                info["totalTracks"] = json!(total);
                info["isPartial"] = json!(offset + returned < total);
                if offset + returned < total {
                    info["nextOffset"] = json!(offset + returned);
                }
            }
            if result["data"]["tracks"]
                .as_array()
                .is_some_and(Vec::is_empty)
            {
                return json!({ "loadType": "empty", "data": {} });
            }
        }
        Some("search") => {
            if let Some(list) = result["data"].as_array_mut() {
                window(list);
                if list.is_empty() {
                    return json!({ "loadType": "empty", "data": {} });
                }
            }
        }
        _ => {}
    }
    result
}

async fn load_tracks_inner(state: Arc<AppState>, q: HashMap<String, String>) -> Json<Value> {
    // Strip control characters and cap the length so a crafted identifier can't forge log lines.
    let id: String = q
        .get("identifier")
        .map(|s| s.chars().filter(|c| !c.is_control()).take(200).collect())
        .unwrap_or_default();
    let max_limit = state.config.resolve.max_limit.max(1);
    let offset = q
        .get("offset")
        .and_then(|value| value.trim().parse::<usize>().ok())
        .unwrap_or(0)
        .min(max_limit);
    // The sources load from the start, so they fetch offset + limit tracks and
    // the wrapper above cuts the window out.
    let limit = q
        .get("limit")
        .and_then(|value| value.trim().parse::<usize>().ok())
        .map(|value| value.clamp(1, max_limit))
        .map(|value| value.saturating_add(offset).min(max_limit))
        .or((offset > 0).then_some(max_limit));
    let eager = flag(&q, "resolve") || flag(&q, "eager");
    let refresh = flag(&q, "refresh");

    if is_spotify_identifier(&id) {
        info!(tag = "load", "Loading Spotify identifier.");
        return Json(
            match state
                .spotify
                .load_identifier(&id, &state.youtube, limit, eager, refresh)
                .await
            {
                Ok(data) => data,
                Err(error) => {
                    tracing::warn!(tag = "load", "Spotify load failed: {error}");
                    json!({
                        "loadType": "error",
                        "data": {
                            "message": error,
                            "severity": "common",
                            "cause": "Spotify load failed"
                        }
                    })
                }
            },
        );
    }

    let load_limit = limit.unwrap_or(crate::sources::common::DEFAULT_LIMIT);
    if crate::sources::youtube::load::matches(&id) {
        info!(tag = "load", "Loading YouTube identifier.");
        return Json(state.youtube.load(&id, load_limit).await);
    }
    if let Some(result) = state.sources.load(&id, load_limit).await {
        info!(tag = "load", "Loaded an extra track source identifier.");
        return Json(result);
    }

    if let Some(query) = id.strip_prefix("spsearch:") {
        info!(tag = "load", "Searching Spotify catalog.");
        return Json(
            match state
                .spotify
                .search(query, &state.youtube, limit, eager, refresh)
                .await
            {
                Ok(data) => data,
                Err(error) => {
                    tracing::warn!(tag = "load", "Spotify search failed: {error}");
                    json!({
                        "loadType": "error",
                        "data": {
                            "message": error,
                            "severity": "common",
                            "cause": "Spotify search failed"
                        }
                    })
                }
            },
        );
    }

    info!(tag = "load", "No source matched \"{id}\".");
    Json(json!({ "loadType": "empty", "data": {} }))
}

type ApiError = (StatusCode, Json<Value>);

fn api_error(status: StatusCode, error: &str, message: &str, path: &str) -> ApiError {
    (
        status,
        Json(json!({
            "timestamp": crate::playback::now_ms(),
            "status": status.as_u16(),
            "error": error,
            "message": message,
            "path": path,
        })),
    )
}

/// GET /v4/decodetrack?encodedTrack=...
pub async fn decode_track(
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    const PATH: &str = "/v4/decodetrack";
    // Clients sometimes send base64 with the `+` turned into a space.
    let encoded = query
        .get("encodedTrack")
        .map(|value| value.trim().replace(' ', "+"))
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            api_error(
                StatusCode::BAD_REQUEST,
                "Bad Request",
                "Missing encodedTrack parameter.",
                PATH,
            )
        })?;
    let track = Track::decode(&encoded).map_err(|error| {
        api_error(
            StatusCode::BAD_REQUEST,
            "Bad Request",
            &format!("Invalid encoded track: {error}"),
            PATH,
        )
    })?;
    let mut value = track.to_json();
    value["encoded"] = json!(encoded);
    Ok(Json(value))
}

/// POST /v4/decodetracks with a JSON array of encoded tracks.
pub async fn decode_tracks(Json(body): Json<Value>) -> Result<Json<Value>, ApiError> {
    const PATH: &str = "/v4/decodetracks";
    let list = body
        .as_array()
        .filter(|list| !list.is_empty())
        .ok_or_else(|| {
            api_error(
                StatusCode::BAD_REQUEST,
                "Bad Request",
                "Body must be a non-empty array of encoded tracks.",
                PATH,
            )
        })?;
    let mut tracks = Vec::with_capacity(list.len());
    for item in list {
        let encoded = item
            .as_str()
            .map(|value| value.trim().replace(' ', "+"))
            .ok_or_else(|| {
                api_error(
                    StatusCode::BAD_REQUEST,
                    "Bad Request",
                    "Every entry must be an encoded track string.",
                    PATH,
                )
            })?;
        let track = Track::decode(&encoded).map_err(|error| {
            api_error(
                StatusCode::BAD_REQUEST,
                "Bad Request",
                &format!("Invalid encoded track: {error}"),
                PATH,
            )
        })?;
        let mut value = track.to_json();
        value["encoded"] = json!(encoded);
        tracks.push(value);
    }
    Ok(Json(Value::Array(tracks)))
}

/// Builds a track from a NodeLink style info object (or `{ "info": {...} }`).
fn track_from_info(value: &Value) -> Option<Track> {
    let info = value
        .get("info")
        .filter(|info| info.is_object())
        .unwrap_or(value);
    let text = |key: &str| info.get(key).and_then(Value::as_str).map(str::to_owned);
    let nullable = |key: &str| match info.get(key) {
        Some(Value::Null) | None => Some(None),
        Some(Value::String(text)) => Some(Some(text.clone())),
        _ => None,
    };
    Some(Track {
        identifier: text("identifier")?,
        title: text("title")?,
        author: text("author")?,
        length: info.get("length").and_then(Value::as_i64)?,
        is_stream: info.get("isStream").and_then(Value::as_bool)?,
        uri: nullable("uri")?,
        artwork_url: nullable("artworkUrl")?,
        isrc: nullable("isrc")?,
        source_name: text("sourceName")?,
    })
}

/// GET/POST /v4/encodetrack, with `?track={json}` or a JSON body.
pub async fn encode_track(
    Query(query): Query<HashMap<String, String>>,
    body: Option<Json<Value>>,
) -> Result<Json<Value>, ApiError> {
    const PATH: &str = "/v4/encodetrack";
    let candidate = match query.get("track").filter(|value| !value.trim().is_empty()) {
        Some(raw) => serde_json::from_str::<Value>(raw).map_err(|_| {
            api_error(
                StatusCode::BAD_REQUEST,
                "Bad Request",
                "Track payload must be a valid track info object.",
                PATH,
            )
        })?,
        None => body
            .map(|Json(value)| value)
            .filter(Value::is_object)
            .ok_or_else(|| {
                api_error(
                    StatusCode::BAD_REQUEST,
                    "Bad Request",
                    "Track payload is required.",
                    PATH,
                )
            })?,
    };
    let track = track_from_info(&candidate).ok_or_else(|| {
        api_error(
            StatusCode::BAD_REQUEST,
            "Bad Request",
            "Track payload must be a valid track info object.",
            PATH,
        )
    })?;
    Ok(Json(Value::String(track.encode())))
}

/// POST /v4/encodedtracks (also /v4/encodetracks) with an array of track infos.
pub async fn encode_tracks(Json(body): Json<Value>) -> Result<Json<Value>, ApiError> {
    const PATH: &str = "/v4/encodedtracks";
    let invalid = || {
        api_error(
            StatusCode::BAD_REQUEST,
            "Invalid request",
            "tracks parameter must be an array and cannot be empty.",
            PATH,
        )
    };
    let list = body
        .as_array()
        .filter(|list| !list.is_empty())
        .ok_or_else(invalid)?;
    let mut encoded = Vec::with_capacity(list.len());
    for item in list {
        encoded.push(Value::String(
            track_from_info(item).ok_or_else(invalid)?.encode(),
        ));
    }
    Ok(Json(Value::Array(encoded)))
}

/// GET /v4/sessions/{sessionId}/players/{guildId}
pub async fn get_player(
    State(state): State<Arc<AppState>>,
    Path((session_id, guild_id)): Path<(String, String)>,
) -> Result<Json<Value>, ApiError> {
    state
        .players
        .for_session(&session_id)
        .into_iter()
        .find(|player| player["guildId"].as_str() == Some(guild_id.as_str()))
        .map(Json)
        .ok_or_else(|| {
            api_error(
                StatusCode::NOT_FOUND,
                "Not Found",
                "No player exists for that guild.",
                &format!("/v4/sessions/{session_id}/players/{guild_id}"),
            )
        })
}

fn sponsorblock_target(
    state: &AppState,
    session_id: &str,
    guild_id: &str,
    path: &str,
) -> Result<Arc<std::sync::Mutex<crate::sponsorblock::State>>, ApiError> {
    if guild_id.len() < 17 || guild_id.len() > 20 || !guild_id.chars().all(|c| c.is_ascii_digit()) {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            "Bad Request",
            "Invalid path parameters",
            path,
        ));
    }
    if state
        .players
        .get(&players::key(session_id, guild_id))
        .is_none()
    {
        return Err(api_error(
            StatusCode::NOT_FOUND,
            "Not Found",
            "Player not found",
            path,
        ));
    }
    Ok(state
        .sponsorblock
        .state(&players::key(session_id, guild_id)))
}

pub async fn get_sponsorblock(
    State(state): State<Arc<AppState>>,
    Path((session_id, guild_id)): Path<(String, String)>,
) -> Result<Json<Value>, ApiError> {
    let path = format!("/v4/sessions/{session_id}/players/{guild_id}/sponsorblock");
    let target = sponsorblock_target(&state, &session_id, &guild_id, &path)?;
    let json = target.lock().unwrap_or_else(|e| e.into_inner()).to_json();
    Ok(Json(json))
}

pub async fn patch_sponsorblock(
    State(state): State<Arc<AppState>>,
    Path((session_id, guild_id)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    let path = format!("/v4/sessions/{session_id}/players/{guild_id}/sponsorblock");
    let target = sponsorblock_target(&state, &session_id, &guild_id, &path)?;
    let mut guard = target.lock().unwrap_or_else(|e| e.into_inner());
    guard
        .apply_update(&body)
        .map_err(|message| api_error(StatusCode::BAD_REQUEST, "Bad Request", &message, &path))?;
    Ok(Json(guard.to_json()))
}

pub async fn post_sponsorblock(
    State(state): State<Arc<AppState>>,
    Path((session_id, guild_id)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    let path = format!("/v4/sessions/{session_id}/players/{guild_id}/sponsorblock");
    let target = sponsorblock_target(&state, &session_id, &guild_id, &path)?;
    let invalid = || {
        api_error(
            StatusCode::BAD_REQUEST,
            "Bad Request",
            "Invalid segments array",
            &path,
        )
    };
    let list = body
        .get("segments")
        .and_then(Value::as_array)
        .ok_or_else(invalid)?;
    let segments = list
        .iter()
        .map(crate::sponsorblock::Segment::from_client)
        .collect::<Option<Vec<_>>>()
        .ok_or_else(invalid)?;
    let mut guard = target.lock().unwrap_or_else(|e| e.into_inner());
    guard.set_segments(segments);
    Ok(Json(guard.to_json()))
}

pub async fn delete_sponsorblock(
    State(state): State<Arc<AppState>>,
    Path((session_id, guild_id)): Path<(String, String)>,
) -> Result<StatusCode, ApiError> {
    let path = format!("/v4/sessions/{session_id}/players/{guild_id}/sponsorblock");
    let target = sponsorblock_target(&state, &session_id, &guild_id, &path)?;
    target.lock().unwrap_or_else(|e| e.into_inner()).clear();
    Ok(StatusCode::NO_CONTENT)
}

/// GET /v4/loadlyrics?encodedTrack=...&lang=...&source=...&type=...
pub async fn load_lyrics(
    State(state): State<Arc<AppState>>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    const PATH: &str = "/v4/loadlyrics";
    let encoded = query
        .get("encodedTrack")
        .map(|value| value.trim().replace(' ', "+"))
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            api_error(
                StatusCode::BAD_REQUEST,
                "Bad Request",
                "Missing encodedTrack parameter.",
                PATH,
            )
        })?;
    let track = Track::decode(&encoded).map_err(|error| {
        api_error(
            StatusCode::BAD_REQUEST,
            "Bad Request",
            &format!("Invalid encoded track: {error}"),
            PATH,
        )
    })?;
    // WhimsLink has lyrics, not video captions.
    if matches!(
        query.get("type").map(|t| t.to_lowercase()).as_deref(),
        Some("onlycaptions" | "captions")
    ) {
        return Ok(Json(json!({"loadType": "empty", "data": {}})));
    }
    let source = query.get("source").map(String::as_str);
    Ok(Json(
        state
            .lyrics
            .load(&crate::lyrics::Query::from_track(&track), source)
            .await,
    ))
}

fn lyrics_target(
    state: &AppState,
    session_id: &str,
    guild_id: &str,
    path: &str,
) -> Result<String, ApiError> {
    if guild_id.len() < 17 || guild_id.len() > 20 || !guild_id.chars().all(|c| c.is_ascii_digit()) {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            "Bad Request",
            "Invalid path parameters",
            path,
        ));
    }
    let key = players::key(session_id, guild_id);
    if state.players.get(&key).is_none() {
        return Err(api_error(
            StatusCode::NOT_FOUND,
            "Not Found",
            "Player not found",
            path,
        ));
    }
    Ok(key)
}

/// POST /v4/sessions/{sessionId}/players/{guildId}/lyrics/subscribe
pub async fn subscribe_lyrics(
    State(state): State<Arc<AppState>>,
    Path((session_id, guild_id)): Path<(String, String)>,
) -> Result<StatusCode, ApiError> {
    let path = format!("/v4/sessions/{session_id}/players/{guild_id}/lyrics/subscribe");
    let key = lyrics_target(&state, &session_id, &guild_id, &path)?;
    state.lyrics.subscribe(&key);
    Ok(StatusCode::NO_CONTENT)
}

/// DELETE /v4/sessions/{sessionId}/players/{guildId}/lyrics/subscribe
pub async fn unsubscribe_lyrics(
    State(state): State<Arc<AppState>>,
    Path((session_id, guild_id)): Path<(String, String)>,
) -> Result<StatusCode, ApiError> {
    let path = format!("/v4/sessions/{session_id}/players/{guild_id}/lyrics/subscribe");
    let key = lyrics_target(&state, &session_id, &guild_id, &path)?;
    state.lyrics.unsubscribe(&key);
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod window_tests {
    use super::*;

    fn playlist(count: usize, total: Option<usize>) -> Value {
        let tracks: Vec<Value> = (0..count)
            .map(|i| json!({"info": {"identifier": i.to_string()}}))
            .collect();
        let mut plugin = json!({});
        if let Some(total) = total {
            plugin["totalTracks"] = json!(total);
        }
        json!({"loadType": "playlist", "data": {"info": {"name": "p"}, "pluginInfo": plugin, "tracks": tracks}})
    }

    fn ids(result: &Value) -> Vec<String> {
        result["data"]["tracks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["info"]["identifier"].as_str().unwrap().to_string())
            .collect()
    }

    #[test]
    fn the_first_slice_reports_what_is_left() {
        // The source fetched offset + limit = 2 of 10 tracks.
        let result = window_result(playlist(2, Some(10)), 0, Some(2));
        assert_eq!(ids(&result), ["0", "1"]);
        assert_eq!(result["data"]["pluginInfo"]["totalTracks"], 10);
        assert_eq!(result["data"]["pluginInfo"]["isPartial"], true);
        assert_eq!(result["data"]["pluginInfo"]["nextOffset"], 2);
    }

    #[test]
    fn the_follow_up_returns_only_the_rest() {
        let result = window_result(playlist(10, Some(10)), 2, None);
        assert_eq!(ids(&result), ["2", "3", "4", "5", "6", "7", "8", "9"]);
        assert_eq!(result["data"]["pluginInfo"]["isPartial"], false);
        assert!(result["data"]["pluginInfo"].get("nextOffset").is_none());
    }

    #[test]
    fn windows_chain_without_gaps_or_repeats() {
        let first = window_result(playlist(3, Some(9)), 0, Some(3));
        let next = first["data"]["pluginInfo"]["nextOffset"].as_u64().unwrap() as usize;
        let second = window_result(playlist(next + 3, Some(9)), next, Some(3));
        assert_eq!(ids(&first), ["0", "1", "2"]);
        assert_eq!(ids(&second), ["3", "4", "5"]);
    }

    #[test]
    fn an_unknown_total_is_taken_from_what_was_fetched() {
        let result = window_result(playlist(5, None), 0, Some(2));
        assert_eq!(ids(&result), ["0", "1"]);
        assert_eq!(result["data"]["pluginInfo"]["totalTracks"], 5);
        assert_eq!(result["data"]["pluginInfo"]["nextOffset"], 2);
    }

    #[test]
    fn past_the_end_is_empty_and_no_window_changes_nothing() {
        assert_eq!(
            window_result(playlist(3, Some(3)), 5, None)["loadType"],
            "empty"
        );
        let untouched = playlist(3, None);
        assert_eq!(window_result(untouched.clone(), 0, None), untouched);
    }

    #[test]
    fn search_results_are_windowed_too() {
        let search = json!({"loadType": "search", "data": [{"a": 1}, {"a": 2}, {"a": 3}]});
        assert_eq!(window_result(search, 1, Some(1))["data"], json!([{"a": 2}]));
    }
}

#[cfg(test)]
mod track_route_tests {
    use super::*;

    #[test]
    fn encode_then_decode_round_trips_through_the_route_helpers() {
        let info = json!({
            "identifier": "dQw4w9WgXcQ", "title": "Song", "author": "Artist",
            "length": 212000, "isStream": false,
            "uri": "https://open.spotify.com/track/abc", "artworkUrl": null,
            "isrc": null, "sourceName": "spotify", "position": 0
        });
        // Both the bare info object and the { "info": ... } wrapper work.
        let bare = track_from_info(&info).unwrap();
        let wrapped = track_from_info(&json!({ "info": info })).unwrap();
        assert_eq!(bare, wrapped);
        let decoded = Track::decode(&bare.encode()).unwrap();
        assert_eq!(decoded, bare);
    }

    #[test]
    fn incomplete_track_info_is_rejected() {
        assert!(track_from_info(&json!({ "title": "no identifier" })).is_none());
        assert!(track_from_info(&json!({
            "identifier": "x", "title": "t", "author": "a", "length": 1,
            "isStream": false, "uri": 5, "sourceName": "s"
        }))
        .is_none());
    }
}
