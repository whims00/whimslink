pub mod audiomack;
pub mod bandcamp;
pub mod common;
pub mod deezer;
pub mod soundcloud;
pub mod spotify;
pub mod track;
pub mod youtube;

use crate::config::{FallbackConfig, SourcesConfig};
use common::StreamSpec;
use serde_json::Value;
use soundcloud::SoundCloud;
use track::Track;

#[derive(Clone)]
pub struct ExtraSources {
    soundcloud: Option<SoundCloud>,
    deezer: bool,
    bandcamp: bool,
    audiomack: bool,
    fallback: FallbackConfig,
}

impl ExtraSources {
    pub fn new(config: &SourcesConfig, fallback: &FallbackConfig) -> Self {
        Self {
            soundcloud: config
                .soundcloud
                .enabled
                .then(|| SoundCloud::new(&config.soundcloud)),
            deezer: config.deezer.enabled,
            bandcamp: config.bandcamp.enabled,
            audiomack: config.audiomack.enabled,
            fallback: fallback.clone(),
        }
    }

    pub fn fallback_enabled(&self) -> bool {
        self.fallback.enabled && !self.fallback.sources.is_empty()
    }

    pub fn names(&self) -> Vec<&'static str> {
        let mut names = Vec::new();
        if self.soundcloud.is_some() {
            names.push("soundcloud");
        }
        if self.deezer {
            names.push("deezer");
        }
        if self.bandcamp {
            names.push("bandcamp");
        }
        if self.audiomack {
            names.push("audiomack");
        }
        names
    }

    pub async fn load(&self, identifier: &str, limit: usize) -> Option<Value> {
        if self.soundcloud.is_some() && SoundCloud::matches(identifier) {
            return Some(self.soundcloud.as_ref()?.load(identifier, limit).await);
        }
        if self.deezer && deezer::matches(identifier) {
            return Some(deezer::load(identifier, limit).await);
        }
        if self.bandcamp && bandcamp::matches(identifier) {
            return Some(bandcamp::load(identifier, limit).await);
        }
        if self.audiomack && audiomack::matches(identifier) {
            return Some(audiomack::load(identifier, limit).await);
        }
        None
    }

    /// Tries the configured fallback chain for a track whose primary source
    /// failed. Only direct-stream sources are useful here (SoundCloud,
    /// Bandcamp, Audiomack); metadata-only sources such as Deezer still need
    /// YouTube resolution.
    pub async fn fallback_stream(
        &self,
        original: &Track,
        failed_source: &str,
    ) -> Option<Result<(Track, StreamSpec), String>> {
        if !self.fallback_enabled() {
            return None;
        }
        let query_base = if self.fallback.mirror_official_albums {
            format!("{} {} official album", original.title, original.author)
        } else {
            format!("{} {}", original.title, original.author)
        };
        let mut errors = Vec::new();
        for name in &self.fallback.sources {
            let source = name.trim().to_ascii_lowercase();
            if source == failed_source {
                continue;
            }
            let result = match source.as_str() {
                "soundcloud" => match &self.soundcloud {
                    Some(soundcloud) => {
                        let result = soundcloud
                            .load(&format!("scsearch:{query_base}"), 5)
                            .await;
                        match best_search_track(&result, original, self.fallback.mirror_official_albums) {
                            Some(candidate) => match soundcloud.stream(&candidate).await {
                                Ok(spec) => Ok((candidate, spec)),
                                Err(error) => Err(format!("soundcloud stream: {error}")),
                            },
                            None => Err("soundcloud found no matching track".to_string()),
                        }
                    }
                    None => Err("soundcloud is disabled".to_string()),
                },
                "bandcamp" if self.bandcamp => {
                    let result = bandcamp::load(&format!("bcsearch:{query_base}"), 5).await;
                    match best_search_track(&result, original, self.fallback.mirror_official_albums) {
                        Some(candidate) => match bandcamp::stream(&candidate).await {
                            Ok(spec) => Ok((candidate, spec)),
                            Err(error) => Err(format!("bandcamp stream: {error}")),
                        },
                        None => Err("bandcamp found no matching track".to_string()),
                    }
                }
                "audiomack" if self.audiomack => {
                    let result = audiomack::load(&format!("admsearch:{query_base}"), 5).await;
                    match best_search_track(&result, original, self.fallback.mirror_official_albums) {
                        Some(candidate) => match audiomack::stream(&candidate).await {
                            Ok(spec) => Ok((candidate, spec)),
                            Err(error) => Err(format!("audiomack stream: {error}")),
                        },
                        None => Err("audiomack found no matching track".to_string()),
                    }
                }
                "youtube" | "deezer" => Err(format!(
                    "{source} has no direct stream fallback"
                )),
                _ => continue,
            };
            match result {
                Ok((track, spec)) => {
                    tracing::info!(
                        tag = "player",
                        "Fallback source {source} supplied \"{}\" (primary {failed_source} failed).",
                        track.title
                    );
                    return Some(Ok((track, spec)));
                }
                Err(error) => errors.push(format!("{source}: {error}")),
            }
        }
        if errors.is_empty() {
            None
        } else {
            Some(Err(errors.join("; ")))
        }
    }

    pub async fn stream(&self, track: &Track) -> Option<Result<StreamSpec, String>> {
        match track.source_name.as_str() {
            "soundcloud" => Some(match &self.soundcloud {
                Some(source) => source.stream(track).await,
                None => Err("SoundCloud is disabled in config.toml.".into()),
            }),
            "bandcamp" if self.bandcamp => Some(bandcamp::stream(track).await),
            "audiomack" if self.audiomack => Some(audiomack::stream(track).await),
            _ => None,
        }
    }
}

fn parse_track_info(value: &serde_json::Value) -> Option<Track> {
    let info = value.get("info").unwrap_or(value);
    let text = |key: &str| info.get(key).and_then(serde_json::Value::as_str).map(str::to_owned);
    let nullable = |key: &str| match info.get(key) {
        Some(serde_json::Value::Null) | None => Some(None),
        Some(serde_json::Value::String(text)) => Some(Some(text.clone())),
        _ => None,
    };
    Some(Track {
        identifier: text("identifier")?,
        title: text("title")?,
        author: text("author")?,
        length: info.get("length").and_then(serde_json::Value::as_i64)?,
        is_stream: info.get("isStream").and_then(serde_json::Value::as_bool)?,
        uri: nullable("uri")?,
        artwork_url: nullable("artworkUrl")?,
        isrc: nullable("isrc")?,
        source_name: text("sourceName")?,
    })
}

fn normalized_words(text: &str) -> Vec<String> {
    text.to_ascii_lowercase()
        .split(|ch: char| !ch.is_alphanumeric())
        .filter(|word| word.len() >= 2)
        .map(str::to_owned)
        .collect()
}

/// Picks the first result, preferring one that shares a title/artist word.
/// When mirror_official_albums is enabled, official/Topic uploads get a nudge.
fn best_search_track(result: &serde_json::Value, original: &Track, official: bool) -> Option<Track> {
    let items = result.get("data").and_then(serde_json::Value::as_array)?;
    let want_title = normalized_words(&original.title);
    let want_author = normalized_words(&original.author);
    let mut best: Option<(i32, Track)> = None;
    for item in items.iter().take(5) {
        let Some(track) = parse_track_info(item) else { continue };
        let title = normalized_words(&track.title);
        let author = normalized_words(&track.author);
        let mut score = 0;
        score += title.iter().filter(|word| want_title.contains(word)).count() as i32 * 2;
        score += author.iter().filter(|word| want_author.contains(word)).count() as i32 * 2;
        if official {
            let author_lower = track.author.to_ascii_lowercase();
            if author_lower.contains("topic") || author_lower.contains("official") {
                score += 3;
            }
            if track.title.to_ascii_lowercase().contains("album") {
                score += 1;
            }
        }
        if best.as_ref().map(|(best_score, _)| score > *best_score).unwrap_or(true) {
            best = Some((score, track));
        }
    }
    best.map(|(_, track)| track)
}
