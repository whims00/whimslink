// whimslink/src/config.rs
use serde::Deserialize;
use std::{fs, path::Path};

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
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct PlayerConfig {
    pub max_players: usize,
    pub buffer_seconds: u32,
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
    /// Extra arguments inserted before the URL passed to yt-dlp.
    pub ytdlp_args: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct LoggingConfig {
    pub level: String,
}impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            host: "0.0.0.0".into(),
            port: 2333,
            password: DEFAULT_PASSWORD.into(),
            public_host: String::new(),
        }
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
        }
    }
}
impl Default for PlayerConfig {
    fn default() -> Self {
        Self {
            max_players: 100,
            buffer_seconds: 5,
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
            ytdlp_args: Vec::new(),
        }
    }
}
impl Default for LoggingConfig {
    fn default() -> Self {
        Self {
            level: "info".into(),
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


/// Adds a YouTube OAuth refresh token to `config.toml` under
/// `[sources.youtube]`, preserving the rest of the file, and saves it. The
/// in-memory server keeps working even when this fails (read-only config).
pub fn save_youtube_refresh_token(field: &str, token: &str) -> Result<(), String> {
    let raw = match fs::read_to_string(CONFIG_PATH) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => EXAMPLE.to_string(),
        Err(error) => return Err(format!("could not read {CONFIG_PATH}: {error}")),
    };
    let updated = add_youtube_refresh_token(&raw, field, token)?;
    fs::write(CONFIG_PATH, updated).map_err(|error| format!("could not write {CONFIG_PATH}: {error}"))
}

fn add_youtube_refresh_token(raw: &str, field: &str, token: &str) -> Result<String, String> {
    let token = token.trim();
    if !token.starts_with("1//") {
        return Err("not a Google refresh token".to_string());
    }
    let mut doc = raw
        .parse::<toml_edit::DocumentMut>()
        .map_err(|error| format!("{CONFIG_PATH} is invalid: {error}"))?;
    let sources = doc.entry("sources").or_insert(toml_edit::table());
    let sources = sources
        .as_table_mut()
        .ok_or_else(|| format!("[sources] in {CONFIG_PATH} is not a table"))?;
    let youtube = sources.entry("youtube").or_insert(toml_edit::table());
    let youtube = youtube
        .as_table_mut()
        .ok_or_else(|| format!("[sources.youtube] in {CONFIG_PATH} is not a table"))?;
    let item = youtube
        .entry(field)
        .or_insert(toml_edit::value(toml_edit::Array::new()));
    let array = item
        .as_array_mut()
        .ok_or_else(|| format!("{field} in {CONFIG_PATH} is not an array"))?;
    if !array.iter().any(|value| value.as_str() == Some(token)) {
        array.push(token);
    }
    Ok(doc.to_string())
}

impl Config {
    /// Loads config.toml (creating it from the example if missing), then applies env overrides.
    /// Returns the config and whether we had to create the file. Logging is not up yet, so main prints the notice.
    pub fn load() -> Result<(Config, bool), String> {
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
        let mut cfg: Config =
            toml::from_str(&raw).map_err(|e| format!("{CONFIG_PATH} is invalid: {e}"))?;
        cfg.apply_env()?;
        Ok((cfg, created))
    }

    fn apply_env(&mut self) -> Result<(), String> {
        if let Some(v) = env("WHIMSLINK_HOST") {
            self.server.host = v;
        }
        if let Some(v) = env("WHIMSLINK_PORT") {
            self.server.port = v
                .parse()
                .map_err(|_| format!("WHIMSLINK_PORT is not a valid port: {v}"))?;
        }
        if let Some(v) = env("WHIMSLINK_PUBLIC_HOST") {
            self.server.public_host = v;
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
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refresh_token_is_added_without_losing_the_rest_of_the_config() {
        let raw = "# keep me\n[sources.youtube]\nenabled = true\nandroid_vr_refresh_tokens = []\n\n[logging]\nlevel = \"info\"\n";
        let updated = add_youtube_refresh_token(raw, "android_vr_refresh_tokens", "1//abc").unwrap();
        assert!(updated.contains("# keep me"));
        assert!(updated.contains("[logging]"));
        assert!(updated.contains("\"1//abc\""), "{updated}");
        let parsed: Config = toml::from_str(&updated).unwrap();
        assert_eq!(parsed.sources.youtube.android_vr_refresh_tokens, vec!["1//abc"]);

        let again = add_youtube_refresh_token(&updated, "android_vr_refresh_tokens", "1//abc").unwrap();
        assert_eq!(again.matches("1//abc").count(), 1);
        assert!(add_youtube_refresh_token(raw, "android_vr_refresh_tokens", "nope").is_err());
    }
}
