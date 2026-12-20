// whimslink/src/main.rs
mod api;
mod cache;
mod config;
mod logger;
mod metrics;
mod players;
mod playback;
mod sessions;
mod lyrics;
mod sponsorblock;
mod voice;
mod ytstream;
pub mod sources;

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
    pub sources: sources::ExtraSources,
    pub players: Arc<players::Players>,
    pub voice: voice::VoiceManager,
    pub playback: playback::PlaybackManager,
    pub sponsorblock: sponsorblock::SponsorBlock,
    pub lyrics: lyrics::Lyrics,
    pub sessions: sessions::Sessions,
    pub metrics: Arc<metrics::SystemMetrics>,
    pub started_at: Instant,
}

/// A fully assembled app for tests, with the default configuration.
#[cfg(test)]
pub(crate) fn test_state() -> Arc<AppState> {
    let config = config::Config::default();
    let spotify = sources::spotify::SpotifySource::new(&config.sources.spotify, &config.resolve, &config.cache)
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
        started_at: std::time::Instant::now(),
        config,
    });
    install_session_cleanup(&state);
    state
}

/// When a session is gone for good (its socket closed without resuming, or the
/// resume window ran out) everything it owns is released here.
pub(crate) fn install_session_cleanup(state: &Arc<AppState>) {
    let weak = Arc::downgrade(state);
    state.sessions.set_cleanup(Arc::new(move |session_id: &str| {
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

    let (config, created) = match config::Config::load() {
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

    if created {
        warn!(
            tag = "config",
            "{} did not exist, wrote a default one.",
            config::CONFIG_PATH
        );
    } else {
        info!(tag = "config", "Loaded {}.", config::CONFIG_PATH);
    }
    if config.server.password == config::DEFAULT_PASSWORD {
        warn!(
            tag = "config",
            "Default password in use, change it before exposing this server."
        );
    }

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
            "Spotify enabled (market {}, auth: {auth}).", sp.country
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
    let voice = voice::VoiceManager::default();
    let playback = playback::PlaybackManager::default();
    let sponsorblock = sponsorblock::SponsorBlock::new(config.sponsorblock.clone());
    let extra_sources = sources::ExtraSources::new(&config.sources);
    let lyrics = lyrics::Lyrics::new(&config.lyrics.providers);
    let state = Arc::new(AppState {
        config,
        spotify,
        youtube,
        players: Arc::new(players::Players::default()),
        voice,
        playback,
        sponsorblock,
        lyrics,
        sources: extra_sources,
        sessions: sessions::Sessions::default(),
        metrics,
        started_at: Instant::now(),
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
    state.youtube.flush_cache();
    info!(tag = "boot", ok = true, "Stopped.");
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
