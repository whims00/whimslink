// whimslink/src/sources/common.rs
//
// Pieces every extra source (SoundCloud, Deezer, Bandcamp, Audiomack) shares:
// one HTTP client, the Lavalink-shaped result builders, and what a source
// hands the player so it can stream a track.

use super::track::Track;
use reqwest::Client;
use serde_json::{json, Value};
use std::{sync::OnceLock, time::Duration};

pub const BROWSER_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

/// HTTP/1.1 only, like NodeLink's `http1makeRequest`. These CDNs and APIs
/// are happier with it.
pub fn http() -> &'static Client {
    static CLIENT: OnceLock<Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        Client::builder()
            .http1_only()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(20))
            .user_agent(BROWSER_UA)
            .build()
            .unwrap_or_default()
    })
}

/// How many results a search or collection returns when the client sets no limit.
pub const DEFAULT_LIMIT: usize = 50;

/// What the player needs to open a track's audio.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamSpec {
    pub url: String,
    /// Extra request headers ffmpeg must send (referer, cookies, ...).
    pub headers: Vec<(String, String)>,
}

impl StreamSpec {
    pub fn plain(url: String) -> Self {
        Self {
            url,
            headers: Vec::new(),
        }
    }
}

pub fn track_value(track: &Track, plugin_info: Value) -> Value {
    let mut value = track.to_json();
    value["pluginInfo"] = plugin_info;
    value
}

pub fn error_value(message: &str, cause: &str) -> Value {
    json!({
        "loadType": "error",
        "data": { "message": message, "severity": "common", "cause": cause }
    })
}

pub fn empty_value() -> Value {
    json!({ "loadType": "empty", "data": {} })
}

pub fn single_track_value(track: Value) -> Value {
    json!({ "loadType": "track", "data": track })
}

pub fn search_value(tracks: Vec<Value>) -> Value {
    if tracks.is_empty() {
        empty_value()
    } else {
        json!({ "loadType": "search", "data": tracks })
    }
}

pub fn playlist_value(name: &str, plugin_info: Value, tracks: Vec<Value>) -> Value {
    if tracks.is_empty() {
        return empty_value();
    }
    json!({
        "loadType": "playlist",
        "data": {
            "info": { "name": name, "selectedTrack": 0 },
            "pluginInfo": plugin_info,
            "tracks": tracks,
        }
    })
}

/// Reads a JSON field that may be a string or a number as a string.
pub fn text_or_number(value: &Value) -> Option<String> {
    match value {
        Value::String(text) if !text.is_empty() => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

pub fn non_empty(value: &Value) -> Option<String> {
    value
        .as_str()
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_collections_become_the_empty_load_type() {
        assert_eq!(search_value(vec![])["loadType"], "empty");
        assert_eq!(playlist_value("x", json!({}), vec![])["loadType"], "empty");
        assert_eq!(search_value(vec![json!({})])["loadType"], "search");
    }

    #[test]
    fn ids_can_be_strings_or_numbers() {
        assert_eq!(text_or_number(&json!(42)).as_deref(), Some("42"));
        assert_eq!(text_or_number(&json!("abc")).as_deref(), Some("abc"));
        assert_eq!(text_or_number(&json!("")), None);
        assert_eq!(text_or_number(&json!(null)), None);
    }
}
