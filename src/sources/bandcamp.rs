// whimslink/src/sources/bandcamp.rs
//
// Bandcamp, ported from NodeLink: bcsearch, track and album pages, and fan
// playlists. Streams are the 128 kbps mp3 the site itself plays.

use super::common::{
    empty_value, error_value, http, non_empty, playlist_value, search_value, single_track_value,
    text_or_number, track_value, StreamSpec,
};
use super::track::Track;
use regex::Regex;
use serde_json::{json, Value};
use std::sync::OnceLock;
use tracing::warn;

const SEARCH_URL: &str = "https://bandcamp.com/api/bcsearch_public_api/1/autocomplete_elastic";
const PLAYER_API: &str = "https://bandcamp.com/api/player/2/player_data_web";
const CHALLENGE_MARKER: &str = "<title>Client Challenge</title>";

fn re(cell: &'static OnceLock<Regex>, pattern: &str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pattern).expect("valid built-in regex"))
}
fn track_pattern() -> &'static Regex {
    static C: OnceLock<Regex> = OnceLock::new();
    re(
        &C,
        r"^https?://([^/]+)\.bandcamp\.com/(track|album)/([^/?]+)",
    )
}
fn playlist_pattern() -> &'static Regex {
    static C: OnceLock<Regex> = OnceLock::new();
    re(
        &C,
        r"^https?://(?:www\.)?bandcamp\.com/([^/?#]+)/playlist/([^/?#]+)",
    )
}
fn tralbum_pattern() -> &'static Regex {
    static C: OnceLock<Regex> = OnceLock::new();
    re(&C, r#"data-tralbum="([^"]*)""#)
}
fn json_ld_pattern() -> &'static Regex {
    static C: OnceLock<Regex> = OnceLock::new();
    re(
        &C,
        r#"(?s)<script\s+type="application/ld\+json"\s*>(.*?)</script>"#,
    )
}
fn stream_url_pattern() -> &'static Regex {
    static C: OnceLock<Regex> = OnceLock::new();
    re(&C, r#"https?://t4\.bcbits\.com/stream/[^"'\s]+"#)
}
fn playlist_element_pattern() -> &'static Regex {
    static C: OnceLock<Regex> = OnceLock::new();
    re(&C, r#"(?i)<[a-z][^>]*\sid="PlaylistPage"[^>]*>"#)
}
fn data_blob_pattern() -> &'static Regex {
    static C: OnceLock<Regex> = OnceLock::new();
    re(&C, r#"\sdata-blob="([^"]*)""#)
}

pub fn matches(identifier: &str) -> bool {
    let id = identifier.trim();
    id.to_ascii_lowercase().starts_with("bcsearch")
        || track_pattern().is_match(id)
        || playlist_pattern().is_match(id)
}

fn decode_entities(value: &str) -> String {
    static HEX: OnceLock<Regex> = OnceLock::new();
    static DEC: OnceLock<Regex> = OnceLock::new();
    let step = value
        .replace("&quot;", "\"")
        .replace("&#34;", "\"")
        .replace("&#39;", "'")
        .replace("&#x27;", "'")
        .replace("&apos;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&nbsp;", " ");
    let step = re(&HEX, r"&#x([0-9a-fA-F]+);").replace_all(&step, |caps: &regex::Captures| {
        u32::from_str_radix(&caps[1], 16)
            .ok()
            .and_then(char::from_u32)
            .map(String::from)
            .unwrap_or_default()
    });
    let step = re(&DEC, r"&#(\d+);").replace_all(&step, |caps: &regex::Captures| {
        caps[1]
            .parse::<u32>()
            .ok()
            .and_then(char::from_u32)
            .map(String::from)
            .unwrap_or_default()
    });
    step.replace("&amp;", "&")
}

fn normalize(value: &Value) -> Option<String> {
    let text = decode_entities(value.as_str()?)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    (!text.is_empty()).then_some(text)
}

fn art_url(art_id: &Value) -> Option<String> {
    text_or_number(art_id).map(|id| format!("https://f4.bcbits.com/img/a{id}_10.jpg"))
}

fn duration_ms(seconds: &Value) -> i64 {
    seconds
        .as_f64()
        .filter(|s| *s > 0.0)
        .map(|s| (s * 1000.0).round() as i64)
        .unwrap_or(-1)
}

fn last_segment(url: &str) -> String {
    url.split(['?', '#'])
        .next()
        .unwrap_or(url)
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or(url)
        .to_string()
}

fn make_track(
    identifier: String,
    title: Option<String>,
    author: Option<String>,
    length: i64,
    uri: String,
    artwork: Option<String>,
    isrc: Option<String>,
) -> Value {
    let track = Track {
        identifier,
        title: title.unwrap_or_else(|| "Unknown Title".into()),
        author: author.unwrap_or_else(|| "Unknown Artist".into()),
        length: length.max(0),
        is_stream: false,
        uri: Some(uri),
        artwork_url: artwork,
        isrc,
        source_name: "bandcamp".into(),
    };
    track_value(&track, json!({}))
}

struct Page {
    raw: String,
    tralbum: Option<Value>,
    json_ld: Option<Value>,
}

async fn fetch_page(url: &str) -> Result<Page, String> {
    let response = http()
        .get(url)
        .send()
        .await
        .map_err(|error| format!("Failed to fetch the Bandcamp page: {error}"))?;
    if !response.status().is_success() {
        return Err(format!(
            "Bandcamp answered {} for this page",
            response.status().as_u16()
        ));
    }
    let raw = response
        .text()
        .await
        .map_err(|error| format!("Bandcamp sent an unreadable page: {error}"))?;
    if raw.contains(CHALLENGE_MARKER) {
        return Err("Bandcamp is showing a bot challenge page".into());
    }
    Ok(Page {
        tralbum: parse_tralbum(&raw),
        json_ld: parse_json_ld(&raw),
        raw,
    })
}

fn parse_tralbum(page: &str) -> Option<Value> {
    let raw = tralbum_pattern().captures(page)?.get(1)?.as_str();
    serde_json::from_str(&decode_entities(raw)).ok()
}

fn parse_json_ld(page: &str) -> Option<Value> {
    serde_json::from_str(json_ld_pattern().captures(page)?.get(1)?.as_str().trim()).ok()
}

/// "P00H05M20S" style durations from the page's JSON-LD.
fn parse_iso_duration(iso: &str) -> i64 {
    static C: OnceLock<Regex> = OnceLock::new();
    let Some(found) = re(
        &C,
        r"P(?:(\d+)D)?(?:T)?(?:(\d+)H)?(?:(\d+)M)?(?:(\d+(?:\.\d+)?)S)?",
    )
    .captures(iso) else {
        return -1;
    };
    let number = |index: usize| {
        found
            .get(index)
            .and_then(|m| m.as_str().parse::<f64>().ok())
            .unwrap_or(0.0)
    };
    let total = number(1) * 86_400.0 + number(2) * 3_600.0 + number(3) * 60.0 + number(4);
    if total > 0.0 {
        (total * 1000.0).round() as i64
    } else {
        -1
    }
}

fn track_identifier(item: &Value, fallback_url: &str) -> String {
    text_or_number(&item["track_id"])
        .or_else(|| text_or_number(&item["id"]))
        .unwrap_or_else(|| last_segment(fallback_url))
}

fn absolute(link: &str, parent: &str) -> Option<String> {
    reqwest::Url::parse(parent)
        .ok()?
        .join(link)
        .ok()
        .map(|url| url.to_string())
}

pub async fn load(identifier: &str, limit: usize) -> Value {
    match load_inner(identifier.trim(), limit).await {
        Ok(value) => value,
        Err(message) => {
            warn!(tag = "sources", "Bandcamp load failed: {message}");
            error_value(&message, "Bandcamp load failed")
        }
    }
}

async fn load_inner(identifier: &str, limit: usize) -> Result<Value, String> {
    if identifier.to_ascii_lowercase().starts_with("bcsearch") {
        let query = identifier["bcsearch".len()..]
            .trim_start_matches(':')
            .trim();
        return search(query, limit).await;
    }
    if playlist_pattern().is_match(identifier) {
        return playlist(identifier, limit).await;
    }
    let page = fetch_page(identifier).await?;
    let Some(tralbum) = page.tralbum.filter(|t| {
        t["trackinfo"]
            .as_array()
            .is_some_and(|list| !list.is_empty())
    }) else {
        return Ok(empty_value());
    };
    let json_ld = page.json_ld.unwrap_or(Value::Null);
    let artwork = art_url(&tralbum["art_id"]).or_else(|| non_empty(&json_ld["image"]));
    let author = normalize(&tralbum["artist"])
        .or_else(|| normalize(&json_ld["byArtist"]["name"]))
        .unwrap_or_else(|| "Unknown Artist".into());
    let infos = tralbum["trackinfo"].as_array().cloned().unwrap_or_default();

    if infos.len() > 1 {
        let tracks: Vec<Value> = infos
            .iter()
            .filter_map(|item| {
                let url = absolute(item["title_link"].as_str()?, identifier)?;
                Some(make_track(
                    track_identifier(item, &url),
                    normalize(&item["title"]),
                    Some(author.clone()),
                    duration_ms(&item["duration"]),
                    url,
                    artwork.clone(),
                    None,
                ))
            })
            .take(limit)
            .collect();
        let is_album = tralbum["current"]["type"].as_str() == Some("album")
            || tralbum["item_type"].as_str() == Some("album");
        let plugin = json!({
            "type": if is_album { "album" } else { "playlist" },
            "identifier": text_or_number(&tralbum["id"]).or_else(|| text_or_number(&tralbum["current"]["id"])).unwrap_or_default(),
            "url": non_empty(&tralbum["url"]).unwrap_or_else(|| identifier.to_string()),
            "artworkUrl": artwork,
            "author": author,
            "isAlbum": is_album,
            "createdAt": tralbum["current"]["release_date"],
            "totalTracks": tracks.len(),
        });
        let name =
            normalize(&tralbum["current"]["title"]).unwrap_or_else(|| "BandCamp Playlist".into());
        return Ok(playlist_value(&name, plugin, tracks));
    }

    let item = &infos[0];
    let isrc = non_empty(&tralbum["current"]["isrc"]).or_else(|| non_empty(&json_ld["isrcCode"]));
    let length = match duration_ms(&item["duration"]) {
        -1 => json_ld["duration"]
            .as_str()
            .map(parse_iso_duration)
            .unwrap_or(-1),
        known => known,
    };
    Ok(single_track_value(make_track(
        track_identifier(item, identifier),
        normalize(&item["title"]),
        Some(author),
        length,
        identifier.to_string(),
        artwork,
        isrc,
    )))
}

async fn search(query: &str, limit: usize) -> Result<Value, String> {
    if query.is_empty() {
        return Ok(empty_value());
    }
    let response = http()
        .post(SEARCH_URL)
        .json(
            &json!({"search_text": query, "search_filter": "t", "full_page": true, "fan_id": null}),
        )
        .send()
        .await
        .map_err(|error| format!("Bandcamp search failed: {error}"))?;
    if !response.status().is_success() {
        return Err(format!(
            "BandCamp search API returned status {}.",
            response.status().as_u16()
        ));
    }
    let body: Value = response
        .json()
        .await
        .map_err(|error| format!("Bandcamp sent an unreadable response: {error}"))?;
    let tracks: Vec<Value> = body["auto"]["results"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| {
            let title = non_empty(&item["name"])?;
            let uri = non_empty(&item["item_url_path"])?;
            let artwork = if item["art_id"].is_null() {
                non_empty(&item["img"])
            } else {
                art_url(&item["art_id"])
            };
            Some(make_track(
                text_or_number(&item["id"]).unwrap_or_else(|| last_segment(&uri)),
                Some(title),
                non_empty(&item["band_name"]),
                -1,
                uri,
                artwork,
                None,
            ))
        })
        .take(limit)
        .collect();
    Ok(search_value(tracks))
}

fn parse_playlist_blob(page: &str) -> Option<Value> {
    let element = playlist_element_pattern().find(page)?.as_str();
    let raw = data_blob_pattern().captures(element)?.get(1)?.as_str();
    let blob: Value = serde_json::from_str(&decode_entities(raw)).ok()?;
    let tracklist = blob["appData"]["tracklist"].clone();
    tracklist["tracks"].is_array().then_some(tracklist)
}

async fn playlist(url: &str, limit: usize) -> Result<Value, String> {
    let page = fetch_page(url).await?;
    let Some(first) = parse_playlist_blob(&page.raw) else {
        return Ok(empty_value());
    };

    let mut items: Vec<Value> = Vec::new();
    let add = |items: &mut Vec<Value>, page: &Value| {
        for item in page["tracks"].as_array().into_iter().flatten() {
            if item["url"].is_string() && item["isStreamingDisabled"].as_bool() != Some(true) {
                items.push(item.clone());
            }
        }
    };
    add(&mut items, &first);

    let mut cursor = if !first["itemType"].is_null() && !first["itemId"].is_null() {
        first["nextCursor"].clone()
    } else {
        Value::Null
    };
    while !cursor.is_null() && items.len() < limit {
        let response = http()
            .post(PLAYER_API)
            .json(&json!({"item_type": first["itemType"], "item_id": first["itemId"], "next_cursor": cursor}))
            .send()
            .await;
        let Ok(response) = response else { break };
        let Ok(body) = response.json::<Value>().await else {
            break;
        };
        let next = body.get("tracklist").cloned().unwrap_or(body);
        if !next["tracks"].as_array().is_some_and(|t| !t.is_empty()) {
            break;
        }
        add(&mut items, &next);
        if next["nextCursor"] == cursor {
            break;
        }
        cursor = next["nextCursor"].clone();
    }

    let tracks: Vec<Value> = items
        .iter()
        .take(limit)
        .filter_map(|item| {
            let uri = item["url"].as_str()?.to_string();
            let art = if item["artId"].is_null() {
                &item["album"]["artId"]
            } else {
                &item["artId"]
            };
            Some(make_track(
                text_or_number(&item["id"])?,
                normalize(&item["title"]),
                normalize(&item["artistName"]),
                duration_ms(&item["duration"]),
                uri,
                art_url(art),
                None,
            ))
        })
        .collect();

    let total = first["tracksSummary"]["totalCount"]
        .as_u64()
        .unwrap_or(tracks.len() as u64);
    let artwork = match text_or_number(&first["imageId"]) {
        Some(id) if first["isArt"].as_bool() == Some(true) => {
            Some(format!("https://f4.bcbits.com/img/a{id}_10.jpg"))
        }
        Some(id) => Some(format!("https://f4.bcbits.com/img/{id}_4x3t_500.webp")),
        None => None,
    };
    let plugin = json!({
        "type": "playlist",
        "identifier": text_or_number(&first["itemId"]),
        "url": non_empty(&first["itemUrl"]).unwrap_or_else(|| url.to_string()),
        "artworkUrl": artwork,
        "author": normalize(&first["attribution"]["name"]),
        "totalTracks": total,
        "isPartial": total > tracks.len() as u64,
    });
    let name = normalize(&first["title"]).unwrap_or_else(|| "BandCamp Playlist".into());
    Ok(playlist_value(&name, plugin, tracks))
}

/// Finds the mp3 URL of a track on its Bandcamp page.
fn extract_stream_url(page: &str, track_id: &str) -> Option<String> {
    if let Some(tralbum) = parse_tralbum(page) {
        let infos = tralbum["trackinfo"].as_array().cloned().unwrap_or_default();
        let item = infos
            .iter()
            .find(|t| {
                text_or_number(&t["track_id"]).as_deref() == Some(track_id)
                    || text_or_number(&t["id"]).as_deref() == Some(track_id)
            })
            .or_else(|| infos.first());
        if let Some(url) = item.and_then(|t| t["file"]["mp3-128"].as_str()) {
            return Some(decode_entities(url));
        }
    }
    stream_url_pattern()
        .find(&decode_entities(page))
        .map(|found| found.as_str().to_string())
}

pub async fn stream(track: &Track) -> Result<StreamSpec, String> {
    let uri = track
        .uri
        .as_deref()
        .filter(|uri| track_pattern().is_match(uri) || playlist_pattern().is_match(uri))
        .ok_or("Invalid Bandcamp track URI.")?;
    let page = fetch_page(uri).await?;
    let url = extract_stream_url(&page.raw, &track.identifier)
        .ok_or("No stream URL was found in the page content.")?;
    Ok(StreamSpec::plain(url))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page_with(tralbum: &str) -> String {
        let escaped = tralbum.replace('"', "&quot;");
        format!(r#"<html><div id="pagedata" data-tralbum="{escaped}"></div></html>"#)
    }

    #[test]
    fn recognises_bandcamp_identifiers() {
        for id in [
            "bcsearch:carpenter brut",
            "https://carpenterbrut.bandcamp.com/track/maniac-feat-yann-ligner",
            "https://carpenterbrut.bandcamp.com/album/trilogy",
            "https://bandcamp.com/someone/playlist/my-mix",
        ] {
            assert!(matches(id), "{id}");
        }
        assert!(!matches("https://bandcamp.com/"));
        assert!(!matches("https://soundcloud.com/a/b"));
    }

    #[test]
    fn decodes_html_entities() {
        assert_eq!(
            decode_entities("Tom &amp; Jerry&#39;s &quot;x&quot; &#x41;&#66;"),
            "Tom & Jerry's \"x\" AB"
        );
        assert_eq!(normalize(&json!("  a   b \n c ")).as_deref(), Some("a b c"));
        assert_eq!(normalize(&json!("   ")), None);
    }

    #[test]
    fn reads_the_stream_url_from_the_embedded_page_data() {
        let tralbum = r#"{"trackinfo":[
            {"track_id":1,"title":"A","file":{"mp3-128":"https://t4.bcbits.com/stream/aaa?p=0&amp;ts=1"}},
            {"track_id":2,"title":"B","file":{"mp3-128":"https://t4.bcbits.com/stream/bbb"}}]}"#;
        let page = page_with(tralbum);
        assert_eq!(
            extract_stream_url(&page, "2").as_deref(),
            Some("https://t4.bcbits.com/stream/bbb")
        );
        // An unknown id falls back to the first track.
        assert_eq!(
            extract_stream_url(&page, "99").as_deref(),
            Some("https://t4.bcbits.com/stream/aaa?p=0&ts=1")
        );
    }

    #[test]
    fn falls_back_to_scanning_the_page_for_a_stream_url() {
        let page = r#"<a href="https://t4.bcbits.com/stream/zzz?token=1">x</a>"#;
        assert_eq!(
            extract_stream_url(page, "1").as_deref(),
            Some("https://t4.bcbits.com/stream/zzz?token=1")
        );
        assert_eq!(extract_stream_url("<html></html>", "1"), None);
    }

    #[test]
    fn parses_durations() {
        assert_eq!(duration_ms(&json!(215.5)), 215_500);
        assert_eq!(duration_ms(&json!(null)), -1);
        assert_eq!(parse_iso_duration("P00H05M20S"), 320_000);
        assert_eq!(parse_iso_duration("nonsense"), -1);
    }

    #[test]
    fn parses_the_playlist_blob() {
        let blob = r#"{"appData":{"tracklist":{"title":"Mix","tracks":[{"id":1,"url":"https://x/track/a"}],"nextCursor":null}}}"#.replace('"', "&quot;");
        let page = format!(r#"<div id="PlaylistPage" data-blob="{blob}"></div>"#);
        let parsed = parse_playlist_blob(&page).unwrap();
        assert_eq!(parsed["title"], "Mix");
        assert!(parse_playlist_blob("<div></div>").is_none());
    }

    #[test]
    fn builds_artwork_urls_and_identifiers() {
        assert_eq!(
            art_url(&json!(12345)).as_deref(),
            Some("https://f4.bcbits.com/img/a12345_10.jpg")
        );
        assert_eq!(art_url(&json!(null)), None);
        assert_eq!(
            last_segment("https://a.bandcamp.com/track/song-name?x=1"),
            "song-name"
        );
        assert_eq!(
            absolute("/track/x", "https://a.bandcamp.com/album/y").as_deref(),
            Some("https://a.bandcamp.com/track/x")
        );
    }
}
