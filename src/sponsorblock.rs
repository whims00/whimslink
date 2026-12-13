// whimslink/src/sponsorblock.rs
//
// SponsorBlock support, modelled on NodeLink: per player settings, segments
// fetched from the public SponsorBlock API by hashed video id, and an
// automatic skip when playback reaches a segment.
//
// Settings and segments live per player (session + guild) so the REST routes
// can read and change them while the track task reads them to skip.

use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};
use tracing::{debug, warn};

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct SponsorBlockConfig {
    /// Whether new players start with SponsorBlock on.
    pub enabled: bool,
    pub api: String,
    pub categories: Vec<String>,
    pub action_types: Vec<String>,
    /// How early before a segment starts the skip may trigger.
    pub skip_margin_ms: u64,
}

impl Default for SponsorBlockConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            api: "https://sponsor.ajay.app".into(),
            categories: [
                "sponsor",
                "selfpromo",
                "interaction",
                "intro",
                "outro",
                "preview",
                "music_offtopic",
                "filler",
            ]
            .map(String::from)
            .to_vec(),
            action_types: vec!["skip".into()],
            skip_margin_ms: 150,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Segment {
    pub uuid: String,
    pub start: i64,
    pub end: i64,
    pub category: String,
    pub action_type: String,
    pub votes: i64,
    pub locked: bool,
    pub video_duration: i64,
    pub description: String,
}

impl Segment {
    pub fn to_json(&self) -> Value {
        json!({
            "uuid": self.uuid,
            "start": self.start,
            "end": self.end,
            "category": self.category,
            "actionType": self.action_type,
            "votes": self.votes,
            "locked": self.locked,
            "videoDuration": self.video_duration,
            "description": self.description,
        })
    }

    /// Reads a segment from either NodeLink's shape (`start`/`end` in ms) or
    /// the shape the SponsorBlock API returns (`segment: [start, end]` in
    /// seconds, `UUID`).
    fn from_api(value: &Value) -> Option<Segment> {
        let (start, end) = match value.get("segment").and_then(Value::as_array) {
            Some(pair) if pair.len() == 2 => (
                (pair[0].as_f64()? * 1000.0).round() as i64,
                (pair[1].as_f64()? * 1000.0).round() as i64,
            ),
            _ => (
                value.get("start").and_then(Value::as_f64)?.round() as i64,
                value.get("end").and_then(Value::as_f64)?.round() as i64,
            ),
        };
        let uuid = value
            .get("UUID")
            .or_else(|| value.get("uuid"))
            .and_then(Value::as_str)?
            .to_string();
        Some(Segment {
            uuid,
            start,
            end,
            category: value.get("category").and_then(Value::as_str)?.to_string(),
            action_type: value
                .get("actionType")
                .and_then(Value::as_str)
                .unwrap_or("skip")
                .to_string(),
            votes: value.get("votes").and_then(Value::as_i64).unwrap_or(0),
            locked: match value.get("locked") {
                Some(Value::Bool(flag)) => *flag,
                Some(Value::Number(number)) => number.as_i64().unwrap_or(0) != 0,
                _ => false,
            },
            video_duration: value
                .get("videoDuration")
                .and_then(Value::as_f64)
                .map(|seconds| (seconds * 1000.0).round() as i64)
                .unwrap_or(0),
            description: value
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
        })
    }

    /// Segments sent by a client (POST) are already in milliseconds.
    pub fn from_client(value: &Value) -> Option<Segment> {
        let mut segment = Segment::from_api(&json!({
            "uuid": value.get("uuid").or_else(|| value.get("UUID"))?,
            "start": value.get("start")?,
            "end": value.get("end")?,
            "category": value.get("category")?,
            "actionType": value.get("actionType").cloned().unwrap_or(json!("skip")),
            "votes": value.get("votes").cloned().unwrap_or(json!(0)),
            "locked": value.get("locked").cloned().unwrap_or(json!(false)),
            "description": value.get("description").cloned().unwrap_or(json!("")),
        }))?;
        segment.video_duration = value
            .get("videoDuration")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        Some(segment)
    }
}

/// Marks segments that a client set by hand, which must not be overwritten by
/// an automatic fetch.
const MANUAL: &str = "manual";

#[derive(Debug, Clone)]
pub struct State {
    pub enabled: bool,
    pub categories: Vec<String>,
    pub action_types: Vec<String>,
    pub segments: Vec<Segment>,
    pub last_skipped_uuid: Option<String>,
    pub skip_margin_ms: u64,
    /// What the current segments were fetched for. `None` means a fetch is due.
    pub fetch_key: Option<String>,
    /// Bumped on every new track so a slow fetch cannot apply to the next one.
    pub epoch: u64,
}

impl State {
    fn new(config: &SponsorBlockConfig) -> Self {
        Self {
            enabled: config.enabled,
            categories: config.categories.clone(),
            action_types: config.action_types.clone(),
            segments: Vec::new(),
            last_skipped_uuid: None,
            skip_margin_ms: config.skip_margin_ms,
            fetch_key: None,
            epoch: 0,
        }
    }

    pub fn to_json(&self) -> Value {
        json!({
            "enabled": self.enabled,
            "categories": self.categories,
            "actionTypes": self.action_types,
            "segments": self.segments.iter().map(Segment::to_json).collect::<Vec<_>>(),
            "lastSkippedUuid": self.last_skipped_uuid,
            "skipMarginMs": self.skip_margin_ms,
        })
    }

    /// A new track starts: forget the old track's segments.
    pub fn reset_for_track(&mut self) {
        self.segments.clear();
        self.last_skipped_uuid = None;
        self.fetch_key = None;
        self.epoch += 1;
    }

    /// The key that identifies what a fetch for this track would return.
    pub fn wanted_key(&self, video_id: &str) -> String {
        format!(
            "{video_id}|{}|{}",
            self.categories.join(","),
            self.action_types.join(",")
        )
    }

    /// The first segment playback is inside of (or about to enter) that has
    /// not just been skipped.
    pub fn due(&self, position_ms: i64) -> Option<Segment> {
        if !self.enabled {
            return None;
        }
        self.segments
            .iter()
            .find(|segment| {
                self.categories.contains(&segment.category)
                    && self.action_types.contains(&segment.action_type)
                    && position_ms + self.skip_margin_ms as i64 >= segment.start
                    && position_ms < segment.end
                    && self.last_skipped_uuid.as_deref() != Some(segment.uuid.as_str())
            })
            .cloned()
    }

    /// Applies a PATCH body. Only the fields that are present change.
    pub fn apply_update(&mut self, body: &Value) -> Result<(), String> {
        let object = body.as_object().ok_or("Invalid body")?;
        let strings = |name: &str| -> Result<Option<Vec<String>>, String> {
            match object.get(name) {
                None | Some(Value::Null) => Ok(None),
                Some(Value::Array(items)) => items
                    .iter()
                    .map(|item| item.as_str().map(str::to_owned))
                    .collect::<Option<Vec<_>>>()
                    .map(Some)
                    .ok_or_else(|| format!("{name} must be an array of strings")),
                Some(_) => Err(format!("{name} must be an array of strings")),
            }
        };
        let enabled = match object.get("enabled") {
            None | Some(Value::Null) => None,
            Some(Value::Bool(flag)) => Some(*flag),
            Some(_) => return Err("enabled must be a boolean".into()),
        };
        let margin = match object.get("skipMarginMs") {
            None | Some(Value::Null) => None,
            Some(value) => Some(
                value
                    .as_u64()
                    .ok_or("skipMarginMs must be a non-negative number")?,
            ),
        };
        let categories = strings("categories")?;
        let action_types = strings("actionTypes")?;

        let mut refetch = false;
        if let Some(enabled) = enabled {
            refetch |= enabled && !self.enabled;
            self.enabled = enabled;
        }
        if let Some(categories) = categories {
            refetch |= categories != self.categories;
            self.categories = categories;
        }
        if let Some(action_types) = action_types {
            refetch |= action_types != self.action_types;
            self.action_types = action_types;
        }
        if let Some(margin) = margin {
            self.skip_margin_ms = margin;
        }
        // Changing what is wanted makes the old segments stale, unless the
        // client supplied them by hand.
        if refetch && self.fetch_key.as_deref() != Some(MANUAL) {
            self.fetch_key = None;
        }
        Ok(())
    }

    /// POST: the client supplies the segments for the current track.
    pub fn set_segments(&mut self, segments: Vec<Segment>) {
        self.segments = segments;
        self.last_skipped_uuid = None;
        self.fetch_key = Some(MANUAL.into());
    }

    /// DELETE: drop the segments and do not fetch again for this track.
    pub fn clear(&mut self) {
        self.segments.clear();
        self.last_skipped_uuid = None;
        self.fetch_key = Some(MANUAL.into());
    }

    /// Whether the track task should start a fetch now.
    pub fn fetch_due(&self, video_id: &str) -> bool {
        self.enabled
            && self.fetch_key.as_deref() != Some(&self.wanted_key(video_id))
            && self.fetch_key.as_deref() != Some(MANUAL)
    }
}

#[derive(Clone)]
pub struct SponsorBlock {
    config: Arc<SponsorBlockConfig>,
    players: Arc<Mutex<HashMap<String, Arc<Mutex<State>>>>>,
}

impl SponsorBlock {
    pub fn new(config: SponsorBlockConfig) -> Self {
        Self {
            config: Arc::new(config),
            players: Arc::default(),
        }
    }

    pub fn api(&self) -> &str {
        &self.config.api
    }

    /// The state for one player, created with the configured defaults.
    pub fn state(&self, key: &str) -> Arc<Mutex<State>> {
        self.players
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(key.to_string())
            .or_insert_with(|| Arc::new(Mutex::new(State::new(&self.config))))
            .clone()
    }

    pub fn remove(&self, key: &str) {
        self.players
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(key);
    }
}

fn http() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .user_agent(concat!("whimslink/", env!("CARGO_PKG_VERSION")))
            .build()
            .unwrap_or_default()
    })
}

/// The first four hex characters of the SHA-256 of the video id. Querying by
/// prefix keeps the exact video private, which is what SponsorBlock suggests.
fn hash_prefix(video_id: &str) -> String {
    let digest = Sha256::digest(video_id.as_bytes());
    digest
        .iter()
        .take(2)
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Picks the entry for this exact video out of a prefix response.
fn parse_segments(body: &Value, video_id: &str) -> Vec<Segment> {
    body.as_array()
        .and_then(|entries| {
            entries
                .iter()
                .find(|entry| entry.get("videoID").and_then(Value::as_str) == Some(video_id))
        })
        .and_then(|entry| entry.get("segments").and_then(Value::as_array))
        .map(|segments| segments.iter().filter_map(Segment::from_api).collect())
        .unwrap_or_default()
}

/// Fetches the segments of a video. Failures are not errors: no segments
/// just means nothing gets skipped.
pub async fn fetch_segments(
    api: &str,
    video_id: &str,
    categories: &[String],
    action_types: &[String],
) -> Vec<Segment> {
    let prefix = hash_prefix(video_id);
    let mut query: Vec<(&str, &str)> = Vec::new();
    for category in categories {
        query.push(("category", category));
    }
    for action in action_types {
        query.push(("actionType", action));
    }
    let url = format!("{}/api/skipSegments/{prefix}", api.trim_end_matches('/'));
    let response = match http().get(&url).query(&query).send().await {
        Ok(response) => response,
        Err(error) => {
            warn!(
                tag = "sponsorblock",
                "Could not reach the SponsorBlock API: {error}."
            );
            return Vec::new();
        }
    };
    // 404 simply means nobody submitted segments for this prefix.
    if !response.status().is_success() {
        debug!(
            tag = "sponsorblock",
            "SponsorBlock API answered {} for {video_id}.",
            response.status().as_u16()
        );
        return Vec::new();
    }
    match response.json::<Value>().await {
        Ok(body) => parse_segments(&body, video_id),
        Err(error) => {
            warn!(
                tag = "sponsorblock",
                "Unreadable SponsorBlock response: {error}."
            );
            Vec::new()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state() -> State {
        State::new(&SponsorBlockConfig {
            enabled: true,
            ..Default::default()
        })
    }

    fn segment(uuid: &str, start: i64, end: i64, category: &str) -> Segment {
        Segment {
            uuid: uuid.into(),
            start,
            end,
            category: category.into(),
            action_type: "skip".into(),
            votes: 0,
            locked: false,
            video_duration: 0,
            description: String::new(),
        }
    }

    #[test]
    fn hash_prefix_is_four_hex_chars_of_sha256() {
        // sha256("dQw4w9WgXcQ") starts with 6c2c...
        assert_eq!(hash_prefix("dQw4w9WgXcQ").len(), 4);
        assert_eq!(hash_prefix("abc"), "ba78"); // sha256("abc") = ba7816bf...
    }

    #[test]
    fn api_response_is_converted_to_milliseconds() {
        let body = json!([
            {"videoID": "other", "segments": [{"UUID": "x", "category": "sponsor", "actionType": "skip", "segment": [1.0, 2.0]}]},
            {"videoID": "vid", "hash": "ab", "segments": [
                {"UUID": "u1", "category": "sponsor", "actionType": "skip",
                 "segment": [10.5, 20.25], "videoDuration": 180.0, "locked": 1, "votes": 4, "description": ""}
            ]}
        ]);
        let segments = parse_segments(&body, "vid");
        assert_eq!(segments.len(), 1);
        assert_eq!((segments[0].start, segments[0].end), (10_500, 20_250));
        assert_eq!(segments[0].uuid, "u1");
        assert_eq!(segments[0].video_duration, 180_000);
        assert!(segments[0].locked);
        assert!(parse_segments(&body, "missing").is_empty());
        assert!(parse_segments(&json!({"message": "nope"}), "vid").is_empty());
    }

    #[test]
    fn nodelink_shaped_segments_are_accepted_too() {
        let parsed = Segment::from_api(&json!({
            "uuid": "u", "start": 1000, "end": 2000, "category": "intro"
        }))
        .unwrap();
        assert_eq!((parsed.start, parsed.end), (1000, 2000));
        assert_eq!(parsed.action_type, "skip");
    }

    #[test]
    fn skips_inside_a_segment_once_and_honours_the_margin() {
        let mut state = state();
        state.segments = vec![segment("a", 10_000, 20_000, "sponsor")];
        assert!(state.due(9_000).is_none());
        // 150 ms before the start the skip already triggers.
        assert!(state.due(9_860).is_some());
        assert!(state.due(15_000).is_some());
        assert!(state.due(20_000).is_none());
        state.last_skipped_uuid = Some("a".into());
        assert!(state.due(15_000).is_none());
    }

    #[test]
    fn disabled_or_unwanted_categories_never_skip() {
        let mut state = state();
        state.segments = vec![segment("a", 0, 5_000, "sponsor")];
        state.categories = vec!["intro".into()];
        assert!(state.due(1_000).is_none());
        state.categories = vec!["sponsor".into()];
        assert!(state.due(1_000).is_some());
        state.enabled = false;
        assert!(state.due(1_000).is_none());
    }

    #[test]
    fn patch_updates_only_the_given_fields_and_validates_types() {
        let mut state = state();
        state
            .apply_update(&json!({"categories": ["sponsor"], "skipMarginMs": 300}))
            .unwrap();
        assert_eq!(state.categories, vec!["sponsor".to_string()]);
        assert_eq!(state.skip_margin_ms, 300);
        assert!(state.enabled);
        assert!(state.apply_update(&json!({"enabled": "yes"})).is_err());
        assert!(state.apply_update(&json!({"categories": [1]})).is_err());
        assert!(state.apply_update(&json!([1])).is_err());
    }

    #[test]
    fn changing_what_is_wanted_triggers_a_fetch_but_manual_segments_survive() {
        let mut state = state();
        assert!(state.fetch_due("vid"));
        state.fetch_key = Some(state.wanted_key("vid"));
        assert!(!state.fetch_due("vid"));
        state
            .apply_update(&json!({"categories": ["intro"]}))
            .unwrap();
        assert!(state.fetch_due("vid"));

        state.set_segments(vec![segment("m", 0, 1_000, "intro")]);
        assert!(!state.fetch_due("vid"));
        state
            .apply_update(&json!({"categories": ["sponsor"]}))
            .unwrap();
        assert!(
            !state.fetch_due("vid"),
            "manual segments must not be replaced"
        );
    }

    #[test]
    fn a_new_track_clears_the_old_segments() {
        let mut state = state();
        state.set_segments(vec![segment("m", 0, 1_000, "intro")]);
        let epoch = state.epoch;
        state.reset_for_track();
        assert!(state.segments.is_empty());
        assert_eq!(state.epoch, epoch + 1);
        assert!(state.fetch_due("next"));
    }

    #[test]
    fn client_segments_round_trip() {
        let original = segment("u", 1_000, 2_000, "outro");
        let parsed = Segment::from_client(&original.to_json()).unwrap();
        assert_eq!(parsed, original);
        assert!(Segment::from_client(&json!({"start": 1})).is_none());
    }
}
