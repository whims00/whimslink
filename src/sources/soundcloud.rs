// whimslink/src/sources/soundcloud.rs
//
// SoundCloud, ported from NodeLink: scsearch, track / playlist / user / short /
// embed URLs, and stream selection from the track's transcodings. The API
// client id is scraped from soundcloud.com (or set in config.toml).

use super::common::{
    empty_value, error_value, non_empty, playlist_value, search_value, single_track_value,
    text_or_number, track_value, StreamSpec,
};
use super::track::Track;
use regex::Regex;
use reqwest::StatusCode;
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};
use tracing::{debug, info, warn};

const BASE_URL: &str = "https://api-v2.soundcloud.com";
const SOUNDCLOUD_URL: &str = "https://soundcloud.com";
const BATCH_SIZE: usize = 50;
const CLIENT_ID_TTL: Duration = Duration::from_secs(7 * 24 * 3600);

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct SoundCloudConfig {
    pub enabled: bool,
    /// Leave empty to find one automatically.
    pub client_id: String,
    /// Optional proxy URLs for SoundCloud API requests.
    pub proxies: Vec<String>,
}

impl Default for SoundCloudConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            client_id: String::new(),
            proxies: Vec::new(),
        }
    }
}

fn regex(cell: &'static OnceLock<Regex>, pattern: &str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pattern).expect("valid built-in regex"))
}

fn client_id_pattern() -> &'static Regex {
    static CELL: OnceLock<Regex> = OnceLock::new();
    regex(
        &CELL,
        r#"(?:[?&/]?(?:client_id)[\s:=&]*"?|"data":\{"id":")([A-Za-z0-9]{32})"?"#,
    )
}
fn asset_pattern() -> &'static Regex {
    static CELL: OnceLock<Regex> = OnceLock::new();
    regex(&CELL, r"https://a-v2\.sndcdn\.com/assets/[a-zA-Z0-9-]+\.js")
}
fn track_pattern() -> &'static Regex {
    static CELL: OnceLock<Regex> = OnceLock::new();
    regex(
        &CELL,
        r"^https?://(?:www\.|m\.)?soundcloud\.com/[^/\s]+/(?:sets/)?[^/\s?]+(?:/[^/\s?]+)?(\?.*)?$",
    )
}
fn user_pattern() -> &'static Regex {
    static CELL: OnceLock<Regex> = OnceLock::new();
    regex(
        &CELL,
        r"^https?://(?:www\.|m\.)?soundcloud\.com/[a-zA-Z0-9\-_]+(?:/(?:tracks|popular-tracks))?/?(?:\?.*)?$",
    )
}
fn search_url_pattern() -> &'static Regex {
    static CELL: OnceLock<Regex> = OnceLock::new();
    regex(
        &CELL,
        r"^https?://(?:www\.)?soundcloud\.com/search(?:/(sounds|people|albums|sets))?(?:\?|$)",
    )
}
fn short_pattern() -> &'static Regex {
    static CELL: OnceLock<Regex> = OnceLock::new();
    regex(
        &CELL,
        r"^https?://(?:www\.)?on\.soundcloud\.com/[A-Za-z0-9]+/?(?:\?.*)?$",
    )
}
fn embed_pattern() -> &'static Regex {
    static CELL: OnceLock<Regex> = OnceLock::new();
    regex(
        &CELL,
        r"^https?://(?:w|player|p)\.soundcloud\.com/(?:player(?:\.swf)?/?|\?)\??.*url=.+",
    )
}
fn api_url_pattern() -> &'static Regex {
    static CELL: OnceLock<Regex> = OnceLock::new();
    regex(
        &CELL,
        r"^https?://api(?:-v2)?\.soundcloud\.com/(?:tracks|playlists)/[0-9]+",
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SearchType {
    Tracks,
    Users,
    Albums,
    Playlists,
    All,
}

impl SearchType {
    fn from_word(word: &str) -> Option<Self> {
        match word {
            "track" | "tracks" | "sound" | "sounds" => Some(Self::Tracks),
            "user" | "users" | "people" | "artist" | "artists" => Some(Self::Users),
            "album" | "albums" => Some(Self::Albums),
            "playlist" | "playlists" | "set" | "sets" => Some(Self::Playlists),
            "all" => Some(Self::All),
            _ => None,
        }
    }

    fn endpoint(self) -> &'static str {
        match self {
            Self::Tracks => "/search/tracks",
            Self::Users => "/search/users",
            Self::Albums => "/search/albums",
            Self::Playlists => "/search/playlists",
            Self::All => "/search",
        }
    }
}

/// `scsearch:users:daft punk` -> (Users, "daft punk").
fn parse_search(identifier: &str) -> (SearchType, String) {
    let mut query = identifier.trim();
    if let Some(rest) = query.to_ascii_lowercase().strip_prefix("scsearch") {
        let consumed = query.len() - rest.len();
        query = query[consumed..].trim_start_matches(':').trim();
    }
    if let Some(colon) = query.find(':') {
        if colon > 0 && colon <= 12 {
            if let Some(kind) = SearchType::from_word(&query[..colon].to_ascii_lowercase()) {
                return (kind, query[colon + 1..].trim().to_string());
            }
        }
    }
    (SearchType::Tracks, query.to_string())
}

/// Replaces the small artwork size in a SoundCloud image URL with a big one.
fn upgrade_artwork(url: &str) -> String {
    static CELL: OnceLock<Regex> = OnceLock::new();
    regex(
        &CELL,
        r"(?i)-(?:large|small|tiny|badge|mini|crop|t\d+x\d+)(\.[a-z0-9]+)($|\?)",
    )
    .replace(url, "-t500x500$1$2")
    .into_owned()
}

fn build_track(item: &Value) -> Option<(Track, Value)> {
    let identifier = text_or_number(&item["id"])?;
    let policy = item["policy"]
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| {
            let snipped = item["media"]["transcodings"]
                .as_array()
                .is_some_and(|list| list.iter().any(|t| t["snipped"].as_bool() == Some(true)));
            if snipped { "SNIP" } else { "ALLOW" }.to_string()
        });
    let playback = if policy == "BLOCK" {
        "BLOCK"
    } else if policy == "SNIP" || item["snippet"].as_bool() == Some(true) {
        "PARTIAL"
    } else {
        "FULL"
    };
    let track = Track {
        identifier,
        title: non_empty(&item["title"]).unwrap_or_else(|| "Unknown".into()),
        author: non_empty(&item["user"]["username"]).unwrap_or_else(|| "Unknown".into()),
        length: item["duration"].as_i64().unwrap_or(0),
        is_stream: false,
        uri: non_empty(&item["permalink_url"]),
        artwork_url: non_empty(&item["artwork_url"]),
        isrc: non_empty(&item["publisher_metadata"]["isrc"]),
        source_name: "soundcloud".into(),
    };
    Some((track, json!({ "policy": policy, "playback": playback })))
}

/// Users and playlists in search results are not playable, NodeLink returns
/// them as tracks that only carry a title and link.
fn build_collection_entry(item: &Value) -> Option<Value> {
    let kind = item["kind"]
        .as_str()
        .unwrap_or(if item["username"].is_string() {
            "user"
        } else {
            ""
        });
    let (title, author, length, artwork, plugin_type) = match kind {
        "user" => (
            non_empty(&item["username"])?,
            "SoundCloud".to_string(),
            0,
            non_empty(&item["avatar_url"]),
            "user",
        ),
        "playlist" => (
            non_empty(&item["title"])?,
            non_empty(&item["user"]["username"]).unwrap_or_else(|| "Unknown".into()),
            item["duration"].as_i64().unwrap_or(0),
            non_empty(&item["artwork_url"]),
            if item["set_type"].as_str() == Some("album") {
                "album"
            } else {
                "playlist"
            },
        ),
        _ => return None,
    };
    let track = Track {
        identifier: text_or_number(&item["id"])?,
        title,
        author,
        length,
        is_stream: false,
        uri: non_empty(&item["permalink_url"]),
        artwork_url: artwork,
        isrc: None,
        source_name: "soundcloud".into(),
    };
    Some(track_value(&track, json!({ "type": plugin_type })))
}

fn process_search(collection: &[Value], kind: SearchType, max: usize) -> Vec<Value> {
    let mut out = Vec::new();
    for item in collection {
        if out.len() >= max {
            break;
        }
        let item_kind = item["kind"].as_str().unwrap_or("");
        let wanted = match kind {
            SearchType::Tracks => item_kind == "track",
            SearchType::Users => item_kind == "user",
            SearchType::Albums | SearchType::Playlists => item_kind == "playlist",
            SearchType::All => true,
        };
        if !wanted {
            continue;
        }
        if item_kind == "track" {
            if item["policy"].as_str() == Some("BLOCK") {
                continue;
            }
            if let Some((track, plugin)) = build_track(item) {
                out.push(track_value(&track, plugin));
            }
        } else if let Some(entry) = build_collection_entry(item) {
            out.push(entry);
        }
    }
    out
}

fn is_drm(protocol: &str) -> bool {
    protocol == "cbc-encrypted-hls" || protocol == "ctr-encrypted-hls"
}

fn mime(t: &Value) -> String {
    t["format"]["mime_type"]
        .as_str()
        .unwrap_or("")
        .to_ascii_lowercase()
}

fn protocol(t: &Value) -> &str {
    t["format"]["protocol"].as_str().unwrap_or("progressive")
}

/// Picks the transcoding to stream, in NodeLink's order of preference.
fn select_transcoding(body: &Value) -> Result<Value, (String, &'static str)> {
    if body["policy"].as_str() == Some("BLOCK") {
        return Err((
            "This track is not available in your country (geo-blocked policy: BLOCK)".into(),
            "GeoBlocked",
        ));
    }
    let all: Vec<Value> = body["media"]["transcodings"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let mut usable: Vec<Value> = all
        .iter()
        .filter(|t| matches!(protocol(t), "progressive" | "hls"))
        .cloned()
        .collect();
    if usable.is_empty() {
        for (field, quality) in [("hls_aac_160_url", "hq"), ("hls_aac_96_url", "sq")] {
            if let Some(url) = body[field].as_str() {
                usable.push(json!({
                    "format": {"protocol": "hls", "mime_type": "audio/aac"},
                    "url": url,
                    "quality": quality,
                }));
            }
        }
    }
    if usable.is_empty() {
        if all.iter().any(|t| is_drm(protocol(t))) {
            return Err((
                "Track only provides DRM-protected SoundCloud streams, which are not supported"
                    .into(),
                "DRMProtected",
            ));
        }
        let message = if all.is_empty() {
            "No transcodings available"
        } else {
            "No supported transcodings available"
        };
        return Err((message.into(), "common"));
    }

    let aac = |t: &Value| mime(t).contains("aac") || mime(t).contains("mp4");
    let high = |t: &Value| {
        t["quality"].as_str() == Some("hq")
            || t["preset"].as_str().is_some_and(|p| p.contains("160"))
            || t["url"].as_str().is_some_and(|u| u.contains("160"))
    };
    let find = |predicate: &dyn Fn(&Value) -> bool| usable.iter().find(|t| predicate(t)).cloned();

    let chosen = find(&|t| protocol(t) == "progressive" && mime(t).contains("mpeg"))
        .or_else(|| find(&|t| protocol(t) == "progressive" && mime(t).contains("aac")))
        .or_else(|| find(&|t| protocol(t) == "hls" && aac(t) && high(t)))
        .or_else(|| find(&|t| protocol(t) == "hls" && aac(t)))
        .or_else(|| find(&|t| protocol(t) == "progressive"))
        .or_else(|| find(&|t| protocol(t) == "hls"))
        .or_else(|| usable.first().cloned());
    chosen
        .filter(|t| t["url"].as_str().is_some())
        .ok_or(("No valid transcoding found".into(), "common"))
}

#[derive(Clone)]
pub struct SoundCloud {
    configured: Option<String>,
    scraped: Arc<Mutex<Option<(String, Instant)>>>,
    http: reqwest::Client,
}

impl SoundCloud {
    pub fn new(config: &SoundCloudConfig) -> Self {
        let pool = crate::http::ProxyPool::new(&config.proxies, std::time::Duration::from_secs(20), true);
        let http = if config.proxies.iter().any(|proxy| !proxy.trim().is_empty()) {
            pool.client(0)
        } else {
            super::common::http()
        };
        Self {
            configured: Some(config.client_id.trim().to_string()).filter(|id| !id.is_empty()),
            scraped: Arc::default(),
            http,
        }
    }

    /// True for `scsearch:` and any SoundCloud link.
    pub fn matches(identifier: &str) -> bool {
        let id = identifier.trim();
        id.to_ascii_lowercase().starts_with("scsearch")
            || [
                track_pattern(),
                user_pattern(),
                search_url_pattern(),
                short_pattern(),
                embed_pattern(),
                api_url_pattern(),
            ]
            .iter()
            .any(|pattern| pattern.is_match(id))
    }

    async fn scrape_client_id(&self) -> Result<String, String> {
        let page = self.http
            .get(SOUNDCLOUD_URL)
            .send()
            .await
            .map_err(|error| format!("could not load soundcloud.com: {error}"))?
            .text()
            .await
            .map_err(|error| format!("could not read soundcloud.com: {error}"))?;
        if let Some(found) = client_id_pattern().captures(&page) {
            return Ok(found[1].to_string());
        }
        let assets: Vec<String> = asset_pattern()
            .find_iter(&page)
            .map(|found| found.as_str().to_string())
            .collect();
        if assets.is_empty() {
            return Err("no SoundCloud script was found on the home page".into());
        }
        // The id sits in one of the site's scripts. Ask all of them at once.
        let mut requests = tokio::task::JoinSet::new();
        let http = self.http.clone();
        for asset in assets {
            let http = http.clone();
            requests.spawn(async move {
                let body = http.get(&asset).send().await.ok()?.text().await.ok()?;
                client_id_pattern()
                    .captures(&body)
                    .map(|found| found[1].to_string())
            });
        }
        while let Some(result) = requests.join_next().await {
            if let Ok(Some(id)) = result {
                return Ok(id);
            }
        }
        Err("no client_id was found in the SoundCloud scripts".into())
    }

    async fn client_id(&self) -> Result<String, String> {
        if let Some(id) = &self.configured {
            return Ok(id.clone());
        }
        if let Some((id, fetched)) = self
            .scraped
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            if fetched.elapsed() < CLIENT_ID_TTL {
                return Ok(id.clone());
            }
        }
        let id = self.scrape_client_id().await?;
        info!(tag = "sources", "Loaded a SoundCloud client id.");
        *self.scraped.lock().unwrap_or_else(|e| e.into_inner()) =
            Some((id.clone(), Instant::now()));
        Ok(id)
    }

    fn forget_client_id(&self) {
        *self.scraped.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    /// GET against the API with the client id attached. A rejected id (401/403)
    /// is refreshed once and the request retried.
    async fn api(
        &self,
        path: &str,
        params: &[(&str, String)],
    ) -> Result<(StatusCode, Value), String> {
        for attempt in 0..2 {
            let client_id = self.client_id().await?;
            let mut query: Vec<(&str, String)> = params.to_vec();
            query.push(("client_id", client_id));
            let response = self.http
                .get(format!("{BASE_URL}{path}"))
                .query(&query)
                .send()
                .await
                .map_err(|error| format!("SoundCloud request failed: {error}"))?;
            let status = response.status();
            if (status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN)
                && attempt == 0
                && self.configured.is_none()
            {
                warn!(
                    tag = "sources",
                    "SoundCloud rejected the client id, fetching a new one."
                );
                self.forget_client_id();
                continue;
            }
            let body = response.json::<Value>().await.unwrap_or(Value::Null);
            return Ok((status, body));
        }
        Err("SoundCloud kept rejecting the client id".into())
    }

    pub async fn load(&self, identifier: &str, limit: usize) -> Value {
        match self.load_inner(identifier.trim(), limit).await {
            Ok(value) => value,
            Err(message) => {
                warn!(tag = "sources", "SoundCloud load failed: {message}");
                error_value(&message, "SoundCloud load failed")
            }
        }
    }

    async fn load_inner(&self, identifier: &str, limit: usize) -> Result<Value, String> {
        if identifier.to_ascii_lowercase().starts_with("scsearch") {
            let (kind, query) = parse_search(identifier);
            return self.search(&query, kind, limit).await;
        }
        let mut url = identifier.to_string();
        if short_pattern().is_match(&url) {
            let response = self.http
                .head(&url)
                .send()
                .await
                .map_err(|error| format!("could not expand the short link: {error}"))?;
            url = response
                .url()
                .as_str()
                .split('?')
                .next()
                .unwrap_or_default()
                .to_string();
            if url.is_empty() || short_pattern().is_match(&url) {
                return Err("Failed to expand short URL".into());
            }
        }
        url = url
            .replace("://m.soundcloud.com", "://soundcloud.com")
            .replace("://api-v2.soundcloud.com", "://api.soundcloud.com");
        if embed_pattern().is_match(&url) {
            if let Ok(parsed) = reqwest::Url::parse(&url) {
                let find = |name: &str| {
                    parsed
                        .query_pairs()
                        .find(|(key, _)| key == name)
                        .map(|(_, value)| value.into_owned())
                };
                if let Some(target) = find("url") {
                    url = match find("secret_token") {
                        Some(token) if !target.contains("secret_token") => {
                            format!(
                                "{target}{}secret_token={token}",
                                if target.contains('?') { '&' } else { '?' }
                            )
                        }
                        _ => target,
                    };
                }
            }
        }
        if let Some(found) = search_url_pattern().captures(&url) {
            let query = reqwest::Url::parse(&url).ok().and_then(|parsed| {
                parsed
                    .query_pairs()
                    .find(|(key, _)| key == "q")
                    .map(|(_, value)| value.into_owned())
            });
            let Some(query) = query else {
                return Ok(empty_value());
            };
            let kind = match found.get(1).map(|m| m.as_str()) {
                Some("sounds") => SearchType::Tracks,
                Some("people") => SearchType::Users,
                Some("albums") => SearchType::Albums,
                Some("sets") => SearchType::Playlists,
                _ => SearchType::All,
            };
            return self.search(&query, kind, limit).await;
        }

        let (status, body) = self.api("/resolve", &[("url", url)]).await?;
        if status == StatusCode::NOT_FOUND {
            return Ok(empty_value());
        }
        if !status.is_success() {
            return Err(format!("Status: {}", status.as_u16()));
        }
        match body["kind"].as_str() {
            Some("track") => {
                if body["policy"].as_str() == Some("BLOCK") {
                    return Ok(error_value(
                        "This track is not available in your country (geo-blocked policy: BLOCK).",
                        "GeoBlocked",
                    ));
                }
                let transcodings = body["media"]["transcodings"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default();
                if !transcodings.is_empty() && transcodings.iter().all(|t| is_drm(protocol(t))) {
                    return Ok(error_value(
                        "Track only provides DRM-protected SoundCloud streams, which are not supported.",
                        "DRMProtected",
                    ));
                }
                let (track, plugin) = build_track(&body).ok_or("Invalid track response")?;
                Ok(single_track_value(track_value(&track, plugin)))
            }
            Some("playlist") => self.playlist(&body, limit).await,
            Some("user") => self.user_tracks(&body, limit).await,
            Some(_) => Ok(empty_value()),
            None => Err("Invalid response".into()),
        }
    }

    async fn search(&self, query: &str, kind: SearchType, limit: usize) -> Result<Value, String> {
        if query.is_empty() {
            return Err("Invalid query".into());
        }
        let mut params = vec![
            ("q", query.to_string()),
            ("limit", limit.to_string()),
            ("offset", "0".into()),
            ("linked_partitioning", "1".into()),
        ];
        if kind == SearchType::All {
            params.push(("facet", "model".into()));
        }
        let (status, body) = self.api(kind.endpoint(), &params).await?;
        if !status.is_success() {
            return Err(format!("Status: {}", status.as_u16()));
        }
        let collection = body["collection"].as_array().cloned().unwrap_or_default();
        debug!(
            tag = "sources",
            "SoundCloud search '{query}' returned {} item(s).",
            collection.len()
        );
        Ok(search_value(process_search(&collection, kind, limit)))
    }

    async fn playlist(&self, body: &Value, limit: usize) -> Result<Value, String> {
        let mut complete: Vec<Value> = Vec::new();
        let mut ids: Vec<i64> = Vec::new();
        for entry in body["tracks"].as_array().into_iter().flatten() {
            if entry["title"].is_string() && entry["user"].is_object() {
                complete.push(entry.clone());
            } else if let Some(id) = entry["id"].as_i64() {
                ids.push(id);
            }
        }
        let needed = limit.saturating_sub(complete.len());
        ids.truncate(needed);
        // Playlist entries often come as bare ids. Fetch them in batches.
        let mut batches = tokio::task::JoinSet::new();
        for (index, chunk) in ids.chunks(BATCH_SIZE).enumerate() {
            let this = self.clone();
            let joined = chunk
                .iter()
                .map(i64::to_string)
                .collect::<Vec<_>>()
                .join(",");
            batches.spawn(async move {
                let result = this.api("/tracks", &[("ids", joined)]).await;
                (index, result)
            });
        }
        let mut fetched: Vec<(usize, Vec<Value>)> = Vec::new();
        while let Some(joined) = batches.join_next().await {
            if let Ok((index, Ok((_, Value::Array(tracks))))) = joined {
                fetched.push((index, tracks));
            }
        }
        fetched.sort_by_key(|(index, _)| *index);
        for (_, tracks) in fetched {
            complete.extend(tracks);
        }

        let tracks: Vec<(Track, Value)> = complete
            .iter()
            .take(limit)
            .filter(|t| t["title"].is_string())
            .filter_map(build_track)
            .collect();
        let artwork = non_empty(&body["artwork_url"])
            .or_else(|| tracks.iter().find_map(|(t, _)| t.artwork_url.clone()))
            .map(|url| upgrade_artwork(&url))
            .unwrap_or_default();
        let total = body["track_count"]
            .as_u64()
            .or_else(|| body["tracks"].as_array().map(|t| t.len() as u64))
            .unwrap_or(tracks.len() as u64);
        let plugin = json!({
            "type": "playlist",
            "identifier": text_or_number(&body["id"]).unwrap_or_default(),
            "url": body["permalink_url"].as_str().unwrap_or_default(),
            "artworkUrl": artwork,
            "author": body["user"]["username"].as_str().unwrap_or_default().trim(),
            "authorUrl": body["user"]["permalink_url"],
            "isAlbum": body["set_type"].as_str() == Some("album"),
            "createdAt": body["created_at"],
            "totalTracks": total,
            "isPartial": total > tracks.len() as u64,
        });
        let name = non_empty(&body["title"]).unwrap_or_else(|| "Untitled playlist".into());
        let values = tracks
            .iter()
            .map(|(t, p)| track_value(t, p.clone()))
            .collect();
        Ok(playlist_value(&name, plugin, values))
    }

    async fn user_tracks(&self, user: &Value, limit: usize) -> Result<Value, String> {
        let id = text_or_number(&user["id"]).ok_or("Invalid user response")?;
        let (status, body) = self
            .api(
                &format!("/users/{id}/tracks"),
                &[("limit", BATCH_SIZE.min(limit).to_string())],
            )
            .await?;
        if !status.is_success() {
            return Err(format!("Status: {}", status.as_u16()));
        }
        let tracks: Vec<Value> = body["collection"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|t| t["id"].is_number())
            .filter_map(build_track)
            .map(|(t, p)| track_value(&t, p))
            .collect();
        let name = format!(
            "{}'s Tracks",
            non_empty(&user["username"]).unwrap_or_else(|| "SoundCloud User".into())
        );
        Ok(playlist_value(&name, json!({}), tracks))
    }

    /// Resolves the audio URL of a track (an mp3/aac file or an HLS playlist).
    pub async fn stream(&self, track: &Track) -> Result<StreamSpec, String> {
        let track_url = format!("https://api.soundcloud.com/tracks/{}", track.identifier);
        let (status, body) = self.api("/resolve", &[("url", track_url)]).await?;
        if !status.is_success() {
            return Err(format!(
                "SoundCloud answered {} for this track",
                status.as_u16()
            ));
        }
        if let Some(message) = body["errors"][0]["error_message"].as_str() {
            return Err(message.to_string());
        }
        let selected = select_transcoding(&body).map_err(|(message, _)| message)?;
        let client_id = self.client_id().await?;
        let auth_url = format!(
            "{}?client_id={client_id}",
            selected["url"].as_str().unwrap_or_default()
        );
        let response = self.http
            .get(&auth_url)
            .send()
            .await
            .map_err(|error| format!("could not resolve the stream URL: {error}"))?;
        let final_url = if response.url().as_str() != auth_url {
            Some(response.url().to_string())
        } else if response.status().is_success() {
            response
                .json::<Value>()
                .await
                .ok()
                .and_then(|json| json["url"].as_str().map(str::to_owned))
                .or(Some(auth_url.clone()))
        } else {
            None
        }
        .ok_or("Failed to resolve stream URL")?;
        let snipped =
            selected["snipped"].as_bool() == Some(true) || body["policy"].as_str() == Some("SNIP");
        if final_url.contains("cf-preview-media.sndcdn.com")
            || final_url.contains("/preview/")
            || snipped
        {
            return Err("Track only has a 30 second preview on SoundCloud".into());
        }
        Ok(StreamSpec::plain(final_url))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognises_soundcloud_identifiers() {
        for id in [
            "scsearch:daft punk",
            "https://soundcloud.com/artist/song",
            "https://soundcloud.com/artist/sets/my-set",
            "https://m.soundcloud.com/artist/song",
            "https://on.soundcloud.com/AbC123",
            "https://soundcloud.com/artist",
            "https://soundcloud.com/search/sounds?q=hello",
            "https://api.soundcloud.com/tracks/12345",
        ] {
            assert!(SoundCloud::matches(id), "{id}");
        }
        for id in [
            "https://youtube.com/watch?v=abc",
            "spsearch:x",
            "https://example.com/soundcloud.com/a/b",
        ] {
            assert!(!SoundCloud::matches(id), "{id}");
        }
    }

    #[test]
    fn search_identifiers_carry_a_type() {
        assert_eq!(
            parse_search("scsearch:hello world"),
            (SearchType::Tracks, "hello world".into())
        );
        assert_eq!(
            parse_search("scsearch:users:daft punk"),
            (SearchType::Users, "daft punk".into())
        );
        assert_eq!(
            parse_search("scsearch:playlists:chill"),
            (SearchType::Playlists, "chill".into())
        );
        // A colon that is not a type keyword belongs to the query.
        assert_eq!(
            parse_search("scsearch:re: zero"),
            (SearchType::Tracks, "re: zero".into())
        );
    }

    #[test]
    fn finds_the_client_id_in_page_and_script_text() {
        let id = "a1B2c3D4e5F6g7H8i9J0k1L2m3N4o5P6";
        let script = format!("...,client_id:\"{id}\",env:\"prod\"...");
        assert_eq!(&client_id_pattern().captures(&script).unwrap()[1], id);
        let url = format!("https://api-v2.soundcloud.com/x?client_id={id}&y=1");
        assert_eq!(&client_id_pattern().captures(&url).unwrap()[1], id);
        assert!(client_id_pattern().captures("nothing here").is_none());
    }

    #[test]
    fn upgrades_artwork_size() {
        assert_eq!(
            upgrade_artwork("https://i1.sndcdn.com/artworks-abc-large.jpg"),
            "https://i1.sndcdn.com/artworks-abc-t500x500.jpg"
        );
        assert_eq!(upgrade_artwork("https://x/y.png"), "https://x/y.png");
    }

    fn track_json() -> Value {
        json!({
            "kind": "track", "id": 123, "title": "Song", "duration": 200000,
            "permalink_url": "https://soundcloud.com/a/song", "artwork_url": "https://i/a-large.jpg",
            "user": {"username": "Artist"}, "publisher_metadata": {"isrc": "USX"},
            "policy": "ALLOW"
        })
    }

    #[test]
    fn builds_tracks_with_policy_info() {
        let (track, plugin) = build_track(&track_json()).unwrap();
        assert_eq!(track.identifier, "123");
        assert_eq!(track.author, "Artist");
        assert_eq!(track.source_name, "soundcloud");
        assert_eq!(track.isrc.as_deref(), Some("USX"));
        assert_eq!(plugin, json!({"policy": "ALLOW", "playback": "FULL"}));
        let mut snipped = track_json();
        snipped["policy"] = json!("SNIP");
        assert_eq!(build_track(&snipped).unwrap().1["playback"], "PARTIAL");
    }

    #[test]
    fn search_skips_blocked_tracks_and_other_kinds() {
        let mut blocked = track_json();
        blocked["policy"] = json!("BLOCK");
        blocked["id"] = json!(9);
        let collection = vec![
            track_json(),
            blocked,
            json!({"kind": "user", "id": 5, "username": "U"}),
        ];
        assert_eq!(process_search(&collection, SearchType::Tracks, 10).len(), 1);
        assert_eq!(process_search(&collection, SearchType::Users, 10).len(), 1);
        assert_eq!(process_search(&collection, SearchType::All, 10).len(), 2);
        assert_eq!(process_search(&collection, SearchType::All, 1).len(), 1);
    }

    #[test]
    fn transcoding_choice_prefers_progressive_mp3() {
        let body = json!({"media": {"transcodings": [
            {"url": "https://hls-aac", "quality": "hq", "format": {"protocol": "hls", "mime_type": "audio/mp4; codecs=\"mp4a.40.2\""}},
            {"url": "https://prog-mp3", "format": {"protocol": "progressive", "mime_type": "audio/mpeg"}},
            {"url": "https://drm", "format": {"protocol": "ctr-encrypted-hls", "mime_type": "audio/mp4"}}
        ]}});
        assert_eq!(
            select_transcoding(&body).unwrap()["url"],
            "https://prog-mp3"
        );
    }

    #[test]
    fn transcoding_choice_falls_back_and_reports_problems() {
        let hls_only = json!({"media": {"transcodings": [
            {"url": "https://hls-std", "format": {"protocol": "hls", "mime_type": "audio/mp4"}},
            {"url": "https://hls-hq", "quality": "hq", "format": {"protocol": "hls", "mime_type": "audio/mp4"}}
        ]}});
        assert_eq!(
            select_transcoding(&hls_only).unwrap()["url"],
            "https://hls-hq"
        );

        let drm = json!({"media": {"transcodings": [
            {"url": "u", "format": {"protocol": "cbc-encrypted-hls", "mime_type": "audio/mp4"}}
        ]}});
        assert_eq!(select_transcoding(&drm).unwrap_err().1, "DRMProtected");
        assert_eq!(
            select_transcoding(&json!({"policy": "BLOCK"}))
                .unwrap_err()
                .1,
            "GeoBlocked"
        );
        assert!(select_transcoding(&json!({})).is_err());

        let legacy = json!({"hls_aac_160_url": "https://legacy160"});
        assert_eq!(
            select_transcoding(&legacy).unwrap()["url"],
            "https://legacy160"
        );
    }
}
