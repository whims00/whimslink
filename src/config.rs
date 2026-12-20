// whimslink/src/config.rs
use serde::Deserialize;
use std::{fs, path::Path};
use toml_edit::{DocumentMut, Item, Table};

pub const CONFIG_PATH: &str = "config.toml";
const LEGACY_CONFIG_PATH: &str = "whimslink.toml";
// The example file is baked into the binary so we can write a default config on first run.
const EXAMPLE: &str = include_str!("../config.example.toml");
const LEGACY_DEFAULT_PASSWORD: &str = "change-me-to-something-long";
pub const MIN_SERVER_PASSWORD_LENGTH: usize = 15;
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
            providers: crate::lyrics::ALL_PROVIDERS
                .iter()
                .map(|name| name.to_string())
                .collect(),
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
    /// Maximum number of process-spawning audio pipelines (ffmpeg/yt-dlp
    /// process trees) running at once. Excess players wait for a free slot
    /// instead of failing to spawn processes once the OS process/thread
    /// limit is hit. NativeOpus passthrough (no ffmpeg) is not counted.
    /// 0 disables the limit.
    pub max_concurrent_streams: usize,
    /// Extra arguments inserted before the URL passed to yt-dlp.
    pub ytdlp_args: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct LoggingConfig {
    pub level: String,
}
impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            host: "0.0.0.0".into(),
            port: 2333,
            password: String::new(),
            public_host: String::new(),
        }
    }
}
impl Default for YoutubeConfig {
    fn default() -> Self {
        Self { enabled: true }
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
            max_concurrent_streams: 128,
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

impl Config {
    /// Loads config.toml (creating it from the example if missing), then applies env overrides.
    /// Returns the config, whether the file was created, and a newly generated password if needed.
    /// Logging is not up yet, so main prints the startup notices.
    pub fn load() -> Result<(Config, bool, Option<String>, bool), String> {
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
        let (raw, updated) = reconcile_config(EXAMPLE, &raw)?;
        if updated {
            fs::write(CONFIG_PATH, &raw)
                .map_err(|e| format!("Could not update {CONFIG_PATH}: {e}."))?;
        }
        let mut cfg: Config =
            toml::from_str(&raw).map_err(|e| format!("{CONFIG_PATH} is invalid: {e}"))?;
        let password_from_environment = env("WHIMSLINK_PASSWORD").is_some();
        cfg.apply_env()?;
        let password_is_unset = cfg.server.password.trim().is_empty()
            || (!password_from_environment && cfg.server.password == LEGACY_DEFAULT_PASSWORD);
        let generated_password = if password_is_unset {
            let password = uuid::Uuid::new_v4().simple().to_string();
            let updated = set_server_password(&raw, &password)?;
            fs::write(CONFIG_PATH, updated).map_err(|error| {
                format!("Could not save generated password to {CONFIG_PATH}: {error}.")
            })?;
            cfg.server.password = password.clone();
            Some(password)
        } else {
            validate_server_password(&cfg.server.password)?;
            None
        };
        Ok((cfg, created, generated_password, updated))
    }

    fn apply_env(&mut self) -> Result<(), String> {
        if let Some(v) = env("WHIMSLINK_HOST") {
            self.server.host = v;
        }
        if let Some(v) = env("WHIMSLINK_PORT") {
            self.server.port = v
                .parse()
                .map_err(|_| format!("WHIMSLINK_PORT is not a valid port: {v}"))?;
        } else if let Some(v) = env("PORT") {
            // Generic Node/hosting platforms inject PORT and expect the app
            // to bind it; index.js forwards it too, this covers bare runs.
            self.server.port = v
                .trim()
                .parse()
                .map_err(|_| format!("PORT is not a valid port: {v}"))?;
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
            self.audio.bitrate_kbps =
                env_u64("WHIMSLINK_AUDIO_BITRATE_KBPS", &v)?.clamp(32, 512) as u32;
        }
        if let Some(v) = env("WHIMSLINK_AUDIO_START_TIMEOUT_SECONDS") {
            self.audio.start_timeout_seconds =
                env_u64("WHIMSLINK_AUDIO_START_TIMEOUT_SECONDS", &v)?.max(1);
        }
        if let Some(v) = env("WHIMSLINK_AUDIO_MAX_CONCURRENT_STREAMS") {
            self.audio.max_concurrent_streams =
                env_u64("WHIMSLINK_AUDIO_MAX_CONCURRENT_STREAMS", &v)?.min(100_000) as usize;
        }
        Ok(())
    }
}

fn reconcile_config(template: &str, current: &str) -> Result<(String, bool), String> {
    let template = template
        .parse::<DocumentMut>()
        .map_err(|error| format!("The embedded config template is invalid: {error}."))?;
    let mut current = current
        .parse::<DocumentMut>()
        .map_err(|error| format!("{CONFIG_PATH} is invalid: {error}"))?;
    let original = current.to_string();
    let mut removed = Vec::new();
    merge_table(
        template.as_table(),
        current.as_table_mut(),
        "",
        &mut removed,
    );
    if !removed.is_empty() {
        let output = current.to_string();
        let mut lines = output.lines().map(str::to_owned).collect::<Vec<_>>();
        if lines.last().is_some_and(|line| !line.is_empty()) {
            lines.push(String::new());
        }
        lines.extend(removed);
        current = lines.join("\n").parse::<DocumentMut>().map_err(|error| {
            format!("Could not reconcile removed settings in {CONFIG_PATH}: {error}.")
        })?;
    }
    let merged = current.to_string();
    Ok((merged.clone(), merged != original))
}

fn merge_table(template: &Table, current: &mut Table, prefix: &str, removed: &mut Vec<String>) {
    let current_keys = current
        .iter()
        .map(|(key, _)| key.to_owned())
        .collect::<Vec<_>>();
    for key in current_keys {
        if template.get(&key).is_none() {
            if let Some(item) = current.remove(&key) {
                collect_removed(&item, &join_key(prefix, &key), removed);
            }
        }
    }

    for (key, template_item) in template.iter() {
        let path = join_key(prefix, key);
        match current.get_mut(key) {
            None => {
                current.insert_formatted(
                    template.key(key).expect("key came from template"),
                    template_item.clone(),
                );
            }
            Some(current_item) => match (template_item.is_table(), current_item.is_table()) {
                (true, true) => merge_table(
                    template_item.as_table().expect("table shape was checked"),
                    current_item
                        .as_table_mut()
                        .expect("table shape was checked"),
                    &path,
                    removed,
                ),
                (true, false) | (false, true) => {
                    let old = current.remove(key).expect("key exists");
                    collect_removed(&old, &path, removed);
                    current.insert_formatted(
                        template.key(key).expect("key came from template"),
                        template_item.clone(),
                    );
                }
                (false, false) => {}
            },
        }
    }
}

fn collect_removed(item: &Item, path: &str, removed: &mut Vec<String>) {
    if let Some(table) = item.as_table() {
        for (key, child) in table.iter() {
            collect_removed(child, &join_key(path, key), removed);
        }
        return;
    }

    for line in item.to_string().lines() {
        removed.push(format!("# Removed setting {path}: {}", line.trim()));
    }
}

fn join_key(prefix: &str, key: &str) -> String {
    if prefix.is_empty() {
        key.to_owned()
    } else {
        format!("{prefix}.{key}")
    }
}

fn validate_server_password(password: &str) -> Result<(), String> {
    let length = password.chars().count();
    if length < MIN_SERVER_PASSWORD_LENGTH {
        return Err(format!(
            "server.password must be at least {MIN_SERVER_PASSWORD_LENGTH} characters."
        ));
    }
    Ok(())
}

fn set_server_password(config: &str, password: &str) -> Result<String, String> {
    let mut lines: Vec<String> = config.lines().map(str::to_owned).collect();
    let trailing_newline = config.ends_with('\n');
    let mut server_header = None;
    let mut in_server = false;

    for (index, line) in lines.iter_mut().enumerate() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            let table = trimmed.split('#').next().unwrap_or("").trim();
            in_server = table == "[server]";
            if in_server {
                server_header = Some(index);
            }
            continue;
        }

        if in_server {
            if let Some((key, _)) = trimmed.split_once('=') {
                if key.trim() == "password" {
                    let indent = &line[..line.len() - line.trim_start().len()];
                    *line = format!("{indent}password = \"{password}\"");
                    return Ok(join_config_lines(lines, trailing_newline));
                }
            }
        }
    }

    if let Some(header) = server_header {
        lines.insert(header + 1, format!("password = \"{password}\""));
    } else {
        if lines
            .iter()
            .any(|line| line.trim_start().starts_with("server ="))
        {
            return Err(format!(
                "Could not save the generated password to {CONFIG_PATH}: use a [server] table."
            ));
        }
        if lines.last().is_some_and(|line| !line.is_empty()) {
            lines.push(String::new());
        }
        lines.push("[server]".into());
        lines.push(format!("password = \"{password}\""));
    }

    Ok(join_config_lines(lines, trailing_newline))
}

fn join_config_lines(lines: Vec<String>, trailing_newline: bool) -> String {
    let mut config = lines.join("\n");
    if trailing_newline {
        config.push('\n');
    }
    config
}

#[cfg(test)]
mod tests {
    use super::{
        reconcile_config, set_server_password, validate_server_password, MIN_SERVER_PASSWORD_LENGTH,
    };

    #[test]
    fn reconciliation_adds_template_settings_and_keeps_user_values() {
        let template = "[server]\nhost = \"0.0.0.0\"\nport = 2333\n\n[sources]\nenabled = true\n# Newly documented option.\nnew_option = 10\n";
        let current =
            "[server]\nhost = \"192.168.1.2\"\nport = 9000\n\n[sources]\nenabled = false\n";
        let (updated, changed) = reconcile_config(template, current).unwrap();
        let parsed: toml::Value = toml::from_str(&updated).unwrap();

        assert!(changed);
        assert_eq!(parsed["server"]["host"].as_str(), Some("192.168.1.2"));
        assert_eq!(parsed["server"]["port"].as_integer(), Some(9000));
        assert_eq!(parsed["sources"]["enabled"].as_bool(), Some(false));
        assert_eq!(parsed["sources"]["new_option"].as_integer(), Some(10));
        assert!(updated.contains("# Newly documented option."));
    }

    #[test]
    fn reconciliation_comments_out_removed_settings() {
        let template = "[server]\nport = 2333\n";
        let current = "[server]\nport = 9000\nold_option = \"keep for reference\"\n\n[obsolete]\nsecret = \"old value\"\n";
        let (updated, changed) = reconcile_config(template, current).unwrap();
        let parsed: toml::Value = toml::from_str(&updated).unwrap();

        assert!(changed);
        assert_eq!(parsed["server"]["port"].as_integer(), Some(9000));
        assert!(parsed["server"].get("old_option").is_none());
        assert!(parsed.get("obsolete").is_none());
        assert!(updated.contains("# Removed setting server.old_option: \"keep for reference\""));
        assert!(updated.contains("# Removed setting obsolete.secret: \"old value\""));
    }

    #[test]
    fn unchanged_config_is_not_reported_as_updated() {
        let template = "[server]\nport = 2333\n";
        let (updated, changed) = reconcile_config(template, template).unwrap();

        assert!(!changed);
        assert_eq!(
            toml::from_str::<toml::Value>(&updated).unwrap()["server"]["port"].as_integer(),
            Some(2333)
        );
    }

    #[test]
    fn generated_password_replaces_the_server_value_without_reformatting_other_sections() {
        let config =
            "[server]\nhost = \"0.0.0.0\"\npassword = \"\"\n\n[sources.youtube]\nenabled = true\n";
        let updated = set_server_password(config, "0123456789abcdef0123456789abcdef").unwrap();
        assert_eq!(
            updated,
            "[server]\nhost = \"0.0.0.0\"\npassword = \"0123456789abcdef0123456789abcdef\"\n\n[sources.youtube]\nenabled = true\n"
        );
    }

    #[test]
    fn server_password_must_meet_the_minimum_length() {
        assert!(validate_server_password(&"x".repeat(MIN_SERVER_PASSWORD_LENGTH)).is_ok());
        assert!(validate_server_password(&"x".repeat(MIN_SERVER_PASSWORD_LENGTH - 1)).is_err());
    }
}
