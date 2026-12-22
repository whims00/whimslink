// whimslink/src/ytstream.rs
//
// Native YouTube audio streaming, modelled on how NodeLink does it:
//
//   1. Ask YouTube's innertube `player` endpoint for the stream URL while
//      pretending to be an app client (VisionOS, IOS, Android VR, Android).
//      These clients hand out plain URLs, no signature cipher or PO token.
//   2. When YouTube refuses every anonymous client with LOGIN_REQUIRED
//      ("Sign in to confirm you're not a bot", typical on datacenter IPs),
//      fall back to the OAuth-authenticated AndroidVR_OAUTH and TV clients
//      (`Authorization: Bearer` from a Google refresh token) and, when a
//      cookie header is configured, send it on every player request.
//   3. Download the audio with small HTTP/1.1 Range requests that look like a
//      browser player (206 responses, one chunk at a time).
//   4. If a chunk is refused (403/404/bad range), move on to the next client,
//      get a fresh URL for the same itag and continue from the same byte.
//
// The bytes are written to ffmpeg's stdin, ffmpeg does the Opus encoding.

use crate::config::YoutubeConfig;
use crate::http::ProxyPool;
use reqwest::{header, Client, StatusCode};
use serde_json::{json, Value};
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, OnceLock,
    },
    time::{Duration, Instant},
};
use tokio::{io::AsyncWriteExt, process::ChildStdin, sync::mpsc};
use tracing::{debug, info, warn};

const PLAYER_URL: &str = "https://youtubei.googleapis.com/youtubei/v1/player?prettyPrint=false";
const TOKEN_URL: &str = "https://www.youtube.com/o/oauth2/token";
const DEVICE_CODE_URL: &str = "https://www.youtube.com/o/oauth2/device/code";
const VISITOR_URL: &str = "https://music.youtube.com/sw.js_data";
const VISITOR_TTL: Duration = Duration::from_secs(3600);

/// NodeLink's "high" quality order: Opus 160k, Opus 70k, AAC 128k, then the
/// two low-bitrate formats as a last resort.
const AUDIO_ITAGS: [u64; 5] = [251, 250, 140, 249, 139];
/// The Opus-in-WebM formats, the only ones that can skip re-encoding.
const OPUS_ITAGS: [u64; 3] = [251, 250, 249];

// Chunk sizes copied from NodeLink: small while the connection is unproven,
// larger once three chunks in a row went through cleanly.
const MIN_CHUNK: u64 = 64 * 1024;
const START_CHUNK: u64 = 256 * 1024;
const MAX_CHUNK: u64 = 512 * 1024;
const HEALTHY_CHUNK: u64 = 2 * 1024 * 1024;
const CLEAN_TO_UNLOCK: u32 = 3;
const RECOVER_BASE_DELAY: Duration = Duration::from_secs(2);
const MAX_RETRY_DELAY: Duration = Duration::from_secs(8);
const MAX_TRANSIENT_RETRIES: u32 = 3;

/// Which embedded Google OAuth client a refresh token was issued to. The
/// client id/secret pairs are the public ones embedded in YouTube's TV and
/// VR apps (the same ones NodeLink's `OAuth.ts` uses); a refresh token only
/// exchanges against the client that issued it, so TV and Android VR tokens
/// are configured separately.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum OAuthKind {
    Tv,
    AndroidVr,
}

impl OAuthKind {
    fn client_id(self) -> &'static str {
        match self {
            Self::Tv => "861556708454-d6dlm3lh05idd8npek18k6be8ba3oc68.apps.googleusercontent.com",
            Self::AndroidVr => {
                "652469312169-4lvs9bnhr9lpns9v451j5oivd81vjvu1.apps.googleusercontent.com"
            }
        }
    }

    fn client_secret(self) -> &'static str {
        match self {
            Self::Tv => "SboVhoG9s0rNafixCSGGKXAT",
            Self::AndroidVr => "3fTWrBJI5Uojm1TK7_iJCW5Z",
        }
    }

    fn scopes(self) -> &'static str {
        match self {
            Self::Tv => "http://gdata.youtube.com https://www.googleapis.com/auth/youtube",
            Self::AndroidVr => "https://www.googleapis.com/auth/youtube",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "tv" => Some(Self::Tv),
            "android-vr" | "androidvr" | "android_vr" | "vr" => Some(Self::AndroidVr),
            _ => None,
        }
    }
}

struct OAuthState {
    access_token: Option<String>,
    expires_at: Option<Instant>,
    next: usize,
}

/// Refresh-token holder for one OAuth client. Access tokens are exchanged
/// lazily, cached until shortly before they expire, and rotated to the next
/// configured refresh token when an exchange fails (revoked token etc.).
/// Token values are never logged.
struct OAuthClient {
    kind: OAuthKind,
    state: tokio::sync::Mutex<OAuthState>,
}

impl Default for OAuthClient {
    fn default() -> Self {
        Self::new(OAuthKind::Tv)
    }
}

impl OAuthClient {
    fn new(kind: OAuthKind) -> Self {
        Self {
            kind,
            state: tokio::sync::Mutex::new(OAuthState {
                access_token: None,
                expires_at: None,
                next: 0,
            }),
        }
    }

    async fn reset(&self) {
        *self.state.lock().await = OAuthState {
            access_token: None,
            expires_at: None,
            next: 0,
        };
    }

    async fn access_token(&self, http: &Client, refresh_tokens: &[String]) -> Option<String> {
        if refresh_tokens.is_empty() {
            return None;
        }
        let mut state = self.state.lock().await;
        if let (Some(token), Some(expires_at)) = (&state.access_token, state.expires_at) {
            if Instant::now() < expires_at {
                return Some(token.clone());
            }
        }
        let count = refresh_tokens.len();
        for _ in 0..count {
            let index = state.next % count;
            let refresh = refresh_tokens[index].clone();
            match exchange_refresh_token(http, self.kind, &refresh).await {
                Some((token, expires_in)) => {
                    let ttl = Duration::from_secs(expires_in.saturating_sub(30).max(1));
                    state.expires_at = Some(Instant::now() + ttl);
                    state.access_token = Some(token.clone());
                    state.next = index;
                    return Some(token);
                }
                None => state.next = (index + 1) % count,
            }
        }
        state.access_token = None;
        state.expires_at = None;
        None
    }

    async fn invalidate(&self, token_count: usize) {
        let mut state = self.state.lock().await;
        state.access_token = None;
        state.expires_at = None;
        if token_count > 0 {
            state.next = (state.next + 1) % token_count;
        }
    }
}

/// Parses a token-endpoint JSON body into (access_token, expires_in secs).
fn parse_token_response(body: &Value) -> Option<(String, u64)> {
    let token = body.get("access_token")?.as_str()?.to_string();
    if token.is_empty() {
        return None;
    }
    let expires_in = body
        .get("expires_in")
        .and_then(Value::as_u64)
        .unwrap_or(3600);
    Some((token, expires_in))
}

/// `application/x-www-form-urlencoded` body for the OAuth endpoints.
fn form_body(pairs: &[(&str, &str)]) -> String {
    pairs
        .iter()
        .map(|(key, value)| format!("{}={}", form_encode(key), form_encode(value)))
        .collect::<Vec<_>>()
        .join("&")
}

fn form_encode(value: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            _ => {
                out.push('%');
                out.push(HEX[(byte >> 4) as usize] as char);
                out.push(HEX[(byte & 0xF) as usize] as char);
            }
        }
    }
    out
}

async fn post_form(http: &Client, url: &str, body: &str) -> Option<Value> {
    let response = http
        .post(url)
        .timeout(Duration::from_secs(15))
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(body.to_string())
        .send()
        .await
        .ok()?;
    if response.status() != StatusCode::OK {
        return None;
    }
    response.json().await.ok()
}

/// Exchanges one refresh token for a short-lived access token.
async fn exchange_refresh_token(
    http: &Client,
    kind: OAuthKind,
    refresh_token: &str,
) -> Option<(String, u64)> {
    let body = form_body(&[
        ("grant_type", "refresh_token"),
        ("client_id", kind.client_id()),
        ("client_secret", kind.client_secret()),
        ("refresh_token", refresh_token),
    ]);
    let json = post_form(http, TOKEN_URL, &body).await?;
    parse_token_response(&json)
}

/// Turns a Netscape `cookies.txt` export into a `Cookie` header value,
/// keeping only youtube.com/google.com cookies.
fn cookie_header_from_netscape(text: &str) -> Option<String> {
    let mut pairs: Vec<String> = Vec::new();
    for raw_line in text.lines() {
        // curl/yt-dlp exports mark HttpOnly cookies with a `#HttpOnly_` prefix.
        let line = raw_line
            .strip_prefix("#HttpOnly_")
            .unwrap_or(raw_line)
            .trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let fields: Vec<&str> = line.split('\t').collect();
        if fields.len() < 7 {
            continue;
        }
        let domain = fields[0];
        if !domain.contains("youtube.com") && !domain.contains("google.com") {
            continue;
        }
        let (name, value) = (fields[5], fields[6]);
        if !name.is_empty() {
            pairs.push(format!("{name}={value}"));
        }
    }
    (!pairs.is_empty()).then(|| pairs.join("; "))
}

/// Everything WhimsLink can present to YouTube to prove it is not a bot:
/// OAuth bearers for the TV/AndroidVR_OAUTH clients and an optional cookie
/// header for the anonymous clients. Empty by default; shared via `Arc`.
struct YtAuthShared {
    tv_tokens: Vec<String>,
    android_vr_tokens: Vec<String>,
    cookie_header: Option<Arc<str>>,
    pool: ProxyPool,
}

struct LoginPrompt {
    url: String,
    code: String,
    code_url: String,
    expires_at: Instant,
}

pub struct YtAuth {
    tv: OAuthClient,
    android_vr: OAuthClient,
    shared: std::sync::RwLock<YtAuthShared>,
    login_running: AtomicBool,
    login_prompt: std::sync::RwLock<Option<LoginPrompt>>,
}

impl Default for YtAuth {
    fn default() -> Self {
        Self::from_config(&YoutubeConfig::default())
    }
}

fn filter_refresh_tokens(tokens: &[String]) -> Vec<String> {
    // Google refresh tokens start with `1//`; anything else cannot be one.
    tokens
        .iter()
        .map(|token| token.trim().to_string())
        .filter(|token| token.starts_with("1//"))
        .collect()
}

fn read_cookie_header(config: &YoutubeConfig) -> Option<Arc<str>> {
    let raw = config.cookies.trim();
    if !raw.is_empty() {
        return Some(Arc::from(raw));
    }
    if config.cookie_file.trim().is_empty() {
        return None;
    }
    match std::fs::read_to_string(config.cookie_file.trim()) {
        Ok(text) => match cookie_header_from_netscape(&text) {
            Some(header) => Some(Arc::from(header.as_str())),
            None => {
                warn!(
                    tag = "youtube",
                    "No youtube.com cookies found in {}; cookie auth disabled.",
                    config.cookie_file
                );
                None
            }
        },
        Err(error) => {
            warn!(
                tag = "youtube",
                "Could not read cookie file {} ({error}); cookie auth disabled.",
                config.cookie_file
            );
            None
        }
    }
}

fn shared_from_config(config: &YoutubeConfig) -> YtAuthShared {
    YtAuthShared {
        tv_tokens: filter_refresh_tokens(&config.tv_refresh_tokens),
        android_vr_tokens: filter_refresh_tokens(&config.android_vr_refresh_tokens),
        cookie_header: read_cookie_header(config),
        pool: ProxyPool::new(&config.proxies, Duration::from_secs(60), true),
    }
}

impl YtAuth {
    pub fn from_config(config: &YoutubeConfig) -> Self {
        Self {
            tv: OAuthClient::new(OAuthKind::Tv),
            android_vr: OAuthClient::new(OAuthKind::AndroidVr),
            shared: std::sync::RwLock::new(shared_from_config(config)),
            login_running: AtomicBool::new(false),
            login_prompt: std::sync::RwLock::new(None),
        }
    }

    /// Hot-reloads tokens, cookies and proxies without dropping sessions.
    pub async fn reload(&self, config: &YoutubeConfig) -> Option<String> {
        let shared = shared_from_config(config);
        let summary = describe_parts(
            &shared.tv_tokens,
            &shared.android_vr_tokens,
            shared.cookie_header.is_some(),
            &shared.pool,
        );
        *self.shared.write().unwrap_or_else(|e| e.into_inner()) = shared;
        self.tv.reset().await;
        self.android_vr.reset().await;
        summary
    }

    pub fn is_configured(&self) -> bool {
        let shared = self.shared.read().unwrap_or_else(|e| e.into_inner());
        !shared.tv_tokens.is_empty() || !shared.android_vr_tokens.is_empty() || shared.cookie_header.is_some()
    }

    /// One-line, secret-free summary for the startup log.
    pub fn describe(&self) -> Option<String> {
        let shared = self.shared.read().unwrap_or_else(|e| e.into_inner());
        describe_parts(
            &shared.tv_tokens,
            &shared.android_vr_tokens,
            shared.cookie_header.is_some(),
            &shared.pool,
        )
    }

    pub fn oauth_configured(&self) -> bool {
        let shared = self.shared.read().unwrap_or_else(|e| e.into_inner());
        !shared.tv_tokens.is_empty() || !shared.android_vr_tokens.is_empty()
    }

    /// Adds a freshly minted refresh token for immediate use. Returns false
    /// when the value is not a Google refresh token or already present.
    async fn add_refresh_token(&self, kind: OAuthKind, token: &str) -> bool {
        let token = token.trim();
        if !token.starts_with("1//") {
            return false;
        }
        {
            let mut shared = self.shared.write().unwrap_or_else(|e| e.into_inner());
            let tokens = match kind {
                OAuthKind::Tv => &mut shared.tv_tokens,
                OAuthKind::AndroidVr => &mut shared.android_vr_tokens,
            };
            if tokens.iter().any(|existing| existing == token) {
                return false;
            }
            tokens.push(token.to_string());
        }
        match kind {
            OAuthKind::Tv => self.tv.reset().await,
            OAuthKind::AndroidVr => self.android_vr.reset().await,
        }
        true
    }

    /// When no YouTube OAuth token is configured, starts the device-code
    /// login in the background and logs the verification link and code. Safe
    /// to call often: no-op if already signed in or a login is in progress.
    pub fn ensure_login(self: &Arc<Self>) {
        if self.oauth_configured() {
            return;
        }
        if self.login_running.swap(true, Ordering::AcqRel) {
            return;
        }
        let auth = self.clone();
        tokio::spawn(async move {
            let outcome = auto_login(&auth).await;
            auth.set_login_prompt(None);
            if let Err(error) = outcome {
                warn!(
                    tag = "auth",
                    "YouTube sign-in did NOT complete: {error}. A new link and code will appear the next time a track is played."
                );
            }
            auth.login_running.store(false, Ordering::Release);
        });
    }

    pub fn cookies_configured(&self) -> bool {
        self.shared
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .cookie_header
            .is_some()
    }

    fn set_login_prompt(&self, prompt: Option<LoginPrompt>) {
        *self
            .login_prompt
            .write()
            .unwrap_or_else(|error| error.into_inner()) = prompt;
    }

    /// The active device-code prompt for the dashboard, if sign-in is pending.
    pub fn login_prompt_json(&self) -> Option<Value> {
        let prompt = self
            .login_prompt
            .read()
            .unwrap_or_else(|error| error.into_inner());
        let prompt = prompt.as_ref()?;
        let remaining = prompt
            .expires_at
            .checked_duration_since(Instant::now())?
            .as_secs();
        Some(json!({
            "url": prompt.url,
            "code": prompt.code,
            "codeUrl": prompt.code_url,
            "expiresInSeconds": remaining,
        }))
    }

    pub fn proxy_pool(&self) -> ProxyPool {
        self.shared
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .pool
            .clone()
    }

    fn cookie(&self) -> Option<Arc<str>> {
        self.shared
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .cookie_header
            .clone()
    }

    async fn bearer_for(&self, http: &Client, oauth: Option<OAuthKind>) -> Option<String> {
        let tokens = {
            let shared = self.shared.read().unwrap_or_else(|e| e.into_inner());
            match oauth {
                Some(OAuthKind::Tv) => shared.tv_tokens.clone(),
                Some(OAuthKind::AndroidVr) => shared.android_vr_tokens.clone(),
                None => return None,
            }
        };
        match oauth {
            Some(OAuthKind::Tv) => self.tv.access_token(http, &tokens).await,
            Some(OAuthKind::AndroidVr) => self.android_vr.access_token(http, &tokens).await,
            None => None,
        }
    }

    async fn invalidate(&self, oauth: Option<OAuthKind>) {
        let count = {
            let shared = self.shared.read().unwrap_or_else(|e| e.into_inner());
            match oauth {
                Some(OAuthKind::Tv) => shared.tv_tokens.len(),
                Some(OAuthKind::AndroidVr) => shared.android_vr_tokens.len(),
                None => 0,
            }
        };
        match oauth {
            Some(OAuthKind::Tv) => self.tv.invalidate(count).await,
            Some(OAuthKind::AndroidVr) => self.android_vr.invalidate(count).await,
            None => {}
        }
    }
}

fn describe_parts(
    tv_tokens: &[String],
    android_vr_tokens: &[String],
    has_cookies: bool,
    pool: &ProxyPool,
) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    if !tv_tokens.is_empty() {
        parts.push(format!("TV OAuth ({} token(s))", tv_tokens.len()));
    }
    if !android_vr_tokens.is_empty() {
        parts.push(format!(
            "AndroidVR OAuth ({} token(s))",
            android_vr_tokens.len()
        ));
    }
    if has_cookies {
        parts.push("cookies".to_string());
    }
    if pool.has_proxies() {
        parts.push(pool.describe());
    }
    (!parts.is_empty()).then(|| parts.join(", "))
}

fn login_required_hint(failures: &[String]) -> Option<String> {
    let text = failures.join(" ").to_ascii_lowercase();
    if text.contains("login_required")
        || text.contains("sign in to confirm")
        || text.contains("not a bot")
    {
        Some(
            "YouTube is asking for sign-in from this IP. Check the [auth] link and code in the log, run `whimslink get-oauth-token android-vr` (or `tv`) with a burner Google account, or configure [sources.youtube].proxies."
                .to_string(),
        )
    } else {
        None
    }
}

struct Profile {
    name: &'static str,
    client_name: &'static str,
    client_version: &'static str,
    user_agent: &'static str,
    device_make: Option<&'static str>,
    device_model: Option<&'static str>,
    os_name: &'static str,
    os_version: &'static str,
    android_sdk: Option<&'static str>,
    player_params: Option<&'static str>,
    utc_offset: bool,
    browser_name: Option<&'static str>,
    browser_version: Option<&'static str>,
    /// Set for the OAuth-only clients: skipped unless a bearer token can be
    /// obtained, mirroring NodeLink's `rejectOAuthClientWithoutToken`.
    oauth: Option<OAuthKind>,
}

/// Client identities taken from NodeLink, in its playback order, keeping the anonymous
/// ones that need neither a signature cipher nor an OAuth login, followed by
/// the OAuth-authenticated AndroidVR_OAUTH and TV clients, which are skipped
/// unless `YtAuth` can mint a bearer token for them.
const PROFILES: [Profile; 6] = [
    Profile {
        name: "VisionOS",
        client_name: "VISIONOS",
        client_version: "1.08",
        user_agent: "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.0 Safari/605.1.1)",
        device_make: Some("Apple"),
        device_model: Some("RealityDevice17,1"),
        os_name: "visionOS",
        os_version: "26.5.23O471",
        android_sdk: None,
        player_params: Some("2AMB"),
        utc_offset: false,
        browser_name: None,
        browser_version: None,
        oauth: None,
    },
    Profile {
        name: "IOS",
        client_name: "IOS",
        client_version: "21.02.1",
        user_agent: "com.google.ios.youtube/21.02.1 (iPhone16,2; U; CPU iOS 18_2 like Mac OS X;)",
        device_make: Some("Apple"),
        device_model: Some("iPhone16,2"),
        os_name: "iPhone",
        os_version: "18.2.22C152",
        android_sdk: None,
        player_params: Some("2AMB"),
        utc_offset: true,
        browser_name: None,
        browser_version: None,
        oauth: None,
    },
    Profile {
        name: "AndroidVR",
        client_name: "ANDROID_VR",
        client_version: "1.65.10",
        user_agent: "com.google.android.apps.youtube.vr.oculus/1.65.10 (Linux; U; Android 12L; eureka-user Build/SQ3A.220605.009.A1) gzip",
        device_make: Some("Meta"),
        device_model: None,
        os_name: "Android",
        os_version: "12L",
        android_sdk: Some("32"),
        player_params: None,
        utc_offset: false,
        browser_name: None,
        browser_version: None,
        oauth: None,
    },
    Profile {
        name: "Android",
        client_name: "ANDROID",
        client_version: "20.01.35",
        user_agent: "com.google.android.youtube/20.01.35 (Linux; U; Android 14) identity",
        device_make: Some("Google"),
        device_model: Some("Pixel 6"),
        os_name: "Android",
        os_version: "14",
        android_sdk: Some("34"),
        player_params: None,
        utc_offset: false,
        browser_name: None,
        browser_version: None,
        oauth: None,
    },
    Profile {
        name: "AndroidVR_OAUTH",
        client_name: "ANDROID_VR",
        client_version: "1.65.10",
        user_agent: "com.google.android.apps.youtube.vr.oculus/1.65.10 (Linux; U; Android 12L; eureka-user Build/SQ3A.220605.009.A1) gzip",
        device_make: Some("Meta"),
        device_model: None,
        os_name: "Android",
        os_version: "12L",
        android_sdk: Some("32"),
        player_params: Some("2AMB"),
        utc_offset: false,
        browser_name: None,
        browser_version: None,
        oauth: Some(OAuthKind::AndroidVr),
    },
    Profile {
        name: "TV",
        client_name: "TVHTML5",
        client_version: "7.20260708.13.02",
        user_agent: "Mozilla/5.0 (SMART-TV; Linux; Tizen 8.0) Cobalt/Version (unlike Gecko) v8/11.4.233.17-gold Starboard/16, Tizen;Samsung;KantM_2024;8.0/2300.0 (Samsung, QN90D_98, Wired",
        device_make: None,
        device_model: None,
        os_name: "",
        os_version: "",
        android_sdk: None,
        player_params: Some("2AMB"),
        utc_offset: false,
        browser_name: Some("Cobalt"),
        browser_version: Some("25.lts.40.1035033-gold"),
        oauth: Some(OAuthKind::Tv),
    },
];

impl Profile {
    fn context(&self, visitor: Option<&str>) -> Value {
        let mut client = json!({
            "clientName": self.client_name,
            "clientVersion": self.client_version,
            "userAgent": self.user_agent,
            "osName": self.os_name,
            "osVersion": self.os_version,
            "hl": "en",
            "gl": "US",
        });
        if let Some(object) = client.as_object_mut() {
            if !self.os_name.is_empty() {
                object.insert("osName".into(), json!(self.os_name));
            } else {
                object.remove("osName");
            }
            if self.os_version.is_empty() {
                object.remove("osVersion");
            }
            if let Some(value) = self.device_make {
                object.insert("deviceMake".into(), json!(value));
            }
            if let Some(value) = self.device_model {
                object.insert("deviceModel".into(), json!(value));
            }
            if let Some(value) = self.android_sdk {
                object.insert("androidSdkVersion".into(), json!(value));
            }
            if let Some(value) = self.browser_name {
                object.insert("browserName".into(), json!(value));
            }
            if let Some(value) = self.browser_version {
                object.insert("browserVersion".into(), json!(value));
            }
            if self.utc_offset {
                object.insert("utcOffsetMinutes".into(), json!(0));
            }
            if let Some(value) = visitor {
                object.insert("visitorData".into(), json!(value));
            }
        }
        json!({
            "client": client,
            "user": {"lockedSafetyMode": false},
            "request": {"useSsl": true},
        })
    }
}

#[derive(Clone, Debug)]
struct Resolved {
    url: String,
    itag: u64,
    content_length: Option<u64>,
    profile: usize,
    proxy: usize,
}

fn http_client() -> Result<Client, String> {
    // Shared HTTP/1.1 client: googlevideo behaves more like a browser player
    // on plain HTTP/1.1 range requests.
    Ok(crate::http::http1())
}

fn visitor_cache() -> &'static Mutex<Option<(String, Instant)>> {
    static CACHE: OnceLock<Mutex<Option<(String, Instant)>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(None))
}

/// Pulls the visitor id out of the `sw.js_data` response: a junk first line,
/// then JSON where the `yt.sw.adr` entry holds it at payload index 6.
fn parse_visitor_data(text: &str) -> Option<String> {
    let json = text.split_once('\n')?.1;
    let data: Value = serde_json::from_str(json).ok()?;
    data.as_array()?
        .iter()
        .find(|entry| entry.get(0).and_then(Value::as_str) == Some("yt.sw.adr"))?
        .get(2)?
        .get(6)?
        .as_str()
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

async fn visitor_data(http: &Client) -> Option<String> {
    if let Some((value, fetched)) = visitor_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
    {
        if fetched.elapsed() < VISITOR_TTL {
            return Some(value.clone());
        }
    }
    let response = http
        .get(VISITOR_URL)
        .timeout(Duration::from_secs(10))
        .send()
        .await
        .ok()?;
    if response.status() != StatusCode::OK {
        return None;
    }
    let value = parse_visitor_data(&response.text().await.ok()?)?;
    *visitor_cache().lock().unwrap_or_else(|e| e.into_inner()) =
        Some((value.clone(), Instant::now()));
    debug!(tag = "youtube", "Refreshed the YouTube visitor id.");
    Some(value)
}

/// Picks the best audio format that has a plain URL. `only_itag` pins the
/// format, which a mid-stream refresh needs so the byte offsets still match.
fn pick_audio_format(
    player: &Value,
    only_itag: Option<u64>,
    opus_only: bool,
) -> Option<(String, u64, Option<u64>)> {
    let streaming = player.get("streamingData")?;
    let mut formats: Vec<&Value> = Vec::new();
    for key in ["adaptiveFormats", "formats"] {
        if let Some(list) = streaming.get(key).and_then(Value::as_array) {
            formats.extend(list.iter());
        }
    }
    let candidates: Vec<u64> = match only_itag {
        Some(itag) => vec![itag],
        None if opus_only => OPUS_ITAGS.to_vec(),
        None => AUDIO_ITAGS.to_vec(),
    };
    for itag in candidates {
        for format in &formats {
            if format.get("itag").and_then(Value::as_u64) != Some(itag) {
                continue;
            }
            let is_audio = format
                .get("mimeType")
                .and_then(Value::as_str)
                .is_some_and(|mime| mime.starts_with("audio/"));
            if !is_audio && only_itag.is_none() {
                continue;
            }
            let Some(url) = format.get("url").and_then(Value::as_str) else {
                continue;
            };
            let length = format
                .get("contentLength")
                .and_then(Value::as_str)
                .and_then(|value| value.parse::<u64>().ok());
            return Some((url.to_owned(), itag, length));
        }
    }
    None
}

fn playability_summary(player: &Value) -> String {
    let status = player["playabilityStatus"]["status"]
        .as_str()
        .unwrap_or("unknown");
    match player["playabilityStatus"]["reason"].as_str() {
        Some(reason) => format!("{status}: {reason}"),
        None => status.to_string(),
    }
}

/// Tries the configured proxies in rotation, then asks each YouTube client in
/// turn for a usable audio URL. Falls back to direct connections when no
/// proxies are configured.
#[allow(clippy::too_many_arguments)]
async fn resolve(
    auth: &YtAuth,
    video_id: &str,
    first: usize,
    only_itag: Option<u64>,
    opus_only: bool,
    visitor: Option<&str>,
    failures: &mut Vec<String>,
) -> Result<Resolved, String> {
    let pool = auth.proxy_pool();
    let order = pool.order();
    let mut last_error = String::from("YouTube refused every client.");
    for (position, index) in order.iter().enumerate() {
        let http = pool.client(*index);
        let mut attempt_failures = Vec::new();
        match resolve_with_client(
            &http,
            auth,
            video_id,
            first,
            only_itag,
            opus_only,
            visitor,
            &mut attempt_failures,
        )
        .await
        {
            Ok(mut resolved) => {
                pool.mark_success(*index);
                resolved.proxy = *index;
                return Ok(resolved);
            }
            Err(error) => {
                pool.mark_failure(*index, &error);
                last_error = error;
                if position + 1 < order.len() {
                    failures.push(format!(
                        "{}: failed, trying next proxy",
                        pool.snapshot().get(*index).map(|s| s.label.clone()).unwrap_or_else(|| "proxy".into())
                    ));
                }
                failures.extend(attempt_failures);
            }
        }
    }
    Err(last_error)
}

#[allow(clippy::too_many_arguments)]
async fn resolve_with_client(
    http: &Client,
    auth: &YtAuth,
    video_id: &str,
    first: usize,
    only_itag: Option<u64>,
    opus_only: bool,
    visitor: Option<&str>,
    failures: &mut Vec<String>,
) -> Result<Resolved, String> {
    let mut login_required = false;
    for (index, profile) in PROFILES.iter().enumerate().skip(first) {
        let bearer = match profile.oauth {
            None => None,
            Some(kind) => match auth.bearer_for(http, Some(kind)).await {
                Some(token) => Some(token),
                None => {
                    failures.push(format!("{}: not signed in", profile.name));
                    continue;
                }
            },
        };
        let mut body = json!({
            "context": profile.context(visitor),
            "videoId": video_id,
            "contentCheckOk": true,
            "racyCheckOk": true,
            "attestationRequest": {"omitBotguardData": true},
        });
        if let Some(params) = profile.player_params {
            body["params"] = json!(params);
        }
        let mut request = http
            .post(PLAYER_URL)
            .timeout(Duration::from_secs(15))
            .header(header::USER_AGENT, profile.user_agent)
            .json(&body);
        if let Some(visitor) = visitor {
            request = request.header("X-Goog-Visitor-Id", visitor);
        }
        if let Some(token) = &bearer {
            request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        if let Some(cookie) = auth.cookie() {
            request = request.header(header::COOKIE, cookie.as_ref());
        }
        let response = match request.send().await {
            Ok(response) => response,
            Err(error) => {
                failures.push(format!("{}: request failed ({error})", profile.name));
                continue;
            }
        };
        if response.status() != StatusCode::OK {
            failures.push(format!(
                "{}: player API returned HTTP {}",
                profile.name,
                response.status().as_u16()
            ));
            continue;
        }
        let player: Value = match response.json().await {
            Ok(player) => player,
            Err(error) => {
                failures.push(format!(
                    "{}: unreadable player response ({error})",
                    profile.name
                ));
                continue;
            }
        };
        match pick_audio_format(&player, only_itag, opus_only) {
            Some((url, itag, content_length)) => {
                info!(
                    tag = "youtube",
                    "{} gave itag {itag} for {video_id}.", profile.name
                );
                return Ok(Resolved {
                    url,
                    itag,
                    content_length,
                    profile: index,
                    proxy: 0,
                });
            }
            None => {
                // A rejected bearer (revoked/flagged account) should not be
                // retried for the next track: drop it and rotate.
                if bearer.is_some() {
                    auth.invalidate(profile.oauth).await;
                }
                let summary = playability_summary(&player);
                if profile.oauth.is_none()
                    && !auth.oauth_configured()
                    && (summary.contains("LOGIN_REQUIRED") || summary.contains("Sign in"))
                {
                    login_required = true;
                }
                failures.push(format!(
                    "{}: no usable audio stream ({})",
                    profile.name, summary
                ));
            }
        }
    }
    if login_required {
        return Err(AUTH_REQUIRED.to_string());
    }
    let mut message = format!(
        "YouTube refused every client: {}",
        failures.join("; ")
    );
    if let Some(hint) = login_required_hint(failures) {
        message.push(' ');
        message.push_str(&hint);
    }
    Err(message)
}

const AUTH_REQUIRED: &str =
    "YouTube requires sign-in: open the link and enter the code shown in the [auth] log line, then play the track again";

fn chunk_size(clean_chunks: u32) -> u64 {
    // NodeLink sizes chunks from a bandwidth estimate. The output here is
    // paced by the voice connection anyway, so fixed steps are enough: small
    // while unproven, bigger once three chunks in a row were clean, with the
    // same +-5% jitter it uses so requests don't look machine-regular.
    let base = if clean_chunks == 0 {
        START_CHUNK
    } else if clean_chunks < CLEAN_TO_UNLOCK {
        MAX_CHUNK
    } else {
        HEALTHY_CHUNK
    };
    let jitter = 0.95 + (uuid::Uuid::new_v4().as_u128() % 1000) as f64 / 10_000.0;
    ((base as f64 * jitter) as u64).clamp(MIN_CHUNK, HEALTHY_CHUNK)
}

/// Parses `bytes 0-65535/1234567` into (start, end, total).
fn parse_content_range(value: &str) -> Option<(u64, u64, Option<u64>)> {
    let rest = value.trim().strip_prefix("bytes")?.trim();
    let (range, total) = rest.split_once('/')?;
    let (start, end) = range.split_once('-')?;
    Some((
        start.trim().parse().ok()?,
        end.trim().parse().ok()?,
        total.trim().parse().ok(),
    ))
}

/// Where the downloaded bytes go.
enum Sink {
    /// Raw container bytes into ffmpeg, which decodes and re-encodes.
    Stdin(ChildStdin),
    /// WebM demuxed in-process, the Opus packets go straight to Discord.
    Opus {
        demux: WebmOpus,
        frames: mpsc::Sender<Vec<u8>>,
        sent: u64,
        /// Playback time still to be skipped, for seeking.
        skip_ms: f32,
    },
}

impl Sink {
    /// Called when the download ended on its own. An empty result is a
    /// failure worth explaining, not a silent end of track.
    fn check_delivered(&self, bytes: u64, itag: u64, client: &str) -> Result<(), String> {
        if bytes == 0 {
            return Err(format!("{client} (itag {itag}) returned no audio data"));
        }
        if let Sink::Opus { sent: 0, .. } = self {
            return Err(format!(
                "{client} (itag {itag}) sent {bytes} bytes but no Opus packets could be read from them"
            ));
        }
        Ok(())
    }

    /// Returns Ok(false) when the consumer is gone (the track was stopped).
    async fn write(&mut self, bytes: &[u8]) -> Result<bool, String> {
        match self {
            Sink::Stdin(stdin) => Ok(stdin.write_all(bytes).await.is_ok()),
            Sink::Opus {
                demux,
                frames,
                sent,
                skip_ms,
            } => {
                for frame in demux.push(bytes)? {
                    *sent += 1;
                    if *skip_ms > 0.0 {
                        *skip_ms -= crate::voice::opus_duration_ms(&frame);
                        continue;
                    }
                    if frames.send(frame).await.is_err() {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
        }
    }
}

/// Streams `video_id` into ffmpeg's stdin. ffmpeg handles any format.
pub async fn feed(
    auth: Arc<YtAuth>,
    video_id: String,
    sink: ChildStdin,
    error: Arc<Mutex<String>>,
) {
    let mut sink = Sink::Stdin(sink);
    let result = stream(&auth, &video_id, &mut sink, false).await;
    if result
        .as_ref()
        .is_err_and(|message| message.contains("requires sign-in"))
    {
        auth.ensure_login();
    }
    finish(&video_id, result, &error);
    // Dropping the sink is what tells ffmpeg the input is over, so it has to
    // happen after the error is stored.
    if let Sink::Stdin(mut stdin) = sink {
        let _ = stdin.shutdown().await;
    }
}

/// Streams the original Opus packets, with no decode and no re-encode, the
/// way NodeLink does. Fails when the video has no Opus format.
pub async fn feed_opus(
    auth: Arc<YtAuth>,
    video_id: String,
    frames: mpsc::Sender<Vec<u8>>,
    error: Arc<Mutex<String>>,
    seek_ms: u64,
) {
    let mut sink = Sink::Opus {
        demux: WebmOpus::default(),
        frames,
        sent: 0,
        skip_ms: seek_ms as f32,
    };
    let result = stream(&auth, &video_id, &mut sink, true).await;
    if result
        .as_ref()
        .is_err_and(|message| message.contains("requires sign-in"))
    {
        auth.ensure_login();
    }
    finish(&video_id, result, &error);
}

fn finish(video_id: &str, result: Result<(), String>, error: &Arc<Mutex<String>>) {
    if let Err(message) = result {
        warn!(tag = "youtube", "Stream for {video_id} failed: {message}");
        *error.lock().unwrap_or_else(|e| e.into_inner()) = message;
    }
}

/// Outcome of one device-flow token poll.
#[derive(Debug, PartialEq, Eq)]
enum Poll {
    Pending,
    SlowDown,
    Done(String),
    Failed(String),
}

fn classify_poll(body: &Value) -> Poll {
    if let Some(refresh) = body.get("refresh_token").and_then(Value::as_str) {
        if refresh.starts_with("1//") {
            return Poll::Done(refresh.to_string());
        }
    }
    match body.get("error").and_then(Value::as_str) {
        Some("authorization_pending") => Poll::Pending,
        Some("slow_down") => Poll::SlowDown,
        Some(error) => Poll::Failed(error.to_string()),
        None => Poll::Failed("no refresh_token in token response".to_string()),
    }
}

struct DeviceFlow {
    device_code: String,
    user_code: String,
    verification_url: String,
    interval: u64,
    expires_in: u64,
}

async fn begin_device_flow(http: &Client, kind: OAuthKind) -> Result<DeviceFlow, String> {
    let mut device_body = vec![("client_id", kind.client_id()), ("scope", kind.scopes())];
    // The VR client asks Google to bind the grant to a Quest-like device.
    let device_id;
    if kind == OAuthKind::AndroidVr {
        device_id = uuid::Uuid::new_v4().simple().to_string();
        device_body.push(("device_id", &device_id));
        device_body.push(("device_model", "QUEST3"));
    }
    let device = post_form(http, DEVICE_CODE_URL, &form_body(&device_body))
        .await
        .ok_or("could not obtain a device code from Google")?;
    let device_code = device
        .get("device_code")
        .and_then(Value::as_str)
        .ok_or("device code response had no device_code")?
        .to_string();
    let user_code = device
        .get("user_code")
        .and_then(Value::as_str)
        .ok_or("device code response had no user_code")?
        .to_string();
    let verification_url = device
        .get("verification_url")
        .and_then(Value::as_str)
        .unwrap_or("https://www.youtube.com/activate")
        .to_string();
    let interval = device
        .get("interval")
        .and_then(Value::as_u64)
        .unwrap_or(5)
        .max(1);
    let expires_in = device
        .get("expires_in")
        .and_then(Value::as_u64)
        .unwrap_or(1800);
    Ok(DeviceFlow {
        device_code,
        user_code,
        verification_url,
        interval,
        expires_in,
    })
}

async fn wait_for_device_token(
    http: &Client,
    kind: OAuthKind,
    flow: &DeviceFlow,
) -> Result<String, String> {
    let deadline = Instant::now() + Duration::from_secs(flow.expires_in);
    let mut interval = flow.interval.max(1);
    loop {
        tokio::time::sleep(Duration::from_secs(interval)).await;
        if Instant::now() >= deadline {
            return Err("device code expired before it was approved".to_string());
        }
        let body = form_body(&[
            ("grant_type", "http://oauth.net/grant_type/device/1.0"),
            ("code", &flow.device_code),
            ("client_id", kind.client_id()),
            ("client_secret", kind.client_secret()),
        ]);
        // Poll responses are errors until approval, so read the body of
        // non-200 responses too instead of going through `post_form`.
        let response = http
            .post(TOKEN_URL)
            .timeout(Duration::from_secs(15))
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(body)
            .send()
            .await
            .map_err(|error| format!("token poll request failed: {error}"))?;
        let json: Value = response.json().await.unwrap_or(Value::Null);
        match classify_poll(&json) {
            Poll::Done(refresh_token) => return Ok(refresh_token),
            Poll::Pending => {}
            Poll::SlowDown => interval += 5,
            Poll::Failed(reason) => return Err(format!("device authorization failed: {reason}")),
        }
    }
}

/// Background login used when the server starts (or playback fails) without
/// YouTube OAuth configured: logs the verification link and code right in the
/// server console, waits for approval, then saves the token into config.toml
/// and starts using it immediately.
async fn auto_login(auth: &Arc<YtAuth>) -> Result<(), String> {
    let http = http_client()?;
    let kind = OAuthKind::AndroidVr;
    let flow = begin_device_flow(&http, kind).await?;
    let link = flow.verification_url.as_str();
    let code = flow.user_code.as_str();
    let code_url = format!("{link}?user_code={code}");
    let minutes = flow.expires_in.div_ceil(60);
    auth.set_login_prompt(Some(LoginPrompt {
        url: link.to_string(),
        code: code.to_string(),
        code_url: code_url.clone(),
        expires_at: Instant::now() + Duration::from_secs(flow.expires_in),
    }));
    warn!(tag = "auth", "YouTube sign-in required (one-time setup).");
    // Use the prefilled URL so the plain clickable link in the log already
    // carries the code (works in panels and terminals that ignore OSC 8).
    info!(tag = "auth", url = code_url.as_str(), "Open this link:");
    info!(
        tag = "auth",
        code = code,
        code_url = code_url.as_str(),
        "Enter this code:"
    );
    warn!(
        tag = "auth",
        "Use a burner Google account, never your main one."
    );
    info!(
        tag = "auth",
        "Waiting for approval (up to {minutes} min); playback starts automatically once approved."
    );
    let token = wait_for_device_token(&http, kind, &flow).await?;
    if !auth.add_refresh_token(OAuthKind::AndroidVr, &token).await {
        return Err("Google returned an invalid refresh token".to_string());
    }
    match crate::config::write_refresh_token(
        std::path::Path::new(crate::config::CONFIG_PATH),
        "android_vr_refresh_tokens",
        &token,
    ) {
        Ok(()) => info!(
            tag = "auth",
            ok = true,
            "YouTube sign-in complete. Token saved to config.toml; play the track again."
        ),
        Err(error) => warn!(
            tag = "auth",
            "YouTube sign-in complete, but saving the token to config.toml failed ({error}); it works until restart."
        ),
    }
    Ok(())
}

/// Mints a new OAuth refresh token via Google's device-code flow
/// (`whimslink get-oauth-token tv|android-vr`). Prints the verification URL
/// and code for the operator, then polls until they approve on their device.
/// The token is only ever printed to stdout; nothing is written to disk.
pub async fn acquire_oauth_refresh_token(kind: OAuthKind) -> Result<String, String> {
    let http = http_client()?;
    let flow = begin_device_flow(&http, kind).await?;
    println!("==================================================================");
    println!("ALERT: DO NOT USE YOUR MAIN GOOGLE ACCOUNT!");
    println!("Authorize with a secondary/burner account only - YouTube can ban");
    println!("accounts used for automated playback.");
    println!("To authorize, visit: {}", flow.verification_url);
    println!("And enter the code: {}", flow.user_code);
    println!("Waiting for approval (up to {}s)...", flow.expires_in);
    println!("==================================================================");
    wait_for_device_token(&http, kind, &flow).await
}

pub async fn video_details(auth: &YtAuth, video_id: &str) -> Result<Value, String> {
    let pool = auth.proxy_pool();
    let order = pool.order();
    let mut last_error = String::from("YouTube returned no video details.");
    for index in order {
        let http = pool.client(index);
        let visitor = visitor_data(&http).await;
        let mut failures = Vec::new();
        for profile in PROFILES.iter() {
            let bearer = match profile.oauth {
                None => None,
                Some(kind) => match auth.bearer_for(&http, Some(kind)).await {
                    Some(token) => Some(token),
                    None => continue,
                },
            };
            let mut body = json!({
                "context": profile.context(visitor.as_deref()),
                "videoId": video_id,
                "contentCheckOk": true,
                "racyCheckOk": true,
            });
            if let Some(params) = profile.player_params {
                body["params"] = json!(params);
            }
            let mut request = http
                .post(PLAYER_URL)
                .timeout(Duration::from_secs(15))
                .header(header::USER_AGENT, profile.user_agent)
                .json(&body);
            if let Some(token) = &bearer {
                request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
            }
            if let Some(cookie) = auth.cookie() {
                request = request.header(header::COOKIE, cookie.as_ref());
            }
            let response = request.send().await;
            let player: Value = match response {
                Ok(response) if response.status() == StatusCode::OK => match response.json().await {
                    Ok(player) => player,
                    Err(error) => {
                        failures.push(format!("{}: {error}", profile.name));
                        continue;
                    }
                },
                Ok(response) => {
                    failures.push(format!(
                        "{}: HTTP {}",
                        profile.name,
                        response.status().as_u16()
                    ));
                    continue;
                }
                Err(error) => {
                    failures.push(format!("{}: {error}", profile.name));
                    continue;
                }
            };
            if player["videoDetails"]["videoId"].as_str() == Some(video_id) {
                pool.mark_success(index);
                return Ok(player["videoDetails"].clone());
            }
            failures.push(format!(
                "{}: {}",
                profile.name,
                playability_summary(&player)
            ));
        }
        pool.mark_failure(index, &failures.join("; "));
        let mut message = failures.join("; ");
        if let Some(hint) = login_required_hint(&failures) {
            message.push(' ');
            message.push_str(&hint);
        }
        last_error = message;
    }
    Err(last_error)
}

async fn stream(
    auth: &YtAuth,
    video_id: &str,
    sink: &mut Sink,
    opus_only: bool,
) -> Result<(), String> {
    let pool = auth.proxy_pool();
    let visitor_http = pool.client(pool.order().first().copied().unwrap_or(0));
    let visitor = visitor_data(&visitor_http).await;
    let mut failures: Vec<String> = Vec::new();
    let mut session: Option<Resolved> = None;
    let mut next_profile = 0usize;
    let mut wraps = 0u32;
    let mut position = 0u64;
    let mut total: Option<u64> = None;
    let mut pinned_itag: Option<u64> = None;
    let mut clean = 0u32;
    let mut transient = 0u32;

    loop {
        let current = match session.clone() {
            Some(current) => current,
            None => {
                let resolved = resolve(
                    auth,
                    video_id,
                    next_profile,
                    pinned_itag,
                    opus_only,
                    visitor.as_deref(),
                    &mut failures,
                )
                .await?;
                if let (Some(known), Some(new)) = (total, resolved.content_length) {
                    if known != new {
                        failures.push(format!(
                            "{}: refreshed stream has a different length",
                            PROFILES[resolved.profile].name
                        ));
                        next_profile = resolved.profile + 1;
                        if next_profile >= PROFILES.len() {
                            let mut message = format!(
                                "could not continue the stream: {}",
                                failures.join("; ")
                            );
                            if let Some(hint) = login_required_hint(&failures) {
                                message.push(' ');
                                message.push_str(&hint);
                            }
                            return Err(message);
                        }
                        continue;
                    }
                }
                total = total.or(resolved.content_length);
                if position > 0 {
                    pinned_itag = Some(resolved.itag);
                }
                session = Some(resolved.clone());
                resolved
            }
        };

        let http = pool.client(current.proxy);
        let profile = &PROFILES[current.profile];
        if total.is_some_and(|total| position >= total) {
            return sink.check_delivered(position, current.itag, profile.name);
        }

        let mut end = position + chunk_size(clean) - 1;
        if let Some(total) = total {
            end = end.min(total - 1);
        }

        let response = tokio::time::timeout(
            Duration::from_secs(30),
            http.get(&current.url)
                .header(header::USER_AGENT, profile.user_agent)
                .header(header::RANGE, format!("bytes={position}-{end}"))
                .header(header::ACCEPT_ENCODING, "identity;q=1, *;q=0")
                .header("Sec-Fetch-Dest", "video")
                .header("Sec-Fetch-Mode", "no-cors")
                .header("Sec-Fetch-Site", "same-origin")
                .header(header::REFERER, current.url.as_str())
                .header(header::ACCEPT, "*/*")
                .header(header::ACCEPT_LANGUAGE, "en-US,en;q=0.9")
                .header(header::CACHE_CONTROL, "no-cache")
                .header(header::PRAGMA, "no-cache")
                .header("Priority", "i")
                .send(),
        )
        .await;

        let mut response = match response {
            Ok(Ok(response)) => response,
            Ok(Err(error)) => {
                if retry_or_refresh(
                    &mut transient,
                    &mut clean,
                    &mut session,
                    &mut failures,
                    profile.name,
                    &format!("network error ({error})"),
                    current.profile,
                    &mut next_profile,
                )
                .await
                {
                    continue;
                }
                return Err(format!(
                    "{}: network error ({error}) and no retries left: {}",
                    profile.name,
                    failures.join("; ")
                ));
            }
            Err(_) => {
                if retry_or_refresh(
                    &mut transient,
                    &mut clean,
                    &mut session,
                    &mut failures,
                    profile.name,
                    "request timed out",
                    current.profile,
                    &mut next_profile,
                )
                .await
                {
                    continue;
                }
                return Err(format!(
                    "{}: request timed out and no retries left: {}",
                    profile.name,
                    failures.join("; ")
                ));
            }
        };

        let status = response.status();
        if status == StatusCode::RANGE_NOT_SATISFIABLE
            && total.is_some_and(|total| position >= total)
        {
            return sink.check_delivered(position, current.itag, profile.name);
        }
        let range = response
            .headers()
            .get(header::CONTENT_RANGE)
            .and_then(|value| value.to_str().ok())
            .and_then(parse_content_range);
        let valid = status == StatusCode::PARTIAL_CONTENT
            && range
                .is_some_and(|(start, last, _)| start == position && last >= start && last <= end);
        if !valid {
            // 403/404/410, a wrong range, or a server that ignores Range:
            // the URL is no good, so ask the next client for a fresh one.
            failures.push(format!(
                "{}: HTTP {} on bytes {position}-{end}",
                profile.name,
                status.as_u16()
            ));
            session = None;
            clean = 0;
            transient = 0;
            next_profile = current.profile + 1;
            if next_profile >= PROFILES.len() {
                if position > 0 && wraps == 0 {
                    wraps += 1;
                    next_profile = 0;
                } else {
                    return Err(format!(
                        "YouTube refused the stream: {}",
                        failures.join("; ")
                    ));
                }
            }
            continue;
        }
        if let Some((_, _, Some(size))) = range {
            total = Some(size);
        }

        let mut broken = false;
        loop {
            match tokio::time::timeout(Duration::from_secs(30), response.chunk()).await {
                Ok(Ok(Some(bytes))) => {
                    if !sink.write(&bytes).await? {
                        // The consumer went away: the track was stopped.
                        return Ok(());
                    }
                    position += bytes.len() as u64;
                }
                Ok(Ok(None)) => break,
                Ok(Err(_)) | Err(_) => {
                    broken = true;
                    break;
                }
            }
        }
        if broken {
            // The connection dropped mid-chunk. Resume from the byte we got to.
            clean = 0;
            transient += 1;
            if transient > MAX_TRANSIENT_RETRIES {
                session = None;
                transient = 0;
                next_profile = current.profile + 1;
                if next_profile >= PROFILES.len() {
                    return Err(format!(
                        "the connection kept dropping: {}",
                        failures.join("; ")
                    ));
                }
            } else {
                tokio::time::sleep(backoff(transient)).await;
            }
            continue;
        }
        transient = 0;
        clean = clean.saturating_add(1);
    }
}

fn backoff(attempt: u32) -> Duration {
    (RECOVER_BASE_DELAY * 2u32.pow(attempt.saturating_sub(1))).min(MAX_RETRY_DELAY)
}

/// A request failed before any response. Retries the same URL a few times
/// with backoff, then moves to the next client. Returns false when out of options.
#[allow(clippy::too_many_arguments)]
async fn retry_or_refresh(
    transient: &mut u32,
    clean: &mut u32,
    session: &mut Option<Resolved>,
    failures: &mut Vec<String>,
    profile_name: &str,
    reason: &str,
    profile: usize,
    next_profile: &mut usize,
) -> bool {
    *clean = 0;
    *transient += 1;
    if *transient <= MAX_TRANSIENT_RETRIES {
        tokio::time::sleep(backoff(*transient)).await;
        return true;
    }
    failures.push(format!("{profile_name}: {reason}"));
    *transient = 0;
    *session = None;
    *next_profile = profile + 1;
    *next_profile < PROFILES.len()
}

/// Minimal streaming WebM reader that only extracts Opus packets.
///
/// YouTube's audio-only WebM is a flat Segment of Clusters holding
/// SimpleBlocks, one Opus packet each (no lacing). Everything that is not a
/// container on that path or a block is skipped without being buffered.
#[derive(Default)]
pub struct WebmOpus {
    buf: Vec<u8>,
    skip: u64,
}

const ID_SEGMENT: u32 = 0x1853_8067;
const ID_CLUSTER: u32 = 0x1F43_B675;
const ID_BLOCK_GROUP: u32 = 0xA0;
const ID_BLOCK: u32 = 0xA1;
const ID_SIMPLE_BLOCK: u32 = 0xA3;
const UNKNOWN_SIZE: u64 = u64::MAX;
const MAX_BLOCK: u64 = 1 << 20;

/// Reads an EBML variable length integer. `Ok(None)` means more bytes are needed.
fn read_vint(buf: &[u8], keep_marker: bool) -> Result<Option<(u64, usize)>, String> {
    let Some(&first) = buf.first() else {
        return Ok(None);
    };
    let length = first.leading_zeros() as usize + 1;
    if length > 8 {
        return Err("invalid EBML length marker".into());
    }
    if buf.len() < length {
        return Ok(None);
    }
    let mut value = if keep_marker {
        first as u64
    } else {
        (first as u64) & ((1u64 << (8 - length)) - 1)
    };
    let mut all_ones = (first as u64 | !((1u64 << (8 - length)) - 1) & 0xFF) == 0xFF;
    for byte in &buf[1..length] {
        value = (value << 8) | *byte as u64;
        all_ones &= *byte == 0xFF;
    }
    if !keep_marker && all_ones {
        value = UNKNOWN_SIZE;
    }
    Ok(Some((value, length)))
}

impl WebmOpus {
    /// Feeds more bytes and returns every Opus packet that is now complete.
    pub fn push(&mut self, data: &[u8]) -> Result<Vec<Vec<u8>>, String> {
        self.buf.extend_from_slice(data);
        let mut frames = Vec::new();
        let mut pos = 0usize;
        loop {
            if self.skip > 0 {
                let take = (self.buf.len() - pos).min(self.skip as usize);
                pos += take;
                self.skip -= take as u64;
                if self.skip > 0 {
                    break;
                }
            }
            let Some((id, id_len)) = read_vint(&self.buf[pos..], true)? else {
                break;
            };
            let Some((size, size_len)) = read_vint(&self.buf[pos + id_len..], false)? else {
                break;
            };
            let header = id_len + size_len;
            match id as u32 {
                ID_SEGMENT | ID_CLUSTER | ID_BLOCK_GROUP => pos += header,
                ID_SIMPLE_BLOCK | ID_BLOCK => {
                    if size == UNKNOWN_SIZE || size > MAX_BLOCK {
                        return Err("WebM block has an unusable size".into());
                    }
                    let total = header + size as usize;
                    if self.buf.len() - pos < total {
                        break;
                    }
                    let payload = &self.buf[pos + header..pos + total];
                    let (_, track_len) = read_vint(payload, false)?
                        .ok_or("WebM block is missing its track number")?;
                    if payload.len() < track_len + 3 {
                        return Err("WebM block is too short".into());
                    }
                    if (payload[track_len + 2] >> 1) & 0b11 != 0 {
                        return Err("WebM block uses lacing, which is not supported".into());
                    }
                    let frame = &payload[track_len + 3..];
                    if !frame.is_empty() {
                        frames.push(frame.to_vec());
                    }
                    pos += total;
                }
                _ => {
                    if size == UNKNOWN_SIZE {
                        return Err("WebM element of unknown size is not supported here".into());
                    }
                    pos += header;
                    self.skip = size;
                }
            }
        }
        self.buf.drain(..pos);
        Ok(frames)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn visitor_data_is_read_from_the_service_worker_payload() {
        let text = ")]}'\n[[\"yt.sw.adr\",1,[null,null,null,null,null,null,\"VISITOR123\"]],[\"other\",1,[]]]";
        assert_eq!(parse_visitor_data(text).as_deref(), Some("VISITOR123"));
        assert_eq!(parse_visitor_data("no newline"), None);
        assert_eq!(parse_visitor_data(")]}'\n[]"), None);
    }

    #[test]
    fn content_range_is_parsed() {
        assert_eq!(
            parse_content_range("bytes 0-65535/1234567"),
            Some((0, 65535, Some(1234567)))
        );
        assert_eq!(parse_content_range("bytes 10-20/*"), Some((10, 20, None)));
        assert_eq!(parse_content_range("garbage"), None);
    }

    #[test]
    fn format_picker_prefers_opus_and_skips_ciphered_formats() {
        let player = json!({"streamingData": {"adaptiveFormats": [
            {"itag": 140, "mimeType": "audio/mp4", "url": "https://a/140", "contentLength": "100"},
            {"itag": 251, "mimeType": "audio/webm; codecs=\"opus\"", "signatureCipher": "s=abc&url=x"},
            {"itag": 250, "mimeType": "audio/webm; codecs=\"opus\"", "url": "https://a/250", "contentLength": "200"},
            {"itag": 137, "mimeType": "video/mp4", "url": "https://a/137"}
        ]}});
        let (url, itag, length) = pick_audio_format(&player, None, false).unwrap();
        assert_eq!(
            (url.as_str(), itag, length),
            ("https://a/250", 250, Some(200))
        );
        // A refresh pinned to 140 must give back exactly 140.
        assert_eq!(pick_audio_format(&player, Some(140), false).unwrap().1, 140);
        assert!(pick_audio_format(&player, Some(251), false).is_none());
        assert!(pick_audio_format(&json!({}), None, false).is_none());
    }

    #[test]
    fn chunk_sizes_grow_only_after_clean_chunks() {
        for _ in 0..50 {
            assert!(chunk_size(0) <= START_CHUNK + START_CHUNK / 10);
            assert!(chunk_size(1) <= MAX_CHUNK + MAX_CHUNK / 10);
            assert!(chunk_size(CLEAN_TO_UNLOCK) > MAX_CHUNK);
            assert!(chunk_size(CLEAN_TO_UNLOCK) <= HEALTHY_CHUNK);
        }
    }

    #[test]
    fn opus_only_skips_aac() {
        let player = json!({"streamingData": {"adaptiveFormats": [
            {"itag": 140, "mimeType": "audio/mp4", "url": "https://a/140"}
        ]}});
        assert!(pick_audio_format(&player, None, true).is_none());
        assert_eq!(pick_audio_format(&player, None, false).unwrap().1, 140);
    }

    fn element(id: &[u8], payload: &[u8]) -> Vec<u8> {
        let mut out = id.to_vec();
        assert!(payload.len() < 127);
        out.push(0x80 | payload.len() as u8);
        out.extend_from_slice(payload);
        out
    }

    fn simple_block(frame: &[u8]) -> Vec<u8> {
        // track 1, timecode 0, flags 0x80 (keyframe, no lacing)
        let mut payload = vec![0x81, 0x00, 0x00, 0x80];
        payload.extend_from_slice(frame);
        element(&[0xA3], &payload)
    }

    fn sample_webm() -> Vec<u8> {
        let mut cluster = element(&[0xE7], &[0x00]); // Timecode
        cluster.extend(simple_block(&[0xFC, 1, 2, 3]));
        cluster.extend(simple_block(&[0xFC, 4, 5]));
        let mut file = element(&[0x1A, 0x45, 0xDF, 0xA3], b"webm-header"); // EBML header
                                                                           // Segment with unknown size
        file.extend_from_slice(&[
            0x18, 0x53, 0x80, 0x67, 0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
        ]);
        file.extend(element(&[0x16, 0x54, 0xAE, 0x6B], b"tracks-skipped"));
        file.extend(element(&[0x1F, 0x43, 0xB6, 0x75], &cluster));
        file
    }

    #[test]
    fn webm_demuxer_extracts_opus_packets() {
        let frames = WebmOpus::default().push(&sample_webm()).unwrap();
        assert_eq!(frames, vec![vec![0xFC, 1, 2, 3], vec![0xFC, 4, 5]]);
    }

    #[test]
    fn webm_demuxer_handles_bytes_arriving_one_at_a_time() {
        let mut demux = WebmOpus::default();
        let mut frames = Vec::new();
        for byte in sample_webm() {
            frames.extend(demux.push(&[byte]).unwrap());
        }
        assert_eq!(frames, vec![vec![0xFC, 1, 2, 3], vec![0xFC, 4, 5]]);
    }

    #[tokio::test]
    async fn seeking_skips_whole_packets_and_keeps_the_rest_untouched() {
        let (tx, mut rx) = mpsc::channel(8);
        // Each packet in the sample is 20 ms, so skipping 20 ms drops one.
        let mut sink = Sink::Opus {
            demux: WebmOpus::default(),
            frames: tx,
            sent: 0,
            skip_ms: 20.0,
        };
        assert!(sink.write(&sample_webm()).await.unwrap());
        drop(sink);
        assert_eq!(rx.recv().await, Some(vec![0xFC, 4, 5]));
        assert_eq!(rx.recv().await, None);
    }

    #[test]
    fn webm_demuxer_rejects_laced_blocks() {
        let mut payload = vec![0x81, 0x00, 0x00, 0x82]; // lacing bits set
        payload.extend_from_slice(&[1, 2, 3]);
        let data = element(&[0xA3], &payload);
        assert!(WebmOpus::default().push(&data).is_err());
    }

    #[test]
    fn cookie_header_keeps_only_youtube_and_google_cookies() {
        let text = [
            "# Netscape HTTP Cookie File",
            ".youtube.com\tTRUE\t/\tTRUE\t4102444800\tSID\tabc123",
            "#HttpOnly_.youtube.com\tTRUE\t/\tTRUE\t4102444800\t__Secure-1PSID\txyz",
            ".example.com\tTRUE\t/\tFALSE\t4102444800\tother\tnope",
            "malformed line",
            ".google.com\tTRUE\t/\tFALSE\t4102444800\tNID\t=nid;",
        ]
        .join("\n");
        assert_eq!(
            cookie_header_from_netscape(&text).as_deref(),
            Some("SID=abc123; __Secure-1PSID=xyz; NID==nid;")
        );
        assert_eq!(cookie_header_from_netscape("# only comments\n"), None);
        assert_eq!(cookie_header_from_netscape(""), None);
    }

    #[test]
    fn oauth_form_and_token_parsing() {
        assert_eq!(form_encode("a b+c/d=e&f"), "a%20b%2Bc%2Fd%3De%26f");
        assert_eq!(form_encode("1//token-_.~"), "1%2F%2Ftoken-_.~");
        assert_eq!(
            form_body(&[("grant_type", "refresh_token"), ("k", "v v")]),
            "grant_type=refresh_token&k=v%20v"
        );
        assert_eq!(
            parse_token_response(&json!({"access_token": "ya29.x", "expires_in": 3599})),
            Some(("ya29.x".to_string(), 3599))
        );
        assert_eq!(
            parse_token_response(&json!({"access_token": "ya29.x"})),
            Some(("ya29.x".to_string(), 3600))
        );
        assert_eq!(
            parse_token_response(&json!({"error": "invalid_grant"})),
            None
        );
        assert_eq!(parse_token_response(&json!({"access_token": ""})), None);
    }

    #[test]
    fn device_flow_poll_classification() {
        assert_eq!(
            classify_poll(&json!({"error": "authorization_pending"})),
            Poll::Pending
        );
        assert_eq!(
            classify_poll(&json!({"error": "slow_down"})),
            Poll::SlowDown
        );
        assert_eq!(
            classify_poll(&json!({"error": "access_denied"})),
            Poll::Failed("access_denied".to_string())
        );
        assert_eq!(
            classify_poll(&json!({"refresh_token": "1//abc", "access_token": "x"})),
            Poll::Done("1//abc".to_string())
        );
        assert!(matches!(classify_poll(&json!({})), Poll::Failed(_)));
    }

    #[test]
    fn oauth_auth_only_counts_real_refresh_tokens_and_never_describes_them() {
        let config = YoutubeConfig {
            tv_refresh_tokens: vec!["not-a-token".to_string(), "1//tv-secret".to_string()],
            android_vr_refresh_tokens: vec!["1//vr-secret".to_string()],
            ..YoutubeConfig::default()
        };
        let auth = YtAuth::from_config(&config);
        {
            let shared = auth.shared.read().unwrap();
            assert_eq!(shared.tv_tokens.len(), 1);
            assert_eq!(shared.android_vr_tokens.len(), 1);
        }
        assert!(auth.is_configured());
        let described = auth.describe().expect("auth should be described");
        assert!(described.contains("TV OAuth (1 token(s))"), "{described}");
        assert!(
            described.contains("AndroidVR OAuth (1 token(s))"),
            "{described}"
        );
        assert!(
            !described.contains("secret"),
            "token leaked into log text: {described}"
        );

        let bare = YtAuth::default();
        assert!(!bare.is_configured());
        assert_eq!(bare.describe(), None);
    }

    #[tokio::test]
    async fn adding_a_refresh_token_enables_auth_and_rejects_junk() {
        let auth = YtAuth::default();
        assert!(!auth.is_configured());
        assert!(!auth.add_refresh_token(OAuthKind::AndroidVr, "not-a-token").await);
        assert!(!auth.is_configured());
        assert!(auth.add_refresh_token(OAuthKind::AndroidVr, "1//fresh").await);
        assert!(!auth.add_refresh_token(OAuthKind::AndroidVr, "1//fresh").await);
        assert!(auth.is_configured());
        assert!(auth.oauth_configured());
        let described = auth.describe().expect("described");
        assert!(
            described.contains("AndroidVR OAuth (1 token(s))"),
            "{described}"
        );
        assert!(!described.contains("fresh"), "{described}");
    }

    #[tokio::test]
    async fn reload_updates_tokens_and_cookies_without_recreating_auth() {
        let mut config = YoutubeConfig {
            tv_refresh_tokens: vec!["1//one".into()],
            cookies: "SID=old".into(),
            ..YoutubeConfig::default()
        };
        let auth = YtAuth::from_config(&config);
        assert!(auth.oauth_configured());
        assert_eq!(auth.cookie().as_deref(), Some("SID=old"));
        config.tv_refresh_tokens = vec!["1//two".into(), "1//three".into()];
        config.cookies = "SID=new".into();
        config.proxies = vec!["http://127.0.0.1:9".into()];
        let summary = auth.reload(&config).await;
        assert!(summary.is_some());
        assert_eq!(auth.cookie().as_deref(), Some("SID=new"));
        let shared = auth.shared.read().unwrap();
        assert_eq!(shared.tv_tokens.len(), 2);
        assert!(shared.pool.has_proxies());
    }

    #[test]
    fn oauth_profiles_come_after_the_anonymous_ones() {
        assert_eq!(PROFILES.len(), 6);
        assert!(PROFILES[..4].iter().all(|profile| profile.oauth.is_none()));
        assert_eq!(PROFILES[4].oauth, Some(OAuthKind::AndroidVr));
        assert_eq!(PROFILES[5].oauth, Some(OAuthKind::Tv));
        assert_eq!(OAuthKind::parse("tv"), Some(OAuthKind::Tv));
        assert_eq!(OAuthKind::parse("Android-VR"), Some(OAuthKind::AndroidVr));
        assert_eq!(OAuthKind::parse("bogus"), None);
    }

    #[test]
    fn raw_cookie_config_wins_over_the_cookie_file() {
        let config = YoutubeConfig {
            cookies: "  SID=raw  ".to_string(),
            cookie_file: "/nonexistent/cookies.txt".to_string(),
            ..YoutubeConfig::default()
        };
        let auth = YtAuth::from_config(&config);
        assert_eq!(auth.cookie().as_deref(), Some("SID=raw"));
    }

    #[test]
    fn backoff_doubles_and_caps() {
        assert_eq!(backoff(1), Duration::from_secs(2));
        assert_eq!(backoff(2), Duration::from_secs(4));
        assert_eq!(backoff(3), Duration::from_secs(8));
        assert_eq!(backoff(9), Duration::from_secs(8));
    }
}
