// whimslink/src/sources/youtube/load.rs
//
// Loading YouTube as a source: ytsearch / ytmsearch, video, short and music
// links, and playlists. The playback side lives in ytstream.rs.

use super::{music_entries, video_entries, SearchKind, Video, YoutubeSource, WEB_CLIENT_VERSION};
use crate::sources::common::{
    empty_value, error_value, non_empty, playlist_value, search_value, single_track_value,
    track_value,
};
use crate::sources::track::Track;
use regex::Regex;
use serde_json::{json, Value};
use std::sync::OnceLock;
use tracing::warn;

const BROWSE_URL: &str = "https://www.youtube.com/youtubei/v1/browse?prettyPrint=false";
/// Lavalink's marker for a live stream's length.
const STREAM_LENGTH: i64 = i64::MAX;

fn re(cell: &'static OnceLock<Regex>, pattern: &str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pattern).expect("valid built-in regex"))
}

fn url_pattern() -> &'static Regex {
    static C: OnceLock<Regex> = OnceLock::new();
    re(
        &C,
        r"^https?://(?:www\.|m\.|music\.)?(?:youtube\.com|youtu\.be|youtube-nocookie\.com)(?:/|$)",
    )
}

fn video_id_pattern() -> &'static Regex {
    static C: OnceLock<Regex> = OnceLock::new();
    re(&C, r"^[A-Za-z0-9_-]{11}$")
}

pub fn matches(identifier: &str) -> bool {
    let id = identifier.trim();
    let lower = id.to_ascii_lowercase();
    lower.starts_with("ytsearch") || lower.starts_with("ytmsearch") || url_pattern().is_match(id)
}

/// What a YouTube link points at.
#[derive(Debug, PartialEq, Eq)]
enum Target {
    Video(String),
    Playlist {
        list: String,
        selected: Option<String>,
    },
}

fn parse_url(url: &str) -> Option<Target> {
    let parsed = reqwest::Url::parse(url).ok()?;
    let host = parsed
        .host_str()?
        .trim_start_matches("www.")
        .trim_start_matches("m.")
        .trim_start_matches("music.");
    let query = |name: &str| {
        parsed
            .query_pairs()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.into_owned())
    };
    let valid = |id: &str| video_id_pattern().is_match(id);
    let segments: Vec<&str> = parsed.path().split('/').filter(|s| !s.is_empty()).collect();

    let video = if host == "youtu.be" {
        segments.first().map(|s| s.to_string())
    } else {
        match segments.as_slice() {
            ["shorts" | "embed" | "live" | "v", id, ..] => Some(id.to_string()),
            _ => query("v"),
        }
    }
    .filter(|id| valid(id));

    // Auto-generated mixes (RD...) are endless, so they load as the single video.
    let list = query("list").filter(|list| !list.is_empty() && !list.starts_with("RD"));
    match (list, video) {
        (Some(list), selected) => Some(Target::Playlist { list, selected }),
        (None, Some(id)) => Some(Target::Video(id)),
        (None, None) => None,
    }
}

fn thumbnail(details: &Value, id: &str) -> String {
    details["thumbnail"]["thumbnails"]
        .as_array()
        .and_then(|list| list.iter().max_by_key(|t| t["width"].as_u64().unwrap_or(0)))
        .and_then(|t| t["url"].as_str())
        .map(|url| url.split('?').next().unwrap_or(url).to_string())
        .unwrap_or_else(|| format!("https://i.ytimg.com/vi/{id}/hqdefault.jpg"))
}

fn track_from_details(details: &Value) -> Option<Track> {
    let identifier = non_empty(&details["videoId"])?;
    let live = details["isLive"].as_bool() == Some(true)
        || details["isLiveContent"].as_bool() == Some(true)
            && details["lengthSeconds"].as_str() == Some("0");
    let seconds = details["lengthSeconds"]
        .as_str()
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(0);
    Some(Track {
        title: non_empty(&details["title"]).unwrap_or_else(|| "Unknown title".into()),
        author: non_empty(&details["author"]).unwrap_or_else(|| "Unknown artist".into()),
        length: if live { STREAM_LENGTH } else { seconds * 1000 },
        is_stream: live,
        uri: Some(format!("https://www.youtube.com/watch?v={identifier}")),
        artwork_url: Some(thumbnail(details, &identifier)),
        isrc: None,
        source_name: "youtube".into(),
        identifier,
    })
}

fn track_from_video(video: Video) -> Track {
    Track {
        identifier: video.id,
        title: video.title,
        author: if video.author.is_empty() {
            "Unknown artist".into()
        } else {
            video.author
        },
        length: video.duration_ms.unwrap_or(0),
        is_stream: false,
        uri: video.url,
        artwork_url: video.artwork_url,
        isrc: None,
        source_name: "youtube".into(),
    }
}

/// Playlist entries from a `browse` response (first page).
fn playlist_entries(payload: &Value) -> Vec<Track> {
    let contents = payload
        .pointer("/contents/twoColumnBrowseResultsRenderer/tabs/0/tabRenderer/content/sectionListRenderer/contents/0/itemSectionRenderer/contents/0/playlistVideoListRenderer/contents")
        .and_then(Value::as_array);
    let text = |value: &Value| {
        value["simpleText"].as_str().map(str::to_owned).or_else(|| {
            value["runs"].as_array().map(|runs| {
                runs.iter()
                    .filter_map(|run| run["text"].as_str())
                    .collect::<String>()
            })
        })
    };
    contents
        .into_iter()
        .flatten()
        .filter_map(|item| {
            let entry = &item["playlistVideoRenderer"];
            let id = non_empty(&entry["videoId"])?;
            // Deleted or private videos have no length and are not playable.
            let seconds = entry["lengthSeconds"].as_str()?.parse::<i64>().ok()?;
            Some(Track {
                title: text(&entry["title"])
                    .filter(|t| !t.is_empty())
                    .unwrap_or_else(|| "Unknown title".into()),
                author: text(&entry["shortBylineText"])
                    .filter(|t| !t.is_empty())
                    .unwrap_or_else(|| "Unknown artist".into()),
                length: seconds * 1000,
                is_stream: false,
                uri: Some(format!("https://www.youtube.com/watch?v={id}")),
                artwork_url: Some(thumbnail(entry, &id)),
                isrc: None,
                source_name: "youtube".into(),
                identifier: id,
            })
        })
        .collect()
}

fn playlist_name(payload: &Value) -> Option<String> {
    payload
        .pointer("/metadata/playlistMetadataRenderer/title")
        .or_else(|| payload.pointer("/header/playlistHeaderRenderer/title/simpleText"))
        .and_then(Value::as_str)
        .map(str::to_owned)
}

impl YoutubeSource {
    /// Handles `ytsearch:`, `ytmsearch:` and YouTube links.
    pub async fn load(&self, identifier: &str, limit: usize) -> Value {
        if !self.enabled {
            return error_value("YouTube is disabled in config.toml.", "YouTube disabled");
        }
        match self.load_inner(identifier.trim(), limit).await {
            Ok(value) => value,
            Err(message) => {
                warn!(tag = "sources", "YouTube load failed: {message}");
                error_value(&message, "YouTube load failed")
            }
        }
    }

    async fn load_inner(&self, identifier: &str, limit: usize) -> Result<Value, String> {
        let lower = identifier.to_ascii_lowercase();
        if lower.starts_with("ytmsearch") {
            let query = identifier["ytmsearch".len()..]
                .trim_start_matches(':')
                .trim();
            return self.search_tracks(SearchKind::Music, query, limit).await;
        }
        if lower.starts_with("ytsearch") {
            let query = identifier["ytsearch".len()..]
                .trim_start_matches(':')
                .trim();
            return self.search_tracks(SearchKind::Video, query, limit).await;
        }
        match parse_url(identifier) {
            Some(Target::Video(id)) => self.load_video(&id).await,
            Some(Target::Playlist { list, selected }) => {
                self.load_playlist(&list, selected.as_deref(), limit).await
            }
            None => Ok(empty_value()),
        }
    }

    async fn search_tracks(
        &self,
        kind: SearchKind,
        query: &str,
        limit: usize,
    ) -> Result<Value, String> {
        if query.is_empty() {
            return Ok(empty_value());
        }
        let body = match kind {
            SearchKind::Music => json!({
                "context": {"client": {"clientName": "WEB_REMIX", "clientVersion": super::MUSIC_CLIENT_VERSION, "userAgent": super::SEARCH_USER_AGENT, "hl": "en", "gl": "US"}},
                "query": query,
                "params": super::MUSIC_SONGS_PARAMS,
            }),
            SearchKind::Video => json!({
                "context": {"client": {"clientName": "WEB", "clientVersion": WEB_CLIENT_VERSION, "userAgent": super::SEARCH_USER_AGENT, "hl": "en", "gl": "US"}},
                "query": query,
            }),
        };
        let url = match kind {
            SearchKind::Music => super::MUSIC_SEARCH_URL,
            SearchKind::Video => super::SEARCH_URL,
        };
        let payload = self.post_json(url, &body, kind).await?;
        let videos = match kind {
            SearchKind::Music => music_entries(&payload),
            SearchKind::Video => video_entries(&payload),
        };
        let tracks = videos
            .into_iter()
            .take(limit)
            .map(|video| track_value(&track_from_video(video), json!({})))
            .collect();
        Ok(search_value(tracks))
    }

    async fn load_video(&self, id: &str) -> Result<Value, String> {
        let details = crate::ytstream::video_details(self.auth(), id)
            .await
            .map_err(|reason| format!("This video is not available: {reason}"))?;
        let track = track_from_details(&details).ok_or("YouTube sent no video details.")?;
        Ok(single_track_value(track_value(&track, json!({}))))
    }

    async fn load_playlist(
        &self,
        list: &str,
        selected: Option<&str>,
        limit: usize,
    ) -> Result<Value, String> {
        let body = json!({
            "context": {"client": {"clientName": "WEB", "clientVersion": WEB_CLIENT_VERSION, "userAgent": super::SEARCH_USER_AGENT, "hl": "en", "gl": "US"}},
            "browseId": format!("VL{list}"),
        });
        let payload = self.post_json(BROWSE_URL, &body, SearchKind::Video).await?;
        let mut tracks = playlist_entries(&payload);
        tracks.truncate(limit);
        if tracks.is_empty() {
            return Ok(empty_value());
        }
        let selected_index = selected
            .and_then(|id| tracks.iter().position(|t| t.identifier == id))
            .unwrap_or(0);
        let name = playlist_name(&payload).unwrap_or_else(|| "YouTube playlist".into());
        let values: Vec<Value> = tracks.iter().map(|t| track_value(t, json!({}))).collect();
        let mut result = playlist_value(
            &name,
            json!({"type": "playlist", "url": format!("https://www.youtube.com/playlist?list={list}")}),
            values,
        );
        result["data"]["info"]["selectedTrack"] = json!(selected_index);
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognises_youtube_identifiers() {
        for id in [
            "ytsearch:never gonna give you up",
            "ytmsearch:daft punk",
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
            "https://youtu.be/dQw4w9WgXcQ",
            "https://music.youtube.com/watch?v=dQw4w9WgXcQ",
            "https://m.youtube.com/shorts/dQw4w9WgXcQ",
            "https://www.youtube.com/playlist?list=PLabc",
        ] {
            assert!(matches(id), "{id}");
        }
        assert!(!matches("https://soundcloud.com/a/b"));
        assert!(!matches("https://notyoutube.com/watch?v=dQw4w9WgXcQ"));
    }

    #[test]
    fn urls_resolve_to_videos_or_playlists() {
        let id = "dQw4w9WgXcQ".to_string();
        assert_eq!(
            parse_url("https://www.youtube.com/watch?v=dQw4w9WgXcQ&t=30s"),
            Some(Target::Video(id.clone()))
        );
        assert_eq!(
            parse_url("https://youtu.be/dQw4w9WgXcQ?si=abc"),
            Some(Target::Video(id.clone()))
        );
        assert_eq!(
            parse_url("https://www.youtube.com/shorts/dQw4w9WgXcQ"),
            Some(Target::Video(id.clone()))
        );
        assert_eq!(
            parse_url("https://www.youtube.com/playlist?list=PL123"),
            Some(Target::Playlist {
                list: "PL123".into(),
                selected: None
            })
        );
        assert_eq!(
            parse_url("https://www.youtube.com/watch?v=dQw4w9WgXcQ&list=PL123"),
            Some(Target::Playlist {
                list: "PL123".into(),
                selected: Some(id.clone())
            })
        );
        // Endless auto-mixes load as the one video.
        assert_eq!(
            parse_url("https://www.youtube.com/watch?v=dQw4w9WgXcQ&list=RDdQw4w9WgXcQ"),
            Some(Target::Video(id))
        );
        assert_eq!(parse_url("https://www.youtube.com/"), None);
        assert_eq!(parse_url("https://www.youtube.com/watch?v=short"), None);
    }

    #[test]
    fn builds_tracks_from_video_details() {
        let details = json!({
            "videoId": "dQw4w9WgXcQ", "title": "Song", "author": "Artist", "lengthSeconds": "213",
            "thumbnail": {"thumbnails": [{"url": "https://i/small.jpg", "width": 120}, {"url": "https://i/big.jpg?sqp=x", "width": 480}]}
        });
        let track = track_from_details(&details).unwrap();
        assert_eq!((track.length, track.is_stream), (213_000, false));
        assert_eq!(track.artwork_url.as_deref(), Some("https://i/big.jpg"));
        assert_eq!(
            track.uri.as_deref(),
            Some("https://www.youtube.com/watch?v=dQw4w9WgXcQ")
        );
        let live = json!({"videoId": "dQw4w9WgXcQ", "title": "Live", "author": "A", "lengthSeconds": "0", "isLive": true});
        let live = track_from_details(&live).unwrap();
        assert!(live.is_stream);
        assert_eq!(live.length, i64::MAX);
        assert!(track_from_details(&json!({"title": "no id"})).is_none());
    }

    #[test]
    fn reads_playlist_pages_and_skips_unplayable_entries() {
        let payload = json!({
            "metadata": {"playlistMetadataRenderer": {"title": "My Mix"}},
            "contents": {"twoColumnBrowseResultsRenderer": {"tabs": [{"tabRenderer": {"content": {"sectionListRenderer": {"contents": [
                {"itemSectionRenderer": {"contents": [{"playlistVideoListRenderer": {"contents": [
                    {"playlistVideoRenderer": {"videoId": "aaaaaaaaaaa", "lengthSeconds": "100",
                        "title": {"runs": [{"text": "One"}]}, "shortBylineText": {"runs": [{"text": "Ch"}]}}},
                    {"playlistVideoRenderer": {"videoId": "bbbbbbbbbbb", "title": {"runs": [{"text": "Deleted video"}]}}},
                    {"continuationItemRenderer": {}}
                ]}}]}}
            ]}}}}]}}
        });
        let tracks = playlist_entries(&payload);
        assert_eq!(tracks.len(), 1);
        assert_eq!(
            (
                tracks[0].title.as_str(),
                tracks[0].author.as_str(),
                tracks[0].length
            ),
            ("One", "Ch", 100_000)
        );
        assert_eq!(playlist_name(&payload).as_deref(), Some("My Mix"));
    }
}
