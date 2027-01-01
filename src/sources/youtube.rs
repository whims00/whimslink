// whimslink/src/sources/youtube.rs
//
// Turns Spotify metadata into playable YouTube audio.
//
// Resolution is lazy by default (matching NodeLink): `loadtracks` answers from
// Spotify metadata right away and this module is only asked for audio when a
// track is actually played or prefetched. Results are cached by ISRC (or a
// normalised title/artist/duration key) and concurrent requests for the same
// track share one upstream lookup.

use crate::{
    cache::{backoff, BreakerPermit, CacheStats, CircuitBreaker, SingleFlight, TtlCache},
    config::{CacheConfig, ResolveConfig, YoutubeConfig},
    sources::track::Track,
    ytstream::YtAuth,
};
use reqwest::{header, StatusCode};
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::sync::Semaphore;
use tracing::{debug, info};

pub mod load;

const SEARCH_URL: &str = "https://www.youtube.com/youtubei/v1/search?prettyPrint=false";
const MUSIC_SEARCH_URL: &str = "https://music.youtube.com/youtubei/v1/search?prettyPrint=false";
const WEB_CLIENT_VERSION: &str = "2.20240101.00.00";
const MUSIC_CLIENT_VERSION: &str = "1.20240101.01.00";
/// YouTube Music "songs" filter. Structured rows include artist and duration,
/// which makes matching both faster and more accurate than raw video search.
const MUSIC_SONGS_PARAMS: &str = "EgWKAQIIAWoKEAkQBRAKEAMQBA==";
const MAX_RETRY_DELAY_MS: u64 = 4_000;

/// Browser user agent sent on search requests and echoed in the InnerTube
/// client context. YouTube rejects bot-like requests that carry no user
/// agent or no `userAgent` context field.
pub(crate) const SEARCH_USER_AGENT: &str =
    "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.0 Safari/605.1.1";

/// Words that describe a YouTube upload, not the recording. Removed before
/// comparing titles so "(Official Video)" does not dilute a perfect match.
const TITLE_NOISE: &[&str] = &[
    "official",
    "video",
    "audio",
    "lyric",
    "lyrics",
    "visualizer",
    "visualiser",
    "mv",
    "m",
    "v",
    "hd",
    "hq",
    "4k",
    "8k",
    "remaster",
    "remastered",
    "topic",
    "explicit",
    "clean",
    "full",
    "song",
    "new",
    "hits",
];

const VARIANT_REMIX: u16 = 1 << 0;
const VARIANT_LIVE: u16 = 1 << 1;
const VARIANT_INSTRUMENTAL: u16 = 1 << 2;
const VARIANT_KARAOKE: u16 = 1 << 3;
const VARIANT_COVER: u16 = 1 << 4;
const VARIANT_SPEED: u16 = 1 << 5;
const VARIANT_ACOUSTIC: u16 = 1 << 6;

#[derive(Clone)]
pub struct YoutubeSource {
    enabled: bool,
    searches: Arc<Semaphore>,
    cache: Arc<TtlCache<Arc<Track>>>,
    misses: Arc<TtlCache<Arc<str>>>,
    flights: Arc<SingleFlight<Arc<Track>>>,
    breaker: Arc<CircuitBreaker>,
    /// YouTube session auth for playback (OAuth refresh tokens, cookies).
    /// Built once from config and shared with the native streamer.
    auth: Arc<YtAuth>,
    attempts: usize,
    disk: Option<String>,
    resolved: Arc<AtomicU64>,
    failed: Arc<AtomicU64>,
    negative_ttl: Duration,
}

impl YoutubeSource {
    pub fn new(config: &YoutubeConfig, resolve: &ResolveConfig, cache: &CacheConfig) -> Self {
        let enabled = config.enabled;
        let track_cache = Arc::new(TtlCache::new(
            cache.enabled,
            Duration::from_secs(cache.track_ttl_seconds.max(1)),
            cache.max_entries,
        ));
        let source = Self {
            enabled,
            searches: Arc::new(Semaphore::new(resolve.concurrency.max(1))),
            cache: track_cache,
            misses: Arc::new(TtlCache::new(
                cache.enabled,
                Duration::from_secs(resolve.negative_ttl_seconds.max(1)),
                cache.max_entries,
            )),
            flights: Arc::new(SingleFlight::new()),
            breaker: Arc::new(CircuitBreaker::new(
                resolve.breaker_threshold,
                Duration::from_secs(resolve.breaker_cooldown_seconds.max(1)),
            )),
            auth: Arc::new(YtAuth::from_config(config)),
            attempts: resolve.request_attempts.max(1),
            disk: cache.disk.then(|| cache.disk_path.clone()),
            resolved: Arc::new(AtomicU64::new(0)),
            failed: Arc::new(AtomicU64::new(0)),
            negative_ttl: Duration::from_secs(resolve.negative_ttl_seconds.max(1)),
        };
        source.restore_disk_cache();
        source
    }

    /// Session auth shared with the native YouTube streamer.
    pub fn auth(&self) -> &Arc<YtAuth> {
        &self.auth
    }

    pub async fn resolve_spotify_track(&self, track: &Track) -> Result<Arc<Track>, String> {
        if !self.enabled {
            return Err(
                "Spotify metadata was found, but YouTube audio resolution is disabled.".into(),
            );
        }

        let key = resolution_key(track);
        if let Some(hit) = self.cache.get(&key) {
            return Ok(hit);
        }
        if let Some(reason) = self.misses.get(&key) {
            return Err(reason.to_string());
        }

        let this = self.clone();
        let flight_key = key.clone();
        let source = track.clone();
        let outcome = self
            .flights
            .run(key.clone(), move || async move {
                if let Some(hit) = this.cache.get(&flight_key) {
                    return Ok(hit);
                }
                match this.resolve_uncached(&source).await {
                    Ok(track) => {
                        let track = Arc::new(track);
                        this.cache.insert(flight_key.clone(), track.clone());
                        this.resolved.fetch_add(1, Ordering::Relaxed);
                        Ok(track)
                    }
                    Err(Failure::NoMatch(reason)) => {
                        this.misses
                            .insert(flight_key.clone(), Arc::from(reason.as_str()));
                        this.failed.fetch_add(1, Ordering::Relaxed);
                        Err(reason)
                    }
                    Err(Failure::Upstream(reason)) => {
                        this.failed.fetch_add(1, Ordering::Relaxed);
                        Err(reason)
                    }
                }
            })
            .await;
        outcome
    }

    pub fn is_cached(&self, track: &Track) -> bool {
        self.cache.contains(&resolution_key(track))
    }

    pub fn cache_stats(&self) -> CacheStats {
        self.cache.stats()
    }

    pub fn miss_stats(&self) -> CacheStats {
        self.misses.stats()
    }

    pub fn resolution_stats(&self) -> (u64, u64, u64) {
        (
            self.resolved.load(Ordering::Relaxed),
            self.failed.load(Ordering::Relaxed),
            self.searches.available_permits() as u64,
        )
    }

    pub fn negative_ttl(&self) -> Duration {
        self.negative_ttl
    }

    /// Drops expired cache entries; called by the periodic maintenance task so
    /// a long-running node does not accumulate dead keys between lookups.
    pub fn prune_cache(&self) {
        self.cache.prune();
        self.misses.prune();
    }

    /// True while upstream searches are failing fast due to the breaker.
    pub fn breaker_open(&self) -> bool {
        self.breaker.is_open()
    }

    /// Persists the resolved-track cache when disk caching is enabled.
    pub fn flush_cache(&self) {
        let Some(path) = self.disk.as_deref() else {
            return;
        };
        let entries = self
            .cache
            .snapshot()
            .into_iter()
            .map(|(key, value, saved_at)| {
                (
                    key.to_string(),
                    crate::cache::DiskEntry {
                        saved_at,
                        value: (*value).clone(),
                    },
                )
            })
            .collect::<HashMap<_, _>>();
        match crate::cache::save_disk(path, &entries) {
            Ok(()) => debug!(
                tag = "cache",
                "Wrote {} cached tracks to {path}.",
                entries.len()
            ),
            Err(error) => tracing::warn!(tag = "cache", "Could not save {path}: {error}"),
        }
    }

    fn restore_disk_cache(&self) {
        let Some(path) = self.disk.as_deref() else {
            return;
        };
        let Some(file) = crate::cache::load_disk::<Track>(path) else {
            return;
        };
        let mut restored = 0usize;
        for (key, entry) in file.entries {
            self.cache.insert_with_time(
                Arc::from(key.as_str()),
                Arc::new(entry.value),
                entry.saved_at,
            );
            restored += 1;
        }
        if restored > 0 {
            info!(
                tag = "cache",
                "Restored {restored} cached tracks from {path}."
            );
        }
    }

    async fn resolve_uncached(&self, track: &Track) -> Result<Track, Failure> {
        let profile = TrackProfile::new(track);
        let mut errors: Vec<String> = Vec::new();
        let mut saw_empty = false;

        for (label, video) in self.candidate_queries(track) {
            match self.search(label.1, &video, &profile).await {
                Ok(Some(video)) => return Ok(video.into_track(track)),
                Ok(None) => saw_empty = true,
                Err(error) => errors.push(format!("{}: {error}", label.0)),
            }
        }

        if !errors.is_empty() && !saw_empty {
            return Err(Failure::Upstream(format!(
                "No reasonable YouTube audio match was found for \"{}\" by {}. {}",
                track.title,
                track.author,
                errors.join("; ")
            )));
        }
        let mut reason = format!(
            "No reasonable YouTube audio match was found for \"{}\" by {}.",
            track.title, track.author
        );
        if !errors.is_empty() {
            reason.push(' ');
            reason.push_str(&errors.join("; "));
        }
        Err(Failure::NoMatch(reason))
    }

    #[allow(clippy::type_complexity)]
    fn candidate_queries<'a>(
        &'a self,
        track: &'a Track,
    ) -> Vec<((&'static str, SearchKind), String)> {
        let title = clean_title(&track.title);
        let artist = primary_artist(&track.author);
        let mut query = title;
        if !artist.is_empty() {
            query.push(' ');
            query.push_str(&artist);
        }
        let mut queries = vec![(("YouTube Music search", SearchKind::Music), query.clone())];
        if let Some(isrc) = track.isrc.as_deref().filter(|isrc| !isrc.is_empty()) {
            queries.push((("YouTube ISRC search", SearchKind::Video), isrc.to_string()));
        }
        queries.push((("YouTube title search", SearchKind::Video), query));
        queries
    }

    async fn search(
        &self,
        kind: SearchKind,
        query: &str,
        profile: &TrackProfile<'_>,
    ) -> Result<Option<Video>, String> {
        let body = match kind {
            SearchKind::Music => json!({
                "context": {
                    "client": {
                        "clientName": "WEB_REMIX",
                        "clientVersion": MUSIC_CLIENT_VERSION,
                        "userAgent": SEARCH_USER_AGENT,
                        "hl": "en",
                        "gl": "US"
                    }
                },
                "query": query,
                "params": MUSIC_SONGS_PARAMS
            }),
            SearchKind::Video => json!({
                "context": {
                    "client": {
                        "clientName": "WEB",
                        "clientVersion": WEB_CLIENT_VERSION,
                        "userAgent": SEARCH_USER_AGENT,
                        "hl": "en",
                        "gl": "US"
                    }
                },
                "query": query
            }),
        };
        let url = match kind {
            SearchKind::Music => MUSIC_SEARCH_URL,
            SearchKind::Video => SEARCH_URL,
        };

        let payload = self.post_json(url, &body, kind).await?;
        let videos = match kind {
            SearchKind::Music => music_entries(&payload),
            SearchKind::Video => video_entries(&payload),
        };

        Ok(videos
            .into_iter()
            .filter_map(|video| match_score(profile, &video).map(|score| (score, video)))
            .max_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal))
            .map(|(_, video)| video))
    }

    /// One InnerTube HTTP request with bounded retries for transient failures.
    async fn post_json(&self, url: &str, body: &Value, kind: SearchKind) -> Result<Value, String> {
        let pool = self.auth.proxy_pool();
        let order = pool.order();

        // The breaker records one outcome per post_json call (after retries),
        // for every caller - not only the half-open probe. Recording only
        // probe outcomes meant failures accumulated forever (any 6 unhappy
        // searches ever, not 6 in a row, opened the breaker), and a probe
        // that failed via the non-retryable-status path below never cleared
        // `probing`, locking every other caller out permanently. The search
        // slot is also taken before the permit check and released before
        // every sleep, so queued callers cannot hold slots while backing off
        // (which left freeSlots pinned at 0 under load).
        // The permit is taken ONCE per call, before the retry loop. Taking
        // it per attempt strands the probe: the prober's own retry sees
        // `probing == true`, reports Open, and bails without recording an
        // outcome - the breaker then never recovers. Every exit path after
        // taking the permit records exactly one outcome.
        let mut _slot = Some(
            self.searches
                .clone()
                .acquire_owned()
                .await
                .map_err(|_| "YouTube search is shutting down.".to_string())?,
        );
        if self.breaker.permit() == BreakerPermit::Open {
            return Err("YouTube search is temporarily unavailable (circuit open).".into());
        }

        let mut last_error = String::from("YouTube search failed.");
        let mut made_attempt = false;
        // Set when the upstream answers 401: the search needs a YouTube
        // session (OAuth, cookies, or the device sign-in flow).
        let mut login_required = false;
        let mut last_proxy = order.first().copied().unwrap_or(0);
        let mut proxy_queue: VecDeque<usize> = order.iter().copied().collect();
        for attempt in 0..self.attempts {
            if attempt > 0 {
                tokio::time::sleep(backoff(attempt - 1, 150, MAX_RETRY_DELAY_MS)).await;
                _slot = Some(
                    self.searches
                        .clone()
                        .acquire_owned()
                        .await
                        .map_err(|_| "YouTube search is shutting down.".to_string())?,
                );
            }

            let proxy = match proxy_queue.pop_front() {
                Some(proxy) => proxy,
                None => order.last().copied().unwrap_or(0),
            };
            last_proxy = proxy;
            let mut request = pool
                .client(proxy)
                .post(url)
                .header(header::ACCEPT_LANGUAGE, "en-US,en;q=0.9")
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::USER_AGENT, SEARCH_USER_AGENT);
            match kind {
                SearchKind::Music => {
                    request = request
                        .header(header::ORIGIN, "https://music.youtube.com")
                        .header(header::REFERER, "https://music.youtube.com/");
                }
                SearchKind::Video => {
                    request = request
                        .header(header::ORIGIN, "https://www.youtube.com")
                        .header(header::REFERER, "https://www.youtube.com/");
                }
            }
            let request = request.json(body);

            let response = match request.send().await {
                Ok(response) => response,
                Err(error) => {
                    last_error = format!("could not reach YouTube search: {error}");
                    pool.mark_failure(proxy, &last_error);
                    made_attempt = true;
                    drop(_slot.take());
                    continue;
                }
            };
            let status = response.status();
            // 429/5xx (Retry-After honoured) and 401/403 (YouTube bot
            // detection / sign-in prompts) are retried; any other
            // non-success status is not transient and stops the retry loop.
            if status == StatusCode::TOO_MANY_REQUESTS
                || status.is_server_error()
                || status == StatusCode::FORBIDDEN
                || status == StatusCode::UNAUTHORIZED
            {
                let retry_after = if status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error() {
                    response
                        .headers()
                        .get(header::RETRY_AFTER)
                        .and_then(|value| value.to_str().ok())
                        .and_then(|value| value.parse::<u64>().ok())
                        .map(|seconds| seconds.saturating_mul(1000))
                        .unwrap_or(MAX_RETRY_DELAY_MS)
                        .min(MAX_RETRY_DELAY_MS)
                } else {
                    MAX_RETRY_DELAY_MS
                };
                drop(response);
                last_error = format!("YouTube search returned HTTP {status}.");
                if status == StatusCode::UNAUTHORIZED {
                    login_required = true;
                }
                pool.mark_failure(proxy, &last_error);
                made_attempt = true;
                drop(_slot.take());
                if status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error() {
                    tokio::time::sleep(Duration::from_millis(retry_after)).await;
                }
                continue;
            }
            if !status.is_success() {
                // Non-transient client error: stop retrying this call, but
                // still record exactly one breaker outcome below.
                last_error = format!("YouTube search returned HTTP {status}.");
                made_attempt = true;
                drop(_slot.take());
                break;
            }

            let payload: Value = match response.json().await {
                Ok(payload) => payload,
                Err(error) => {
                    last_error = format!("YouTube search returned invalid JSON: {error}");
                    made_attempt = true;
                    drop(_slot.take());
                    continue;
                }
            };
            self.breaker.record_success();
            pool.mark_success(proxy);
            return Ok(payload);
        }

        if made_attempt {
            self.breaker.record_failure();
            pool.mark_failure(last_proxy, &last_error);
        }
        let mut message = last_error;
        if login_required || message.to_ascii_lowercase().contains("login_required") {
            message.push_str(" Run `whimslink get-oauth-token android-vr` (or `tv`), set cookies, or configure [sources.youtube].proxies.");
        }
        Err(message)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SearchKind {
    Music,
    Video,
}

/// A failure is either "this recording is not on YouTube" (safe to negative
/// cache) or "the upstream is unhappy" (retry later, do not cache).
enum Failure {
    NoMatch(String),
    Upstream(String),
}

/// Pre-computed search terms for one source track. Built once per resolution
/// instead of once per candidate result.
struct TrackProfile<'a> {
    track: &'a Track,
    title_tokens: HashSet<String>,
    artist_tokens: HashSet<String>,
    variants: u16,
}

impl<'a> TrackProfile<'a> {
    fn new(track: &'a Track) -> Self {
        Self {
            track,
            title_tokens: title_tokens(&track.title),
            artist_tokens: artist_tokens(&track.author),
            variants: variant_flags(&format!("{} {}", track.title, track.author)),
        }
    }
}

/// Cache key: ISRC when available, otherwise normalised title/artist plus a
/// one-second duration bucket. Stable across providers and restarts.
pub fn resolution_key(track: &Track) -> Arc<str> {
    if let Some(isrc) = track
        .isrc
        .as_deref()
        .map(str::trim)
        .filter(|isrc| !isrc.is_empty())
    {
        return Arc::from(format!("isrc:{}", isrc.to_ascii_uppercase()).as_str());
    }
    Arc::from(
        format!(
            "meta:{}|{}|{}",
            normalise_key(&track.title),
            normalise_key(&track.author),
            (track.length.max(0) / 1000)
        )
        .as_str(),
    )
}

fn normalise_key(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut previous_dash = false;
    for character in value.chars().flat_map(char::to_lowercase) {
        if character.is_alphanumeric() {
            out.push(character);
            previous_dash = false;
        } else if !previous_dash && !out.is_empty() {
            out.push('-');
            previous_dash = true;
        }
    }
    out.trim_end_matches('-').to_string()
}

/// Removes common upload decorations from a title before using it as a query.
fn clean_title(title: &str) -> String {
    let mut out = String::with_capacity(title.len());
    let mut depth = 0usize;
    for character in title.chars() {
        match character {
            '(' | '[' => depth += 1,
            ')' | ']' => depth = depth.saturating_sub(1),
            _ if depth == 0 => out.push(character),
            _ => {}
        }
    }
    let out = out.trim();
    let cleaned = if out.is_empty() { title.trim() } else { out };
    cleaned
        .split_whitespace()
        .filter(|word| {
            let word = word
                .trim_matches(|c: char| !c.is_alphanumeric())
                .to_ascii_lowercase();
            !TITLE_NOISE.contains(&word.as_str())
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// The part of the artist string that actually appears in YouTube metadata.
fn primary_artist(author: &str) -> String {
    author
        .split([',', '&', ';'])
        .next()
        .unwrap_or(author)
        .split(" feat")
        .next()
        .unwrap_or(author)
        .split(" ft.")
        .next()
        .unwrap_or(author)
        .trim()
        .to_string()
}

/// Walks the `sectionListRenderer` shape used by the WEB search response.
fn video_entries(payload: &Value) -> Vec<Video> {
    let sections = payload
        .pointer(
            "/contents/twoColumnSearchResultsRenderer/primaryContents/sectionListRenderer/contents",
        )
        .and_then(Value::as_array);
    let mut videos = Vec::new();
    for item in sections.into_iter().flatten().flat_map(|section| {
        section
            .pointer("/itemSectionRenderer/contents")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
    }) {
        if let Some(video) = item.get("videoRenderer").and_then(Video::from_innertube) {
            videos.push(video);
        }
    }
    videos
}

/// Walks YouTube Music's `musicShelfRenderer` rows. Each row carries the video
/// id plus structured artist/album/duration text.
fn music_entries(payload: &Value) -> Vec<Video> {
    let sections = payload
        .pointer(
            "/contents/tabbedSearchResultsRenderer/tabs/0/tabRenderer/content/sectionListRenderer/contents",
        )
        .or_else(|| payload.pointer("/contents/sectionListRenderer/contents"))
        .and_then(Value::as_array);

    let mut videos = Vec::new();
    for section in sections.into_iter().flatten() {
        let Some(items) = section
            .pointer("/musicShelfRenderer/contents")
            .and_then(Value::as_array)
        else {
            continue;
        };
        for item in items {
            if let Some(video) = item
                .get("musicResponsiveListItemRenderer")
                .and_then(Video::from_music_row)
            {
                videos.push(video);
            }
        }
    }
    videos
}

#[derive(Debug)]
struct Video {
    id: String,
    title: String,
    author: String,
    duration_ms: Option<i64>,
    url: Option<String>,
    artwork_url: Option<String>,
}

impl Video {
    fn from_innertube(value: &Value) -> Option<Self> {
        let id = value.get("videoId")?.as_str()?.to_string();
        let title = value.get("title").and_then(runs_text)?;
        let author = value
            .get("ownerText")
            .and_then(runs_text)
            .or_else(|| value.get("longBylineText").and_then(runs_text))
            .or_else(|| value.get("shortBylineText").and_then(runs_text))
            .unwrap_or_default();
        let duration_ms = value
            .get("lengthText")
            .and_then(runs_text)
            .as_deref()
            .and_then(parse_duration_ms);
        let artwork_url = largest_thumbnail(value.get("thumbnail"))
            .or_else(|| Some(format!("https://i.ytimg.com/vi/{id}/hqdefault.jpg")));
        Some(Self {
            id: id.clone(),
            title,
            author,
            duration_ms,
            url: Some(format!("https://www.youtube.com/watch?v={id}")),
            artwork_url,
        })
    }

    fn from_music_row(value: &Value) -> Option<Self> {
        let id = value
            .pointer("/playlistItemData/videoId")
            .and_then(Value::as_str)
            .or_else(|| {
                value
                    .pointer(
                        "/overlay/musicItemThumbnailOverlayRenderer/content/musicPlayButtonRenderer/playNavigationEndpoint/watchEndpoint/videoId",
                    )
                    .and_then(Value::as_str)
            })?
            .to_string();

        let columns = value.get("flexColumns").and_then(Value::as_array)?;
        let title = column_text(columns.first()?)?;
        let subtitle = columns.get(1).and_then(column_text).unwrap_or_default();
        let mut parts = subtitle
            .split('•')
            .map(str::trim)
            .filter(|part| !part.is_empty());
        let author = parts.next().unwrap_or_default().to_string();
        let rest = parts.collect::<Vec<_>>();
        let duration_ms = rest
            .last()
            .filter(|part| part.contains(':'))
            .and_then(|part| parse_duration_ms(part));

        let artwork_url = value
            .pointer("/thumbnail/musicThumbnailRenderer/thumbnail/thumbnails")
            .and_then(Value::as_array)
            .and_then(|thumbnails| {
                thumbnails
                    .iter()
                    .max_by_key(|item| item.get("width").and_then(Value::as_u64).unwrap_or(0))
                    .and_then(|item| item.get("url").and_then(Value::as_str))
                    .map(str::to_string)
            })
            .or_else(|| Some(format!("https://i.ytimg.com/vi/{id}/hqdefault.jpg")));

        Some(Self {
            id: id.clone(),
            title,
            author,
            duration_ms,
            url: Some(format!("https://www.youtube.com/watch?v={id}")),
            artwork_url,
        })
    }

    fn into_track(self, source: &Track) -> Track {
        Track {
            identifier: self.id,
            title: self.title,
            author: if self.author.is_empty() {
                source.author.clone()
            } else {
                self.author
            },
            length: self.duration_ms.unwrap_or(source.length),
            is_stream: false,
            uri: self.url,
            artwork_url: self.artwork_url,
            isrc: source.isrc.clone(),
            source_name: "youtube".into(),
        }
    }
}

fn column_text(column: &Value) -> Option<String> {
    column
        .pointer("/musicResponsiveListItemFlexColumnRenderer/text")
        .and_then(runs_text)
}

/// InnerTube renders text either as `runs: [{ text }]` or `simpleText`.
fn runs_text(value: &Value) -> Option<String> {
    value
        .get("runs")
        .and_then(Value::as_array)
        .map(|runs| {
            runs.iter()
                .filter_map(|run| run.get("text").and_then(Value::as_str))
                .collect::<String>()
        })
        .filter(|text| !text.is_empty())
        .or_else(|| {
            value
                .get("simpleText")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
}

fn largest_thumbnail(value: Option<&Value>) -> Option<String> {
    value?
        .get("thumbnails")?
        .as_array()?
        .iter()
        .max_by_key(|item| item.get("width").and_then(Value::as_u64).unwrap_or(0))
        .and_then(|item| item.get("url").and_then(Value::as_str))
        .map(str::to_string)
}

/// YouTube renders durations as `M:SS` or `H:MM:SS`.
fn parse_duration_ms(text: &str) -> Option<i64> {
    let text = text.trim();
    if text.is_empty() || !text.contains(':') {
        return None;
    }
    let mut seconds = 0i64;
    for part in text.split(':') {
        let value: i64 = part.trim().parse().ok()?;
        seconds = seconds.checked_mul(60)?.checked_add(value)?;
    }
    (seconds > 0).then_some(seconds * 1000)
}

fn tokens(value: &str) -> HashSet<String> {
    value
        .split(|c: char| !c.is_alphanumeric())
        .map(str::to_lowercase)
        .filter(|word| !word.is_empty())
        .collect()
}

fn title_tokens(value: &str) -> HashSet<String> {
    tokens(value)
        .into_iter()
        .filter(|word| !TITLE_NOISE.contains(&word.as_str()))
        .collect()
}

fn artist_tokens(value: &str) -> HashSet<String> {
    tokens(&primary_artist(value))
        .into_iter()
        .filter(|word| !matches!(word.as_str(), "vevo" | "topic" | "official"))
        .collect()
}

/// Variant markers that change the recording rather than the upload.
fn variant_flags(text: &str) -> u16 {
    let lower = text.to_ascii_lowercase();
    let words = tokens(&lower);
    let has = |needle: &str| words.contains(needle);
    let phrase = |needle: &str| lower.contains(needle);
    let mut flags = 0u16;
    if has("remix") || has("remixed") || phrase("remix") || phrase("mashup") {
        flags |= VARIANT_REMIX;
    }
    if has("live") || phrase("live at") || phrase("live from") || phrase("concert") {
        flags |= VARIANT_LIVE;
    }
    if has("instrumental") || has("instrumentals") || phrase("instrumental") {
        flags |= VARIANT_INSTRUMENTAL;
    }
    if has("karaoke") || phrase("backing track") {
        flags |= VARIANT_KARAOKE;
    }
    if has("cover") || has("covered") || phrase("cover by") {
        flags |= VARIANT_COVER;
    }
    if has("sped") || has("slowed") || has("nightcore") || has("reverb") || has("8d") {
        flags |= VARIANT_SPEED;
    }
    if has("acoustic") || phrase("unplugged") {
        flags |= VARIANT_ACOUSTIC;
    }
    flags
}

fn overlap_tokens(expected: &HashSet<String>, actual: &HashSet<String>) -> f64 {
    if expected.is_empty() {
        return 1.0;
    }
    expected.intersection(actual).count() as f64 / expected.len() as f64
}

/// Returns a 0..1 score when the candidate is a plausible audio match, or
/// `None` when it is a different recording, artist or runtime.
fn match_score(profile: &TrackProfile<'_>, video: &Video) -> Option<f64> {
    let candidate_title = title_tokens(&video.title);
    let candidate_artist = artist_tokens(&video.author);
    let candidate_text = format!("{} {}", video.title, video.author);
    let candidate_variants = variant_flags(&candidate_text);

    // A remix/live/instrumental upload must not stand in for the studio
    // recording, and a requested variant must actually be present.
    if candidate_variants & !profile.variants != 0 {
        return None;
    }
    if profile.variants & VARIANT_REMIX != 0 && candidate_variants & VARIANT_REMIX == 0 {
        return None;
    }

    let title_score = overlap_tokens(&profile.title_tokens, &candidate_title);
    let artist_score = if profile.artist_tokens.is_empty() {
        1.0
    } else {
        overlap_tokens(&profile.artist_tokens, &candidate_artist)
    };

    if title_score < 0.6 || artist_score < 0.4 {
        return None;
    }

    let duration_score = match video.duration_ms {
        Some(duration) if profile.track.length > 0 => {
            let difference = duration.abs_diff(profile.track.length);
            let tolerance = ((profile.track.length / 10).max(10_000)) as u64;
            if difference > tolerance {
                return None;
            }
            1.0 - (difference as f64 / tolerance as f64)
        }
        _ => 0.85,
    };

    Some(title_score * 0.6 + artist_score * 0.3 + duration_score * 0.1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn music_songs_params_is_raw_base64() {
        // The search request body is JSON, so the "songs" filter must be
        // the plain base64 value, not its percent-encoded form.
        assert_eq!(MUSIC_SONGS_PARAMS, "EgWKAQIIAWoKEAkQBRAKEAMQBA==");
        assert!(!MUSIC_SONGS_PARAMS.contains('%'));
    }

    fn source_track() -> Track {
        Track {
            identifier: "spotify-id".into(),
            title: "Never Gonna Give You Up".into(),
            author: "Rick Astley".into(),
            length: 212_000,
            is_stream: false,
            uri: Some("https://open.spotify.com/track/spotify-id".into()),
            artwork_url: None,
            isrc: Some("GBARL9300135".into()),
            source_name: "spotify".into(),
        }
    }

    fn video(title: &str, author: &str, duration_ms: Option<i64>) -> Video {
        Video {
            id: "dQw4w9WgXcQ".into(),
            title: title.into(),
            author: author.into(),
            duration_ms,
            url: None,
            artwork_url: None,
        }
    }

    #[test]
    fn accepts_a_close_title_artist_and_duration_match() {
        let source = source_track();
        let profile = TrackProfile::new(&source);
        assert!(match_score(
            &profile,
            &video("Never Gonna Give You Up", "Rick Astley", Some(214_000))
        )
        .is_some());
    }

    #[test]
    fn accepts_an_official_upload_with_extra_noise() {
        let source = source_track();
        let profile = TrackProfile::new(&source);
        assert!(match_score(
            &profile,
            &video(
                "Rick Astley - Never Gonna Give You Up (Official Video) [4K]",
                "Rick Astley",
                Some(213_000)
            )
        )
        .is_some());
    }

    #[test]
    fn rejects_wrong_artists_and_materially_different_durations() {
        let source = source_track();
        let profile = TrackProfile::new(&source);
        assert!(match_score(
            &profile,
            &video(
                "Never Gonna Give You Up",
                "A Different Artist",
                Some(214_000)
            )
        )
        .is_none());
        assert!(match_score(
            &profile,
            &video("Never Gonna Give You Up", "Rick Astley", Some(80_000))
        )
        .is_none());
    }

    #[test]
    fn rejects_variants_the_source_did_not_ask_for() {
        let source = source_track();
        let profile = TrackProfile::new(&source);
        for title in [
            "Never Gonna Give You Up (Live)",
            "Never Gonna Give You Up (Instrumental)",
            "Never Gonna Give You Up (Karaoke Version)",
            "Never Gonna Give You Up (Nightcore)",
            "Never Gonna Give You Up (Acoustic Cover)",
            "Never Gonna Give You Up (Remix)",
        ] {
            assert!(
                match_score(&profile, &video(title, "Rick Astley", Some(214_000))).is_none(),
                "{title} should be rejected"
            );
        }
    }

    #[test]
    fn requires_a_requested_variant_to_be_present() {
        let mut source = source_track();
        source.title = "Never Gonna Give You Up (Remix)".into();
        let profile = TrackProfile::new(&source);
        assert!(match_score(
            &profile,
            &video("Never Gonna Give You Up", "Rick Astley", Some(212_000))
        )
        .is_none());
        assert!(match_score(
            &profile,
            &video(
                "Never Gonna Give You Up (Remix)",
                "Rick Astley",
                Some(212_000)
            )
        )
        .is_some());
    }

    #[test]
    fn parses_youtube_durations() {
        assert_eq!(parse_duration_ms("3:34"), Some(214_000));
        assert_eq!(parse_duration_ms("1:02:03"), Some(3_723_000));
        assert_eq!(parse_duration_ms("LIVE"), None);
        assert_eq!(parse_duration_ms("0:00"), None);
    }

    #[test]
    fn maps_innertube_video_renderers() {
        let payload = json!({
            "contents": {
                "twoColumnSearchResultsRenderer": {
                    "primaryContents": {
                        "sectionListRenderer": {
                            "contents": [{
                                "itemSectionRenderer": {
                                    "contents": [{
                                        "videoRenderer": {
                                            "videoId": "dQw4w9WgXcQ",
                                            "title": {"runs": [{"text": "Rick Astley - Never Gonna Give You Up"}]},
                                            "ownerText": {"runs": [{"text": "Rick Astley"}]},
                                            "lengthText": {"simpleText": "3:34"},
                                            "thumbnail": {"thumbnails": [
                                                {"url": "https://img.example/small.jpg", "width": 120},
                                                {"url": "https://img.example/large.jpg", "width": 480}
                                            ]}
                                        }
                                    }]
                                }
                            }]
                        }
                    }
                }
            }
        });

        let videos = video_entries(&payload);
        assert_eq!(videos.len(), 1);
        let video = &videos[0];
        assert_eq!(video.id, "dQw4w9WgXcQ");
        assert_eq!(video.author, "Rick Astley");
        assert_eq!(video.duration_ms, Some(214_000));
        assert_eq!(
            video.artwork_url.as_deref(),
            Some("https://img.example/large.jpg")
        );
        assert!(match_score(&TrackProfile::new(&source_track()), video).is_some());
    }

    #[test]
    fn maps_youtube_music_rows() {
        let payload = json!({
            "contents": {
                "tabbedSearchResultsRenderer": {
                    "tabs": [{
                        "tabRenderer": {
                            "content": {
                                "sectionListRenderer": {
                                    "contents": [{
                                        "musicShelfRenderer": {
                                            "contents": [{
                                                "musicResponsiveListItemRenderer": {
                                                    "playlistItemData": {"videoId": "lYBUbBu4W08"},
                                                    "flexColumns": [
                                                        {"musicResponsiveListItemFlexColumnRenderer": {"text": {"runs": [{"text": "Never Gonna Give You Up"}]}}},
                                                        {"musicResponsiveListItemFlexColumnRenderer": {"text": {"runs": [{"text": "Rick Astley"}, {"text": " • "}, {"text": "Whenever You Need Somebody"}, {"text": " • "}, {"text": "3:34"}]}}}
                                                    ],
                                                    "thumbnail": {"musicThumbnailRenderer": {"thumbnail": {"thumbnails": [
                                                        {"url": "https://img.example/m1.jpg", "width": 60},
                                                        {"url": "https://img.example/m2.jpg", "width": 1200}
                                                    ]}}}
                                                }
                                            }]
                                        }
                                    }]
                                }
                            }
                        }
                    }]
                }
            }
        });

        let videos = music_entries(&payload);
        assert_eq!(videos.len(), 1);
        let video = &videos[0];
        assert_eq!(video.id, "lYBUbBu4W08");
        assert_eq!(video.author, "Rick Astley");
        assert_eq!(video.duration_ms, Some(214_000));
        assert_eq!(
            video.artwork_url.as_deref(),
            Some("https://img.example/m2.jpg")
        );
        assert!(match_score(&TrackProfile::new(&source_track()), video).is_some());
    }

    #[test]
    fn resolution_keys_are_stable_and_isrc_first() {
        let source = source_track();
        assert_eq!(resolution_key(&source).as_ref(), "isrc:GBARL9300135");
        let mut without_isrc = source.clone();
        without_isrc.isrc = None;
        assert_eq!(
            resolution_key(&without_isrc).as_ref(),
            "meta:never-gonna-give-you-up|rick-astley|212"
        );
        let mut other = without_isrc.clone();
        other.title = "Never Gonna Give You Up (Remastered)".into();
        assert_ne!(resolution_key(&without_isrc), resolution_key(&other));
    }

    #[test]
    fn queries_drop_upload_noise_and_extra_artists() {
        assert_eq!(
            clean_title("Never Gonna Give You Up (Official Video) [4K]"),
            "Never Gonna Give You Up"
        );
        assert_eq!(primary_artist("Rick Astley, Foo Bar & Baz"), "Rick Astley");
        assert_eq!(primary_artist("Rick Astley feat. Somebody"), "Rick Astley");
    }
}
