pub mod audiomack;
pub mod bandcamp;
pub mod common;
pub mod deezer;
pub mod soundcloud;
pub mod spotify;
pub mod track;
pub mod youtube;

use crate::config::SourcesConfig;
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
}

impl ExtraSources {
    pub fn new(config: &SourcesConfig) -> Self {
        Self {
            soundcloud: config
                .soundcloud
                .enabled
                .then(|| SoundCloud::new(&config.soundcloud)),
            deezer: config.deezer.enabled,
            bandcamp: config.bandcamp.enabled,
            audiomack: config.audiomack.enabled,
        }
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
