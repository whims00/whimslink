// whimslink/src/lyrics.rs
//
// Lyrics, modelled on NodeLink: `GET /v4/loadlyrics` for a track, and live
// line events (`LyricsFoundEvent`, `LyricsLineEvent`, `LyricsNotFoundEvent`)
// for players that subscribed. The provider is LRCLIB, which needs no key and
// has synced (timestamped) lyrics for a lot of songs.

use crate::sources::common::http;
use crate::sources::track::Track;
use regex::Regex;
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, OnceLock},
};
use tracing::{debug, warn};

mod deezer;
mod genius;
mod musixmatch;

pub const PROVIDER: &str = "lrclib";
pub const PROVIDER_MUSIXMATCH: &str = "musixmatch";
pub const PROVIDER_DEEZER: &str = "deezer";
pub const PROVIDER_GENIUS: &str = "genius";

/// Every provider that exists, in the order they are tried by default.
pub const ALL_PROVIDERS: [&str; 4] = [
    PROVIDER,
    PROVIDER_MUSIXMATCH,
    PROVIDER_DEEZER,
    PROVIDER_GENIUS,
];
const SEPARATORS: [&str; 3] = [" - ", " \u{2013} ", " \u{2014} "];

fn re(cell: &'static OnceLock<Vec<Regex>>, patterns: &[&str]) -> &'static [Regex] {
    cell.get_or_init(|| {
        patterns
            .iter()
            .map(|p| Regex::new(p).expect("valid built-in regex"))
            .collect()
    })
}

fn clean_patterns() -> &'static [Regex] {
    static CELL: OnceLock<Vec<Regex>> = OnceLock::new();
    re(
        &CELL,
        &[
            r"(?i)\s*\([^)]*(?:official|lyrics?|video|audio|mv|visualizer|color\s*coded|hd|4k|prod\.)[^)]*\)",
            r"(?i)\s*\[[^\]]*(?:official|lyrics?|video|audio|mv|visualizer|color\s*coded|hd|4k|prod\.)[^\]]*\]",
            r"(?i)\s*-\s*Topic$",
            r"(?i)VEVO$",
        ],
    )
}

fn feat_pattern() -> &'static Regex {
    static CELL: OnceLock<Regex> = OnceLock::new();
    CELL.get_or_init(|| {
        Regex::new(r"(?i)\s*[(\[]\s*(?:ft\.?|feat\.?|featuring)\s+[^)\]]+[)\]]")
            .expect("valid regex")
    })
}

fn time_tag() -> &'static Regex {
    static CELL: OnceLock<Regex> = OnceLock::new();
    CELL.get_or_init(|| Regex::new(r"\[(\d+):(\d{2})(?:\.(\d{2,3}))?\]").expect("valid regex"))
}

fn instrumental_marker() -> &'static Regex {
    static CELL: OnceLock<Regex> = OnceLock::new();
    CELL.get_or_init(|| {
        Regex::new(r"(?i)^(?:\.{2,}|•{2,}|♪+|\[(?:instrumental|music|interlude|solo|break|intro|outro)\]|end\s+of\s+lyrics?)$")
            .expect("valid regex")
    })
}

/// Strips "(Official Video)", "[Lyrics]", "- Topic", "VEVO" and optionally
/// "(feat. X)" from a title or artist.
pub fn clean_metadata(text: &str, remove_featuring: bool) -> String {
    let mut result = text.to_string();
    for pattern in clean_patterns() {
        result = pattern.replace_all(&result, "").into_owned();
    }
    if remove_featuring {
        result = feat_pattern().replace_all(&result, "").into_owned();
    }
    result.trim().to_string()
}

/// "Artist - Title" titles are common on YouTube.
pub fn parse_track_query(query: &str) -> (Option<String>, String) {
    let cleaned = clean_metadata(query, true);
    for separator in SEPARATORS {
        if let Some(index) = cleaned.find(separator) {
            if index > 0 && index < cleaned.len() - separator.len() {
                let artist = cleaned[..index].trim().to_string();
                let title = cleaned[index + separator.len()..].trim().to_string();
                if !artist.is_empty() && !title.is_empty() {
                    return (Some(artist), title);
                }
            }
        }
    }
    (None, cleaned)
}

#[derive(Debug, Clone, PartialEq)]
pub struct Line {
    pub text: String,
    /// Start in milliseconds, 0 for unsynced lyrics.
    pub time: u64,
    pub duration: u64,
    pub instrumental: bool,
}

impl Line {
    pub fn to_json(&self) -> Value {
        let mut value = json!({"text": self.text, "time": self.time, "duration": self.duration});
        if self.instrumental {
            value["kind"] = json!("instrumental");
        }
        value
    }
}

pub fn parse_lrc(lrc: &str) -> Vec<Line> {
    let mut lines = Vec::new();
    for raw in lrc.lines() {
        let times: Vec<u64> = time_tag()
            .captures_iter(raw)
            .map(|c| {
                let minutes: u64 = c[1].parse().unwrap_or(0);
                let seconds: u64 = c[2].parse().unwrap_or(0);
                let fraction = c.get(3).map(|m| m.as_str()).unwrap_or("0");
                let millis: u64 = format!("{fraction:0<3}")[..3].parse().unwrap_or(0);
                minutes * 60_000 + seconds * 1_000 + millis
            })
            .collect();
        if times.is_empty() {
            continue;
        }
        let text = time_tag().replace_all(raw, "").trim().to_string();
        let instrumental = !text.is_empty() && instrumental_marker().is_match(&text);
        for time in times {
            lines.push(Line {
                text: text.clone(),
                time,
                duration: 0,
                instrumental,
            });
        }
    }
    lines.sort_by_key(|line| line.time);
    let starts: Vec<u64> = lines.iter().map(|line| line.time).collect();
    for (index, line) in lines.iter_mut().enumerate() {
        line.duration = match starts.get(index + 1) {
            Some(next) if *next > line.time => next - line.time,
            _ => 0,
        };
    }
    lines.retain(|line| !line.text.is_empty());
    lines
}

pub fn parse_plain(lyrics: &str) -> Vec<Line> {
    lyrics
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(|text| Line {
            text: text.to_string(),
            time: 0,
            duration: 0,
            instrumental: false,
        })
        .collect()
}

#[derive(Debug, Clone)]
struct Candidate {
    track_name: String,
    artist_name: String,
    instrumental: bool,
    synced: Option<String>,
    plain: Option<String>,
}

fn candidate(value: &Value) -> Option<Candidate> {
    Some(Candidate {
        track_name: value["trackName"].as_str()?.to_string(),
        artist_name: value["artistName"].as_str()?.to_string(),
        instrumental: value["instrumental"].as_bool().unwrap_or(false),
        synced: value["syncedLyrics"].as_str().map(str::to_owned),
        plain: value["plainLyrics"].as_str().map(str::to_owned),
    })
}

fn comparable(text: &str, remove_featuring: bool) -> String {
    clean_metadata(text, remove_featuring).to_lowercase()
}

fn best_match<'a>(results: &'a [Candidate], title: &str, artist: &str) -> Option<&'a Candidate> {
    let title = comparable(title, true);
    let artist = comparable(artist, false);
    let usable = |c: &&Candidate| !c.instrumental;
    results
        .iter()
        .filter(usable)
        .find(|c| {
            comparable(&c.track_name, true) == title && comparable(&c.artist_name, false) == artist
        })
        .or_else(|| {
            results
                .iter()
                .filter(usable)
                .find(|c| comparable(&c.track_name, true) == title)
        })
        .or_else(|| results.iter().find(usable))
}

/// The lyrics of one candidate as a load result, synced lyrics first.
fn lyrics_result(candidate: &Candidate) -> Value {
    let synced = candidate
        .synced
        .as_deref()
        .map(parse_lrc)
        .unwrap_or_default();
    let (synced_flag, lines) = if !synced.is_empty() {
        (true, synced)
    } else {
        (
            false,
            candidate
                .plain
                .as_deref()
                .map(parse_plain)
                .unwrap_or_default(),
        )
    };
    if lines.is_empty() {
        return json!({"loadType": "empty", "data": {}});
    }
    json!({
        "loadType": "lyrics",
        "data": {
            "name": candidate.track_name,
            "synced": synced_flag,
            "lines": lines.iter().map(Line::to_json).collect::<Vec<_>>(),
            "provider": PROVIDER,
        }
    })
}

/// What the lyrics lookup needs to know about a track.
pub struct Query {
    pub title: String,
    pub author: String,
    pub length_ms: i64,
    pub identifier: Option<String>,
    pub source_name: String,
}

impl Query {
    pub fn from_track(track: &Track) -> Self {
        Self {
            title: track.title.clone(),
            author: track.author.clone(),
            length_ms: track.length,
            identifier: Some(track.identifier.clone()).filter(|id| !id.is_empty()),
            source_name: track.source_name.clone(),
        }
    }
}

async fn get_json(url: &str) -> Result<(u16, Value), String> {
    let response = http()
        .get(url)
        .header("accept", "application/json, text/plain, */*")
        .header("referer", "https://lrclib.net/")
        .send()
        .await
        .map_err(|error| format!("LRCLIB request failed: {error}"))?;
    let status = response.status().as_u16();
    let body = response.json::<Value>().await.unwrap_or(Value::Null);
    Ok((status, body))
}

fn encode(value: &str) -> String {
    reqwest::Url::parse_with_params("https://x/", [("q", value)])
        .map(|url| {
            url.query()
                .unwrap_or("")
                .trim_start_matches("q=")
                .to_string()
        })
        .unwrap_or_default()
}

/// Looks lyrics up on LRCLIB: an exact lookup first, then a search.
async fn lrclib_load(query: &Query) -> Value {
    let (parsed_artist, parsed_title) = parse_track_query(&query.title);
    let (artist, title) = match parsed_artist {
        Some(artist) => (artist, parsed_title),
        None => (
            clean_metadata(&query.author, false),
            clean_metadata(&query.title, true),
        ),
    };
    debug!(tag = "lyrics", "Searching LRCLIB for {title} by {artist}.");

    let mut exact = format!(
        "https://lrclib.net/api/get?track_name={}&artist_name={}",
        encode(&title),
        encode(&artist)
    );
    if query.length_ms > 0 && query.length_ms != crate::sources::track::STREAM_LENGTH {
        exact.push_str(&format!(
            "&duration={}",
            (query.length_ms as f64 / 1000.0).round() as i64
        ));
    }
    if let Ok((200, body)) = get_json(&exact).await {
        if let Some(found) = candidate(&body) {
            let result = lyrics_result(&found);
            if result["loadType"] == "lyrics" {
                return result;
            }
        }
    }

    let search = format!(
        "https://lrclib.net/api/search?q={}",
        encode(&format!("{title} {artist}").trim().to_string())
    );
    match get_json(&search).await {
        Ok((200, body)) => {
            let results: Vec<Candidate> = body
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(candidate)
                .collect();
            match best_match(&results, &title, &artist) {
                Some(found) => lyrics_result(found),
                None => json!({"loadType": "empty", "data": {}}),
            }
        }
        Ok((status, _)) => {
            warn!(tag = "lyrics", "LRCLIB answered {status}.");
            json!({"loadType": "error", "data": {"message": format!("Unexpected LRCLIB status code: {status}"), "severity": "fault"}})
        }
        Err(message) => {
            json!({"loadType": "error", "data": {"message": message, "severity": "fault"}})
        }
    }
}

/// The line shape clients get in `LyricsFoundEvent` (same as the Lavalyrics plugin).
pub fn playback_line(line: &Line) -> Value {
    json!({"timestamp": line.time, "duration": line.duration, "line": line.text, "plugin": {}})
}

/// Lines from a `loadType: lyrics` result, in playback form. Only synced
/// lyrics produce usable timestamps.
pub fn lines_from_result(result: &Value) -> Option<(bool, Vec<Line>)> {
    if result["loadType"] != "lyrics" {
        return None;
    }
    let synced = result["data"]["synced"].as_bool().unwrap_or(false);
    let lines = result["data"]["lines"]
        .as_array()?
        .iter()
        .filter_map(|line| {
            Some(Line {
                text: line["text"].as_str()?.to_string(),
                time: line["time"].as_u64().unwrap_or(0),
                duration: line["duration"].as_u64().unwrap_or(0),
                instrumental: line["kind"].as_str() == Some("instrumental"),
            })
        })
        .collect();
    Some((synced, lines))
}

/// Index of the line playing at `position_ms`, if one has started.
pub fn line_at(lines: &[Line], position_ms: u64) -> Option<usize> {
    lines.iter().rposition(|line| line.time <= position_ms)
}

/// Picks the result to return while providers are tried one after another:
/// the first synced lyrics win at once, otherwise the first plain lyrics, and a
/// provider error is only reported when nothing else was found.
#[derive(Default)]
struct Selector {
    plain: Option<Value>,
    error: Option<Value>,
}

impl Selector {
    /// Returns `Some` when this result settles the lookup.
    fn offer(&mut self, result: Value) -> Option<Value> {
        match result["loadType"].as_str() {
            Some("lyrics") if result["data"]["synced"].as_bool() == Some(true) => Some(result),
            Some("lyrics") => {
                self.plain.get_or_insert(result);
                None
            }
            Some("error") => {
                self.error = Some(result);
                None
            }
            _ => None,
        }
    }

    fn finish(self) -> Value {
        self.plain
            .or(self.error)
            .unwrap_or_else(|| json!({"loadType": "empty", "data": {}}))
    }
}

async fn run_provider(name: &str, query: &Query) -> Value {
    match name {
        PROVIDER => lrclib_load(query).await,
        PROVIDER_MUSIXMATCH => musixmatch::load(query).await,
        PROVIDER_DEEZER => deezer::load(query).await,
        PROVIDER_GENIUS => genius::load(query).await,
        other => {
            json!({"loadType": "error", "data": {"message": format!("Lyrics source '{other}' is not available."), "severity": "common"}})
        }
    }
}

/// Lyrics lookups and which players want live lyric events.
#[derive(Clone)]
pub struct Lyrics {
    providers: Arc<Vec<String>>,
    inner: Arc<Mutex<HashMap<String, bool>>>,
}

impl Lyrics {
    /// `providers` is the order to try them in. Unknown names are ignored.
    pub fn new(providers: &[String]) -> Self {
        let mut list: Vec<String> = Vec::new();
        for name in providers {
            let name = name.trim().to_lowercase();
            if ALL_PROVIDERS.contains(&name.as_str()) && !list.contains(&name) {
                list.push(name);
            } else if !ALL_PROVIDERS.contains(&name.as_str()) {
                warn!(tag = "lyrics", "Ignoring unknown lyrics provider '{name}'.");
            }
        }
        Self {
            providers: Arc::new(list),
            inner: Arc::default(),
        }
    }

    pub fn providers(&self) -> &[String] {
        &self.providers
    }

    /// Finds lyrics. With `source` only that provider is asked, otherwise all
    /// of them in turn until one has synced lyrics.
    pub async fn load(&self, query: &Query, source: Option<&str>) -> Value {
        if let Some(name) = source
            .map(|s| s.trim().to_lowercase())
            .filter(|s| !s.is_empty())
        {
            if !self.providers.contains(&name) {
                return json!({"loadType": "error", "data": {"message": format!("Lyrics source '{name}' is not available."), "severity": "common"}});
            }
            return run_provider(&name, query).await;
        }
        let mut selector = Selector::default();
        for name in self.providers.iter() {
            if let Some(done) = selector.offer(run_provider(name, query).await) {
                return done;
            }
        }
        selector.finish()
    }

    pub fn subscribe(&self, key: &str) {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key.to_string(), true);
    }

    pub fn unsubscribe(&self, key: &str) {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(key);
    }

    pub fn is_subscribed(&self, key: &str) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleans_youtube_style_titles() {
        assert_eq!(
            clean_metadata("Song Name (Official Video)", false),
            "Song Name"
        );
        assert_eq!(
            clean_metadata("Song [Lyrics] (feat. Someone)", true),
            "Song"
        );
        assert_eq!(clean_metadata("Artist - Topic", false), "Artist");
        assert_eq!(clean_metadata("ArtistVEVO", false), "Artist");
        assert_eq!(clean_metadata("Plain title", true), "Plain title");
    }

    #[test]
    fn splits_artist_and_title_from_one_string() {
        assert_eq!(
            parse_track_query("Daft Punk - One More Time (Official Audio)"),
            (Some("Daft Punk".into()), "One More Time".into())
        );
        assert_eq!(
            parse_track_query("Just A Title"),
            (None, "Just A Title".into())
        );
        assert_eq!(
            parse_track_query("- leading separator"),
            (None, "- leading separator".into())
        );
    }

    #[test]
    fn parses_synced_lyrics_with_durations() {
        let lrc = "[ti:Song]\n[00:01.50] First line\n[00:04.00]Second line\n[01:00.123]Third\n[00:10.00][00:20.00]Chorus\n[00:30.00]";
        let lines = parse_lrc(lrc);
        let summary: Vec<(u64, &str, u64)> = lines
            .iter()
            .map(|l| (l.time, l.text.as_str(), l.duration))
            .collect();
        assert_eq!(
            summary,
            [
                (1_500, "First line", 2_500),
                (4_000, "Second line", 6_000),
                (10_000, "Chorus", 10_000),
                (20_000, "Chorus", 10_000),
                (60_123, "Third", 0),
            ]
        );
    }

    #[test]
    fn two_digit_fractions_are_hundredths() {
        // "[00:01.5]" style is not valid LRC, "[00:01.50]" means 500 ms.
        assert_eq!(parse_lrc("[00:01.50] a")[0].time, 1_500);
        assert_eq!(parse_lrc("[00:01.05] a")[0].time, 1_050);
        assert_eq!(parse_lrc("[00:01.005] a")[0].time, 1_005);
    }

    #[test]
    fn marks_instrumental_breaks() {
        let lines = parse_lrc("[00:01.00] ♪\n[00:05.00] Words");
        assert!(lines[0].instrumental);
        assert!(!lines[1].instrumental);
        assert_eq!(lines[0].to_json()["kind"], "instrumental");
    }

    #[test]
    fn plain_lyrics_have_no_timing() {
        let lines = parse_plain("one\n\n  two  \nthree");
        assert_eq!(
            lines.iter().map(|l| l.text.as_str()).collect::<Vec<_>>(),
            ["one", "two", "three"]
        );
        assert!(lines.iter().all(|l| l.time == 0));
    }

    fn candidates() -> Vec<Candidate> {
        let make = |name: &str, artist: &str, instrumental: bool| Candidate {
            track_name: name.into(),
            artist_name: artist.into(),
            instrumental,
            synced: Some("[00:01.00] hi".into()),
            plain: None,
        };
        vec![
            make("Song", "Other Artist", false),
            make("Song (Official Video)", "Real Artist", false),
            make("Song", "Real Artist", true),
        ]
    }

    #[test]
    fn best_match_prefers_title_and_artist_and_skips_instrumentals() {
        let list = candidates();
        let found = best_match(&list, "Song", "Real Artist").unwrap();
        assert_eq!(found.artist_name, "Real Artist");
        assert!(!found.instrumental);
        // Title only match when the artist is unknown.
        assert_eq!(
            best_match(&list, "Song", "Nobody").unwrap().artist_name,
            "Other Artist"
        );
        // Nothing usable at all.
        assert!(best_match(&list[2..], "Song", "Real Artist").is_none());
    }

    #[test]
    fn results_carry_the_load_type_provider_and_sync_flag() {
        let synced = lyrics_result(&candidates()[0]);
        assert_eq!(synced["loadType"], "lyrics");
        assert_eq!(synced["data"]["synced"], true);
        assert_eq!(synced["data"]["provider"], "lrclib");
        let empty = lyrics_result(&Candidate {
            track_name: "x".into(),
            artist_name: "y".into(),
            instrumental: false,
            synced: None,
            plain: None,
        });
        assert_eq!(empty["loadType"], "empty");
        let plain = lyrics_result(&Candidate {
            track_name: "x".into(),
            artist_name: "y".into(),
            instrumental: false,
            synced: None,
            plain: Some("a\nb".into()),
        });
        assert_eq!(plain["data"]["synced"], false);
        assert_eq!(plain["data"]["lines"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn finds_the_current_line_and_round_trips_through_json() {
        let lines = parse_lrc("[00:01.00] a\n[00:05.00] b\n[00:09.00] c");
        assert_eq!(line_at(&lines, 500), None);
        assert_eq!(line_at(&lines, 1_000), Some(0));
        assert_eq!(line_at(&lines, 6_000), Some(1));
        assert_eq!(line_at(&lines, 99_000), Some(2));
        let result = json!({"loadType": "lyrics", "data": {"synced": true, "lines": lines.iter().map(Line::to_json).collect::<Vec<_>>()}});
        let (synced, parsed) = lines_from_result(&result).unwrap();
        assert!(synced);
        assert_eq!(parsed, lines);
        assert!(lines_from_result(&json!({"loadType": "empty"})).is_none());
        assert_eq!(playback_line(&lines[0])["timestamp"], 1_000);
    }

    fn fake_result(provider: &str, synced: bool) -> Value {
        json!({"loadType": "lyrics", "data": {"provider": provider, "synced": synced, "lines": []}})
    }

    #[test]
    fn the_first_synced_result_wins_immediately() {
        let mut selector = Selector::default();
        assert!(selector.offer(fake_result("a", false)).is_none());
        assert!(selector
            .offer(json!({"loadType": "empty", "data": {}}))
            .is_none());
        let done = selector
            .offer(fake_result("b", true))
            .expect("synced settles it");
        assert_eq!(done["data"]["provider"], "b");
    }

    #[test]
    fn without_synced_lyrics_the_first_plain_ones_are_used() {
        let mut selector = Selector::default();
        assert!(selector.offer(fake_result("first", false)).is_none());
        assert!(selector.offer(fake_result("second", false)).is_none());
        assert_eq!(selector.finish()["data"]["provider"], "first");
    }

    #[test]
    fn an_error_only_shows_when_nothing_else_was_found() {
        let error = json!({"loadType": "error", "data": {"message": "boom"}});
        let mut selector = Selector::default();
        selector.offer(error.clone());
        assert_eq!(selector.finish()["loadType"], "error");
        let mut selector = Selector::default();
        selector.offer(error);
        selector.offer(fake_result("p", false));
        assert_eq!(selector.finish()["loadType"], "lyrics");
        assert_eq!(Selector::default().finish()["loadType"], "empty");
    }

    #[test]
    fn provider_lists_are_normalised() {
        let lyrics = Lyrics::new(&[
            "Genius".into(),
            "bogus".into(),
            "genius".into(),
            " LRCLIB ".into(),
        ]);
        assert_eq!(lyrics.providers(), ["genius", "lrclib"]);
        assert_eq!(Lyrics::new(&[]).providers().len(), 0);
    }

    #[tokio::test]
    async fn asking_for_a_provider_that_is_off_is_an_error() {
        let lyrics = Lyrics::new(&["lrclib".into()]);
        let query = Query {
            title: "t".into(),
            author: "a".into(),
            length_ms: 0,
            identifier: None,
            source_name: "x".into(),
        };
        let result = lyrics.load(&query, Some("musixmatch")).await;
        assert_eq!(result["loadType"], "error");
        assert!(result["data"]["message"]
            .as_str()
            .unwrap()
            .contains("musixmatch"));
    }

    #[test]
    fn subscriptions_toggle_per_player() {
        let subs = Lyrics::new(&[]);
        assert!(!subs.is_subscribed("a"));
        subs.subscribe("a");
        assert!(subs.is_subscribed("a"));
        assert!(!subs.is_subscribed("b"));
        subs.unsubscribe("a");
        assert!(!subs.is_subscribed("a"));
    }
}
