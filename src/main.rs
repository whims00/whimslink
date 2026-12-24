// whimslink/src/main.rs
mod api;
mod cache;
mod config;
mod http;
mod launcher_update;
mod logger;
mod metrics;
mod network;
mod ops;
mod players;
mod playback;
mod rate_limit;
mod sessions;
mod lyrics;
mod sponsorblock;
mod tools;
mod voice;
mod ytstream;
pub mod sources;

use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use tracing::{debug, error, info, warn};

/// Release version baked in by the release workflow (for example
/// `0.1.0-build.15`), or the Cargo package version for local builds.
pub const VERSION: &str = match option_env!("WHIMSLINK_BUILD_VERSION") {
    Some(version) => version,
    None => env!("CARGO_PKG_VERSION"),
};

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
    pub network: Arc<network::NetworkMetrics>,
    pub network_traffic: Arc<network::NetworkTrafficMetrics>,
    pub rate_limiter: Arc<rate_limit::RateLimiter>,
    pub last_upstream_error: Arc<std::sync::Mutex<Option<(String, String, Instant)>>>,
    pub started_at: Instant,
}

impl AppState {
    /// Records the latest upstream failure for /healthz without exposing secrets.
    pub fn record_upstream_error(&self, source: &str, message: &str) {
        let clean: String = message
            .chars()
            .filter(|ch| !ch.is_control())
            .take(300)
            .collect();
        if let Ok(mut slot) = self.last_upstream_error.lock() {
            *slot = Some((source.to_string(), clean, Instant::now()));
        }
    }

    pub fn upstream_error_json(&self) -> serde_json::Value {
        let guard = self
            .last_upstream_error
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        match guard.as_ref() {
            Some((source, message, at)) => serde_json::json!({
                "source": source,
                "message": message,
                "secondsAgo": at.elapsed().as_secs(),
            }),
            None => serde_json::Value::Null,
        }
    }
}

/// A fully assembled app for tests, with the default configuration.
#[cfg(test)]
pub(crate) fn test_state() -> Arc<AppState> {
    let config = config::Config::default();
    let spotify = sources::spotify::SpotifySource::new(&config.sources.spotify, &config.resolve, &config.cache)
        .expect("spotify source");
    let youtube = sources::youtube::YoutubeSource::new(&config.sources.youtube, &config.resolve, &config.cache);
    let rate_limiter = rate_limit::RateLimiter::new(config.rate_limit.clone());
    let state = Arc::new(AppState {
        spotify,
        youtube,
        sources: sources::ExtraSources::new(&config.sources, &config.fallback),
        players: Arc::new(players::Players::default()),
        voice: voice::VoiceManager::default(),
        playback: playback::PlaybackManager::default(),
        sponsorblock: sponsorblock::SponsorBlock::new(config.sponsorblock.clone()),
        lyrics: lyrics::Lyrics::new(&config.lyrics.providers),
        sessions: sessions::Sessions::default(),
        metrics: metrics::SystemMetrics::new().expect("metrics"),
        network: network::NetworkMetrics::new(),
        network_traffic: network::NetworkTrafficMetrics::new(),
        rate_limiter,
        last_upstream_error: Arc::new(std::sync::Mutex::new(None)),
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
    // CLI subcommands run without starting the server.
    let args: Vec<String> = std::env::args().skip(1).collect();
    // Detached helper spawned by launcher_update's Windows handoff: wait
    // for the old launcher to exit, then start the new index.js. Not a
    // server, and it must never reach the bootstrap check below.
    if args.first().map(String::as_str) == Some(launcher_update::RELAUNCH_ARG) {
        launcher_update::run_relaunch_helper(&args[1..]).await;
    }
    if let Some(command) = args.first().map(String::as_str) {
        match command {
            "get-oauth-token" => {
                let mut which = String::from("android-vr");
                let mut write_config = false;
                let mut config_path: Option<std::path::PathBuf> = None;
                let mut index = 1;
                while index < args.len() {
                    match args[index].as_str() {
                        "--write-config" => write_config = true,
                        "--config" => {
                            index += 1;
                            match args.get(index) {
                                Some(path) => config_path = Some(std::path::PathBuf::from(path)),
                                None => {
                                    eprintln!("usage: whimslink get-oauth-token <tv|android-vr> [--write-config] [--config path]");
                                    std::process::exit(2);
                                }
                            }
                        }
                        other if other.starts_with("--") => {
                            eprintln!("usage: whimslink get-oauth-token <tv|android-vr> [--write-config] [--config path]");
                            std::process::exit(2);
                        }
                        other => which = other.to_string(),
                    }
                    index += 1;
                }
                let Some(kind) = ytstream::OAuthKind::parse(&which) else {
                    eprintln!("usage: whimslink get-oauth-token <tv|android-vr> [--write-config] [--config path]");
                    std::process::exit(2);
                };
                match ytstream::acquire_oauth_refresh_token(kind).await {
                    Ok(token) => {
                        let key = match kind {
                            ytstream::OAuthKind::Tv => "tv_refresh_tokens",
                            ytstream::OAuthKind::AndroidVr => "android_vr_refresh_tokens",
                        };
                        if write_config {
                            match ops::write_oauth_token(&which, &token, config_path.as_deref()) {
                                Ok(path) => {
                                    println!("\nAuthorization granted and saved under [sources.youtube].{key} in {}.", path.display());
                                    println!("Comments and other settings in that file were preserved.");
                                    println!("The token is stored in the config file and is not printed here.");
                                    println!("If whimslink is already running, reload it without dropping sessions: kill -HUP <pid> (or use your panel's restart button).");
                                    println!("Check the result with: whimslink config check");
                                    std::process::exit(0);
                                }
                                Err(error) => {
                                    eprintln!("could not save the refresh token: {error}");
                                    eprintln!("Add it manually under [sources.youtube]: {key} = [\"<token>\"]");
                                    std::process::exit(1);
                                }
                            }
                        }
                        println!("\nAuthorization granted. Refresh token ({key}):");
                        println!("{token}");
                        println!("\nAdd it to config.toml under [sources.youtube]:");
                        println!("  {key} = [\"{token}\"]");
                        println!("Or let whimslink save it for you next time: whimslink get-oauth-token {which} --write-config");
                        println!("Keep it secret: anyone with it controls that Google account.");
                        std::process::exit(0);
                    }
                    Err(error) => {
                        eprintln!("could not obtain a refresh token: {error}");
                        std::process::exit(1);
                    }
                }
            }
            "config" if args.get(1).map(String::as_str) == Some("check") => {
                std::process::exit(ops::config_check());
            }
            "config-check" => {
                std::process::exit(ops::config_check());
            }
            "doctor" => {
                std::process::exit(ops::doctor().await);
            }
            "init" => {
                std::process::exit(ops::init_config(&args));
            }
            "install-tools" => {
                std::process::exit(ops::install_tools(&args).await);
            }
            "help" | "--help" | "-h" => {
                println!("whimslink {}", VERSION);
                println!("Usage:");
                println!("  whimslink                     start the Lavalink-compatible node");
                println!("  whimslink doctor              check config, tools, port, network and auth");
                println!("  whimslink config check        validate config.toml and print warnings");
                println!("  whimslink init <profile>      create config.toml (local, pterodactyl, vps, proxy)");
                println!("  whimslink install-tools       download verified ffmpeg/yt-dlp into ./tools");
                println!("  whimslink get-oauth-token <tv|android-vr> [--write-config] [--config path]");
                println!("  whimslink --version           print the version");
                std::process::exit(0);
            }
            "--version" | "-V" => {
                println!("whimslink {}", VERSION);
                std::process::exit(0);
            }
            _ => {}
        }
    }

    let boot = Instant::now();

    let (config, created, config_warnings) = match config::Config::load_with_warnings() {
        Ok(v) => v,
        Err(e) => {
            logger::early_error("config", &e);
            std::process::exit(1);
        }
    };

    logger::init_with_config(&config.logging);
    for warning in &config_warnings {
        warn!(tag = "config", "{warning}");
    }
    info!(
        tag = "boot",
        "whimslink {} starting.",
        VERSION
    );

    // Very old launchers cannot update index.js themselves; the binary can.
    // One silent background check per startup (see launcher_update.rs).
    launcher_update::spawn_background_check();

    if created {
        warn!(
            tag = "config",
            "{} did not exist, wrote a default one.",
            config::CONFIG_PATH
        );
    } else {
        info!(tag = "config", "Loaded {}.", config::CONFIG_PATH);
    }
    ops::print_panel_notes(&config);

    let yt = &config.sources.youtube;
    if yt.enabled {
        info!(tag = "sources", "YouTube enabled (HTTP search).");
        if let Some(auth) = ytstream::YtAuth::from_config(yt).describe() {
            info!(tag = "sources", "YouTube session auth: {auth}.");
        }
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
    let metrics_sampler = tokio::spawn(metrics::monitor(metrics.clone()));
    let network_metrics = network::NetworkMetrics::new();
    tokio::spawn(network::monitor_speed_with_metrics(network_metrics.clone()));
    let network_traffic_metrics = network::NetworkTrafficMetrics::new();
    tokio::spawn(network::monitor_traffic(network_traffic_metrics.clone()));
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
        &config.sources.youtube,
        &config.resolve,
        &config.cache,
    );
    let voice = voice::VoiceManager::default();
    let playback = playback::PlaybackManager::default();
    let sponsorblock = sponsorblock::SponsorBlock::new(config.sponsorblock.clone());
    let extra_sources = sources::ExtraSources::new(&config.sources, &config.fallback);
    let state_rate_config = config.rate_limit.clone();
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
        network: network_metrics,
        network_traffic: network_traffic_metrics,
        rate_limiter: rate_limit::RateLimiter::new(state_rate_config),
        last_upstream_error: Arc::new(std::sync::Mutex::new(None)),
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

    #[cfg(unix)]
    let reload_task = {
        let state = state.clone();
        let initial_log_format = logger::normalize_format(&state.config.logging.format, state.config.logging.json).to_string();
        tokio::spawn(async move {
            let mut hangup = match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup()) {
                Ok(signal) => signal,
                Err(error) => {
                    warn!(tag = "config", "Could not listen for SIGHUP: {error}.");
                    return;
                }
            };
            while hangup.recv().await.is_some() {
                match config::Config::load_with_warnings() {
                    Ok((new_config, _created, warnings)) => {
                        if logger::normalize_format(&new_config.logging.format, new_config.logging.json)
                            != initial_log_format.as_str()
                        {
                            warn!(tag = "config", "Hot reload: logging.format changes take effect after a restart; keeping the current format.");
                        }
                        if let Err(error) = logger::reload_logging(&new_config.logging) {
                            warn!(tag = "config", "Hot reload: {error}; keeping the existing log filter.");
                        } else {
                            info!(
                                tag = "config",
                                "Hot reload: log level set to {} ({} per-tag override(s)).",
                                config::normalize_log_level(&new_config.logging.level),
                                new_config.logging.tags.len()
                            );
                        }
                        let youtube_summary = state
                            .youtube
                            .auth()
                            .reload(&new_config.sources.youtube)
                            .await;
                        info!(
                            tag = "config",
                            "Hot reload: YouTube auth/proxies reloaded ({}). Sessions were kept.",
                            youtube_summary.as_deref().unwrap_or("anonymous, direct")
                        );
                        for warning in warnings {
                            debug!(tag = "config", "Hot reload warning: {warning}");
                        }
                    }
                    Err(error) => {
                        warn!(tag = "config", "Hot reload failed, keeping the running config: {error}");
                    }
                }
            }
        })
    };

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
    // to this node) should actually use: public_url wins, then the configured
    // public_host/public_port, then the auto-detected public address.
    if let Some(base) = state.config.server.public_base_url() {
        info!(
            tag = "http",
            "Dashboard available at {base}/ (configured public address, use this one from outside this machine)."
        );
    } else {
        let wildcard_bind = matches!(state.config.server.host.as_str(), "0.0.0.0" | "::");
        let detected_public = if wildcard_bind {
            network::public_ip().await
        } else {
            None
        };
        let hosts = network::advertised_hosts(
            &state.config.server.host,
            &state.config.server.public_host,
            detected_public,
        );
        if let Some((kind, host)) = hosts.first() {
            if (*kind == "public" || *kind == "configured") && host != "127.0.0.1" {
                info!(
                    tag = "http",
                    "Dashboard available at http://{host}:{}/ (VPS/public address, use this one from outside this machine).",
                    state.config.server.advertised_port()
                );
            }
        }
    }
    info!(
        tag = "boot",
        ok = true,
        "Startup complete in {}ms.",
        boot.elapsed().as_millis()
    );

    // No YouTube sign-in configured: log a verification link and code right
    // away (device-code flow) instead of making the operator run a CLI tool.
    if state.config.sources.youtube.enabled && !state.youtube.auth().is_configured() {
        state.youtube.auth().ensure_login();
    }

    if let Err(e) = axum::serve(
        listener,
        app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
        .with_graceful_shutdown(shutdown_signal())
        .await
    {
        error!(tag = "http", "Server error: {e}.");
    }
    #[cfg(unix)]
    reload_task.abort();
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
