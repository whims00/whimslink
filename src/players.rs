// whimslink/src/players.rs
//
// WhimsLink does not stream audio yet, but it still needs to remember what a
// client asked to play. This registry mirrors NodeLink's behaviour of resolving
// Spotify tracks to YouTube audio at playback time and exposes the current
// state through `GET /v4/sessions/{id}/players`.

use crate::sources::track::Track;
use serde_json::{json, Value};
use std::{collections::HashMap, sync::Mutex, time::Instant};
use tracing::warn;

#[derive(Clone)]
pub struct Player {
    pub session_id: String,
    pub guild_id: String,
    pub track: Option<Track>,
    /// The client's own `encoded` string for `track`, echoed back to it.
    /// Stored separately because the resolved audio `track` may differ from
    /// the track (e.g. a Spotify track) the client asked to play.
    pub encoded: Option<String>,
    /// The client's `userData` for `track`; `{}` until a track is sent.
    pub user_data: Value,
    pub volume: u64,
    pub paused: bool,
    pub voice_endpoint: Option<String>,
    pub position_ms: u64,
    pub connected: bool,
    pub updated_at: Instant,
}

#[derive(Default)]
pub struct Players {
    inner: Mutex<HashMap<String, Player>>,
}

pub fn key(session_id: &str, guild_id: &str) -> String {
    format!("{session_id}:{guild_id}")
}

impl Players {
    /// Inserts or updates a player. The registry is bounded by `max_players`;
    /// when it is full the least recently updated player is evicted instead of
    /// refusing the new one, so an abandoned session can never permanently
    /// block new players.
    pub fn update(&self, player: Player, max_players: usize) {
        let key = key(&player.session_id, &player.guild_id);
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !inner.contains_key(&key) && inner.len() >= max_players.max(1) {
            if let Some(oldest) = inner
                .iter()
                .min_by_key(|(_, existing)| existing.updated_at)
                .map(|(key, _)| key.clone())
            {
                inner.remove(&oldest);
                warn!(
                    tag = "player",
                    "Player limit ({max_players}) reached; evicted idle player {oldest}."
                );
            }
        }
        inner.insert(key, player);
    }

    /// Replaces the stored track after background resolution succeeds.
    pub fn resolve(&self, key: &str, track: Track) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(player) = inner.get_mut(key) {
            player.track = Some(track);
            player.updated_at = Instant::now();
        }
    }

    pub fn get(&self, key: &str) -> Option<Player> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(key)
            .cloned()
    }

    pub fn remove(&self, session_id: &str, guild_id: &str) {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&key(session_id, guild_id));
    }

    /// Drops every player owned by a disconnected session. Lavalink sessions own
    /// their players, so closing the socket must release them even if the client
    /// never sent a DELETE for each guild.
    pub fn remove_session(&self, session_id: &str) -> usize {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let before = inner.len();
        inner.retain(|_, player| player.session_id != session_id);
        before - inner.len()
    }

    pub fn len(&self) -> usize {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    pub fn playing_len(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .filter(|player| player.track.is_some() && !player.paused)
            .count()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn for_session(&self, session_id: &str) -> Vec<Value> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner
            .values()
            .filter(|player| player.session_id == session_id)
            .map(Player::to_json)
            .collect()
    }

    /// Clears the current track after it ended (finished or failed), matching
    /// Lavalink: `GET player` then reports `track: null, position: 0` instead
    /// of a finished track frozen at its final position, which polling clients
    /// would otherwise read as "still playing" forever.
    pub fn clear_track(&self, key: &str) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(player) = inner.get_mut(key) {
            player.track = None;
            player.encoded = None;
            player.user_data = json!({});
            player.position_ms = 0;
            player.updated_at = Instant::now();
        }
    }

    /// Updates the live playback state reported to the client.
    pub fn set_playback(
        &self,
        key: &str,
        position_ms: u64,
        connected: bool,
        paused: bool,
        volume: u64,
    ) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(player) = inner.get_mut(key) {
            player.position_ms = position_ms;
            player.connected = connected;
            player.paused = paused;
            player.volume = volume;
            player.updated_at = Instant::now();
        }
    }
}

impl Player {
    pub fn to_json(&self) -> Value {
        let track = self.track.as_ref().map(|track| {
            let mut value = track.to_json();
            // Echo the client's own encoded string and userData, not the
            // resolved audio track's.
            if let Some(encoded) = &self.encoded {
                value["encoded"] = json!(encoded);
            }
            value["userData"] = self.user_data.clone();
            value
        });
        json!({
            "guildId": self.guild_id,
            "track": track,
            "volume": self.volume,
            "paused": self.paused,
            "state": {
                "time": self.updated_at.elapsed().as_millis() as u64,
                "position": self.position_ms,
                "connected": self.connected,
                "ping": -1
            },
            "voice": {
                "token": "",
                "endpoint": self.voice_endpoint.clone().unwrap_or_default(),
                "sessionId": ""
            },
            "filters": {}
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn player(session: &str, guild: &str) -> Player {
        Player {
            session_id: session.into(),
            guild_id: guild.into(),
            track: None,
            encoded: None,
            user_data: json!({}),
            volume: 100,
            paused: false,
            voice_endpoint: None,
            position_ms: 0,
            connected: false,
            updated_at: Instant::now(),
        }
    }

    #[test]
    fn evicts_the_least_recently_used_player_at_the_limit() {
        let players = Players::default();
        let mut oldest = player("s", "1");
        oldest.updated_at = Instant::now() - Duration::from_secs(30);
        players.update(oldest, 2);
        players.update(player("s", "2"), 2);
        players.update(player("s", "3"), 2);
        assert_eq!(players.len(), 2);
        assert!(players.get(&key("s", "1")).is_none());
        assert!(players.get(&key("s", "2")).is_some());
        assert!(players.get(&key("s", "3")).is_some());
    }

    #[test]
    fn removes_every_player_of_a_disconnected_session() {
        let players = Players::default();
        players.update(player("a", "1"), 10);
        players.update(player("a", "2"), 10);
        players.update(player("b", "1"), 10);
        assert_eq!(players.remove_session("a"), 2);
        assert_eq!(players.len(), 1);
        assert_eq!(players.remove_session("a"), 0);
    }

    #[test]
    fn updates_existing_players_when_full() {
        let players = Players::default();
        players.update(player("s", "1"), 1);
        let mut again = player("s", "1");
        again.volume = 40;
        players.update(again, 1);
        assert_eq!(players.get(&key("s", "1")).unwrap().volume, 40);
    }

    #[test]
    fn clear_track_drops_the_finished_track_and_rewinds() {
        let players = Players::default();
        let mut player = player("s", "1");
        player.track = Some(crate::sources::track::Track::decode(
            &crate::sources::track::Track {
                identifier: "abc123".into(),
                title: "T".into(),
                author: "A".into(),
                length: 180_000,
                is_stream: false,
                uri: None,
                artwork_url: None,
                isrc: None,
                source_name: "youtube".into(),
            }
            .encode(),
        )
        .unwrap());
        player.position_ms = 180_000;
        players.update(player, 10);
        players.clear_track(&key("s", "1"));
        let cleared = players.get(&key("s", "1")).unwrap();
        assert!(cleared.track.is_none());
        assert_eq!(cleared.position_ms, 0);
        let json = cleared.to_json();
        assert!(json["track"].is_null());
        assert_eq!(json["state"]["position"], 0);
        assert_eq!(players.playing_len(), 0);
    }

    #[test]
    fn lists_only_the_requested_session_and_removes() {
        let players = Players::default();
        players.update(player("a", "1"), 10);
        players.update(player("b", "2"), 10);
        assert_eq!(players.for_session("a").len(), 1);
        players.remove("a", "1");
        assert!(players.for_session("a").is_empty());
    }
}
