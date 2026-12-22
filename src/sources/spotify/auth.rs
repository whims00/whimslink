// whimslink/src/sources/spotify/auth.rs
//
// Spotify authentication providers, in priority order:
//
//   1. Official client-credentials (only when both client id and secret exist)
//   2. Native anonymous web-player TOTP (the default; no account required)
//   3. External token service (strictly opt-in)
//
// Tokens are cached in a shared structure and refreshed automatically. No
// access token is ever formatted into a log line or an error message.

use crate::config::SpotifyConfig;
use hmac::{Hmac, Mac};
use reqwest::{Client, Response, StatusCode, Url};
use serde::Deserialize;
use serde_json::Value;
use sha1::Sha1;
use std::{
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::{sync::Mutex, time::sleep};
use tracing::{debug, warn};

const OFFICIAL_TOKEN_URL: &str = "https://accounts.spotify.com/api/token";
const OPEN_SPOTIFY_TOKEN_URL: &str = "https://open.spotify.com/api/token";
const SERVER_TIME_URL: &str = "https://open.spotify.com/api/server-time";
const SECRETS_URL: &str =
    "https://raw.githubusercontent.com/xyloflake/spot-secrets-go/refs/heads/main/secrets/secretDict.json";

const WEB_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 \
     (KHTML, like Gecko) Chrome/146.0.0.0 Safari/537.36";

const MAX_REQUEST_ATTEMPTS: usize = 3;
const MAX_RETRY_DELAY: Duration = Duration::from_secs(5);
const TOKEN_REFRESH_MARGIN: Duration = Duration::from_secs(60);
const MAX_TOKEN_LIFETIME: Duration = Duration::from_secs(24 * 60 * 60);
const SECRET_REFRESH_INTERVAL: Duration = Duration::from_secs(60 * 60);

/// Number of possible providers; used as an upper bound for fallback loops.
pub const PROVIDER_COUNT: usize = 3;

/// NodeLink's built-in, obfuscated TOTP secrets. They act as the bootstrap
/// material so anonymous authentication works with no configuration at all.
const EMBEDDED_SECRETS: [(&str, &str); 3] = [
    (",7/*F(\"rLJ2oxaKL^f+E1xvP@N", "61"),
    ("OmE{ZA.J^\":0FG\\Uz?[@WW", "60"),
    ("{iOFn;4}<1PFYKPV?5{%u14]M>/V0hDH", "59"),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Provider {
    Official,
    Anonymous,
    External,
}

impl Provider {
    pub fn label(self) -> &'static str {
        match self {
            Provider::Official => "official client credentials",
            Provider::Anonymous => "native anonymous",
            Provider::External => "external token service",
        }
    }
}

/// Configuration as seen by the auth layer. Empty credentials are valid: they
/// simply mean the official provider is not part of the priority chain.
#[derive(Clone)]
pub struct AuthSettings {
    pub client_id: String,
    pub client_secret: String,
    pub external_enabled: bool,
    pub external_url: String,
}

impl AuthSettings {
    pub fn from_config(config: &SpotifyConfig) -> Self {
        Self {
            client_id: config.client_id.trim().to_string(),
            client_secret: config.client_secret.trim().to_string(),
            external_enabled: config.external_auth_enabled,
            external_url: config.external_auth_url.trim().to_string(),
        }
    }

    pub fn providers(&self) -> Vec<Provider> {
        let mut providers = Vec::with_capacity(PROVIDER_COUNT);
        if !self.client_id.is_empty() && !self.client_secret.is_empty() {
            providers.push(Provider::Official);
        }
        // Anonymous native auth never requires credentials and is always tried.
        providers.push(Provider::Anonymous);
        if self.external_enabled && !self.external_url.is_empty() {
            providers.push(Provider::External);
        }
        providers
    }

    pub fn summary(&self) -> String {
        let mut parts = Vec::new();
        if !self.client_id.is_empty() && !self.client_secret.is_empty() {
            parts.push("official");
        }
        parts.push("native");
        if self.external_enabled && !self.external_url.is_empty() {
            parts.push("external");
        }
        parts.join(" -> ")
    }
}

/// A short-lived Spotify bearer token plus the provider that produced it.
///
/// Deliberately does not implement `Debug`/`Display`: that makes accidental
/// token logging through `{:?}` formatting impossible.
#[derive(Clone)]
pub struct CachedToken {
    pub access_token: String,
    pub provider: Provider,
    expires_at: Instant,
}

impl CachedToken {
    fn is_valid(&self) -> bool {
        self.expires_at > Instant::now()
    }
}

#[derive(Clone)]
struct NativeSecret {
    key: Vec<u8>,
    version: String,
}

#[derive(Default)]
struct AuthState {
    cached: Option<CachedToken>,
    preferred_secret: Option<NativeSecret>,
    remote_secret: Option<(NativeSecret, Instant)>,
}

#[derive(Clone)]
pub struct SpotifyAuth {
    inner: Arc<AuthInner>,
}

struct AuthInner {
    client: Client,
    settings: AuthSettings,
    state: Mutex<AuthState>,
    refresh: Mutex<()>,
}

impl SpotifyAuth {
    #[cfg(test)]
    pub fn new(settings: AuthSettings) -> Result<Self, reqwest::Error> {
        let client = crate::http::client(Duration::from_secs(15), false);
        Ok(Self::new_with_client(settings, client))
    }

    pub fn new_with_client(settings: AuthSettings, client: Client) -> Self {
        Self {
            inner: Arc::new(AuthInner {
                client,
                settings,
                state: Mutex::new(AuthState::default()),
                refresh: Mutex::new(()),
            }),
        }
    }

    /// Returns a valid token from the highest-priority provider that is not in
    /// `exclude`. Concurrent refreshes are serialised so one token request is
    /// shared by every caller waiting at the same time.
    pub async fn token(&self, exclude: &[Provider]) -> Result<CachedToken, String> {
        {
            let state = self.inner.state.lock().await;
            if let Some(token) = state.cached.as_ref() {
                if token.is_valid() && !exclude.contains(&token.provider) {
                    return Ok(token.clone());
                }
            }
        }

        let _refresh = self.inner.refresh.lock().await;

        {
            let state = self.inner.state.lock().await;
            if let Some(token) = state.cached.as_ref() {
                if token.is_valid() && !exclude.contains(&token.provider) {
                    return Ok(token.clone());
                }
            }
        }

        let token = self.refresh_token(exclude).await?;
        self.inner.state.lock().await.cached = Some(token.clone());
        Ok(token)
    }

    /// Drops a token that a request reported as unauthorised. The next call to
    /// `token` will renew it (or move on to the next provider).
    pub async fn invalidate(&self, used: &CachedToken) {
        let mut state = self.inner.state.lock().await;
        if state
            .cached
            .as_ref()
            .is_some_and(|cached| cached.access_token == used.access_token)
        {
            state.cached = None;
        }
    }

    async fn refresh_token(&self, exclude: &[Provider]) -> Result<CachedToken, String> {
        let mut failures = Vec::new();
        let mut attempted = 0usize;

        for provider in self.inner.settings.providers() {
            if exclude.contains(&provider) {
                continue;
            }
            attempted += 1;

            let result = match provider {
                Provider::Official => self.official_token().await,
                Provider::Anonymous => self.native_token().await,
                Provider::External => self.external_token().await,
            };

            match result {
                Ok((access_token, lifetime)) if !access_token.trim().is_empty() => {
                    debug!(
                        tag = "spotify-auth",
                        provider = provider.label(),
                        "Acquired Spotify access token."
                    );
                    return Ok(CachedToken {
                        access_token,
                        provider,
                        expires_at: Instant::now() + cache_lifetime(lifetime),
                    });
                }
                Ok(_) => failures.push(format!(
                    "{}: provider returned an empty access token",
                    provider.label()
                )),
                Err(error) => {
                    warn!(
                        tag = "spotify-auth",
                        provider = provider.label(),
                        "Spotify authentication failed: {error}"
                    );
                    failures.push(format!("{}: {error}", provider.label()));
                }
            }
        }

        if attempted == 0 {
            return Err("No more Spotify authentication providers are available.".into());
        }
        Err(format!(
            "All available Spotify authentication providers failed. {}",
            failures.join("; ")
        ))
    }

    /// Official Spotify client-credentials flow.
    async fn official_token(&self) -> Result<(String, Duration), String> {
        let client_id = self.inner.settings.client_id.as_str();
        let client_secret = self.inner.settings.client_secret.as_str();
        if client_id.is_empty() || client_secret.is_empty() {
            return Err("both client_id and client_secret are required".into());
        }

        for attempt in 0..MAX_REQUEST_ATTEMPTS {
            let response = self
                .inner
                .client
                .post(OFFICIAL_TOKEN_URL)
                .basic_auth(client_id, Some(client_secret))
                .header(reqwest::header::ACCEPT, "application/json")
                .form(&[("grant_type", "client_credentials")])
                .send()
                .await;

            let response = match response {
                Ok(response) => response,
                Err(error) if attempt + 1 < MAX_REQUEST_ATTEMPTS => {
                    debug!(
                        tag = "spotify-auth",
                        "Official token request failed, retrying: {error}"
                    );
                    sleep(retry_delay(None, attempt)).await;
                    continue;
                }
                Err(error) => {
                    return Err(format!(
                        "could not reach Spotify's official token endpoint: {error}"
                    ));
                }
            };

            let status = response.status();
            if status.is_success() {
                let token: OfficialTokenResponse = response.json().await.map_err(|error| {
                    format!("Spotify returned invalid official token JSON: {error}")
                })?;
                let access_token = token
                    .access_token
                    .filter(|value| !value.trim().is_empty())
                    .ok_or_else(|| {
                        "Spotify's official token response did not contain access_token".to_string()
                    })?;
                let expires_in = token.expires_in.unwrap_or(3600).max(1);
                return Ok((access_token, Duration::from_secs(expires_in)));
            }

            if is_retryable(status) && attempt + 1 < MAX_REQUEST_ATTEMPTS {
                let delay = retry_delay(
                    response.headers().get(reqwest::header::RETRY_AFTER),
                    attempt,
                );
                drop(response);
                sleep(delay).await;
                continue;
            }

            let detail = response_detail(response).await;
            return Err(format!(
                "official token request failed with HTTP {status}{detail}"
            ));
        }

        Err("official token request exhausted its retries".into())
    }

    /// Native anonymous web-player flow: obtain Spotify server time, generate
    /// the short- and long-lived TOTP values, then exchange them for a token.
    async fn native_token(&self) -> Result<(String, Duration), String> {
        let server_time_ms = self.server_time().await;
        let mut tried_versions = Vec::new();
        let mut failures = Vec::new();

        for secret in self.native_candidates().await {
            tried_versions.push(secret.version.clone());
            match self.request_native_token(&secret, server_time_ms).await {
                Ok(token) => {
                    self.remember_secret(secret).await;
                    return Ok(token);
                }
                Err(error) => failures.push(format!("TOTP v{}: {error}", secret.version)),
            }
        }

        // The embedded bootstrap secrets are tried first. Only fetch the remote
        // dictionary when they are rejected, which keeps normal startups offline
        // apart from Spotify itself.
        match self.remote_secret().await {
            Ok(secret) if !tried_versions.contains(&secret.version) => {
                match self.request_native_token(&secret, server_time_ms).await {
                    Ok(token) => {
                        self.remember_secret(secret).await;
                        return Ok(token);
                    }
                    Err(error) => failures.push(format!("TOTP v{}: {error}", secret.version)),
                }
            }
            Ok(_) => {}
            Err(error) => failures.push(format!("remote TOTP secret: {error}")),
        }

        Err(format!(
            "native anonymous token request failed. {}",
            failures.join("; ")
        ))
    }

    async fn native_candidates(&self) -> Vec<NativeSecret> {
        let preferred = self.inner.state.lock().await.preferred_secret.clone();
        let mut candidates = Vec::with_capacity(EMBEDDED_SECRETS.len() + 1);
        if let Some(secret) = preferred {
            candidates.push(secret);
        }
        for (encoded, version) in EMBEDDED_SECRETS {
            if candidates
                .iter()
                .any(|candidate| candidate.version == version)
            {
                continue;
            }
            candidates.push(NativeSecret {
                key: decode_secret(encoded),
                version: version.into(),
            });
        }
        candidates
    }

    async fn remember_secret(&self, secret: NativeSecret) {
        self.inner.state.lock().await.preferred_secret = Some(secret);
    }

    async fn remote_secret(&self) -> Result<NativeSecret, String> {
        {
            let state = self.inner.state.lock().await;
            if let Some((secret, fetched_at)) = state.remote_secret.as_ref() {
                if fetched_at.elapsed() < SECRET_REFRESH_INTERVAL {
                    return Ok(secret.clone());
                }
            }
        }

        let secret = self.fetch_remote_secret().await?;
        self.inner.state.lock().await.remote_secret = Some((secret.clone(), Instant::now()));
        Ok(secret)
    }

    async fn fetch_remote_secret(&self) -> Result<NativeSecret, String> {
        let response = self
            .inner
            .client
            .get(SECRETS_URL)
            .header(reqwest::header::ACCEPT, "application/json")
            .header(reqwest::header::USER_AGENT, WEB_USER_AGENT)
            .send()
            .await
            .map_err(|error| format!("could not fetch the TOTP secret dictionary: {error}"))?;
        if !response.status().is_success() {
            return Err(format!(
                "TOTP secret dictionary returned HTTP {}",
                response.status()
            ));
        }
        let value: Value = response
            .json()
            .await
            .map_err(|error| format!("TOTP secret dictionary was not valid JSON: {error}"))?;
        let object = value
            .as_object()
            .ok_or_else(|| "TOTP secret dictionary was not a JSON object".to_string())?;
        let (version, entries) = object
            .iter()
            .filter_map(|(key, value)| key.parse::<u64>().ok().map(|number| (number, key, value)))
            .max_by_key(|(number, _, _)| *number)
            .map(|(_, key, value)| (key.clone(), value.clone()))
            .ok_or_else(|| {
                "TOTP secret dictionary did not contain a numeric version".to_string()
            })?;
        let values: Vec<i64> = serde_json::from_value(entries)
            .map_err(|error| format!("TOTP secret v{version} was malformed: {error}"))?;
        if values.is_empty() {
            return Err(format!("TOTP secret v{version} was empty"));
        }
        Ok(NativeSecret {
            key: decode_secret_numbers(&values),
            version,
        })
    }

    async fn request_native_token(
        &self,
        secret: &NativeSecret,
        server_time_ms: u64,
    ) -> Result<(String, Duration), String> {
        let totp_local = generate_totp(&secret.key, server_time_ms, 30);
        let mut url = Url::parse(OPEN_SPOTIFY_TOKEN_URL)
            .map_err(|error| format!("invalid Spotify token URL: {error}"))?;
        {
            let mut query = url.query_pairs_mut();
            query.append_pair("reason", "init");
            query.append_pair("productType", "web-player");
            query.append_pair("totp", &totp_local);
            query.append_pair("totpServer", &totp_local);
            query.append_pair("totpVer", &secret.version);
        }

        for attempt in 0..MAX_REQUEST_ATTEMPTS {
            let response = self
                .inner
                .client
                .get(url.clone())
                .header(reqwest::header::USER_AGENT, WEB_USER_AGENT)
                .header(reqwest::header::ORIGIN, "https://open.spotify.com")
                .header(reqwest::header::REFERER, "https://open.spotify.com/")
                .header(reqwest::header::ACCEPT, "application/json")
                .send()
                .await;

            let response = match response {
                Ok(response) => response,
                Err(error) if attempt + 1 < MAX_REQUEST_ATTEMPTS => {
                    debug!(
                        tag = "spotify-auth",
                        "Native token request failed, retrying: {error}"
                    );
                    sleep(retry_delay(None, attempt)).await;
                    continue;
                }
                Err(error) => {
                    return Err(format!(
                        "could not reach Spotify's web-player token endpoint: {error}"
                    ));
                }
            };

            let status = response.status();
            if status.is_success() {
                let NativeTokenResponse {
                    access_token,
                    access_token_expiration_timestamp_ms,
                    is_anonymous,
                } = response.json().await.map_err(|error| {
                    format!("Spotify returned invalid native token JSON: {error}")
                })?;
                let access_token = access_token
                    .filter(|value| !value.trim().is_empty())
                    .ok_or_else(|| {
                        "Spotify's native token response did not contain accessToken".to_string()
                    })?;
                debug!(
                    tag = "spotify-auth",
                    anonymous = ?is_anonymous,
                    "Native anonymous token granted."
                );
                let lifetime = access_token_expiration_timestamp_ms
                    .map(epoch_lifetime)
                    .unwrap_or(Duration::from_secs(3600));
                return Ok((access_token, lifetime));
            }

            if is_retryable(status) && attempt + 1 < MAX_REQUEST_ATTEMPTS {
                let delay = retry_delay(
                    response.headers().get(reqwest::header::RETRY_AFTER),
                    attempt,
                );
                drop(response);
                sleep(delay).await;
                continue;
            }

            let detail = response_detail(response).await;
            return Err(format!(
                "Spotify's web-player token endpoint returned HTTP {status}{detail}"
            ));
        }

        Err("native token request exhausted its retries".into())
    }

    async fn server_time(&self) -> u64 {
        let response = self
            .inner
            .client
            .get(SERVER_TIME_URL)
            .header(reqwest::header::USER_AGENT, WEB_USER_AGENT)
            .header(reqwest::header::ACCEPT, "application/json")
            .send()
            .await;

        let response = match response {
            Ok(response) if response.status().is_success() => response,
            Ok(response) => {
                debug!(
                    tag = "spotify-auth",
                    "Spotify server-time endpoint returned HTTP {}.",
                    response.status()
                );
                return now_unix_millis();
            }
            Err(error) => {
                debug!(
                    tag = "spotify-auth",
                    "Could not reach Spotify server time, using local time: {error}"
                );
                return now_unix_millis();
            }
        };

        match response.json::<Value>().await {
            Ok(value) => value
                .get("serverTime")
                .and_then(Value::as_f64)
                .filter(|seconds| seconds.is_finite() && *seconds > 0.0)
                .map(|seconds| (seconds * 1000.0) as u64)
                .unwrap_or_else(now_unix_millis),
            Err(error) => {
                debug!(
                    tag = "spotify-auth",
                    "Spotify server-time response was invalid, using local time: {error}"
                );
                now_unix_millis()
            }
        }
    }

    /// Optional external token service. It is never used unless explicitly
    /// enabled, and it is always the last item in the priority order.
    async fn external_token(&self) -> Result<(String, Duration), String> {
        if !self.inner.settings.external_enabled {
            return Err("external token service is disabled".into());
        }
        let url = parse_external_url(&self.inner.settings.external_url)?;

        for attempt in 0..MAX_REQUEST_ATTEMPTS {
            let response = self
                .inner
                .client
                .get(url.clone())
                .header(reqwest::header::ACCEPT, "application/json")
                .header(reqwest::header::USER_AGENT, WEB_USER_AGENT)
                .send()
                .await;

            let response = match response {
                Ok(response) => response,
                Err(error) if attempt + 1 < MAX_REQUEST_ATTEMPTS => {
                    debug!(
                        tag = "spotify-auth",
                        "External token request failed, retrying: {error}"
                    );
                    sleep(retry_delay(None, attempt)).await;
                    continue;
                }
                Err(error) => {
                    return Err(format!(
                        "could not reach the external token service: {error}"
                    ));
                }
            };

            let status = response.status();
            if status.is_success() {
                let token: ExternalTokenResponse = response.json().await.map_err(|error| {
                    format!("external token service returned invalid JSON: {error}")
                })?;
                let access_token = token
                    .access_token
                    .filter(|value| !value.trim().is_empty())
                    .ok_or_else(|| {
                        "external token service response did not contain an access token"
                            .to_string()
                    })?;
                let lifetime = token
                    .access_token_expiration_timestamp_ms
                    .map(epoch_lifetime)
                    .or_else(|| {
                        token
                            .expires_in
                            .map(|seconds| Duration::from_secs(seconds.max(1)))
                    })
                    .unwrap_or(Duration::from_secs(3600));
                return Ok((access_token, lifetime));
            }

            if is_retryable(status) && attempt + 1 < MAX_REQUEST_ATTEMPTS {
                let delay = retry_delay(
                    response.headers().get(reqwest::header::RETRY_AFTER),
                    attempt,
                );
                drop(response);
                sleep(delay).await;
                continue;
            }

            let detail = response_detail(response).await;
            return Err(format!(
                "external token service returned HTTP {status}{detail}"
            ));
        }

        Err("external token request exhausted its retries".into())
    }
}

/// Applies the refresh margin and sane lifetime bounds to a raw token lifetime.
fn cache_lifetime(raw: Duration) -> Duration {
    let raw = raw.min(MAX_TOKEN_LIFETIME + TOKEN_REFRESH_MARGIN);
    let lifetime = if raw > TOKEN_REFRESH_MARGIN {
        raw - TOKEN_REFRESH_MARGIN
    } else {
        raw
    };
    lifetime.max(Duration::from_secs(1))
}

fn is_retryable(status: StatusCode) -> bool {
    status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error()
}

fn retry_delay(retry_after: Option<&reqwest::header::HeaderValue>, attempt: usize) -> Duration {
    let seconds = retry_after
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
        .map(Duration::from_secs)
        .unwrap_or_else(|| Duration::from_millis(250 * (1u64 << attempt.min(4))));
    seconds.min(MAX_RETRY_DELAY)
}

/// Pulls a human-readable error out of a token-endpoint response without ever
/// including credentials.
async fn response_detail(response: Response) -> String {
    let body = response.text().await.unwrap_or_default();
    if body.trim().is_empty() {
        return String::new();
    }
    let detail = serde_json::from_str::<Value>(&body)
        .ok()
        .and_then(|value| {
            value
                .get("error_description")
                .and_then(Value::as_str)
                .or_else(|| value.get("error").and_then(Value::as_str))
                .or_else(|| value.pointer("/error/message").and_then(Value::as_str))
                .map(str::to_string)
        })
        .unwrap_or_else(|| {
            body.chars()
                .map(|character| {
                    if character.is_control() {
                        ' '
                    } else {
                        character
                    }
                })
                .take(300)
                .collect()
        });
    format!(": {detail}")
}

fn now_unix_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or_default()
}

fn epoch_lifetime(expires_at_ms: u64) -> Duration {
    Duration::from_millis(expires_at_ms.saturating_sub(now_unix_millis()).max(1_000))
}

/// Spotify's obfuscated bootstrap secret: XOR each byte with `(index % 33) + 9`,
/// then concatenate the decimal representations of the resulting byte values.
fn decode_secret(encoded: &str) -> Vec<u8> {
    decode_secret_numbers(&encoded.bytes().map(i64::from).collect::<Vec<_>>())
}

fn decode_secret_numbers(values: &[i64]) -> Vec<u8> {
    let mut joined = String::with_capacity(values.len() * 2);
    for (index, value) in values.iter().enumerate() {
        let decoded = value ^ (((index % 33) + 9) as i64);
        joined.push_str(&decoded.to_string());
    }
    joined.into_bytes()
}

/// RFC 6238 TOTP using HMAC-SHA1, rendered as six digits like NodeLink.
fn generate_totp(secret: &[u8], timestamp_ms: u64, step: u64) -> String {
    let counter = timestamp_ms / 1000 / step.max(1);
    let mut mac =
        <Hmac<Sha1> as Mac>::new_from_slice(secret).expect("HMAC accepts keys of any length");
    mac.update(&counter.to_be_bytes());
    let digest = mac.finalize().into_bytes();
    let offset = (digest[digest.len() - 1] & 0x0f) as usize;
    let binary = (u32::from(digest[offset] & 0x7f) << 24)
        | (u32::from(digest[offset + 1]) << 16)
        | (u32::from(digest[offset + 2]) << 8)
        | u32::from(digest[offset + 3]);
    format!("{:06}", binary % 1_000_000)
}

/// The default external endpoint is plain HTTP, so both schemes are accepted
/// here. The URL is administrator-controlled, never built from user input.
pub fn parse_external_url(value: &str) -> Result<Url, String> {
    let value = value.trim();
    if value.is_empty() {
        return Err("external token service URL is empty".into());
    }
    let url = Url::parse(value)
        .map_err(|error| format!("external token service URL is invalid: {error}"))?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return Err("external token service URL must use HTTP or HTTPS.".into());
    }
    Ok(url)
}

#[derive(Deserialize)]
struct OfficialTokenResponse {
    access_token: Option<String>,
    expires_in: Option<u64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct NativeTokenResponse {
    access_token: Option<String>,
    access_token_expiration_timestamp_ms: Option<u64>,
    is_anonymous: Option<bool>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ExternalTokenResponse {
    #[serde(alias = "access_token")]
    access_token: Option<String>,
    access_token_expiration_timestamp_ms: Option<u64>,
    #[serde(alias = "expires_in")]
    expires_in: Option<u64>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(client_id: &str, client_secret: &str, external: bool) -> AuthSettings {
        AuthSettings {
            client_id: client_id.into(),
            client_secret: client_secret.into(),
            external_enabled: external,
            external_url: "http://get.1lucas1apk.fun/spotify/gettoken".into(),
        }
    }

    #[test]
    fn official_auth_requires_both_credentials() {
        assert_eq!(
            settings("", "", false).providers(),
            vec![Provider::Anonymous]
        );
        assert_eq!(
            settings("id", "", false).providers(),
            vec![Provider::Anonymous]
        );
        assert_eq!(
            settings("", "secret", false).providers(),
            vec![Provider::Anonymous]
        );
        assert_eq!(
            settings("id", "secret", false).providers(),
            vec![Provider::Official, Provider::Anonymous]
        );
    }

    #[test]
    fn external_provider_is_opt_in_and_always_last() {
        assert_eq!(
            settings("id", "secret", true).providers(),
            vec![Provider::Official, Provider::Anonymous, Provider::External]
        );
        assert_eq!(
            settings("", "", true).providers(),
            vec![Provider::Anonymous, Provider::External]
        );
    }

    #[test]
    fn totp_matches_rfc6238_sha1_vector() {
        // RFC 6238 appendix B, truncated to six digits.
        assert_eq!(generate_totp(b"12345678901234567890", 59_000, 30), "287082");
    }

    #[test]
    fn node_link_embedded_secret_decodes_and_generates_known_codes() {
        let secret = decode_secret(EMBEDDED_SECRETS[0].0);
        assert_eq!(
            String::from_utf8_lossy(&secret),
            "376136387538459893883312310911992847112448894410210511297108"
        );
        assert_eq!(generate_totp(&secret, 1_700_000_000_000, 30), "371599");
        assert_eq!(generate_totp(&secret, 1_700_000_000_000, 900), "477956");
    }

    #[test]
    fn external_url_accepts_the_default_http_endpoint() {
        assert!(parse_external_url("http://get.1lucas1apk.fun/spotify/gettoken").is_ok());
        assert!(parse_external_url("https://auth.example/token").is_ok());
        assert!(parse_external_url("file:///etc/passwd").is_err());
        assert!(parse_external_url("not a url").is_err());
        assert!(parse_external_url("").is_err());
    }

    #[test]
    fn token_lifetimes_keep_a_refresh_margin() {
        assert_eq!(
            cache_lifetime(Duration::from_secs(3600)),
            Duration::from_secs(3540)
        );
        assert_eq!(
            cache_lifetime(Duration::from_secs(10)),
            Duration::from_secs(10)
        );
        assert_eq!(cache_lifetime(Duration::ZERO), Duration::from_secs(1));
    }

    #[tokio::test]
    #[ignore = "hits the live Spotify and external token endpoints"]
    async fn live_tokens_prefer_anonymous_and_fall_back_safely() {
        let auth = SpotifyAuth::new(settings("", "", true)).unwrap();
        let token = auth.token(&[]).await.unwrap();
        assert_eq!(token.provider, Provider::Anonymous);
        assert!(token.is_valid());

        // With anonymous excluded the chain reaches the (currently unreachable)
        // external service. It must return an error rather than panic or leak a
        // token into the message.
        let error = match auth.token(&[Provider::Anonymous]).await {
            Ok(_) => panic!("external provider unexpectedly succeeded"),
            Err(error) => error,
        };
        assert!(error.contains("external token service"));
        assert!(!error.contains("Bearer"));
    }
}
