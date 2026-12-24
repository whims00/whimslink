// whimslink/src/config.rs
use serde::Deserialize;
use std::{collections::BTreeMap, fs, path::Path};

pub const CONFIG_PATH: &str = "config.toml";
const LEGACY_CONFIG_PATH: &str = "whimslink.toml";
// The example file is baked into the binary so we can write a default config on first run.
const EXAMPLE: &str = include_str!("../config.example.toml");
pub const DEFAULT_PASSWORD: &str = "change-me-to-something-long";
pub const DEFAULT_SPOTIFY_EXTERNAL_AUTH_URL: &str = "http://get.1lucas1apk.fun/spotify/gettoken";

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default)]
pub struct Config {
    pub server: ServerConfig,
    pub sources: SourcesConfig,
    pub player: PlayerConfig,
    pub resolve: ResolveConfig,
    pub cache: CacheConfig,
    pub audio: AudioConfig,
    pub logging: LoggingConfig,
    pub sponsorblock: crate::sponsorblock::SponsorBlockConfig,
    pub lyrics: LyricsConfig,
    pub crossfade: crate::playback::crossfade::Settings,
    pub fallback: FallbackConfig,
    pub rate_limit: RateLimitConfig,
}

/// Lyrics providers, tried in this order until one has synced lyrics.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct LyricsConfig {
    pub providers: Vec<String>,
}

impl Default for LyricsConfig {
    fn default() -> Self {
        Self {
            providers: crate::lyrics::ALL_PROVIDERS.iter().map(|name| name.to_string()).collect(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct ServerConfig {
    pub host: String,
    pub port: u16,
    pub password: String,
    /// Host/IP printed in the startup links instead of the machine's own
    /// (often private/container) address. Empty = auto-detect.
    pub public_host: String,
    /// Public port printed in startup links when it differs from `port`
    /// (for example a Pterodactyl allocation or router port forward).
    #[serde(alias = "publicPort")]
    pub public_port: Option<u16>,
    /// Full public base URL, e.g. `https://node.example.com:8443`. When set
    /// this wins over public_host/public_port for printed links.
    #[serde(alias = "publicUrl")]
    pub public_url: String,
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default)]
pub struct SourcesConfig {
    pub youtube: YoutubeConfig,
    pub spotify: SpotifyConfig,
    pub soundcloud: crate::sources::soundcloud::SoundCloudConfig,
    pub deezer: ToggleConfig,
    pub bandcamp: ToggleConfig,
    pub audiomack: ToggleConfig,
}

/// A source with nothing to configure except whether it is on.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct ToggleConfig {
    pub enabled: bool,
}

impl Default for ToggleConfig {
    fn default() -> Self {
        Self { enabled: true }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct YoutubeConfig {
    pub enabled: bool,
    /// OAuth refresh tokens (`1//...`) for the TVHTML5 client, as granted by
    /// `whimslink get-oauth-token tv`. Multiple tokens rotate on failure.
    #[serde(alias = "tvRefreshTokens")]
    pub tv_refresh_tokens: Vec<String>,
    /// OAuth refresh tokens for the AndroidVR_OAUTH client, as granted by
    /// `whimslink get-oauth-token android-vr`. Separate from the TV tokens:
    /// a refresh token only works with the OAuth client that issued it.
    #[serde(alias = "androidVrRefreshTokens")]
    pub android_vr_refresh_tokens: Vec<String>,
    /// Path to a Netscape-format `cookies.txt` exported from a logged-in
    /// YouTube session. Sent as a `Cookie` header on player requests.
    #[serde(alias = "cookieFile")]
    pub cookie_file: String,
    /// Raw `Cookie` header value, as an alternative to `cookie_file`
    /// (environment-only is fine: `WHIMSLINK_YOUTUBE_COOKIES`).
    pub cookies: String,
    /// Optional per-source HTTP(S) proxy URLs. Requests are rotated across
    /// the list when YouTube rejects them (LOGIN_REQUIRED, 403, etc.).
    pub proxies: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct SpotifyConfig {
    pub enabled: bool,
    pub country: String,
    #[serde(alias = "clientId")]
    pub client_id: String,
    #[serde(alias = "clientSecret")]
    pub client_secret: String,
    #[serde(alias = "externalAuthEnabled")]
    pub external_auth_enabled: bool,
    #[serde(alias = "externalAuthUrl")]
    pub external_auth_url: String,
    /// Optional proxy URLs for Spotify API requests.
    pub proxies: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct PlayerConfig {
    pub max_players: usize,
    pub buffer_seconds: u32,
    /// Resolve the queued next track while the current one is still playing,
    /// so the start of the next track is already cached.
    pub prefetch_next: bool,
}

/// How `loadtracks` treats Spotify tracks.
///
/// `Lazy` matches NodeLink: Spotify metadata is returned immediately and the
/// playable YouTube audio is resolved only when the track is actually played.
/// `Eager` keeps the old behaviour of resolving audio before responding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ResolveMode {
    Lazy,
    Eager,
}

impl ResolveMode {
    pub fn label(self) -> &'static str {
        match self {
            ResolveMode::Lazy => "lazy",
            ResolveMode::Eager => "eager",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "lazy" | "deferred" | "nodelink" => Some(ResolveMode::Lazy),
            "eager" | "immediate" => Some(ResolveMode::Eager),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct ResolveConfig {
    pub mode: ResolveMode,
    /// Maximum concurrent upstream lookups across the whole node.
    pub concurrency: usize,
    /// Timeout for one upstream HTTP request.
    pub request_timeout_seconds: u64,
    /// Attempts per upstream request (1 disables retries).
    pub request_attempts: usize,
    /// Highest value accepted for the `limit` query parameter.
    pub max_limit: usize,
    /// Warm the cache for the first tracks of a lazily loaded collection.
    pub prefetch: bool,
    pub prefetch_tracks: usize,
    /// ISRC enrichment budget per collection (0 disables it).
    pub isrc_lookup_limit: usize,
    pub isrc_concurrency: usize,
    pub breaker_threshold: u32,
    pub breaker_cooldown_seconds: u64,
    /// How long a track with no usable audio match stays a fast failure.
    pub negative_ttl_seconds: u64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct CacheConfig {
    pub enabled: bool,
    pub metadata_ttl_seconds: u64,
    pub track_ttl_seconds: u64,
    pub max_entries: usize,
    /// Persist resolved tracks so a restart keeps the warm cache.
    pub disk: bool,
    pub disk_path: String,
    pub flush_interval_seconds: u64,
    /// Optional convenience preset for restart-heavy panels:
    /// "off", "small", "balanced", "large", or "panel".
    /// Non-off presets enable disk persistence and tune size/flush interval.
    #[serde(alias = "diskPreset")]
    pub disk_preset: String,
}

/// Audio playback and Discord voice. When disabled, WhimsLink keeps resolving
/// tracks and serving metadata, but never connects to a voice server.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct AudioConfig {
    pub enabled: bool,
    /// ffmpeg executable. It decodes the source and produces Ogg/Opus.
    pub ffmpeg_path: String,
    /// yt-dlp executable, used to turn YouTube page URLs into audio streams.
    pub ytdlp_path: String,
    /// Opus bitrate for the outgoing Discord stream.
    pub bitrate_kbps: u32,
    /// How long to wait for the first Opus frame before reporting a failed load.
    pub start_timeout_seconds: u64,
    /// Maximum number of audio pipelines (ffmpeg/yt-dlp process trees)
    /// running at once. Excess players wait for a free slot instead of
    /// failing to spawn processes once the OS process limit is hit.
    /// 0 disables the limit.
    pub max_concurrent_streams: usize,
    /// Extra arguments inserted before the URL passed to yt-dlp.
    pub ytdlp_args: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct LoggingConfig {
    pub level: String,
    /// "text" (default) or "json" structured log lines.
    pub format: String,
    /// Optional boolean alias for format = "json" when true.
    pub json: bool,
    /// Per-tag level overrides: tag name -> error/warn/info/debug/trace/off.
    pub tags: BTreeMap<String, String>,
}

/// Friendly aliases for `[logging] level`, mapped to tracing filter levels.
pub fn normalize_log_level(level: &str) -> String {
    let trimmed = level.trim();
    let lower = trimmed.to_ascii_lowercase();
    match lower.as_str() {
        "" | "normal" | "standard" | "default" => "info".into(),
        "quiet" | "minimal" => "warn".into(),
        "verbose" | "detailed" => "debug".into(),
        "everything" => "trace".into(),
        "error" | "warn" | "info" | "debug" | "trace" | "off" => lower,
        _ => trimmed.to_string(),
    }
}

/// True when a `[logging] level` is a known level preset, a single standard
/// level, or an EnvFilter directive list.
pub fn log_level_is_valid(level: &str) -> bool {
    let normalized = normalize_log_level(level);
    let lower = normalized.to_ascii_lowercase();
    let plain_level = matches!(
        lower.as_str(),
        "error" | "warn" | "info" | "debug" | "trace" | "off"
    );
    let directive =
        normalized.contains(',') || normalized.contains('=') || normalized.contains("::");
    (plain_level || directive) && tracing_subscriber::EnvFilter::try_new(&normalized).is_ok()
}

/// Parses a per-tag level. `Some(None)` means `off`; `None` is invalid.
pub fn parse_log_tag_level(level: &str) -> Option<Option<tracing::Level>> {
    let trimmed = level.trim();
    if trimmed.eq_ignore_ascii_case("off") {
        return Some(None);
    }
    trimmed.parse::<tracing::Level>().ok().map(Some)
}

/// Fallback source chain used when the primary source cannot resolve or
/// stream a track. Sources are tried in order.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct FallbackConfig {
    pub enabled: bool,
    /// Ordered source names: "soundcloud", "bandcamp", "deezer", "audiomack",
    /// "youtube". Searchable sources are tried for metadata/stream fallbacks.
    pub sources: Vec<String>,
    /// When true, official album/artist metadata is carried into fallback
    /// searches and preferred for album-style results.
    pub mirror_official_albums: bool,
}

impl Default for FallbackConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            sources: vec!["soundcloud".into(), "bandcamp".into()],
            mirror_official_albums: false,
        }
    }
}

/// One configurable rate-limit rule. Rules are matched in order by method
/// (empty = any) and path prefix (empty = any).
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default)]
pub struct RateLimitRule {
    pub name: String,
    pub method: String,
    pub path_prefix: String,
    /// Requests allowed per window. 0 disables this rule.
    pub max_requests: usize,
    /// Window in milliseconds. 0 falls back to per_ip_window_ms/window_ms.
    pub window_ms: u64,
    /// Extra requests allowed above max_requests in one burst.
    pub burst: u32,
    /// Apply the rule per client IP (true) or across all clients (false).
    pub per_ip: bool,
}

/// Highly configurable HTTP rate limiting. Disabled by default so existing
/// deployments keep their behaviour. Every window, burst, per-IP/global/route
/// and concurrency knob can be tuned independently.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct RateLimitConfig {
    pub enabled: bool,
    /// Default window for limits that set window_ms = 0.
    pub window_ms: u64,
    /// Global request cap across all clients per global_window_ms (0 disables).
    pub max_requests: usize,
    pub global_window_ms: u64,
    /// Extra requests allowed in a burst for the global limiter.
    pub burst: u32,
    /// Per-client-IP request cap per per_ip_window_ms (0 disables).
    pub per_ip_max_requests: usize,
    pub per_ip_window_ms: u64,
    /// Extra requests allowed in a burst for each IP.
    pub per_ip_burst: u32,
    /// Maximum in-flight HTTP requests across the whole node (0 = unlimited).
    pub max_concurrent_requests: usize,
    /// Maximum in-flight HTTP requests per client IP (0 = unlimited).
    pub max_concurrent_per_ip: usize,
    /// Maximum number of tracked client/route windows before eviction.
    pub max_tracked_keys: usize,
    /// Trust X-Forwarded-For / CF-Connecting-IP headers. Only enable behind
    /// a reverse proxy you control.
    pub trust_proxy_headers: bool,
    /// Paths that skip rate limiting (health checks, dashboard, metrics...).
    pub exempt_paths: Vec<String>,
    /// Per-route overrides.
    #[serde(rename = "rules")]
    pub rules: Vec<RateLimitRule>,
}

impl Default for RateLimitConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            window_ms: 60_000,
            max_requests: 0,
            global_window_ms: 60_000,
            burst: 0,
            per_ip_max_requests: 120,
            per_ip_window_ms: 60_000,
            per_ip_burst: 20,
            max_concurrent_requests: 0,
            max_concurrent_per_ip: 0,
            max_tracked_keys: 10_000,
            trust_proxy_headers: false,
            exempt_paths: vec![
                "/".into(),
                "/dashboard".into(),
                "/healthz".into(),
                "/metrics".into(),
                "/version".into(),
            ],
            rules: Vec::new(),
        }
    }
}
impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            host: "0.0.0.0".into(),
            port: 2333,
            password: DEFAULT_PASSWORD.into(),
            public_host: String::new(),
            public_port: None,
            public_url: String::new(),
        }
    }
}
impl ServerConfig {
    /// Best-effort public base URL (no trailing slash) for startup links.
    /// public_url wins, then public_host/public_port, then None (auto-detect).
    pub fn public_base_url(&self) -> Option<String> {
        let url = self.public_url.trim().trim_end_matches('/');
        if !url.is_empty() {
            if url.contains("://") {
                return Some(url.to_string());
            }
            return Some(format!("http://{url}"));
        }
        let host = self.public_host.trim();
        if host.is_empty() {
            return None;
        }
        if host.contains("://") {
            return Some(host.trim_end_matches('/').to_string());
        }
        let port = self.public_port.unwrap_or(self.port);
        let host_part = if host.contains(':') && !host.starts_with('[') {
            format!("[{host}]")
        } else {
            host.to_string()
        };
        if port == 80 {
            Some(format!("http://{host_part}"))
        } else {
            Some(format!("http://{host_part}:{port}"))
        }
    }

    pub fn advertised_port(&self) -> u16 {
        self.public_port.unwrap_or(self.port)
    }
}

impl Default for YoutubeConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            tv_refresh_tokens: Vec::new(),
            android_vr_refresh_tokens: Vec::new(),
            cookie_file: String::new(),
            cookies: String::new(),
            proxies: Vec::new(),
        }
    }
}
impl Default for SpotifyConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            country: "AU".into(),
            client_id: String::new(),
            client_secret: String::new(),
            external_auth_enabled: false,
            external_auth_url: DEFAULT_SPOTIFY_EXTERNAL_AUTH_URL.into(),
            proxies: Vec::new(),
        }
    }
}
impl Default for PlayerConfig {
    fn default() -> Self {
        Self {
            max_players: 100,
            buffer_seconds: 5,
            prefetch_next: true,
        }
    }
}
impl Default for ResolveConfig {
    fn default() -> Self {
        Self {
            mode: ResolveMode::Lazy,
            concurrency: 16,
            request_timeout_seconds: 10,
            request_attempts: 2,
            max_limit: 10_000,
            prefetch: true,
            prefetch_tracks: 10,
            isrc_lookup_limit: 100,
            isrc_concurrency: 8,
            breaker_threshold: 6,
            breaker_cooldown_seconds: 15,
            negative_ttl_seconds: 300,
        }
    }
}
impl Default for CacheConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            metadata_ttl_seconds: 3_600,
            track_ttl_seconds: 86_400,
            max_entries: 20_000,
            disk: false,
            disk_path: "whimslink-cache.json".into(),
            flush_interval_seconds: 60,
            disk_preset: String::new(),
        }
    }
}
impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            ffmpeg_path: "ffmpeg".into(),
            ytdlp_path: "yt-dlp".into(),
            bitrate_kbps: 128,
            start_timeout_seconds: 20,
            max_concurrent_streams: 128,
            ytdlp_args: Vec::new(),
        }
    }
}
impl Default for LoggingConfig {
    fn default() -> Self {
        Self {
            level: "info".into(),
            format: "text".into(),
            json: false,
            tags: BTreeMap::new(),
        }
    }
}

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

/// Reads the first configured environment variable. WHIMSLINK_* wins, while the
/// shorter SPOTIFY_* names are accepted for compatibility with NodeLink-style setups.
fn env_any(names: &[&str]) -> Option<String> {
    names.iter().find_map(|name| env(name))
}

fn env_bool(name: &str, value: &str) -> Result<bool, String> {
    match value.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Ok(true),
        "0" | "false" | "no" | "off" => Ok(false),
        _ => Err(format!("{name} must be true or false, got {value:?}.")),
    }
}

fn env_usize(name: &str, value: &str) -> Result<usize, String> {
    value
        .trim()
        .parse()
        .map_err(|_| format!("{name} must be a whole number, got {value:?}."))
}

fn env_u64(name: &str, value: &str) -> Result<u64, String> {
    value
        .trim()
        .parse()
        .map_err(|_| format!("{name} must be a whole number, got {value:?}."))
}

impl Config {
    /// Loads config.toml (creating it from the example if missing), then applies env overrides.
    /// Returns the config and whether we had to create the file. Logging is not up yet, so main prints the notice.
    pub fn load() -> Result<(Config, bool), String> {
        let (config, created, _warnings) = Self::load_with_warnings()?;
        Ok((config, created))
    }

    /// Same as `load`, plus non-fatal validation warnings (unknown keys, typos,
    /// suspicious values) that main/config check can print once logging exists.
    pub fn load_with_warnings() -> Result<(Config, bool, Vec<String>), String> {
        let mut created = false;
        if !Path::new(CONFIG_PATH).exists() {
            if Path::new(LEGACY_CONFIG_PATH).exists() {
                fs::rename(LEGACY_CONFIG_PATH, CONFIG_PATH).map_err(|e| {
                    format!("Could not migrate {LEGACY_CONFIG_PATH} to {CONFIG_PATH}: {e}.")
                })?;
            } else {
                fs::write(CONFIG_PATH, EXAMPLE)
                    .map_err(|e| format!("Could not create {CONFIG_PATH}: {e}."))?;
                created = true;
            }
        }
        let raw = fs::read_to_string(CONFIG_PATH)
            .map_err(|e| format!("Could not read {CONFIG_PATH}: {e}."))?;
        let mut warnings = Self::validate_raw(&raw);
        let mut cfg: Config =
            toml::from_str(&raw).map_err(|e| format!("{CONFIG_PATH} is invalid: {e}"))?;
        cfg.apply_cache_preset()?;
        cfg.apply_env()?;
        cfg.resolve_installed_tools();
        warnings.extend(cfg.validate());
        Ok((cfg, created, warnings))
    }

    /// Parses raw config text and reports unknown keys / likely typos without
    /// rejecting the file. Known keys come from the embedded example config.
    pub fn validate_raw(raw: &str) -> Vec<String> {
        let Ok(value) = raw.parse::<toml::Value>() else {
            return Vec::new(); // syntax errors are reported by the parser
        };
        let known = known_config_keys();
        let mut keys = std::collections::HashSet::new();
        collect_leaf_paths(&value, "", &mut keys);
        let mut warnings = Vec::new();
        for key in keys {
            // [logging.tags] is an open map of tag names -> levels.
            if key.starts_with("logging.tags.") {
                continue;
            }
            if !known.contains(&key) {
                let suggestion = closest_key(&key, known);
                let suffix = suggestion
                    .map(|candidate| format!(" Did you mean `{candidate}`?"))
                    .unwrap_or_default();
                warnings.push(format!("Unknown config key: {key}.{suffix}"));
            }
        }
        warnings
    }

    /// Semantic checks that do not prevent startup.
    pub fn validate(&self) -> Vec<String> {
        let mut warnings = Vec::new();
        if self.server.password == DEFAULT_PASSWORD {
            warnings.push("server.password is still the default; change it before exposing this node.".into());
        }
        if !self.server.public_url.trim().is_empty()
            && !self.server.public_url.starts_with("http://")
            && !self.server.public_url.starts_with("https://")
        {
            warnings.push(format!(
                "server.public_url = {:?} has no http:// or https:// scheme.",
                self.server.public_url
            ));
        }
        match self.logging.format.trim().to_ascii_lowercase().as_str() {
            "text" | "json" | "pretty" | "jsonl" => {}
            other => warnings.push(format!(
                "logging.format = {other:?} is not text or json; using text."
            )),
        }
        if !log_level_is_valid(&self.logging.level) {
            warnings.push(format!(
                "logging.level = {:?} is not a valid level or filter; using info.",
                self.logging.level
            ));
        }
        for (tag, level) in &self.logging.tags {
            if tag.trim().is_empty() {
                warnings.push("logging.tags contains an empty tag name; it will be ignored.".into());
            } else if parse_log_tag_level(level).is_none() {
                warnings.push(format!(
                    "logging.tags.{} = {level:?} is not a valid level; use error, warn, info, debug, trace, or off.",
                    tag.trim()
                ));
            }
        }
        if self.rate_limit.enabled
            && self.rate_limit.max_requests == 0
            && self.rate_limit.per_ip_max_requests == 0
            && self.rate_limit.max_concurrent_requests == 0
            && self.rate_limit.max_concurrent_per_ip == 0
            && !self.rate_limit.rules.iter().any(|rule| rule.max_requests > 0)
        {
            warnings.push(
                "rate_limit.enabled is true but every limit is 0; no requests will be limited.".into(),
            );
        }
        if self.fallback.enabled {
            let known_sources = ["youtube", "soundcloud", "deezer", "bandcamp", "audiomack", "spotify"];
            for name in &self.fallback.sources {
                if !known_sources.contains(&name.trim().to_ascii_lowercase().as_str()) {
                    warnings.push(format!(
                        "fallback.sources contains unknown source {name:?}; it will be skipped."
                    ));
                }
            }
        }
        if self.cache.disk && self.cache.disk_path.trim().is_empty() {
            warnings.push("cache.disk is true but cache.disk_path is empty; disk cache is disabled.".into());
        }
        if self.audio.enabled && self.audio.ffmpeg_path.trim().is_empty() {
            warnings.push("audio.ffmpeg_path is empty.".into());
        }
        if self.audio.enabled && self.audio.ytdlp_path.trim().is_empty() {
            warnings.push("audio.ytdlp_path is empty.".into());
        }
        warnings
    }

    /// If audio paths are bare command names ("ffmpeg", "yt-dlp") and a
    /// managed binary exists in ./tools, point the config at it.
    pub fn resolve_installed_tools(&mut self) {
        let exe = if cfg!(windows) { ".exe" } else { "" };
        for (slot, name) in [
            (&mut self.audio.ffmpeg_path, "ffmpeg"),
            (&mut self.audio.ytdlp_path, "yt-dlp"),
        ] {
            let current = slot.trim();
            if current.contains('/') || current.contains('\\') {
                continue;
            }
            let candidate = Path::new("tools").join(format!("{name}{exe}"));
            if candidate.exists() {
                *slot = candidate.to_string_lossy().to_string();
            }
        }
    }

    pub(crate) fn apply_cache_preset(&mut self) -> Result<(), String> {
        let preset = self.cache.disk_preset.trim().to_ascii_lowercase();
        match preset.as_str() {
            "" | "default" => {}
            "off" | "none" | "disabled" => self.cache.disk = false,
            "small" => {
                self.cache.disk = true;
                self.cache.max_entries = self.cache.max_entries.min(5_000).max(100);
                self.cache.flush_interval_seconds = 120;
                if self.cache.disk_path.trim().is_empty() {
                    self.cache.disk_path = "whimslink-cache.json".into();
                }
            }
            "balanced" => {
                self.cache.disk = true;
                self.cache.max_entries = self.cache.max_entries.max(10_000);
                self.cache.flush_interval_seconds = 60;
                if self.cache.disk_path.trim().is_empty() {
                    self.cache.disk_path = "whimslink-cache.json".into();
                }
            }
            "large" => {
                self.cache.disk = true;
                self.cache.max_entries = self.cache.max_entries.max(50_000);
                self.cache.flush_interval_seconds = 30;
                if self.cache.disk_path.trim().is_empty() {
                    self.cache.disk_path = "whimslink-cache.json".into();
                }
            }
            "panel" | "persistent" => {
                self.cache.disk = true;
                self.cache.max_entries = self.cache.max_entries.max(10_000);
                self.cache.flush_interval_seconds = 60;
                if self.cache.disk_path.trim().is_empty()
                    || self.cache.disk_path == "whimslink-cache.json"
                {
                    self.cache.disk_path = "cache/whimslink-cache.json".into();
                }
            }
            other => {
                return Err(format!(
                    "cache.disk_preset = {other:?} is not valid; use off, small, balanced, large, or panel."
                ))
            }
        }
        Ok(())
    }

    fn apply_env(&mut self) -> Result<(), String> {
        if let Some(v) = env_any(&["WHIMSLINK_HOST", "HOST"]) {
            self.server.host = v;
        }
        if let Some(v) = env("WHIMSLINK_PORT") {
            self.server.port = v
                .parse()
                .map_err(|_| format!("WHIMSLINK_PORT is not a valid port: {v}"))?;
        } else if let Some(v) = env("PORT") {
            self.server.port = v
                .trim()
                .parse()
                .map_err(|_| format!("PORT is not a valid port: {v}"))?;
        }
        if let Some(v) = env("WHIMSLINK_PUBLIC_HOST") {
            self.server.public_host = v;
        }
        if let Some(v) = env("WHIMSLINK_PUBLIC_PORT") {
            let port = v
                .trim()
                .parse::<u16>()
                .map_err(|_| format!("WHIMSLINK_PUBLIC_PORT is not a valid port: {v}"))?;
            self.server.public_port = Some(port);
        }
        if let Some(v) = env("WHIMSLINK_PUBLIC_URL") {
            self.server.public_url = v;
        }
        if let Some(v) = env("WHIMSLINK_PASSWORD") {
            self.server.password = v;
        }
        if let Some(v) = env_any(&[
            "WHIMSLINK_SPOTIFY_EXTERNAL_AUTH_URL",
            "SPOTIFY_EXTERNAL_AUTH_URL",
        ]) {
            self.sources.spotify.external_auth_url = v;
        }
        if let Some(v) = env_any(&["WHIMSLINK_SPOTIFY_CLIENT_ID", "SPOTIFY_CLIENT_ID"]) {
            self.sources.spotify.client_id = v;
        }
        if let Some(v) = env_any(&["WHIMSLINK_SPOTIFY_CLIENT_SECRET", "SPOTIFY_CLIENT_SECRET"]) {
            self.sources.spotify.client_secret = v;
        }
        if let Some(v) = env_any(&[
            "WHIMSLINK_SPOTIFY_EXTERNAL_AUTH_ENABLED",
            "SPOTIFY_EXTERNAL_AUTH_ENABLED",
        ]) {
            self.sources.spotify.external_auth_enabled =
                env_bool("SPOTIFY_EXTERNAL_AUTH_ENABLED", &v)?;
        }
        if let Some(v) = env("WHIMSLINK_LOG") {
            self.logging.level = v;
        }
        if let Some(v) = env("WHIMSLINK_LOG_FORMAT") {
            self.logging.format = v;
        }
        if let Some(v) = env("WHIMSLINK_LOG_JSON") {
            self.logging.json = env_bool("WHIMSLINK_LOG_JSON", &v)?;
        }
        if let Some(v) = env_any(&[
            "WHIMSLINK_YOUTUBE_TV_REFRESH_TOKEN",
            "WHIMSLINK_YOUTUBE_TV_REFRESH_TOKENS",
        ]) {
            self.sources.youtube.tv_refresh_tokens = v
                .split(',')
                .map(|t| t.trim().to_string())
                .filter(|t| !t.is_empty())
                .collect();
        }
        if let Some(v) = env_any(&[
            "WHIMSLINK_YOUTUBE_ANDROID_VR_REFRESH_TOKEN",
            "WHIMSLINK_YOUTUBE_ANDROID_VR_REFRESH_TOKENS",
        ]) {
            self.sources.youtube.android_vr_refresh_tokens = v
                .split(',')
                .map(|t| t.trim().to_string())
                .filter(|t| !t.is_empty())
                .collect();
        }
        if let Some(v) = env("WHIMSLINK_YOUTUBE_COOKIE_FILE") {
            self.sources.youtube.cookie_file = v;
        }
        if let Some(v) = env("WHIMSLINK_YOUTUBE_COOKIES") {
            self.sources.youtube.cookies = v;
        }
        if let Some(v) = env_any(&["WHIMSLINK_YOUTUBE_PROXIES", "WHIMSLINK_YOUTUBE_PROXY"]) {
            self.sources.youtube.proxies = split_list(&v);
        }
        if let Some(v) = env_any(&["WHIMSLINK_SPOTIFY_PROXIES", "WHIMSLINK_SPOTIFY_PROXY"]) {
            self.sources.spotify.proxies = split_list(&v);
        }
        if let Some(v) = env_any(&["WHIMSLINK_SOUNDCLOUD_PROXIES", "WHIMSLINK_SOUNDCLOUD_PROXY"]) {
            self.sources.soundcloud.proxies = split_list(&v);
        }
        if let Some(v) = env("WHIMSLINK_FALLBACK_ENABLED") {
            self.fallback.enabled = env_bool("WHIMSLINK_FALLBACK_ENABLED", &v)?;
        }
        if let Some(v) = env("WHIMSLINK_FALLBACK_SOURCES") {
            self.fallback.sources = split_list(&v);
        }
        if let Some(v) = env("WHIMSLINK_MIRROR_OFFICIAL_ALBUMS") {
            self.fallback.mirror_official_albums =
                env_bool("WHIMSLINK_MIRROR_OFFICIAL_ALBUMS", &v)?;
        }
        if let Some(v) = env("WHIMSLINK_RATE_LIMIT_ENABLED") {
            self.rate_limit.enabled = env_bool("WHIMSLINK_RATE_LIMIT_ENABLED", &v)?;
        }
        if let Some(v) = env("WHIMSLINK_RATE_LIMIT_WINDOW_MS") {
            self.rate_limit.window_ms = env_u64("WHIMSLINK_RATE_LIMIT_WINDOW_MS", &v)?.max(1);
        }
        if let Some(v) = env("WHIMSLINK_RATE_LIMIT_MAX_REQUESTS") {
            self.rate_limit.max_requests = env_usize("WHIMSLINK_RATE_LIMIT_MAX_REQUESTS", &v)?;
        }
        if let Some(v) = env("WHIMSLINK_RATE_LIMIT_GLOBAL_WINDOW_MS") {
            self.rate_limit.global_window_ms =
                env_u64("WHIMSLINK_RATE_LIMIT_GLOBAL_WINDOW_MS", &v)?.max(1);
        }
        if let Some(v) = env("WHIMSLINK_RATE_LIMIT_BURST") {
            self.rate_limit.burst = env_u64("WHIMSLINK_RATE_LIMIT_BURST", &v)?.min(u32::MAX as u64) as u32;
        }
        if let Some(v) = env("WHIMSLINK_RATE_LIMIT_PER_IP_MAX_REQUESTS") {
            self.rate_limit.per_ip_max_requests =
                env_usize("WHIMSLINK_RATE_LIMIT_PER_IP_MAX_REQUESTS", &v)?;
        }
        if let Some(v) = env("WHIMSLINK_RATE_LIMIT_PER_IP_WINDOW_MS") {
            self.rate_limit.per_ip_window_ms =
                env_u64("WHIMSLINK_RATE_LIMIT_PER_IP_WINDOW_MS", &v)?.max(1);
        }
        if let Some(v) = env("WHIMSLINK_RATE_LIMIT_PER_IP_BURST") {
            self.rate_limit.per_ip_burst =
                env_u64("WHIMSLINK_RATE_LIMIT_PER_IP_BURST", &v)?.min(u32::MAX as u64) as u32;
        }
        if let Some(v) = env("WHIMSLINK_RATE_LIMIT_MAX_CONCURRENT") {
            self.rate_limit.max_concurrent_requests =
                env_usize("WHIMSLINK_RATE_LIMIT_MAX_CONCURRENT", &v)?;
        }
        if let Some(v) = env("WHIMSLINK_RATE_LIMIT_MAX_CONCURRENT_PER_IP") {
            self.rate_limit.max_concurrent_per_ip =
                env_usize("WHIMSLINK_RATE_LIMIT_MAX_CONCURRENT_PER_IP", &v)?;
        }
        if let Some(v) = env("WHIMSLINK_RATE_LIMIT_TRUST_PROXY") {
            self.rate_limit.trust_proxy_headers =
                env_bool("WHIMSLINK_RATE_LIMIT_TRUST_PROXY", &v)?;
        }
        if let Some(v) = env("WHIMSLINK_RATE_LIMIT_EXEMPT_PATHS") {
            self.rate_limit.exempt_paths = split_list(&v);
        }
        if let Some(v) = env("WHIMSLINK_RESOLVE_MODE") {
            self.resolve.mode = ResolveMode::parse(&v).ok_or_else(|| {
                format!("WHIMSLINK_RESOLVE_MODE must be lazy or eager, got {v:?}.")
            })?;
        }
        if let Some(v) = env("WHIMSLINK_RESOLVE_CONCURRENCY") {
            self.resolve.concurrency = env_usize("WHIMSLINK_RESOLVE_CONCURRENCY", &v)?.max(1);
        }
        if let Some(v) = env("WHIMSLINK_RESOLVE_TIMEOUT_SECONDS") {
            self.resolve.request_timeout_seconds =
                env_u64("WHIMSLINK_RESOLVE_TIMEOUT_SECONDS", &v)?.max(1);
        }
        if let Some(v) = env("WHIMSLINK_RESOLVE_ATTEMPTS") {
            self.resolve.request_attempts = env_usize("WHIMSLINK_RESOLVE_ATTEMPTS", &v)?.max(1);
        }
        if let Some(v) = env("WHIMSLINK_RESOLVE_PREFETCH") {
            self.resolve.prefetch = env_bool("WHIMSLINK_RESOLVE_PREFETCH", &v)?;
        }
        if let Some(v) = env("WHIMSLINK_RESOLVE_PREFETCH_TRACKS") {
            self.resolve.prefetch_tracks = env_usize("WHIMSLINK_RESOLVE_PREFETCH_TRACKS", &v)?;
        }
        if let Some(v) = env("WHIMSLINK_RESOLVE_MAX_LIMIT") {
            self.resolve.max_limit = env_usize("WHIMSLINK_RESOLVE_MAX_LIMIT", &v)?.max(1);
        }
        if let Some(v) = env("WHIMSLINK_CACHE_ENABLED") {
            self.cache.enabled = env_bool("WHIMSLINK_CACHE_ENABLED", &v)?;
        }
        if let Some(v) = env("WHIMSLINK_CACHE_METADATA_TTL_SECONDS") {
            self.cache.metadata_ttl_seconds = env_u64("WHIMSLINK_CACHE_METADATA_TTL_SECONDS", &v)?;
        }
        if let Some(v) = env("WHIMSLINK_CACHE_TRACK_TTL_SECONDS") {
            self.cache.track_ttl_seconds = env_u64("WHIMSLINK_CACHE_TRACK_TTL_SECONDS", &v)?;
        }
        if let Some(v) = env("WHIMSLINK_CACHE_MAX_ENTRIES") {
            self.cache.max_entries = env_usize("WHIMSLINK_CACHE_MAX_ENTRIES", &v)?;
        }
        if let Some(v) = env("WHIMSLINK_CACHE_DISK") {
            self.cache.disk = env_bool("WHIMSLINK_CACHE_DISK", &v)?;
        }
        if let Some(v) = env("WHIMSLINK_CACHE_DISK_PATH") {
            self.cache.disk_path = v;
        }
        if let Some(v) = env("WHIMSLINK_CACHE_DISK_PRESET") {
            self.cache.disk_preset = v;
            self.apply_cache_preset()?;
        }
        if let Some(v) = env("WHIMSLINK_AUDIO_ENABLED") {
            self.audio.enabled = env_bool("WHIMSLINK_AUDIO_ENABLED", &v)?;
        }
        if let Some(v) = env("WHIMSLINK_FFMPEG_PATH") {
            self.audio.ffmpeg_path = v;
        }
        if let Some(v) = env("WHIMSLINK_YTDLP_PATH") {
            self.audio.ytdlp_path = v;
        }
        if let Some(v) = env("WHIMSLINK_AUDIO_BITRATE_KBPS") {
            self.audio.bitrate_kbps = env_u64("WHIMSLINK_AUDIO_BITRATE_KBPS", &v)?
                .clamp(32, 512) as u32;
        }
        if let Some(v) = env("WHIMSLINK_AUDIO_START_TIMEOUT_SECONDS") {
            self.audio.start_timeout_seconds =
                env_u64("WHIMSLINK_AUDIO_START_TIMEOUT_SECONDS", &v)?.max(1);
        }
        if let Some(v) = env("WHIMSLINK_AUDIO_MAX_CONCURRENT_STREAMS") {
            self.audio.max_concurrent_streams =
                env_u64("WHIMSLINK_AUDIO_MAX_CONCURRENT_STREAMS", &v)?.min(100_000) as usize;
        }
        if self.logging.json {
            self.logging.format = "json".into();
        }
        Ok(())
    }
}

fn split_list(value: &str) -> Vec<String> {
    value
        .split([',', '\n'])
        .map(|item| item.trim().to_string())
        .filter(|item| !item.is_empty())
        .collect()
}

/// Known leaf keys come from the embedded example config plus backwards
/// compatible serde aliases and the array-of-tables rule schema.
fn known_config_keys() -> &'static std::collections::HashSet<String> {
    static KEYS: std::sync::OnceLock<std::collections::HashSet<String>> = std::sync::OnceLock::new();
    KEYS.get_or_init(|| {
        let mut keys = std::collections::HashSet::new();
        if let Ok(value) = EXAMPLE.parse::<toml::Value>() {
            collect_leaf_paths(&value, "", &mut keys);
        }
        for alias in [
            "server.publicPort",
            "server.public_port",
            "server.publicUrl",
            "sources.youtube.tvRefreshTokens",
            "sources.youtube.androidVrRefreshTokens",
            "sources.youtube.cookieFile",
            "sources.spotify.clientId",
            "sources.spotify.clientSecret",
            "sources.spotify.externalAuthEnabled",
            "sources.spotify.externalAuthUrl",
            "cache.diskPreset",
        ] {
            keys.insert(alias.to_string());
        }
        for field in ["name", "method", "path_prefix", "max_requests", "window_ms", "burst", "per_ip"] {
            keys.insert(format!("rate_limit.rules[].{field}"));
        }
        keys
    })
}

fn collect_leaf_paths(value: &toml::Value, prefix: &str, out: &mut std::collections::HashSet<String>) {
    match value {
        toml::Value::Table(table) => {
            for (key, child) in table {
                let path = if prefix.is_empty() {
                    key.clone()
                } else {
                    format!("{prefix}.{key}")
                };
                collect_leaf_paths(child, &path, out);
            }
        }
        toml::Value::Array(items) => {
            let tables: Vec<&toml::Value> = items.iter().filter(|item| item.is_table()).collect();
            if !tables.is_empty() {
                for table in tables {
                    collect_leaf_paths(table, &format!("{prefix}[]"), out);
                }
            } else {
                out.insert(prefix.to_string());
            }
        }
        _ => {
            out.insert(prefix.to_string());
        }
    }
}

fn closest_key<'a>(key: &str, known: &'a std::collections::HashSet<String>) -> Option<&'a str> {
    let leaf = key.rsplit('.').next().unwrap_or(key);
    if let Some(found) = known.get(leaf) {
        return Some(found.as_str());
    }
    let parent = key.rsplit_once('.').map(|(p, _)| p).unwrap_or("");
    let mut best: Option<(usize, &str)> = None;
    for candidate in known {
        if parent.is_empty() || candidate.starts_with(&format!("{parent}.")) {
            let distance = levenshtein(leaf, candidate.rsplit('.').next().unwrap_or(candidate));
            if distance <= 2 && best.map(|(d, _)| distance < d).unwrap_or(true) {
                best = Some((distance, candidate.as_str()));
            }
        }
    }
    best.map(|(_, candidate)| candidate)
}

fn levenshtein(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.iter().enumerate() {
        let mut cur = vec![i + 1; b.len() + 1];
        for (j, cb) in b.iter().enumerate() {
            cur[j + 1] = (prev[j + 1] + 1)
                .min(cur[j] + 1)
                .min(prev[j] + usize::from(ca != cb));
        }
        prev = cur;
    }
    prev[b.len()]
}


/// The embedded example config, used by `init` and the OAuth config writer.
pub fn example_config() -> &'static str {
    EXAMPLE
}

/// Adds a refresh token to `[sources.youtube]` in raw TOML while preserving
/// comments and formatting. Deduplicates an identical token.
pub fn add_refresh_token_to_toml(raw: &str, key: &str, token: &str) -> Result<String, String> {
    if !matches!(key, "tv_refresh_tokens" | "android_vr_refresh_tokens") {
        return Err(format!("unsupported refresh token key: {key}"));
    }
    let mut doc: toml_edit::DocumentMut = raw
        .parse()
        .map_err(|error| format!("config.toml is not valid TOML: {error}"))?;
    if !doc.contains_key("sources") {
        doc.insert("sources", toml_edit::Item::Table(toml_edit::Table::new()));
    }
    let sources = doc["sources"]
        .as_table_mut()
        .ok_or("config.toml has a [sources] section that is not a table")?;
    if !sources.contains_key("youtube") {
        sources.insert("youtube", toml_edit::Item::Table(toml_edit::Table::new()));
    }
    let youtube = sources["youtube"]
        .as_table_mut()
        .ok_or("config.toml has a [sources.youtube] section that is not a table")?;
    if !youtube.contains_key(key) {
        youtube.insert(key, toml_edit::Item::Value(toml_edit::Value::Array(toml_edit::Array::new())));
    }
    let array = youtube[key]
        .as_array_mut()
        .ok_or_else(|| format!("sources.youtube.{key} is not an array"))?;
    if !array.iter().any(|value| value.as_str() == Some(token)) {
        array.push(token);
    }
    Ok(doc.to_string())
}

/// Writes a refresh token into `path`, creating the file from the example if
/// missing, atomically and without discarding comments.
pub fn write_refresh_token(path: &Path, key: &str, token: &str) -> Result<(), String> {
    let raw = if path.exists() {
        fs::read_to_string(path).map_err(|error| format!("Could not read {}: {error}", path.display()))?
    } else {
        EXAMPLE.to_string()
    };
    let updated = add_refresh_token_to_toml(&raw, key, token)?;
    let temp = path.with_extension("toml.tmp");
    fs::write(&temp, updated).map_err(|error| format!("Could not write {}: {error}", temp.display()))?;
    fs::rename(&temp, path).map_err(|error| format!("Could not replace {}: {error}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_keys_are_reported_with_a_suggestion() {
        let raw = "[server]\nport = 2333\nprot = 2334\n";
        let warnings = Config::validate_raw(raw);
        assert!(warnings.iter().any(|warning| warning.contains("prot")), "{warnings:?}");
        assert!(warnings.iter().any(|warning| warning.contains("Did you mean")), "{warnings:?}");
    }

    #[test]
    fn max_concurrent_streams_is_a_known_audio_key() {
        let raw = "[audio]\nmax_concurrent_streams = 64\n";
        let warnings = Config::validate_raw(raw);
        assert!(warnings.is_empty(), "{warnings:?}");
        let parsed: Config = toml::from_str(raw).unwrap();
        assert_eq!(parsed.audio.max_concurrent_streams, 64);
        assert_eq!(Config::default().audio.max_concurrent_streams, 128);
    }

    #[test]
    fn the_example_config_has_no_unknown_key_warnings() {
        let warnings = Config::validate_raw(EXAMPLE);
        assert!(warnings.is_empty(), "{warnings:?}");
        let parsed: Config = toml::from_str(EXAMPLE).expect("example parses");
        assert_eq!(parsed.rate_limit.per_ip_max_requests, 120);
    }

    #[test]
    fn new_rate_limit_rules_and_public_port_are_known_keys() {
        let raw = r#"
[server]
public_port = 8443
public_url = "https://node.example.com"

[rate_limit]
enabled = true
[[rate_limit.rules]]
name = "loadtracks"
method = "GET"
path_prefix = "/v4/loadtracks"
max_requests = 20
window_ms = 60000
burst = 5
per_ip = true
"#;
        let warnings = Config::validate_raw(raw);
        assert!(warnings.is_empty(), "{warnings:?}");
        let parsed: Config = toml::from_str(raw).unwrap();
        assert!(parsed.rate_limit.enabled);
        assert_eq!(parsed.rate_limit.rules.len(), 1);
        assert_eq!(parsed.server.public_port, Some(8443));
    }

    #[test]
    fn logging_presets_and_per_tag_levels_parse_and_validate() {
        let raw = r#"
[logging]
level = "verbose"

[logging.tags]
youtube = "debug"
player = "warn"
http = "off"
"#;
        let warnings = Config::validate_raw(raw);
        assert!(warnings.is_empty(), "{warnings:?}");
        let parsed: Config = toml::from_str(raw).unwrap();
        assert_eq!(normalize_log_level(&parsed.logging.level), "debug");
        assert_eq!(normalize_log_level("quiet"), "warn");
        assert_eq!(normalize_log_level("normal"), "info");
        assert_eq!(normalize_log_level("everything"), "trace");
        assert_eq!(parsed.logging.tags.get("youtube").map(String::as_str), Some("debug"));
        assert_eq!(parse_log_tag_level("off"), Some(None));
        assert_eq!(parse_log_tag_level("warn"), Some(Some(tracing::Level::WARN)));

        let mut cfg = parsed.clone();
        cfg.logging.tags.insert("youtube".into(), "loud".into());
        cfg.logging.tags.insert("".into(), "debug".into());
        let warnings = cfg.validate();
        assert!(
            warnings.iter().any(|warning| warning.contains("logging.tags.youtube")),
            "{warnings:?}"
        );
        assert!(
            warnings.iter().any(|warning| warning.contains("empty tag name")),
            "{warnings:?}"
        );

        cfg = Config::default();
        cfg.logging.level = "not-a-level".into();
        let warnings = cfg.validate();
        assert!(
            warnings.iter().any(|warning| warning.contains("logging.level")),
            "{warnings:?}"
        );
    }

    #[test]
    fn cache_presets_tune_disk_settings() {
        let mut cfg = Config::default();
        cfg.cache.disk_preset = "panel".into();
        cfg.apply_cache_preset().unwrap();
        assert!(cfg.cache.disk);
        assert_eq!(cfg.cache.disk_path, "cache/whimslink-cache.json");
        cfg.cache.disk_preset = "nonsense".into();
        assert!(cfg.apply_cache_preset().is_err());
    }

    #[test]
    fn public_url_and_public_port_build_startup_links() {
        let mut server = ServerConfig::default();
        server.public_host = "node.example.com".into();
        server.public_port = Some(8443);
        assert_eq!(server.public_base_url().as_deref(), Some("http://node.example.com:8443"));
        server.public_url = "https://edge.example.com/".into();
        assert_eq!(server.public_base_url().as_deref(), Some("https://edge.example.com"));
        assert_eq!(server.advertised_port(), 8443);
    }

    #[test]
    fn refresh_token_writer_preserves_comments_and_deduplicates() {
        let raw = "# top comment\n[server]\nport = 2333\n\n[sources.youtube]\n# keep me\ntv_refresh_tokens = []\n";
        let once = add_refresh_token_to_toml(raw, "tv_refresh_tokens", "1//secret-token").unwrap();
        assert!(once.contains("# top comment"));
        assert!(once.contains("# keep me"));
        assert!(once.contains("\"1//secret-token\""));
        let twice = add_refresh_token_to_toml(&once, "tv_refresh_tokens", "1//secret-token").unwrap();
        assert_eq!(twice.matches("1//secret-token").count(), 1);
        let vr = add_refresh_token_to_toml(&once, "android_vr_refresh_tokens", "1//vr").unwrap();
        let parsed: Config = toml::from_str(&vr).unwrap();
        assert_eq!(parsed.sources.youtube.tv_refresh_tokens.len(), 1);
        assert_eq!(parsed.sources.youtube.android_vr_refresh_tokens.len(), 1);
    }
}
