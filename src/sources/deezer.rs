// whimslink/src/sources/deezer.rs
//
// Deezer, ported from NodeLink: dzsearch / dzisrc, and track, album, playlist
// and artist links, all through Deezer's public API. Deezer audio is encrypted
// and needs a paid account, so playback finds the same song on YouTube, which
// is also what NodeLink does when it has no Deezer login.

use super::common::{
    empty_value, error_value, http, non_empty, playlist_value, search_value, single_track_value,
    text_or_number, track_value,
};
use super::track::Track;
use regex::Regex;
use serde_json::{json, Value};
use std::sync::OnceLock;
use tracing::warn;

fn url_pattern() -> &'static Regex {
    static CELL: OnceLock<Regex> = OnceLock::new();
    CELL.get_or_init(|| {
        Regex::new(r"^https?://(?:www\.)?deezer\.com/(?:[a-z]+(?:-[a-z]+)?/)?(track|album|playlist|artist)/(\d+)(?:\?.*)?$")
            .expect("valid regex")
    })
}

fn short_pattern() -> &'static Regex {
    static CELL: OnceLock<Regex> = OnceLock::new();
    CELL.get_or_init(|| {
        Regex::new(r"^https?://link\.deezer\.com/s/[a-zA-Z0-9]+").expect("valid regex")
    })
}

fn kind_in_page() -> &'static Regex {
    static CELL: OnceLock<Regex> = OnceLock::new();
    CELL.get_or_init(|| Regex::new(r"/(track|album|playlist|artist)/(\d+)").expect("valid regex"))
}

pub fn matches(identifier: &str) -> bool {
    let id = identifier.trim();
    let lower = id.to_ascii_lowercase();
    lower.starts_with("dzsearch")
        || lower.starts_with("dzisrc")
        || url_pattern().is_match(id)
        || short_pattern().is_match(id)
}

fn cover(item: &Value, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| non_empty(&item[*key]))
}

fn build_track(item: &Value, artwork_fallback: Option<&str>) -> Option<Value> {
    let id = text_or_number(&item["id"])?;
    let track = Track {
        uri: non_empty(&item["link"])
            .or_else(|| Some(format!("https://www.deezer.com/track/{id}"))),
        identifier: id,
        title: non_empty(&item["title"]).unwrap_or_else(|| "Unknown Title".into()),
        author: non_empty(&item["artist"]["name"]).unwrap_or_else(|| "Unknown Artist".into()),
        length: item["duration"]
            .as_i64()
            .map(|seconds| seconds * 1000)
            .unwrap_or(0),
        is_stream: false,
        artwork_url: artwork_fallback
            .map(str::to_owned)
            .or_else(|| cover(&item["album"], &["cover_xl", "cover_big", "cover_medium"])),
        isrc: non_empty(&item["isrc"]),
        source_name: "deezer".into(),
    };
    let mut plugin = serde_json::Map::new();
    if let Some(name) = non_empty(&item["album"]["title"]) {
        plugin.insert("albumName".into(), json!(name.trim()));
    }
    if let Some(id) = text_or_number(&item["album"]["id"]) {
        plugin.insert(
            "albumUrl".into(),
            json!(format!("https://www.deezer.com/album/{id}")),
        );
    }
    if let Some(id) = text_or_number(&item["artist"]["id"]) {
        plugin.insert(
            "artistUrl".into(),
            json!(format!("https://www.deezer.com/artist/{id}")),
        );
    }
    if let Some(picture) = non_empty(&item["artist"]["picture_xl"]) {
        plugin.insert("artistArtworkUrl".into(), json!(picture));
    }
    if item["preview"].is_string() {
        plugin.insert("previewUrl".into(), item["preview"].clone());
    }
    Some(track_value(&track, Value::Object(plugin)))
}

async fn get(url: &str) -> Result<Value, String> {
    http()
        .get(url)
        .send()
        .await
        .map_err(|error| format!("Deezer request failed: {error}"))?
        .json::<Value>()
        .await
        .map_err(|error| format!("Deezer sent an unreadable response: {error}"))
}

/// Deezer reports errors inside a 200 response: `{"error": {"code": 800}}`.
fn api_error(body: &Value) -> Option<(i64, String)> {
    body.get("error")
        .filter(|error| error.is_object())
        .map(|error| {
            (
                error["code"].as_i64().unwrap_or(0),
                error["message"]
                    .as_str()
                    .unwrap_or("Deezer API error")
                    .to_string(),
            )
        })
}

pub async fn load(identifier: &str, limit: usize) -> Value {
    match load_inner(identifier.trim(), limit).await {
        Ok(value) => value,
        Err(message) => {
            warn!(tag = "sources", "Deezer load failed: {message}");
            error_value(&message, "Deezer load failed")
        }
    }
}

async fn load_inner(identifier: &str, limit: usize) -> Result<Value, String> {
    let lower = identifier.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("dzisrc") {
        let isrc = identifier[identifier.len() - rest.len()..]
            .trim_start_matches(':')
            .trim()
            .trim_matches('"');
        return isrc_lookup(isrc).await;
    }
    if lower.starts_with("dzsearch") {
        let query = identifier["dzsearch".len()..]
            .trim_start_matches(':')
            .trim();
        return search(query, limit).await;
    }
    let mut url = identifier.to_string();
    if short_pattern().is_match(&url) {
        let page = http()
            .get(&url)
            .send()
            .await
            .map_err(|error| format!("could not open the Deezer link: {error}"))?
            .text()
            .await
            .unwrap_or_default();
        let Some(found) = kind_in_page().captures(&page) else {
            return Ok(empty_value());
        };
        url = format!("https://www.deezer.com/{}/{}", &found[1], &found[2]);
    }
    let Some(found) = url_pattern().captures(&url) else {
        return Ok(empty_value());
    };
    resolve(&found[1], &found[2], limit).await
}

async fn isrc_lookup(isrc: &str) -> Result<Value, String> {
    if isrc.is_empty() {
        return Ok(empty_value());
    }
    let body = get(&format!("https://api.deezer.com/2.0/track/isrc:{isrc}")).await?;
    if api_error(&body).is_some() {
        return Ok(empty_value());
    }
    Ok(search_value(build_track(&body, None).into_iter().collect()))
}

async fn search(query: &str, limit: usize) -> Result<Value, String> {
    if query.is_empty() {
        return Ok(empty_value());
    }
    let response = http()
        .get("https://api.deezer.com/2.0/search/track")
        .query(&[("q", query)])
        .send()
        .await
        .map_err(|error| format!("Deezer search failed: {error}"))?
        .json::<Value>()
        .await
        .map_err(|error| format!("Deezer sent an unreadable response: {error}"))?;
    if let Some((_, message)) = api_error(&response) {
        return Err(message);
    }
    let tracks: Vec<Value> = response["data"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|item| {
            item["type"].as_str() == Some("track") && item["readable"].as_bool() != Some(false)
        })
        .filter_map(|item| build_track(item, None))
        .take(limit)
        .collect();
    Ok(search_value(tracks))
}

async fn resolve(kind: &str, id: &str, limit: usize) -> Result<Value, String> {
    let entity = get(&format!("https://api.deezer.com/2.0/{kind}/{id}")).await?;
    if let Some((code, message)) = api_error(&entity) {
        // 800 means "no data", the item does not exist.
        return if code == 800 {
            Ok(empty_value())
        } else {
            Err(message)
        };
    }
    match kind {
        "track" => Ok(build_track(&entity, None)
            .map(single_track_value)
            .unwrap_or_else(empty_value)),
        "album" | "playlist" => {
            let tracklist = entity["tracklist"]
                .as_str()
                .ok_or("Could not fetch playlist tracks.")?;
            let list = get(&format!("{tracklist}?limit={limit}")).await?;
            let items = list["data"]
                .as_array()
                .filter(|items| !items.is_empty())
                .ok_or("Could not fetch playlist tracks.")?;
            // Album listings carry no album object, so they use the album's cover.
            // Playlist tracks keep their own cover.
            let fallback = if kind == "album" {
                cover(&entity, &["cover_xl", "cover_big", "cover_medium"])
            } else {
                None
            };
            let tracks: Vec<Value> = items
                .iter()
                .filter_map(|item| build_track(item, fallback.as_deref()))
                .collect();
            let author = if kind == "album" {
                non_empty(&entity["artist"]["name"])
            } else {
                non_empty(&entity["creator"]["name"]).or_else(|| non_empty(&entity["user"]["name"]))
            };
            let plugin = json!({
                "type": kind,
                "identifier": id,
                "url": entity["link"],
                "artworkUrl": cover(&entity, &["cover_xl", "cover_big", "cover_medium", "picture_xl", "picture_big", "picture_medium", "picture"]),
                "author": author.map(|a| a.trim().to_string()),
                "totalTracks": entity["nb_tracks"].as_u64().unwrap_or(tracks.len() as u64),
            });
            let name =
                non_empty(&entity["title"]).unwrap_or_else(|| "Unknown Deezer Collection".into());
            Ok(playlist_value(&name, plugin, tracks))
        }
        "artist" => {
            let top = get(&format!(
                "https://api.deezer.com/2.0/artist/{id}/top?limit={}",
                limit.min(25)
            ))
            .await?;
            let tracks: Vec<Value> = top["data"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|item| build_track(item, None))
                .collect();
            let name = format!(
                "{}'s Top Tracks",
                non_empty(&entity["name"]).unwrap_or_else(|| "Unknown Artist".into())
            );
            let plugin = json!({
                "type": "artist",
                "identifier": id,
                "url": entity["link"],
                "artworkUrl": cover(&entity, &["picture_xl", "picture_big", "picture_medium", "picture"]),
                "author": entity["name"],
            });
            Ok(playlist_value(&name, plugin, tracks))
        }
        _ => Ok(empty_value()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognises_deezer_identifiers() {
        for id in [
            "dzsearch:daft punk",
            "dzisrc:USUM71703861",
            "https://www.deezer.com/track/3135556",
            "https://www.deezer.com/en/album/302127",
            "https://deezer.com/us/playlist/908622995",
            "https://www.deezer.com/artist/27",
            "https://link.deezer.com/s/32abcDEF",
        ] {
            assert!(matches(id), "{id}");
        }
        assert!(!matches("https://www.deezer.com/en/profile/1"));
        assert!(!matches("https://spotify.com/track/1"));
    }

    #[test]
    fn builds_a_track_with_album_and_artist_info() {
        let item = json!({
            "id": 3135556, "title": " Harder, Better ", "duration": 224, "isrc": "GBDUW0000059",
            "link": "https://www.deezer.com/track/3135556", "preview": "https://p/x.mp3",
            "artist": {"id": 27, "name": "Daft Punk", "picture_xl": "https://a/x.jpg"},
            "album": {"id": 302127, "title": "Discovery", "cover_xl": "https://c/xl.jpg"}
        });
        let value = build_track(&item, None).unwrap();
        assert_eq!(value["info"]["identifier"], "3135556");
        assert_eq!(value["info"]["length"], 224_000);
        assert_eq!(value["info"]["sourceName"], "deezer");
        assert_eq!(value["info"]["artworkUrl"], "https://c/xl.jpg");
        assert_eq!(value["pluginInfo"]["albumName"], "Discovery");
        assert_eq!(
            value["pluginInfo"]["albumUrl"],
            "https://www.deezer.com/album/302127"
        );
        assert_eq!(
            value["pluginInfo"]["artistUrl"],
            "https://www.deezer.com/artist/27"
        );
        // An album's own cover wins over a missing per-track one.
        let bare = json!({"id": 1, "title": "t", "artist": {"name": "a"}});
        assert_eq!(
            build_track(&bare, Some("https://album/cover.jpg")).unwrap()["info"]["artworkUrl"],
            "https://album/cover.jpg"
        );
        assert!(build_track(&json!({"title": "no id"}), None).is_none());
    }

    #[test]
    fn api_errors_arrive_inside_a_normal_response() {
        assert_eq!(
            api_error(&json!({"error": {"code": 800, "message": "no data"}}))
                .unwrap()
                .0,
            800
        );
        assert!(api_error(&json!({"id": 1})).is_none());
    }
}
