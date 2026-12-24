// whimslink/src/api/rest.rs
use crate::{
    cache::CacheStats,
    players::{self, Player},
    playback::{PlaybackContext, PlaybackRequest},
    sources::{spotify::is_spotify_identifier, track::Track},
    voice::VoiceCredentials,
    AppState,
};
use axum::{
    extract::{Path, Query, State},
    http::{
        header::{self, CACHE_CONTROL, ETAG, IF_NONE_MATCH},
        HeaderMap, HeaderName, HeaderValue, StatusCode,
    },
    response::{Html, IntoResponse, Response},
    Json,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{collections::HashMap, sync::Arc};
use tracing::{debug, info, warn};

pub async fn version() -> &'static str {
    crate::VERSION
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

const DASHBOARD_HTML: &str = include_str!("../dashboard.html");
const DOCS_HTML: &str = include_str!("../docs.html");
/// Placeholder in the embedded panel that is replaced with the panel revision
/// when the page is served, so a tab can tell which build it is running.
const DASHBOARD_REV_PLACEHOLDER: &str = "__WHIMSLINK_PANEL_REV__";
const DASHBOARD_REV_HEADER: &str = "x-dashboard-rev";

/// FNV-1a over the embedded panel: any edit to dashboard.html changes the
/// revision, so an already-open tab (still running the old page) can be told
/// it is out of date when the server starts serving a new build.
const fn fnv1a(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mut index = 0;
    while index < bytes.len() {
        hash ^= bytes[index] as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        index += 1;
    }
    hash
}

fn panel_rev() -> String {
    format!("{:016x}", fnv1a(DASHBOARD_HTML.as_bytes()))
}

fn dashboard_html() -> String {
    DASHBOARD_HTML.replace(DASHBOARD_REV_PLACEHOLDER, &panel_rev())
}

pub async fn dashboard(headers: HeaderMap) -> Response {
    let rev = panel_rev();
    let etag = format!("\"{rev}\"");
    let mut response_headers = HeaderMap::new();
    // Quoted hex is always a valid header value.
    response_headers.insert(ETAG, HeaderValue::from_str(&etag).expect("valid etag"));
    response_headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    response_headers.insert(
        HeaderName::from_static(DASHBOARD_REV_HEADER),
        HeaderValue::from_str(&rev).expect("valid rev"),
    );
    // Revalidate cheaply: an unchanged panel answers 304 instead of the page.
    if headers.get(IF_NONE_MATCH).and_then(|value| value.to_str().ok()) == Some(etag.as_str()) {
        let mut response = StatusCode::NOT_MODIFIED.into_response();
        response.headers_mut().extend(response_headers);
        return response;
    }
    let mut response = Html(dashboard_html()).into_response();
    response.headers_mut().extend(response_headers);
    response
}

/// Public in-node documentation page. It has no state or secrets, so it is
/// served without the node password just like the dashboard shell.
pub async fn docs() -> Response {
    let mut response = Html(DOCS_HTML).into_response();
    response
        .headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    response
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
        "panelRev": panel_rev(),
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
        },
        "youtubeAuth": {
            "enabled": state.config.sources.youtube.enabled,
            "configured": state.youtube.auth().is_configured(),
            "oauthConfigured": state.youtube.auth().oauth_configured(),
            "cookiesConfigured": state.youtube.auth().cookies_configured(),
            "prompt": state.youtube.auth().login_prompt_json()
        }
    }))
}

/// GET /healthz: concise, secret-free readiness and diagnostics endpoint.
pub async fn healthz(State(state): State<Arc<AppState>>) -> Json<Value> {
    let tools = if state.config.audio.enabled {
        crate::tools::check_tools(&state.config.audio, false).await
    } else {
        Vec::new()
    };
    let tools_ok = tools.iter().all(|tool| tool.ok);
    let tracks = state.youtube.cache_stats();
    let metadata = state.spotify.metadata_cache_stats();
    let (resolved, failed, free_slots) = state.youtube.resolution_stats();
    let yt_auth = state.youtube.auth();
    let yt_configured = yt_auth.is_configured();
    let proxy_pool = yt_auth.proxy_pool();
    let proxy_configured = proxy_pool.has_proxies();
    let proxy_health = proxy_pool.snapshot();
    let degraded = (state.config.audio.enabled && !tools_ok)
        || state.youtube.breaker_open()
        || state
            .last_upstream_error
            .lock()
            .ok()
            .and_then(|slot| slot.as_ref().map(|(_, _, at)| at.elapsed().as_secs() < 300))
            .unwrap_or(false);
    let cache_warm = tracks.entries > 0 || metadata.entries > 0 || resolved > 0;
    Json(json!({
        "status": if degraded { "degraded" } else { "ok" },
        "version": crate::VERSION,
        "uptimeSeconds": state.started_at.elapsed().as_secs(),
        "auth": {
            "lavalinkPasswordChanged": state.config.server.password != crate::config::DEFAULT_PASSWORD,
            "youtube": {
                "enabled": state.config.sources.youtube.enabled,
                "sessionAuthConfigured": yt_configured,
                "oauthConfigured": yt_auth.oauth_configured(),
                "cookiesConfigured": yt_auth.cookies_configured(),
                "proxies": if proxy_configured { proxy_health.len() } else { 0 },
                "proxiesConfigured": proxy_configured,
            },
            "spotify": {
                "enabled": state.config.sources.spotify.enabled,
                "auth": crate::sources::spotify::describe_auth(&state.config.sources.spotify),
            },
        },
        "tools": tools.iter().map(|tool| tool.to_json()).collect::<Vec<_>>(),
        "toolsReady": tools_ok,
        "cache": {
            "warm": cache_warm,
            "metadataEntries": metadata.entries,
            "trackEntries": tracks.entries,
            "resolved": resolved,
            "failed": failed,
            "freeSlots": free_slots,
            "breakerOpen": state.youtube.breaker_open(),
            "disk": state.config.cache.disk,
            "diskPath": if state.config.cache.disk { Some(state.config.cache.disk_path.as_str()) } else { None },
        },
        "proxyHealth": proxy_health,
        "rateLimit": state.rate_limiter.stats_json(),
        "lastUpstreamError": state.upstream_error_json(),
    }))
}

fn prometheus_escape(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
}

fn metric_line(out: &mut String, name: &str, labels: &[(&str, String)], value: f64) {
    out.push_str(name);
    if !labels.is_empty() {
        out.push('{');
        for (index, (key, value)) in labels.iter().enumerate() {
            if index > 0 {
                out.push(',');
            }
            out.push_str(key);
            out.push_str("=\"");
            out.push_str(&prometheus_escape(value));
            out.push('"');
        }
        out.push('}');
    }
    out.push(' ');
    out.push_str(&format!("{value}\n"));
}

fn cache_metrics(out: &mut String, prefix: &str, stats: &CacheStats) {
    metric_line(out, &format!("whimslink_cache_entries{{scope=\"{prefix}\"}}"), &[], stats.entries as f64);
    metric_line(out, &format!("whimslink_cache_hits{{scope=\"{prefix}\"}}"), &[], stats.hits as f64);
    metric_line(out, &format!("whimslink_cache_misses{{scope=\"{prefix}\"}}"), &[], stats.misses as f64);
    metric_line(out, &format!("whimslink_cache_evictions{{scope=\"{prefix}\"}}"), &[], stats.evictions as f64);
}

/// GET /metrics: Prometheus text exposition.
pub async fn metrics(State(state): State<Arc<AppState>>) -> Response {
    let mut out = String::new();
    out.push_str("# HELP whimslink_up 1 when the node is serving requests.\n");
    out.push_str("# TYPE whimslink_up gauge\n");
    metric_line(&mut out, "whimslink_up", &[], 1.0);
    metric_line(&mut out, "whimslink_uptime_seconds", &[], state.started_at.elapsed().as_secs_f64());
    let players = state.players.len() as f64;
    let playing = state.players.playing_len() as f64;
    out.push_str("# TYPE whimslink_players gauge\n");
    metric_line(&mut out, "whimslink_players", &[], players);
    metric_line(&mut out, "whimslink_players_playing", &[], playing);
    let system = state.metrics.snapshot();
    out.push_str("# TYPE whimslink_memory_bytes gauge\n");
    metric_line(&mut out, "whimslink_memory_process_resident_bytes", &[], system.process_resident_memory as f64);
    metric_line(&mut out, "whimslink_memory_process_virtual_bytes", &[], system.process_virtual_memory as f64);
    metric_line(&mut out, "whimslink_memory_system_total_bytes", &[], system.system_memory_total as f64);
    metric_line(&mut out, "whimslink_memory_system_used_bytes", &[], system.system_memory_used as f64);
    metric_line(&mut out, "whimslink_cpu_system_percent", &[], system.system_cpu_usage as f64);
    metric_line(&mut out, "whimslink_cpu_process_percent", &[], system.process_cpu_usage as f64);
    let metadata = state.spotify.metadata_cache_stats();
    let isrc = state.spotify.isrc_cache_stats();
    let tracks = state.youtube.cache_stats();
    let misses = state.youtube.miss_stats();
    out.push_str("# TYPE whimslink_cache_entries gauge\n");
    cache_metrics(&mut out, "metadata", &metadata);
    cache_metrics(&mut out, "isrc", &isrc);
    cache_metrics(&mut out, "tracks", &tracks);
    cache_metrics(&mut out, "misses", &misses);
    let (resolved, failed, free_slots) = state.youtube.resolution_stats();
    out.push_str("# TYPE whimslink_resolve_total counter\n");
    metric_line(&mut out, "whimslink_resolve_resolved_total", &[], resolved as f64);
    metric_line(&mut out, "whimslink_resolve_failed_total", &[], failed as f64);
    out.push_str("# TYPE whimslink_resolve_free_slots gauge\n");
    metric_line(&mut out, "whimslink_resolve_free_slots", &[], free_slots as f64);
    metric_line(&mut out, "whimslink_resolve_breaker_open", &[], if state.youtube.breaker_open() { 1.0 } else { 0.0 });
    let rate = state.rate_limiter.stats_json();
    if let Some(object) = rate.as_object() {
        out.push_str("# TYPE whimslink_rate_limit_requests_total counter\n");
        metric_line(&mut out, "whimslink_rate_limit_allowed_total", &[], object.get("allowed").and_then(Value::as_f64).unwrap_or(0.0));
        metric_line(&mut out, "whimslink_rate_limit_blocked_total", &[], object.get("blocked").and_then(Value::as_f64).unwrap_or(0.0));
        metric_line(&mut out, "whimslink_rate_limit_concurrency_blocked_total", &[], object.get("concurrencyBlocked").and_then(Value::as_f64).unwrap_or(0.0));
        metric_line(&mut out, "whimslink_rate_limit_in_flight", &[], object.get("inFlight").and_then(Value::as_f64).unwrap_or(0.0));
    }
    let network = state.network.snapshot();
    if let Some(entry) = network.last() {
        if let Some(value) = entry.download_mbps {
            metric_line(&mut out, "whimslink_network_download_mbps", &[], value);
        }
        if let Some(value) = entry.upload_mbps {
            metric_line(&mut out, "whimslink_network_upload_mbps", &[], value);
        }
        if let Some(value) = entry.latency_ms {
            metric_line(&mut out, "whimslink_network_latency_ms", &[], value);
        }
    }
    let proxies = state.youtube.auth().proxy_pool().snapshot();
    for proxy in &proxies {
        let labels = [("proxy", proxy.label.clone())];
        metric_line(&mut out, "whimslink_proxy_failures", &labels, proxy.failures as f64);
        metric_line(&mut out, "whimslink_proxy_failures_total", &labels, proxy.total_failures as f64);
        metric_line(&mut out, "whimslink_proxy_successes_total", &labels, proxy.successes as f64);
        metric_line(&mut out, "whimslink_proxy_cooldown_ms", &labels, proxy.cooldown_ms as f64);
    }
    (
        [(header::CONTENT_TYPE, "text/plain; version=0.0.4; charset=utf-8")],
        out,
    )
        .into_response()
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
) -> Json<Value> {
    let mut parts: Vec<String> = Vec::new();

    let explicit_track = matches!(body.pointer("/track/encoded"), Some(Value::String(_)));
    let raw_encoded = body.pointer("/track/encoded").and_then(Value::as_str).map(str::to_owned);
    let raw_user_data = body.pointer("/track/userData").filter(|value| value.is_object()).cloned();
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
    let wants_audio = track
        .as_ref()
        .is_some_and(|track| matches!(track.source_name.as_str(), "spotify" | "deezer") && !is_resolved_audio(track));

    // `nextTrack` queues the upcoming track (null clears it). `crossfade`
    // configures blending into it. A new current track discards the old queue.
    let next_track = match body.get("nextTrack") {
        Some(Value::Null) => None,
        Some(value) => {
            let queued = value.get("encoded").and_then(Value::as_str).and_then(|raw| {
                Track::decode(&raw.trim().replace(' ', "+")).ok().map(|track| crate::players::NextSlot {
                    track,
                    encoded: raw.trim().replace(' ', "+"),
                    user_data: value.get("userData").filter(|data| data.is_object()).cloned().unwrap_or_else(|| json!({})),
                })
            });
            if queued.is_none() {
                warn!(tag = "player", "Ignoring an invalid nextTrack for guild {guild_id}.");
            }
            queued.or_else(|| existing.as_ref().and_then(|player| player.next_track.clone()))
        }
        None if explicit_track => None,
        None => existing.as_ref().and_then(|player| player.next_track.clone()),
    };
    let crossfade_settings = body
        .get("crossfade")
        .and_then(crate::playback::crossfade::Settings::from_request)
        .or_else(|| existing.as_ref().and_then(|player| player.crossfade));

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
        next_track,
        crossfade: crossfade_settings,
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

    let voice = voice_endpoint.clone().as_deref().filter(|ep| !ep.is_empty()).and_then(|_| {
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
            next: player.next_track.clone(),
            crossfade: player.crossfade.unwrap_or(state.config.crossfade),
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
                        state.record_upstream_error("resolve", &error);
                        debug!(
                            tag = "player",
                            "Could not resolve guild {guild} track: {error}"
                        )
                    }
                }
            });
        }
    }

    // Warm the next queued track's audio metadata while the current one plays,
    // so gapless/crossfade starts do not wait for a fresh upstream lookup.
    if state.config.player.prefetch_next {
        if let Some(next) = player.next_track.clone() {
            if matches!(next.track.source_name.as_str(), "spotify" | "deezer")
                && !is_resolved_audio(&next.track)
            {
                let state = state.clone();
                let guild = guild_id.clone();
                tokio::spawn(async move {
                    match state.youtube.resolve_spotify_track(&next.track).await {
                        Ok(resolved) => debug!(
                            tag = "player",
                            "Prefetched next track for guild {guild} \"{}\" -> {}.",
                            next.track.title, resolved.identifier
                        ),
                        Err(error) => debug!(
                            tag = "player",
                            "Could not prefetch next track for guild {guild}: {error}"
                        ),
                    }
                });
            }
        }
    }

    Json(player.to_json())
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
    state.sponsorblock.remove(&players::key(&session_id, &guild_id));
    state.lyrics.unsubscribe(&players::key(&session_id, &guild_id));
    state.voice.remove_guild_for_session(&guild_id, &session_id);
    StatusCode::NO_CONTENT
}

#[derive(Deserialize)]
pub struct SessionUpdate {
    resuming: Option<bool>,
    timeout: Option<u64>,
}

/// PATCH /v4/sessions/{sessionId}
/// Shoukaku sends this right after "ready" to configure session resuming.
/// We only echo the settings back for now, real resuming comes later.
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
/// `GET /v4/loadtracks`. Besides `identifier` it understands `limit` and
/// `offset`, so a client can start playing the first track of a big playlist
/// right away and fetch the rest while it plays. Playlist results say how many
/// tracks there are in total (`pluginInfo.totalTracks`) and where the next
/// window starts (`pluginInfo.nextOffset`).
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

/// POST /v4/loadtracks with a JSON body such as `{"identifier": "..."}`.
pub async fn load_tracks_post(
    State(state): State<Arc<AppState>>,
    Query(mut q): Query<HashMap<String, String>>,
    Json(body): Json<Value>,
) -> Json<Value> {
    merge_load_body(&mut q, &body);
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

fn merge_load_body(q: &mut HashMap<String, String>, body: &Value) {
    let Some(object) = body.as_object() else { return };
    for key in ["identifier", "url", "query"] {
        if let Some(value) = object.get(key).and_then(Value::as_str) {
            if !value.trim().is_empty() {
                q.insert("identifier".into(), value.to_string());
                break;
            }
        }
    }
    for key in ["limit", "offset"] {
        if let Some(value) = object.get(key).and_then(Value::as_u64) {
            q.insert(key.into(), value.to_string());
        }
    }
    if object.get("eager").and_then(Value::as_bool) == Some(true)
        || object.get("resolve").and_then(Value::as_bool) == Some(true)
        || object.get("resolve").and_then(Value::as_str) == Some("audio")
    {
        q.insert("eager".into(), "true".into());
    }
    if object.get("refresh").and_then(Value::as_bool) == Some(true) {
        q.insert("refresh".into(), "true".into());
    }
}

fn direct_stream_track(identifier: &str) -> Option<Track> {
    let trimmed = identifier.trim();
    if !trimmed.starts_with("http://") && !trimmed.starts_with("https://") {
        return None;
    }
    let parsed = reqwest::Url::parse(trimmed).ok()?;
    let lower = trimmed.to_ascii_lowercase();
    // Known media services should go through their normal loaders.
    if lower.contains("youtube.com")
        || lower.contains("youtu.be")
        || lower.contains("soundcloud.com")
        || lower.contains("bandcamp.com")
        || lower.contains("deezer.com")
        || lower.contains("audiomack.com")
        || lower.contains("spotify.com")
    {
        return None;
    }
    let filename = parsed
        .path_segments()
        .and_then(|segments| segments.filter(|part| !part.is_empty()).last())
        .unwrap_or("Direct stream");
    Some(Track {
        identifier: trimmed.to_string(),
        title: filename.to_string(),
        author: parsed.host_str().unwrap_or("Direct stream").to_string(),
        length: crate::sources::track::STREAM_LENGTH,
        is_stream: true,
        uri: Some(trimmed.to_string()),
        artwork_url: None,
        isrc: None,
        source_name: "http".into(),
    })
}

/// GET /v4/loadstream?identifier=<url-or-search>. Direct HTTP(S) URLs become
/// a playable stream track; all known source identifiers delegate to loadtracks.
pub async fn load_stream(
    State(state): State<Arc<AppState>>,
    Query(mut q): Query<HashMap<String, String>>,
) -> Json<Value> {
    let identifier = q
        .get("identifier")
        .or_else(|| q.get("url"))
        .cloned()
        .unwrap_or_default();
    if let Some(track) = direct_stream_track(&identifier) {
        return Json(json!({ "loadType": "track", "data": track.to_json() }));
    }
    q.insert("identifier".into(), identifier);
    let Json(result) = load_tracks_inner(state, q).await;
    Json(result)
}

/// POST /v4/loadstream with JSON `{"identifier": "..."}` or query params.
pub async fn load_stream_post(
    State(state): State<Arc<AppState>>,
    Query(mut q): Query<HashMap<String, String>>,
    Json(body): Json<Value>,
) -> Json<Value> {
    merge_load_body(&mut q, &body);
    let identifier = q
        .get("identifier")
        .or_else(|| q.get("url"))
        .cloned()
        .unwrap_or_default();
    if let Some(track) = direct_stream_track(&identifier) {
        return Json(json!({ "loadType": "track", "data": track.to_json() }));
    }
    q.insert("identifier".into(), identifier);
    let Json(result) = load_tracks_inner(state, q).await;
    Json(result)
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
                let known_total = result["data"]["pluginInfo"]["totalTracks"].as_u64().map(|n| n as usize);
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
            if result["data"]["tracks"].as_array().is_some_and(Vec::is_empty) {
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

/// Parses `ytsearch5:query` style numbered search prefixes. Returns the
/// normalised identifier (`ytsearch:query`) and an optional implicit limit.
fn normalize_search_prefix(identifier: &str) -> (String, Option<usize>) {
    let lower = identifier.to_ascii_lowercase();
    for prefix in [
        "ytsearch", "ytmsearch", "spsearch", "scsearch", "dzsearch", "bcsearch", "admsearch",
    ] {
        if let Some(rest) = lower.strip_prefix(prefix) {
            let digits: String = rest.chars().take_while(|ch| ch.is_ascii_digit()).collect();
            if !digits.is_empty() {
                let tail = &identifier[prefix.len() + digits.len()..];
                let tail = tail.strip_prefix(':').unwrap_or(tail);
                let count = digits.parse::<usize>().ok().filter(|n| *n > 0);
                return (format!("{prefix}:{tail}"), count);
            }
        }
    }
    if lower.starts_with("amsearch") {
        let rest = identifier["amsearch".len()..].trim_start_matches(':');
        return (format!("admsearch:{rest}"), None);
    }
    (identifier.to_string(), None)
}

async fn load_tracks_inner(state: Arc<AppState>, q: HashMap<String, String>) -> Json<Value> {
    // Strip control characters and cap the length so a crafted identifier can't forge log lines.
    let raw_id: String = q
        .get("identifier")
        .map(|s| s.chars().filter(|c| !c.is_control()).take(200).collect())
        .unwrap_or_default();
    let (id, prefix_limit) = normalize_search_prefix(&raw_id);
    let max_limit = state.config.resolve.max_limit.max(1);
    let offset = q
        .get("offset")
        .and_then(|value| value.trim().parse::<usize>().ok())
        .unwrap_or(0)
        .min(max_limit);
    // The sources load from the start, so they fetch offset + limit tracks and
    // the wrapper above cuts the window out.
    let requested_limit = q
        .get("limit")
        .and_then(|value| value.trim().parse::<usize>().ok())
        .or(prefix_limit);
    let limit = requested_limit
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
                    state.record_upstream_error("spotify", &error);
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
        let result = state.youtube.load(&id, load_limit).await;
        if let Some(message) = result
            .pointer("/data/message")
            .and_then(Value::as_str)
            .filter(|_| result["loadType"].as_str() == Some("error"))
        {
            state.record_upstream_error("youtube", message);
        }
        return Json(result);
    }
    if let Some(result) = state.sources.load(&id, load_limit).await {
        info!(tag = "load", "Loaded a track source identifier.");
        if let Some(message) = result
            .pointer("/data/message")
            .and_then(Value::as_str)
            .filter(|_| result["loadType"].as_str() == Some("error"))
        {
            state.record_upstream_error("sources", message);
        }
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
                    state.record_upstream_error("spotify", &error);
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
pub async fn decode_track(Query(query): Query<HashMap<String, String>>) -> Result<Json<Value>, ApiError> {
    const PATH: &str = "/v4/decodetrack";
    // Clients sometimes send base64 with the `+` turned into a space.
    let encoded = query
        .get("encodedTrack")
        .map(|value| value.trim().replace(' ', "+"))
        .filter(|value| !value.is_empty())
        .ok_or_else(|| api_error(StatusCode::BAD_REQUEST, "Bad Request", "Missing encodedTrack parameter.", PATH))?;
    let track = Track::decode(&encoded)
        .map_err(|error| api_error(StatusCode::BAD_REQUEST, "Bad Request", &format!("Invalid encoded track: {error}"), PATH))?;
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
        .ok_or_else(|| api_error(StatusCode::BAD_REQUEST, "Bad Request", "Body must be a non-empty array of encoded tracks.", PATH))?;
    let mut tracks = Vec::with_capacity(list.len());
    for item in list {
        let encoded = item
            .as_str()
            .map(|value| value.trim().replace(' ', "+"))
            .ok_or_else(|| api_error(StatusCode::BAD_REQUEST, "Bad Request", "Every entry must be an encoded track string.", PATH))?;
        let track = Track::decode(&encoded)
            .map_err(|error| api_error(StatusCode::BAD_REQUEST, "Bad Request", &format!("Invalid encoded track: {error}"), PATH))?;
        let mut value = track.to_json();
        value["encoded"] = json!(encoded);
        tracks.push(value);
    }
    Ok(Json(Value::Array(tracks)))
}

/// Builds a track from a NodeLink style info object (or `{ "info": {...} }`).
fn track_from_info(value: &Value) -> Option<Track> {
    let info = value.get("info").filter(|info| info.is_object()).unwrap_or(value);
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
            api_error(StatusCode::BAD_REQUEST, "Bad Request", "Track payload must be a valid track info object.", PATH)
        })?,
        None => body
            .map(|Json(value)| value)
            .filter(Value::is_object)
            .ok_or_else(|| api_error(StatusCode::BAD_REQUEST, "Bad Request", "Track payload is required.", PATH))?,
    };
    let track = track_from_info(&candidate).ok_or_else(|| {
        api_error(StatusCode::BAD_REQUEST, "Bad Request", "Track payload must be a valid track info object.", PATH)
    })?;
    Ok(Json(Value::String(track.encode())))
}

/// POST /v4/encodedtracks (also /v4/encodetracks) with an array of track infos.
pub async fn encode_tracks(Json(body): Json<Value>) -> Result<Json<Value>, ApiError> {
    const PATH: &str = "/v4/encodedtracks";
    let invalid = || api_error(StatusCode::BAD_REQUEST, "Invalid request", "tracks parameter must be an array and cannot be empty.", PATH);
    let list = body.as_array().filter(|list| !list.is_empty()).ok_or_else(invalid)?;
    let mut encoded = Vec::with_capacity(list.len());
    for item in list {
        encoded.push(Value::String(track_from_info(item).ok_or_else(invalid)?.encode()));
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

#[cfg(test)]
mod dashboard_tests {
    use super::*;

    #[test]
    fn served_dashboard_carries_the_current_panel_rev() {
        let rev = panel_rev();
        let html = dashboard_html();
        assert_eq!(rev.len(), 16);
        assert!(html.contains(&format!("name=\"panel-rev\" content=\"{rev}\"")));
        assert!(!html.contains(DASHBOARD_REV_PLACEHOLDER));
    }

    #[tokio::test]
    async fn dashboard_revalidates_with_its_etag() {
        let rev = panel_rev();
        let response = dashboard(HeaderMap::new()).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[ETAG], format!("\"{rev}\""));
        assert_eq!(response.headers()[CACHE_CONTROL], "no-cache");
        assert_eq!(response.headers()[DASHBOARD_REV_HEADER], rev.as_str());

        let mut headers = HeaderMap::new();
        headers.insert(
            IF_NONE_MATCH,
            HeaderValue::from_str(&format!("\"{rev}\"")).unwrap(),
        );
        let revalidated = dashboard(headers).await;
        assert_eq!(revalidated.status(), StatusCode::NOT_MODIFIED);
    }

    #[tokio::test]
    async fn docs_page_is_embedded_and_cache_revalidated() {
        let response = docs().await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[CACHE_CONTROL], "no-cache");
        assert!(DOCS_HTML.contains("WhimsLink docs"));
        assert!(DOCS_HTML.contains("Logging levels"));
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
    fn numbered_search_prefixes_are_normalized() {
        assert_eq!(normalize_search_prefix("ytsearch5:daft punk"), ("ytsearch:daft punk".into(), Some(5)));
        assert_eq!(normalize_search_prefix("ytmsearch:daft punk"), ("ytmsearch:daft punk".into(), None));
        assert_eq!(normalize_search_prefix("spsearch10:bohemian"), ("spsearch:bohemian".into(), Some(10)));
        assert_eq!(normalize_search_prefix("amsearch:drake"), ("admsearch:drake".into(), None));
        assert_eq!(normalize_search_prefix("https://example.com/a.mp3"), ("https://example.com/a.mp3".into(), None));
    }

    #[test]
    fn loadstream_builds_a_direct_track_for_plain_http_urls() {
        let track = direct_stream_track("https://cdn.example.com/audio/song.opus").unwrap();
        assert_eq!(track.source_name, "http");
        assert!(track.is_stream);
        assert_eq!(track.title, "song.opus");
        assert_eq!(track.author, "cdn.example.com");
        assert!(direct_stream_track("https://www.youtube.com/watch?v=abc").is_none());
        assert!(direct_stream_track("ytsearch:hello").is_none());
    }

    #[test]
    fn incomplete_track_info_is_rejected() {
        assert!(track_from_info(&json!({ "title": "no identifier" })).is_none());
        assert!(track_from_info(&json!({
            "identifier": "x", "title": "t", "author": "a", "length": 1,
            "isStream": false, "uri": 5, "sourceName": "s"
        })).is_none());
    }
}

fn sponsorblock_target(state: &AppState, session_id: &str, guild_id: &str, path: &str) -> Result<Arc<std::sync::Mutex<crate::sponsorblock::State>>, ApiError> {
    if guild_id.len() < 17 || guild_id.len() > 20 || !guild_id.chars().all(|c| c.is_ascii_digit()) {
        return Err(api_error(StatusCode::BAD_REQUEST, "Bad Request", "Invalid path parameters", path));
    }
    let key = players::key(session_id, guild_id);
    if state.players.get(&key).is_none() {
        return Err(api_error(StatusCode::NOT_FOUND, "Not Found", "Player not found", path));
    }
    Ok(state.sponsorblock.state(&key))
}

/// GET /v4/sessions/{sessionId}/players/{guildId}/sponsorblock
pub async fn get_sponsorblock(
    State(state): State<Arc<AppState>>,
    Path((session_id, guild_id)): Path<(String, String)>,
) -> Result<Json<Value>, ApiError> {
    let path = format!("/v4/sessions/{session_id}/players/{guild_id}/sponsorblock");
    let target = sponsorblock_target(&state, &session_id, &guild_id, &path)?;
    let json = target.lock().unwrap_or_else(|e| e.into_inner()).to_json();
    Ok(Json(json))
}

/// PATCH .../sponsorblock changes enabled, categories, actionTypes, skipMarginMs.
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

/// POST .../sponsorblock with `{ "segments": [...] }` sets the segments by hand.
pub async fn post_sponsorblock(
    State(state): State<Arc<AppState>>,
    Path((session_id, guild_id)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    let path = format!("/v4/sessions/{session_id}/players/{guild_id}/sponsorblock");
    let target = sponsorblock_target(&state, &session_id, &guild_id, &path)?;
    let invalid = || api_error(StatusCode::BAD_REQUEST, "Bad Request", "Invalid segments array", &path);
    let list = body.get("segments").and_then(Value::as_array).ok_or_else(invalid)?;
    let segments = list
        .iter()
        .map(crate::sponsorblock::Segment::from_client)
        .collect::<Option<Vec<_>>>()
        .ok_or_else(invalid)?;
    let mut guard = target.lock().unwrap_or_else(|e| e.into_inner());
    guard.set_segments(segments);
    Ok(Json(guard.to_json()))
}

/// DELETE .../sponsorblock clears the segments of the current track.
pub async fn delete_sponsorblock(
    State(state): State<Arc<AppState>>,
    Path((session_id, guild_id)): Path<(String, String)>,
) -> Result<StatusCode, ApiError> {
    let path = format!("/v4/sessions/{session_id}/players/{guild_id}/sponsorblock");
    let target = sponsorblock_target(&state, &session_id, &guild_id, &path)?;
    target.lock().unwrap_or_else(|e| e.into_inner()).clear();
    Ok(StatusCode::NO_CONTENT)
}

fn source_managers(state: &AppState) -> Vec<&'static str> {
    let mut names = vec!["youtube", "spotify"];
    names.extend(state.sources.names());
    names
}

#[cfg(test)]
mod window_tests {
    use super::*;

    fn playlist(count: usize, total: Option<usize>) -> Value {
        let tracks: Vec<Value> = (0..count).map(|i| json!({"info": {"identifier": i.to_string()}})).collect();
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
        assert_eq!(window_result(playlist(3, Some(3)), 5, None)["loadType"], "empty");
        let untouched = playlist(3, None);
        assert_eq!(window_result(untouched.clone(), 0, None), untouched);
    }

    #[test]
    fn search_results_are_windowed_too() {
        let search = json!({"loadType": "search", "data": [{"a": 1}, {"a": 2}, {"a": 3}]});
        assert_eq!(window_result(search, 1, Some(1))["data"], json!([{"a": 2}]));
    }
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
        .ok_or_else(|| api_error(StatusCode::BAD_REQUEST, "Bad Request", "Missing encodedTrack parameter.", PATH))?;
    let track = Track::decode(&encoded)
        .map_err(|error| api_error(StatusCode::BAD_REQUEST, "Bad Request", &format!("Invalid encoded track: {error}"), PATH))?;
    // WhimsLink has lyrics, not video captions.
    if matches!(query.get("type").map(|t| t.to_lowercase()).as_deref(), Some("onlycaptions" | "captions")) {
        return Ok(Json(json!({"loadType": "empty", "data": {}})));
    }
    let source = query.get("source").map(String::as_str);
    Ok(Json(state.lyrics.load(&crate::lyrics::Query::from_track(&track), source).await))
}

fn lyrics_target(state: &AppState, session_id: &str, guild_id: &str, path: &str) -> Result<String, ApiError> {
    if guild_id.len() < 17 || guild_id.len() > 20 || !guild_id.chars().all(|c| c.is_ascii_digit()) {
        return Err(api_error(StatusCode::BAD_REQUEST, "Bad Request", "Invalid path parameters", path));
    }
    let key = players::key(session_id, guild_id);
    if state.players.get(&key).is_none() {
        return Err(api_error(StatusCode::NOT_FOUND, "Not Found", "Player not found", path));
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
