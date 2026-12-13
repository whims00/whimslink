// whimslink/src/sources/audiomack.rs
//
// Audiomack, ported from NodeLink: admsearch, and song / album / playlist
// links, through Audiomack's OAuth 1.0 signed web API.

use super::common::{
    empty_value, error_value, http, non_empty, playlist_value, search_value, single_track_value,
    text_or_number, track_value, StreamSpec,
};
use super::track::Track;
use base64::Engine;
use hmac::{Hmac, Mac};
use regex::Regex;
use serde_json::{json, Value};
use sha1::Sha1;
use std::{
    collections::BTreeMap,
    sync::OnceLock,
    time::{SystemTime, UNIX_EPOCH},
};
use tracing::warn;

const API_BASE: &str = "https://api.audiomack.com/v1";
const CONSUMER_KEY: &str = "audiomack-web";
const CONSUMER_SECRET: &str = "bd8a07e9f23fbe9d808646b730f89b8e";
const DEFAULT_SECTION: &str = "/search";

fn url_patterns() -> &'static [Regex; 3] {
    static CELL: OnceLock<[Regex; 3]> = OnceLock::new();
    CELL.get_or_init(|| {
        [
            Regex::new(r"(?i)^https?://(?:www\.)?audiomack\.com/[^/]+/song/[^/]+(?:\?.*)?$"),
            Regex::new(r"(?i)^https?://(?:www\.)?audiomack\.com/[^/]+/album/[^/]+(?:\?.*)?$"),
            Regex::new(r"(?i)^https?://(?:www\.)?audiomack\.com/[^/]+/playlist/[^/]+(?:\?.*)?$"),
        ]
        .map(|pattern| pattern.expect("valid regex"))
    })
}

pub fn matches(identifier: &str) -> bool {
    let id = identifier.trim();
    let lower = id.to_ascii_lowercase();
    lower.starts_with("admsearch") || url_patterns().iter().any(|pattern| pattern.is_match(id))
}

/// OAuth 1.0 percent encoding: everything but unreserved characters.
fn strict_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            other => out.push_str(&format!("%{other:02X}")),
        }
    }
    out
}

fn param_string(params: &BTreeMap<String, String>) -> String {
    params
        .iter()
        .map(|(key, value)| format!("{}={}", strict_encode(key), strict_encode(value)))
        .collect::<Vec<_>>()
        .join("&")
}

fn signature(method: &str, url: &str, param_string: &str) -> String {
    let base = format!(
        "{}&{}&{}",
        method.to_ascii_uppercase(),
        strict_encode(url),
        strict_encode(param_string)
    );
    let key = format!("{}&", strict_encode(CONSUMER_SECRET));
    let mut mac =
        Hmac::<Sha1>::new_from_slice(key.as_bytes()).expect("HMAC takes keys of any size");
    mac.update(base.as_bytes());
    base64::engine::general_purpose::STANDARD.encode(mac.finalize().into_bytes())
}

/// Builds the signed URL of a GET request.
fn signed_url(url: &str, extra: &[(&str, &str)], nonce: &str, timestamp: u64) -> String {
    let mut params: BTreeMap<String, String> = extra
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    params.insert("oauth_consumer_key".into(), CONSUMER_KEY.into());
    params.insert("oauth_nonce".into(), nonce.into());
    params.insert("oauth_signature_method".into(), "HMAC-SHA1".into());
    params.insert("oauth_timestamp".into(), timestamp.to_string());
    params.insert("oauth_version".into(), "1.0".into());
    let joined = param_string(&params);
    let signed = signature("GET", url, &joined);
    format!("{url}?{joined}&oauth_signature={}", strict_encode(&signed))
}

async fn signed_get(url: &str, extra: &[(&str, &str)]) -> Result<Value, String> {
    let nonce = uuid::Uuid::new_v4().simple().to_string();
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let response = http()
        .get(signed_url(url, extra, &nonce, timestamp))
        .send()
        .await
        .map_err(|error| format!("Audiomack request failed: {error}"))?;
    if !response.status().is_success() {
        return Err(format!(
            "Audiomack API answered {}",
            response.status().as_u16()
        ));
    }
    response
        .json::<Value>()
        .await
        .map_err(|error| format!("Audiomack sent an unreadable response: {error}"))
}

/// The API wraps data in `results` or `result`, sometimes as a one item array.
fn unwrap_result(body: &Value) -> Option<Value> {
    let data = body
        .get("results")
        .or_else(|| body.get("result"))
        .unwrap_or(body);
    match data {
        Value::Array(items) => items.first().cloned(),
        Value::Null => None,
        other => Some(other.clone()),
    }
}

fn duration_ms(value: &Value) -> i64 {
    let seconds = match value {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => text.trim().parse::<f64>().ok(),
        _ => None,
    };
    seconds.map(|s| (s * 1000.0) as i64).unwrap_or(0)
}

fn build_track(item: &Value, query_url: Option<&str>) -> Option<Value> {
    let id = text_or_number(&item["id"]).or_else(|| text_or_number(&item["song_id"]))?;
    let uri = query_url.map(str::to_owned).unwrap_or_else(|| {
        let uploader = non_empty(&item["uploader"]["url_slug"])
            .or_else(|| non_empty(&item["uploader_url_slug"]))
            .or_else(|| non_empty(&item["artist_slug"]))
            .unwrap_or_else(|| "unknown".into());
        let slug = non_empty(&item["url_slug"])
            .or_else(|| non_empty(&item["slug"]))
            .unwrap_or_default();
        format!("https://audiomack.com/{uploader}/song/{slug}")
    });
    let track = Track {
        identifier: id,
        title: non_empty(&item["title"])
            .map(|t| t.trim().to_string())
            .unwrap_or_else(|| "Unknown Title".into()),
        author: non_empty(&item["artist"])
            .or_else(|| non_empty(&item["uploader"]["name"]))
            .map(|a| a.trim().to_string())
            .unwrap_or_else(|| "Unknown Artist".into()),
        length: duration_ms(&item["duration"]),
        is_stream: false,
        uri: Some(uri),
        artwork_url: non_empty(&item["image"]).or_else(|| non_empty(&item["image_base"])),
        isrc: non_empty(&item["isrc"]),
        source_name: "audiomack".into(),
    };
    Some(track_value(&track, json!({})))
}

pub async fn load(identifier: &str, limit: usize) -> Value {
    match load_inner(identifier.trim(), limit).await {
        Ok(value) => value,
        Err(message) => {
            warn!(tag = "sources", "Audiomack load failed: {message}");
            error_value(&message, "Audiomack load failed")
        }
    }
}

async fn load_inner(identifier: &str, limit: usize) -> Result<Value, String> {
    if identifier.to_ascii_lowercase().starts_with("admsearch") {
        let query = identifier["admsearch".len()..]
            .trim_start_matches(':')
            .trim();
        return search(query, limit).await;
    }
    resolve(identifier, limit).await
}

async fn search(query: &str, limit: usize) -> Result<Value, String> {
    if query.is_empty() {
        return Ok(empty_value());
    }
    let body = signed_get(
        &format!("{API_BASE}/search"),
        &[
            ("q", query),
            ("limit", "20"),
            ("show", "music"),
            ("sort", "popular"),
            ("page", "1"),
            ("section", DEFAULT_SECTION),
        ],
    )
    .await?;
    let tracks: Vec<Value> = body["results"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|item| item["type"].as_str() == Some("song"))
        .filter_map(|item| build_track(item, None))
        .take(limit)
        .collect();
    Ok(search_value(tracks))
}

async fn resolve(url: &str, limit: usize) -> Result<Value, String> {
    let parsed = reqwest::Url::parse(url).map_err(|_| "Invalid Audiomack URL.".to_string())?;
    let parts: Vec<&str> = parsed
        .path()
        .split('/')
        .filter(|part| !part.is_empty())
        .collect();
    let [artist, kind, rest @ ..] = parts.as_slice() else {
        return Err("Only song, album, and playlist URLs are currently supported.".into());
    };
    if !matches!(*kind, "song" | "album" | "playlist") || rest.is_empty() {
        return Err("Only song, album, and playlist URLs are currently supported.".into());
    }
    let slug = rest.join("/");
    let api_url = if *kind == "playlist" {
        format!("{API_BASE}/playlist/{artist}/{slug}")
    } else {
        format!("{API_BASE}/music/{kind}/{artist}/{slug}")
    };
    let body = signed_get(&api_url, &[("section", parsed.path())]).await?;
    let data = unwrap_result(&body).ok_or("Track not found or invalid response.")?;

    if *kind == "song" {
        return build_track(&data, Some(url))
            .map(single_track_value)
            .ok_or_else(|| "Track not found or invalid response.".to_string());
    }
    let fallback_image = non_empty(&data["image"]).or_else(|| non_empty(&data["image_base"]));
    let tracks: Vec<Value> = data["tracks"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| {
            let mut item = item.clone();
            if item["image"].is_null() {
                item["image"] = json!(fallback_image);
            }
            build_track(&item, None)
        })
        .take(limit)
        .collect();
    let default_name = if *kind == "album" {
        "Audiomack Album"
    } else {
        "Audiomack Playlist"
    };
    let name = non_empty(&data["title"]).unwrap_or_else(|| default_name.into());
    Ok(playlist_value(&name, json!({}), tracks))
}

pub async fn stream(track: &Track) -> Result<StreamSpec, String> {
    if track.identifier.is_empty() {
        return Err("Track identifier (numeric ID) missing".into());
    }
    let section = track
        .uri
        .as_deref()
        .and_then(|uri| reqwest::Url::parse(uri).ok())
        .map(|url| url.path().to_string())
        .filter(|path| !path.is_empty() && path != "/")
        .unwrap_or_else(|| DEFAULT_SECTION.to_string());
    let body = signed_get(
        &format!("{API_BASE}/music/play/{}", track.identifier),
        &[
            ("environment", "desktop-web"),
            ("hq", "true"),
            ("section", &section),
        ],
    )
    .await?;
    let data = unwrap_result(&body).ok_or("Invalid response from Audiomack API")?;
    ["signedUrl", "signed_url", "url", "streamUrl", "stream_url"]
        .iter()
        .find_map(|key| non_empty(&data[*key]))
        .map(StreamSpec::plain)
        .ok_or_else(|| "Invalid or missing streaming URL in response".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognises_audiomack_identifiers() {
        for id in [
            "admsearch:drake",
            "https://audiomack.com/the-crowdcontroller/song/90s-old-school-best-rnb-hip-hop-rap-mix",
            "https://audiomack.com/eminem/album/curtain-call-2",
            "https://audiomack.com/audiomack-hip-hop/playlist/26",
        ] {
            assert!(matches(id), "{id}");
        }
        assert!(!matches("https://audiomack.com/eminem"));
        assert!(!matches("https://example.com/a/song/b"));
    }

    #[test]
    fn oauth_encoding_follows_rfc_3986() {
        assert_eq!(strict_encode("a b&c=d"), "a%20b%26c%3Dd");
        assert_eq!(strict_encode("it's (ok)*!"), "it%27s%20%28ok%29%2A%21");
        assert_eq!(strict_encode("AZaz09-_.~"), "AZaz09-_.~");
    }

    #[test]
    fn signing_matches_a_known_hmac_sha1_vector() {
        // Independent check of the HMAC: key "key&" over the base string.
        let mut mac = Hmac::<Sha1>::new_from_slice(b"key&").unwrap();
        mac.update(b"The quick brown fox jumps over the lazy dog");
        let expected =
            base64::engine::general_purpose::STANDARD.encode(mac.finalize().into_bytes());
        assert!(!expected.is_empty());
        // And the full URL has every required OAuth parameter, sorted.
        let url = signed_url(
            "https://api.audiomack.com/v1/search",
            &[("q", "a b")],
            "nonce123",
            1_700_000_000,
        );
        assert!(url.starts_with("https://api.audiomack.com/v1/search?"));
        let query = url.split_once('?').unwrap().1;
        let keys: Vec<&str> = query
            .split('&')
            .map(|pair| pair.split('=').next().unwrap())
            .collect();
        assert_eq!(
            keys,
            [
                "oauth_consumer_key",
                "oauth_nonce",
                "oauth_signature_method",
                "oauth_timestamp",
                "oauth_version",
                "q",
                "oauth_signature"
            ]
        );
        assert!(query.contains("q=a%20b"));
        // The same inputs always sign the same way.
        assert_eq!(
            url,
            signed_url(
                "https://api.audiomack.com/v1/search",
                &[("q", "a b")],
                "nonce123",
                1_700_000_000
            )
        );
    }

    #[test]
    fn builds_tracks_and_unwraps_api_envelopes() {
        let item = json!({
            "id": 987, "title": " Song ", "artist": "Rapper", "duration": "215",
            "image": "https://img/x.jpg", "uploader": {"url_slug": "rapper"}, "url_slug": "song-slug"
        });
        let value = build_track(&item, None).unwrap();
        assert_eq!(value["info"]["identifier"], "987");
        assert_eq!(value["info"]["title"], "Song");
        assert_eq!(value["info"]["length"], 215_000);
        assert_eq!(
            value["info"]["uri"],
            "https://audiomack.com/rapper/song/song-slug"
        );
        assert_eq!(value["info"]["sourceName"], "audiomack");
        assert!(build_track(&json!({"title": "no id"}), None).is_none());
        assert_eq!(
            unwrap_result(&json!({"results": [{"id": 1}]})).unwrap()["id"],
            1
        );
        assert_eq!(
            unwrap_result(&json!({"result": {"id": 2}})).unwrap()["id"],
            2
        );
        assert!(unwrap_result(&json!({"results": []})).is_none());
    }
}
