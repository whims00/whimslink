// whimslink/src/main.rs
mod api;
mod cache;
mod config;
mod logger;
mod lyrics;
mod metrics;
mod network;
mod playback;
mod players;
mod sessions;
pub mod sources;
mod sponsorblock;
mod voice;
mod ytstream;

use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use tracing::{error, info, warn};

/// Shared by every request handler.
pub struct AppState {
    pub config: config::Config,
    pub spotify: sources::spotify::SpotifySource,
    pub youtube: sources::youtube::YoutubeSource,
    pub players: Arc<players::Players>,
    pub voice: voice::VoiceManager,
    pub playback: playback::PlaybackManager,
    pub sessions: sessions::Sessions,
    pub metrics: Arc<metrics::SystemMetrics>,
    pub network: Arc<network::NetworkMetrics>,
    pub network_traffic: Arc<network::NetworkTrafficMetrics>,
    pub started_at: Instant,
    pub sources: sources::ExtraSources,
    pub sponsorblock: sponsorblock::SponsorBlock,
    pub lyrics: lyrics::Lyrics,
}

/// When a session is gone for good (its socket closed without resuming, or the
/// resume window ran out) everything it owns is released here.
pub(crate) fn install_session_cleanup(state: &Arc<AppState>) {
    let weak = Arc::downgrade(state);
    state
        .sessions
        .set_cleanup(Arc::new(move |session_id: &str| {
            let Some(state) = weak.upgrade() else { return };
            let players = state.players.remove_session(session_id);
            let voice = state.voice.remove_lavalink_session(session_id);
            state.playback.remove_session(session_id);
            info!(
                tag = "ws",
                "Released session {session_id}: {players} player(s), {voice} voice connection(s)."
            );
        }));
}

#[tokio::main]
async fn main() {
    let boot = Instant::now();

    let (config, created, generated_password, config_updated) = match config::Config::load() {
        Ok(v) => v,
        Err(e) => {
            logger::early_error("config", &e);
            std::process::exit(1);
        }
    };

    logger::init(&config.logging.level);
    info!(
        tag = "boot",
        "whimslink {} starting.",
        env!("CARGO_PKG_VERSION")
    );
    let network_metrics = network::NetworkMetrics::new();
    tokio::spawn(network::monitor_speed_with_metrics(network_metrics.clone()));
    let network_traffic_metrics = network::NetworkTrafficMetrics::new();
    tokio::spawn(network::monitor_traffic(network_traffic_metrics.clone()));

    if created {
        warn!(
            tag = "config",
            "{} did not exist, wrote a default one.",
            config::CONFIG_PATH
        );
    } else {
        info!(tag = "config", "Loaded {}.", config::CONFIG_PATH);
    }
    if config_updated {
        info!(
            tag = "config",
            "Reconciled {} with the embedded config template.",
            config::CONFIG_PATH
        );
    }
    if let Some(password) = generated_password {
        logger::generated_password_notice(&password, config::CONFIG_PATH);
    }
    let password_hint: String = config.server.password.chars().take(5).collect();
    // Startup links should be ones a remote client can actually use: on a
    // VPS that is the public address, not 127.0.0.1 or the container/LAN IP.
    // Auto-detection is a short best-effort lookup, skipped entirely when a
    // public host is configured explicitly (server.public_host /
    // WHIMSLINK_PUBLIC_HOST) or the bind host is a specific address.
    let wildcard_bind = matches!(config.server.host.as_str(), "0.0.0.0" | "::");
    let detected_public = if wildcard_bind && config.server.public_host.trim().is_empty() {
        network::public_ip().await
    } else {
        None
    };
    let hosts = network::advertised_hosts(
        &config.server.host,
        &config.server.public_host,
        detected_public,
    );
    for (kind, host) in &hosts {
        info!(
            tag = "connection",
            "HTTP ({kind}): http://{host}:{}", config.server.port
        );
        info!(
            tag = "connection",
            "WebSocket ({kind}): ws://{host}:{}/v4/websocket", config.server.port
        );
    }
    info!(tag = "connection", "Password hint: {password_hint}***");

    let yt = &config.sources.youtube;
    if yt.enabled {
        info!(tag = "sources", "YouTube enabled (HTTP search).");
    } else {
        info!(tag = "sources", "YouTube disabled.");
    }
    let sp = &config.sources.spotify;
    if !sp.enabled {
        info!(tag = "sources", "Spotify disabled.");
    } else {
        let auth = sources::spotify::describe_auth(sp);
        info!(
            tag = "sources",
            "Spotify enabled ({}; {}).", sp.country, auth
        );
        if sp.client_id.is_empty() != sp.client_secret.is_empty() {
            warn!(
                tag = "sources",
                "Only one Spotify client credential is set; official auth is skipped and native anonymous auth will be used."
            );
        }
        if sp.external_auth_enabled && sp.external_auth_url.starts_with("http://") {
            warn!(
                tag = "sources",
                "Spotify external auth is enabled over plain HTTP; consider an HTTPS endpoint."
            );
        }
    }
    let sc = &config.sources.soundcloud;
    if sc.enabled {
        let client_id = if sc.client_id.trim().is_empty() {
            "auto"
        } else {
            "configured"
        };
        info!(
            tag = "sources",
            "SoundCloud enabled ({client_id} client ID)."
        );
    } else {
        info!(tag = "sources", "SoundCloud disabled.");
    }
    if config.sources.deezer.enabled {
        info!(tag = "sources", "Deezer enabled (YouTube audio fallback).");
    } else {
        info!(tag = "sources", "Deezer disabled.");
    }
    if config.sources.bandcamp.enabled {
        info!(tag = "sources", "Bandcamp enabled.");
    } else {
        info!(tag = "sources", "Bandcamp disabled.");
    }
    if config.sources.audiomack.enabled {
        info!(tag = "sources", "Audiomack enabled.");
    } else {
        info!(tag = "sources", "Audiomack disabled.");
    }
    info!(
        tag = "player",
        "Max {} players, {}s buffer.", config.player.max_players, config.player.buffer_seconds
    );
    info!(
        tag = "resolve",
        "Mode {} ({} concurrent lookups, {} attempt(s), prefetch {} track(s)).",
        config.resolve.mode.label(),
        config.resolve.concurrency,
        config.resolve.request_attempts,
        if config.resolve.prefetch {
            config.resolve.prefetch_tracks
        } else {
            0
        }
    );
    info!(
        tag = "cache",
        "Cache {}: metadata {}s, track {}s, {} entries, disk {}.",
        if config.cache.enabled {
            "enabled"
        } else {
            "disabled"
        },
        config.cache.metadata_ttl_seconds,
        config.cache.track_ttl_seconds,
        config.cache.max_entries,
        if config.cache.disk {
            config.cache.disk_path.as_str()
        } else {
            "off"
        }
    );

    let addr = format!("{}:{}", config.server.host, config.server.port);
    let metrics = match metrics::SystemMetrics::new() {
        Ok(metrics) => metrics,
        Err(error) => {
            error!(
                tag = "http",
                "Could not initialize system metrics: {error}."
            );
            std::process::exit(1);
        }
    };
    let metrics_sampler = tokio::spawn(metrics::monitor(metrics.clone()));
    let spotify = match sources::spotify::SpotifySource::new(
        &config.sources.spotify,
        &config.resolve,
        &config.cache,
    ) {
        Ok(source) => source,
        Err(e) => {
            error!(
                tag = "sources",
                "Could not initialize Spotify auth client: {e}."
            );
            std::process::exit(1);
        }
    };
    let youtube = sources::youtube::YoutubeSource::new(
        config.sources.youtube.enabled,
        &config.resolve,
        &config.cache,
    );
    let extra_sources = sources::ExtraSources::new(&config.sources);
    let sponsorblock = sponsorblock::SponsorBlock::new(config.sponsorblock.clone());
    let voice = voice::VoiceManager::default();
    let playback = playback::PlaybackManager::default();
    let lyrics = lyrics::Lyrics::new(&config.lyrics.providers);
    let state = Arc::new(AppState {
        config,
        spotify,
        youtube,
        players: Arc::new(players::Players::default()),
        voice,
        playback,
        sessions: sessions::Sessions::default(),
        metrics,
        network: network_metrics,
        network_traffic: network_traffic_metrics,
        started_at: Instant::now(),
        sources: extra_sources,
        sponsorblock,
        lyrics,
    });
    install_session_cleanup(&state);

    if state.config.audio.enabled {
        for warning in playback::check_tools(&state.config.audio).await {
            warn!(tag = "audio", "{warning}");
        }
        info!(
            tag = "audio",
            "Audio enabled ({} kbps), ffmpeg={} yt-dlp={}.",
            state.config.audio.bitrate_kbps,
            state.config.audio.ffmpeg_path,
            state.config.audio.ytdlp_path
        );
    } else {
        info!(tag = "audio", "Audio disabled.");
    }

    // Periodically persist the resolved-track cache. No-op unless disk caching
    // is enabled, and always the same single task.
    let maintenance = {
        let state = state.clone();
        let interval =
            Duration::from_secs(state.config.cache.flush_interval_seconds.clamp(5, 3600));
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval);
            ticker.tick().await;
            loop {
                ticker.tick().await;
                state.youtube.prune_cache();
                state.spotify.prune_caches();
                state.youtube.flush_cache();
            }
        })
    };

    let app = api::router(state.clone());

    let listener = match tokio::net::TcpListener::bind(&addr).await {
        Ok(l) => l,
        Err(e) => {
            error!(tag = "http", "Could not bind {addr}: {e}.");
            std::process::exit(1);
        }
    };
    info!(tag = "http", "Listening on {addr}.");
    info!(
        tag = "http",
        "Dashboard available at http://127.0.0.1:{}/.", state.config.server.port
    );
    // Under the local line, the address other people (e.g. a bot connecting
    // to this node on a VPS) should actually use — only when one was found
    // or configured, so loopback-only setups don't print it twice.
    if let Some((kind, host)) = hosts.first() {
        if (*kind == "public" || *kind == "configured") && host != "127.0.0.1" {
            info!(
                tag = "http",
                "Dashboard available at http://{}:{}/ :D (public/VPS address — use this one from outside this machine)",
                host, state.config.server.port
            );
        }
    }
    info!(
        tag = "boot",
        ok = true,
        "Startup complete in {}ms.",
        boot.elapsed().as_millis()
    );

    if let Err(e) = axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await
    {
        error!(tag = "http", "Server error: {e}.");
    }
    maintenance.abort();
    metrics_sampler.abort();
    state.youtube.flush_cache();
    info!(tag = "boot", ok = true, "Stopped.");
    logger::flush();
}

/// Resolves on Ctrl+C or SIGTERM (the launcher sends SIGTERM when it updates us).
async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut s) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            s.recv().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
    info!(tag = "boot", "Shutdown signal received.");
}
