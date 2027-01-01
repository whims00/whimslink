// whimslink/src/playback.rs
//
// Playback has two small actors per guild:
//
// * the guild actor reconciles Lavalink player updates (which are full state
//   snapshots) and starts/stops tracks;
// * the track actor owns ffmpeg, paces Opus frames in real time, and sends
//   them to the Discord voice actor.
//
// ffmpeg produces Ogg/Opus on stdout. A small reader thread turns that stream
// into packets; the bounded channel gives us natural backpressure when paused.
// YouTube URLs are resolved with yt-dlp. Other URLs, including local files,
// are passed straight to ffmpeg.

use crate::sources::common::StreamSpec;

pub mod crossfade;
use crate::{
    config::AudioConfig,
    players::{self, Players},
    sessions::Sessions,
    sources::{track::Track, youtube::YoutubeSource},
    voice::{VoiceCredentials, VoiceHandle, VoiceManager},
};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    process::Stdio,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex, OnceLock,
    },
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::{Child, Command},
    sync::{mpsc, oneshot, OwnedSemaphorePermit, Semaphore},
    time::{sleep, timeout},
};
use tracing::{info, warn};

#[derive(Clone)]
pub struct PlaybackContext {
    pub youtube: YoutubeSource,
    pub sessions: Sessions,
    pub voice: VoiceManager,
    pub players: Arc<Players>,
    pub audio: AudioConfig,
    pub sponsorblock: crate::sponsorblock::SponsorBlock,
    pub lyrics: crate::lyrics::Lyrics,
    pub sources: crate::sources::ExtraSources,
}

#[derive(Clone)]
pub struct PlaybackRequest {
    pub track: Option<Track>,
    /// The client's own `encoded` string and `userData` for that track.
    pub encoded: Option<String>,
    pub user_data: Value,
    /// The track queued to play next and the crossfade settings in effect.
    pub next: Option<crate::players::NextSlot>,
    pub crossfade: crossfade::Settings,
    /// True only when this request itself carried a track to play. Updates
    /// without one (loop, queue edits, volume, pause...) must never swap or
    /// restart the track that is already playing.
    pub explicit_track: bool,
    /// Only set when the client explicitly asked to seek. Updates that leave
    /// it out (pause, volume, shuffle, loop...) must not move the playhead.
    pub position_ms: Option<u64>,
    /// Lavalink volume, where 100 is unchanged and 1000 is 10x.
    pub volume: u64,
    pub paused: bool,
    pub voice: Option<VoiceCredentials>,
}

#[derive(Clone, Default)]
pub struct PlaybackManager {
    inner: Arc<Mutex<HashMap<String, mpsc::UnboundedSender<GuildCommand>>>>,
}

impl PlaybackManager {
    pub fn update(
        &self,
        session_id: &str,
        guild_id: &str,
        context: PlaybackContext,
        request: PlaybackRequest,
    ) {
        if !context.audio.enabled {
            return;
        }
        let key = players::key(session_id, guild_id);
        let command = GuildCommand::Reconcile(Box::new(request));
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(sender) = inner.get(&key) {
            if sender.send(command.clone()).is_ok() {
                return;
            }
            inner.remove(&key);
        }

        let (tx, rx) = mpsc::unbounded_channel();
        tokio::spawn(run_guild(
            session_id.to_string(),
            guild_id.to_string(),
            context,
            tx.clone(),
            rx,
        ));
        let _ = tx.send(command);
        inner.insert(key, tx);
    }

    pub fn shutdown(&self, session_id: &str, guild_id: &str) {
        let key = players::key(session_id, guild_id);
        if let Some(sender) = self
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&key)
        {
            let _ = sender.send(GuildCommand::Shutdown);
        }
    }

    pub fn remove_session(&self, session_id: &str) -> usize {
        let prefix = format!("{session_id}:");
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let before = inner.len();
        inner.retain(|key, sender| {
            if key.starts_with(&prefix) {
                let _ = sender.send(GuildCommand::Shutdown);
                false
            } else {
                true
            }
        });
        before - inner.len()
    }

    pub fn len(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    }
}

#[derive(Clone)]
enum GuildCommand {
    Reconcile(Box<PlaybackRequest>),
    TrackEnded(u64),
    /// A crossfade moved the task on to the next track.
    TrackChanged { generation: u64, encoded: String },
    Shutdown,
}

struct CurrentTrack {
    generation: u64,
    encoded: String,
    tx: mpsc::UnboundedSender<TrackCommand>,
    shared: Arc<SharedState>,
}

struct SharedState {
    position_ms: AtomicU64,
    volume: AtomicU64,
    paused: AtomicBool,
}

impl SharedState {
    fn new(position_ms: u64, volume: u64, paused: bool) -> Self {
        Self {
            position_ms: AtomicU64::new(position_ms),
            volume: AtomicU64::new(volume),
            paused: AtomicBool::new(paused),
        }
    }

    fn position(&self) -> u64 {
        self.position_ms.load(Ordering::Relaxed)
    }
}

async fn run_guild(
    session_id: String,
    guild_id: String,
    context: PlaybackContext,
    tx: mpsc::UnboundedSender<GuildCommand>,
    mut rx: mpsc::UnboundedReceiver<GuildCommand>,
) {
    let key = players::key(&session_id, &guild_id);
    let mut current: Option<CurrentTrack> = None;
    let mut voice: Option<VoiceHandle> = None;
    let mut next_generation = 1u64;

    while let Some(command) = rx.recv().await {
        match command {
            GuildCommand::Reconcile(request) => {
                if let Some(credentials) = request.voice {
                    voice = Some(context.voice.ensure(credentials, &context.sessions));
                }

                match request.track {
                    None => {
                        stop_current(&mut current, "stopped").await;
                    }
                    Some(track) => {
                        let encoded = track.encode();
                        // The stored player track can be the YouTube match of a
                        // Spotify track, which never equals what is playing.
                        // Only an explicit new track may replace the current one.
                        let replace = request.explicit_track
                            && current
                                .as_ref()
                                .is_some_and(|current| current.encoded != encoded);
                        if replace {
                            stop_current(&mut current, "replaced").await;
                        }

                        if let Some(active) = current.as_ref() {
                            let was_paused = active.shared.paused.load(Ordering::Relaxed);
                            if was_paused != request.paused {
                                let _ = active.tx.send(TrackCommand::SetPaused(request.paused));
                            }
                            let _ = active.tx.send(TrackCommand::Configure {
                                next: request.next.clone(),
                                crossfade: request.crossfade,
                            });
                            let old_volume = active.shared.volume.load(Ordering::Relaxed);
                            if old_volume != request.volume {
                                let _ = active.tx.send(TrackCommand::SetVolume(request.volume));
                            }
                            let position = active.shared.position();
                            // Shoukaku includes its last known position in every
                            // update. Only a meaningful difference is a seek.
                            if let Some(target) = request.position_ms {
                                if target.abs_diff(position) > 2_500 {
                                    let _ = active.tx.send(TrackCommand::Seek(target));
                                }
                            }
                        } else {
                            let Some(voice) = voice.clone() else {
                                warn!(
                                    tag = "player",
                                    "Cannot play in guild {guild_id}: no voice credentials yet."
                                );
                                continue;
                            };
                            let generation = next_generation;
                            next_generation += 1;
                            let (track_cmd_tx, track_rx) = mpsc::unbounded_channel();
                            let (swap_tx, swap_rx) = mpsc::unbounded_channel();
                            let start_ms = request.position_ms.unwrap_or(0);
                            let shared = Arc::new(SharedState::new(
                                start_ms,
                                request.volume,
                                request.paused,
                            ));
                            let task = TrackTask {
                                generation,
                                session_id: session_id.clone(),
                                guild_id: guild_id.clone(),
                                key: key.clone(),
                                context: context.clone(),
                                guild_tx: tx.clone(),
                                rx: track_rx,
                                track: track.clone(),
                                client_encoded: request
                                    .encoded
                                    .clone()
                                    .unwrap_or_else(|| track.encode()),
                                user_data: request.user_data.clone(),
                                swap_tx,
                                swap_rx,
                                swap_id: 0,
                                swap_inflight: false,
                                swap_pending: None,
                                lyrics_slot: Arc::new(Mutex::new(LyricsSlot::Idle)),
                                lyrics_announced: false,
                                lyrics_index: None,
                                next: request.next.clone(),
                                crossfade: request.crossfade,
                                swap_is_crossfade: false,
                                crossfade_attempted: false,
                                fade_restore_at: None,
                                voice,
                                shared: shared.clone(),
                                base_ms: start_ms,
                                started_at: Instant::now(),
                                paused: request.paused,
                                paused_position: start_ms,
                                volume: request.volume,
                                pipeline: None,
                                next_deadline: Instant::now(),
                                ended: false,
                            };
                            tokio::spawn(run_track(task));
                            current = Some(CurrentTrack {
                                generation,
                                encoded,
                                tx: track_cmd_tx,
                                shared,
                            });
                        }
                    }
                }
            }
            GuildCommand::TrackChanged { generation, encoded } => {
                if let Some(current) = current.as_mut().filter(|current| current.generation == generation) {
                    current.encoded = encoded;
                }
            }
            GuildCommand::TrackEnded(generation) => {
                if current
                    .as_ref()
                    .is_some_and(|current| current.generation == generation)
                {
                    current = None;
                }
            }
            GuildCommand::Shutdown => {
                stop_current(&mut current, "cleanup").await;
                break;
            }
        }
    }
}

async fn stop_current(current: &mut Option<CurrentTrack>, reason: &'static str) {
    let Some(active) = current.take() else {
        return;
    };
    let (ack_tx, ack_rx) = oneshot::channel();
    if active
        .tx
        .send(TrackCommand::Stop {
            reason,
            ack: Some(ack_tx),
        })
        .is_ok()
    {
        let _ = timeout(Duration::from_secs(2), ack_rx).await;
    }
}

enum TrackCommand {
    SetPaused(bool),
    SetVolume(u64),
    /// The queued next track and crossfade settings, sent with every update.
    Configure {
        next: Option<crate::players::NextSlot>,
        crossfade: crossfade::Settings,
    },
    Seek(u64),
    Stop {
        reason: &'static str,
        ack: Option<oneshot::Sender<()>>,
    },
}

struct TrackTask {
    generation: u64,
    session_id: String,
    guild_id: String,
    key: String,
    context: PlaybackContext,
    guild_tx: mpsc::UnboundedSender<GuildCommand>,
    rx: mpsc::UnboundedReceiver<TrackCommand>,
    track: Track,
    voice: VoiceHandle,
    shared: Arc<SharedState>,
    base_ms: u64,
    started_at: Instant,
    paused: bool,
    paused_position: u64,
    volume: u64,
    pipeline: Option<Pipeline>,
    next_deadline: Instant,
    ended: bool,
    /// What the client sent, echoed in every event about this track.
    client_encoded: String,
    user_data: Value,
    /// Changing the volume prepares a second pipeline while the first one
    /// keeps playing, then swaps them without a gap.
    swap_tx: mpsc::UnboundedSender<SwapResult>,
    swap_rx: mpsc::UnboundedReceiver<SwapResult>,
    swap_id: u64,
    swap_inflight: bool,
    swap_pending: Option<Swap>,
    lyrics_slot: Arc<Mutex<LyricsSlot>>,
    lyrics_announced: bool,
    lyrics_index: Option<usize>,
    /// The queued next track, and crossfade state for the current one.
    next: Option<crate::players::NextSlot>,
    crossfade: crossfade::Settings,
    /// The swap in flight (or waiting) is a crossfade, not a volume change.
    swap_is_crossfade: bool,
    /// A crossfade was already tried for this track.
    crossfade_attempted: bool,
    /// After a fade, go back to the untouched stream once position passes this.
    fade_restore_at: Option<u64>,
}

/// Where the lyrics of the current track are.
enum LyricsSlot {
    Idle,
    Loading,
    Found { synced: bool, provider: String, lines: Vec<crate::lyrics::Line> },
    Missing,
}

/// How far ahead of the playhead a replacement pipeline starts. It only sets
/// how much the new stream has to skip to line up, playback never waits on it.
const SWAP_LEAD_MS: u64 = 3_000;
/// How long before a fade starts the blended stream is built.
const CROSSFADE_PREP_MS: u64 = 10_000;
/// After the fade, the blended stream plays this much longer before the
/// untouched one takes over again.
const CROSSFADE_RESTORE_MARGIN_MS: u64 = 1_500;

struct SwapResult {
    id: u64,
    target_ms: u64,
    result: Result<Pipeline, String>,
    /// Set for a crossfade: the track that takes over when it switches.
    handover: Option<(crate::players::NextSlot, u64)>,
}

struct Swap {
    pipeline: Pipeline,
    handover: Option<(crate::players::NextSlot, u64)>,
    /// Where in the track the new pipeline's first packet is.
    target_ms: u64,
    /// How far the new pipeline has been advanced so far.
    aligned_ms: u64,
}

async fn run_track(mut task: TrackTask) {
    match task.start().await {
        Ok(()) => task.play_loop().await,
        Err(error) => {
            // A stop requested while ffmpeg/yt-dlp was starting wins over the
            // error; the track was intentionally abandoned.
            if task.stop_requested() {
                task.finish_pipeline().await;
                return;
            }
            warn!(
                tag = "player",
                "Could not play \"{}\" in guild {}: {error}.",
                task.track.title,
                task.guild_id
            );
            task.emit_exception(&error);
            task.emit_end("loadFailed");
            task.finish_pipeline().await;
            task.notify_ended();
        }
    }
}

impl TrackTask {
    async fn start(&mut self) -> Result<(), String> {
        let (resolved, stream) = self.prepare_source().await?;

        self.voice.wait_ready(Duration::from_secs(20)).await?;
        // Wait for the first real Opus packet before announcing TrackStart.
        // This catches bad URLs and missing codecs instead of silently playing.
        let pipeline = start_pipeline(
            &resolved,
            self.base_ms,
            self.volume,
            &self.context.audio,
            self.context.youtube.auth(),
            stream.as_ref(),
        )
        .await?;

        self.pipeline = Some(pipeline);
        self.started_at = Instant::now();
        self.next_deadline = Instant::now();
        self.sync_shared();
        self.context
            .sponsorblock
            .state(&self.key)
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .reset_for_track();
        self.context.sessions.send(
            &self.session_id,
            json!({
                "op": "event",
                "type": "TrackStartEvent",
                "guildId": self.guild_id,
                "track": self.track_json(),
            }),
        );
        info!(
            tag = "player",
            "Playing \"{}\" in guild {}.",
            self.track.title,
            self.guild_id
        );
        self.emit_update();
        Ok(())
    }

    /// Fetches SponsorBlock segments when due and skips the segment playback
    /// has reached. Only YouTube tracks have segments, like in NodeLink.
    async fn sponsorblock_tick(&mut self) -> Result<(), String> {
        if self.paused || self.pipeline.is_none() {
            return Ok(());
        }
        if !matches!(self.track.source_name.as_str(), "youtube" | "ytmusic") {
            return Ok(());
        }
        let state = self.context.sponsorblock.state(&self.key);
        let position = self.position() as i64;
        let video_id = self.track.identifier.clone();
        let mut fetch = None;
        let due = {
            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
            if !guard.enabled {
                return Ok(());
            }
            if guard.fetch_due(&video_id) {
                let key = guard.wanted_key(&video_id);
                guard.fetch_key = Some(key.clone());
                fetch = Some((
                    guard.epoch,
                    key,
                    guard.categories.clone(),
                    guard.action_types.clone(),
                ));
            }
            let due = guard.due(position);
            if let Some(segment) = &due {
                guard.last_skipped_uuid = Some(segment.uuid.clone());
            }
            due
        };

        if let Some((epoch, key, categories, action_types)) = fetch {
            let api = self.context.sponsorblock.api().to_string();
            let state = state.clone();
            let sessions = self.context.sessions.clone();
            let session_id = self.session_id.clone();
            let guild_id = self.guild_id.clone();
            let video_id = video_id.clone();
            tokio::spawn(async move {
                let segments =
                    crate::sponsorblock::fetch_segments(&api, &video_id, &categories, &action_types)
                        .await;
                {
                    let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                    // A new track or new settings arrived while this was running.
                    if guard.epoch != epoch || guard.fetch_key.as_deref() != Some(key.as_str()) {
                        return;
                    }
                    guard.segments = segments.clone();
                }
                info!(
                    tag = "sponsorblock",
                    "Applied {} segment(s) for {video_id} in guild {guild_id}.",
                    segments.len()
                );
                if !segments.is_empty() {
                    sessions.send(
                        &session_id,
                        json!({
                            "op": "event",
                            "type": "SponsorBlockSegmentsLoadedEvent",
                            "guildId": guild_id,
                            "segments": segments.iter().map(|s| s.to_json()).collect::<Vec<_>>(),
                        }),
                    );
                }
            });
        }

        if let Some(segment) = due {
            info!(
                tag = "sponsorblock",
                "Skipping {} segment {}ms-{}ms in guild {}.",
                segment.category,
                segment.start,
                segment.end,
                self.guild_id
            );
            match self.restart_at(segment.end.max(0) as u64).await {
                Ok(()) => {
                    self.context.sessions.send(
                        &self.session_id,
                        json!({
                            "op": "event",
                            "type": "SponsorBlockSegmentSkippedEvent",
                            "guildId": self.guild_id,
                            "track": self.track_json(),
                            "segment": segment.to_json(),
                        }),
                    );
                }
                Err(error) => {
                    // Let the next tick try this segment again.
                    state
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .last_skipped_uuid = None;
                    return Err(error);
                }
            }
        }
        Ok(())
    }

    /// Sends lyrics events to a player that subscribed: the lyrics once they
    /// are found, then one event each time a new line starts.
    fn lyrics_tick(&mut self) {
        if !self.context.lyrics.is_subscribed(&self.key) {
            // Subscribing again later announces the lyrics again.
            self.lyrics_announced = false;
            self.lyrics_index = None;
            return;
        }
        let position = self.position();
        let slot = self.lyrics_slot.clone();
        let mut guard = slot.lock().unwrap_or_else(|e| e.into_inner());
        match &*guard {
            LyricsSlot::Idle => {
                *guard = LyricsSlot::Loading;
                let query = crate::lyrics::Query::from_track(&self.track);
                let slot = self.lyrics_slot.clone();
                let lyrics = self.context.lyrics.clone();
                tokio::spawn(async move {
                    let result = lyrics.load(&query, None).await;
                    let provider = result["data"]["provider"].as_str().unwrap_or("unknown").to_string();
                    let next = match crate::lyrics::lines_from_result(&result) {
                        Some((synced, lines)) if !lines.is_empty() => LyricsSlot::Found { synced, provider, lines },
                        _ => LyricsSlot::Missing,
                    };
                    *slot.lock().unwrap_or_else(|e| e.into_inner()) = next;
                });
            }
            LyricsSlot::Loading => {}
            LyricsSlot::Missing => {
                if !self.lyrics_announced {
                    self.lyrics_announced = true;
                    self.context.sessions.send(
                        &self.session_id,
                        json!({"op": "event", "type": "LyricsNotFoundEvent", "guildId": self.guild_id}),
                    );
                }
            }
            LyricsSlot::Found { synced, provider, lines } => {
                if !self.lyrics_announced {
                    self.lyrics_announced = true;
                    self.lyrics_index = None;
                    self.context.sessions.send(
                        &self.session_id,
                        json!({
                            "op": "event",
                            "type": "LyricsFoundEvent",
                            "guildId": self.guild_id,
                            "lyrics": {
                                "sourceName": self.track.source_name,
                                "provider": provider,
                                "synced": synced,
                                "text": lines.iter().map(|l| l.text.as_str()).collect::<Vec<_>>().join("\n"),
                                "lines": lines.iter().map(crate::lyrics::playback_line).collect::<Vec<_>>(),
                                "plugin": {},
                            }
                        }),
                    );
                }
                if *synced && !self.paused {
                    let index = crate::lyrics::line_at(lines, position);
                    if index != self.lyrics_index {
                        if let Some(current) = index {
                            let skipped = self.lyrics_index.is_some_and(|previous| current > previous + 1);
                            self.context.sessions.send(
                                &self.session_id,
                                json!({
                                    "op": "event",
                                    "type": "LyricsLineEvent",
                                    "guildId": self.guild_id,
                                    "lineIndex": current,
                                    "line": crate::lyrics::playback_line(&lines[current]),
                                    "skipped": skipped,
                                    "activeLineIndices": [current],
                                }),
                            );
                        }
                        self.lyrics_index = index;
                    }
                }
            }
        }
    }

    async fn play_loop(&mut self) {
        let mut updates = tokio::time::interval(Duration::from_secs(1));
        updates.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        updates.tick().await;
        // SponsorBlock needs a finer clock than the 1s player update.
        let mut sponsor_tick = tokio::time::interval(Duration::from_millis(100));
        sponsor_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        sponsor_tick.tick().await;

        loop {
            tokio::select! {
                _ = sponsor_tick.tick() => {
                    if let Err(error) = self.sponsorblock_tick().await {
                        self.fail(error);
                        break;
                    }
                    self.lyrics_tick();
                    self.crossfade_tick();
                }
                command = self.rx.recv() => {
                    let Some(command) = command else {
                        self.stop("cleanup", None).await;
                        break;
                    };
                    match command {
                        TrackCommand::SetPaused(paused) => self.set_paused(paused),
                        TrackCommand::Configure { next, crossfade } => {
                            let next_changed = next.as_ref().map(|n| &n.encoded) != self.next.as_ref().map(|n| &n.encoded);
                            let settings_changed = crossfade != self.crossfade;
                            self.next = next;
                            self.crossfade = crossfade;
                            if next_changed || settings_changed {
                                // What the blend was built from is out of date.
                                if self.swap_is_crossfade {
                                    self.cancel_swap();
                                }
                                self.crossfade_attempted = false;
                            }
                        }
                        TrackCommand::SetVolume(volume) => {
                            if volume != self.volume {
                                self.volume = volume;
                                self.sync_shared();
                                // The song keeps playing while the new volume is prepared.
                                self.begin_swap();
                            }
                        }
                        TrackCommand::Seek(position) => {
                            if let Err(error) = self.restart_at(position).await {
                                self.fail(error);
                                break;
                            }
                        }
                        TrackCommand::Stop { reason, ack } => {
                            self.stop(reason, ack).await;
                            break;
                        }
                    }
                }
                result = self.swap_rx.recv() => {
                    if let Some(result) = result {
                        self.on_swap_result(result).await;
                    }
                }
                event = async {
                    match self.pipeline.as_mut() {
                        Some(pipeline) if !self.paused => match pipeline.pending.take() {
                            // The frame that proved the stream works comes first.
                            Some(frame) => Some(AudioEvent::Frame(frame)),
                            None => pipeline.events.recv().await,
                        },
                        _ => std::future::pending().await,
                    }
                } => {
                    match event {
                        Some(AudioEvent::Frame(frame)) => {
                            self.send_frame(frame).await;
                            self.try_swap().await;
                        }
                        // The old stream ran out while its replacement is on the way.
                        Some(AudioEvent::End(_)) | None if self.swap_inflight || self.swap_pending.is_some() => {
                            self.finish_pipeline().await;
                            // Nothing is playing any more, so a ready replacement goes now.
                            self.try_swap().await;
                        }
                        Some(AudioEvent::End(error)) => {
                            let detail = self
                                .pipeline
                                .as_ref()
                                .and_then(|p| p.failure_detail(error))
                                .unwrap_or_default();
                            let has_child = self.pipeline.as_ref().is_some_and(|p| p.child.is_some());
                            let status = self.pipeline_status().await;
                            // No failure text and a clean exit (or no ffmpeg at all
                            // for Opus passthrough) means the track simply ended.
                            if detail.is_empty() && (status == Some(0) || !has_child) {
                                info!(
                                    tag = "player",
                                    "Finished \"{}\" in guild {}.",
                                    self.track.title,
                                    self.guild_id
                                );
                                self.voice.send_silence();
                                self.emit_end("finished");
                            } else {
                                let message = if detail.is_empty() {
                                    format!("ffmpeg exited with status {status:?}")
                                } else {
                                    detail
                                };
                                self.emit_exception(&message);
                                self.emit_end("loadFailed");
                            }
                            self.finish_pipeline().await;
                            self.notify_ended();
                            break;
                        }
                        None => {
                            self.voice.send_silence();
                            self.emit_end("finished");
                            self.finish_pipeline().await;
                            self.notify_ended();
                            break;
                        }
                    }
                }
                _ = updates.tick() => self.emit_update(),
            }
        }
    }

    async fn send_frame(&mut self, frame: Vec<u8>) {
        let duration = crate::voice::opus_duration_ms(&frame);
        let now = Instant::now();
        if self.next_deadline > now {
            tokio::time::sleep_until(self.next_deadline.into()).await;
        } else if now.duration_since(self.next_deadline) > Duration::from_millis(250) {
            self.next_deadline = now;
        }
        self.voice.send_opus(frame);
        self.next_deadline += Duration::from_secs_f32(duration.max(1.0) / 1000.0);
        self.sync_shared();
    }

    fn set_paused(&mut self, paused: bool) {
        if self.paused == paused {
            return;
        }
        if paused {
            self.paused_position = self.position();
            self.paused = true;
            self.voice.send_silence();
        } else {
            self.base_ms = self.paused_position;
            self.started_at = Instant::now();
            self.next_deadline = Instant::now();
            self.paused = false;
        }
        self.sync_shared();
        self.emit_update();
    }

    fn position(&self) -> u64 {
        if self.paused {
            return self.paused_position;
        }
        let position = self.base_ms + self.started_at.elapsed().as_millis() as u64;
        if self.track.length > 0 && self.track.length != crate::sources::track::STREAM_LENGTH {
            position.min(self.track.length as u64)
        } else {
            position
        }
    }

    fn sync_shared(&self) {
        self.shared
            .position_ms
            .store(self.position(), Ordering::Relaxed);
        self.shared.volume.store(self.volume, Ordering::Relaxed);
        self.shared.paused.store(self.paused, Ordering::Relaxed);
        self.context.players.set_playback(
            &self.key,
            self.position(),
            self.voice.status().ready,
            self.paused,
            self.volume,
        );
    }

    fn emit_update(&self) {
        self.sync_shared();
        let status = self.voice.status();
        self.context.sessions.send(
            &self.session_id,
            json!({
                "op": "playerUpdate",
                "guildId": self.guild_id,
                "state": {
                    "connected": status.ready,
                    "position": self.position(),
                    "time": now_ms(),
                    "ping": status.ping,
                }
            }),
        );
    }

    /// The track as the client knows it: its own `encoded` string and userData.
    fn track_json(&self) -> Value {
        let mut value = self.track.to_json();
        value["encoded"] = json!(self.client_encoded);
        value["userData"] = self.user_data.clone();
        value
    }

    fn emit_end(&self, reason: &'static str) {
        if self.ended {
            return;
        }
        self.context.sessions.send(
            &self.session_id,
            json!({
                "op": "event",
                "type": "TrackEndEvent",
                "guildId": self.guild_id,
                "track": self.track_json(),
                "reason": reason,
            }),
        );
    }

    fn emit_exception(&self, message: &str) {
        self.context.sessions.send(
            &self.session_id,
            json!({
                "op": "event",
                "type": "TrackExceptionEvent",
                "guildId": self.guild_id,
                "track": self.track_json(),
                "exception": {
                    "message": message,
                    "severity": "common",
                    "cause": message,
                }
            }),
        );
    }

    fn fail(&mut self, error: String) {
        warn!(
            tag = "player",
            "Playback failed in guild {}: {error}.",
            self.guild_id
        );
        self.emit_exception(&error);
        self.emit_end("loadFailed");
    }

    async fn stop(&mut self, reason: &'static str, ack: Option<oneshot::Sender<()>>) {
        self.ended = false;
        self.voice.send_silence();
        self.emit_end(reason);
        self.ended = true;
        self.finish_pipeline().await;
        if let Some(ack) = ack {
            let _ = ack.send(());
        }
    }

    async fn prepare_source(&self) -> Result<(Track, Option<StreamSpec>), String> {
        prepare_source(&self.context, &self.track).await
    }

    fn cancel_swap(&mut self) {
        self.swap_id += 1;
        self.swap_inflight = false;
        self.swap_pending = None;
        self.swap_is_crossfade = false;
    }

    /// Starts a replacement pipeline a little ahead of the playhead, with the
    /// current volume. Nothing changes for the listener until it is ready.
    fn begin_swap(&mut self) {
        // A blend in progress was built with the old volume, so build it again.
        if self.swap_is_crossfade {
            self.crossfade_attempted = false;
        }
        self.cancel_swap();
        let id = self.swap_id;
        let mut target_ms = self.position() + SWAP_LEAD_MS;
        // Near the end of a track the replacement must still have audio left.
        if self.track.length > 0 && self.track.length != crate::sources::track::STREAM_LENGTH {
            let last_start = (self.track.length as u64).saturating_sub(300);
            target_ms = target_ms.min(last_start).max(self.position());
        }
        let context = self.context.clone();
        let track = self.track.clone();
        let volume = self.volume;
        let tx = self.swap_tx.clone();
        self.swap_inflight = true;
        tokio::spawn(async move {
            let result = async {
                let (resolved, stream) = prepare_source(&context, &track).await?;
                start_pipeline(&resolved, target_ms, volume, &context.audio, context.youtube.auth(), stream.as_ref()).await
            }
            .await;
            let _ = tx.send(SwapResult { id, target_ms, result, handover: None });
        });
    }

    /// Starts blending into the queued next track a few seconds before the
    /// fade is due, so the blended stream is ready when the playhead gets there.
    fn crossfade_tick(&mut self) {
        if self.pipeline.is_none() {
            return;
        }
        if let Some(at) = self.fade_restore_at {
            if self.position() >= at {
                self.fade_restore_at = None;
                // The fade is over: swap the re-encoded stream for the untouched one.
                self.begin_swap();
            }
            return;
        }
        if self.crossfade_attempted || self.swap_inflight || self.swap_pending.is_some() {
            return;
        }
        let Some(next) = self.next.clone() else { return };
        let Some(plan) = crossfade::Plan::for_track(self.track.length, &self.crossfade) else { return };
        let position = self.position();
        if position >= plan.start_ms || position + CROSSFADE_PREP_MS < plan.start_ms {
            return;
        }
        self.crossfade_attempted = true;
        self.cancel_swap();
        self.swap_is_crossfade = true;
        self.swap_inflight = true;
        let id = self.swap_id;
        let context = self.context.clone();
        let outgoing = self.track.clone();
        let volume = self.volume;
        let curve = self.crossfade.curve;
        let tx = self.swap_tx.clone();
        info!(
            tag = "player",
            "Preparing a {}ms crossfade into \"{}\" in guild {}.",
            plan.duration_ms,
            next.track.title,
            self.guild_id
        );
        tokio::spawn(async move {
            let result = async {
                let (out_track, out_stream) = prepare_source(&context, &outgoing).await?;
                let (in_track, in_stream) = prepare_source(&context, &next.track).await?;
                crossfade::build_pipeline(
                    crossfade::Leg { track: &out_track, seek_ms: plan.start_ms, stream: out_stream.as_ref() },
                    crossfade::Leg { track: &in_track, seek_ms: 0, stream: in_stream.as_ref() },
                    &plan,
                    volume,
                    curve,
                    &context.audio,
                    context.youtube.auth(),
                )
                .await
            }
            .await;
            let _ = tx.send(SwapResult { id, target_ms: plan.start_ms, result, handover: Some((next, plan.duration_ms)) });
        });
    }

    async fn on_swap_result(&mut self, swap: SwapResult) {
        if swap.id != self.swap_id {
            // A newer change replaced this one. Dropping the pipeline stops it.
            return;
        }
        self.swap_inflight = false;
        match swap.result {
            Ok(pipeline) => {
                self.swap_pending = Some(Swap {
                    pipeline,
                    handover: swap.handover,
                    target_ms: swap.target_ms,
                    aligned_ms: swap.target_ms,
                });
                self.try_swap().await;
            }
            Err(error) if swap.handover.is_some() => {
                // The next track could not be prepared, so nothing switches and
                // the current track simply ends as usual.
                self.swap_is_crossfade = false;
                warn!(
                    tag = "player",
                    "Crossfade in guild {} was skipped: {error}",
                    self.guild_id
                );
                if self.pipeline.is_none() {
                    self.fail(error);
                }
            }
            Err(error) => {
                warn!(
                    tag = "player",
                    "Could not apply the new volume in guild {}: {error}",
                    self.guild_id
                );
                if self.pipeline.is_none() {
                    self.fail(error);
                }
            }
        }
    }

    /// Switches to the prepared pipeline once the playhead has reached it.
    async fn try_swap(&mut self) {
        let now = self.position();
        let has_old = self.pipeline.is_some();
        let Some(swap) = self.swap_pending.as_mut() else {
            return;
        };
        if has_old {
            if now < swap.target_ms {
                return;
            }
            if !align_pipeline(&mut swap.pipeline, &mut swap.aligned_ms, now) {
                return;
            }
        }
        let Some(swap) = self.swap_pending.take() else {
            return;
        };
        let was_crossfade = self.swap_is_crossfade;
        self.swap_is_crossfade = false;
        self.paused_position = swap.aligned_ms;
        self.started_at = Instant::now();
        // For a crossfade the blended stream starts at the beginning of the new
        // track, so its clock restarts from zero.
        self.base_ms = match &swap.handover {
            Some(_) => swap.aligned_ms.saturating_sub(swap.target_ms),
            None => swap.aligned_ms,
        };
        let old = self.pipeline.replace(swap.pipeline);
        if let Some(mut old) = old {
            old.stop().await;
        }
        match swap.handover {
            Some((next, fade_ms)) if was_crossfade => self.apply_handover(next, fade_ms).await,
            _ => {}
        }
        self.sync_shared();
        info!(
            tag = "player",
            "Switched streams at {}ms in guild {} without interrupting playback.",
            swap.aligned_ms,
            self.guild_id
        );
    }

    /// The blend has started, so the next track is now the current one.
    async fn apply_handover(&mut self, next: crate::players::NextSlot, fade_ms: u64) {
        let encoded = next.track.encode();
        // The guild loop must know the new track before the client hears about
        // it, or the client's reply to the end event would look like a new track.
        let _ = self.guild_tx.send(GuildCommand::TrackChanged {
            generation: self.generation,
            encoded,
        });
        self.emit_end("finished");
        self.track = next.track;
        self.client_encoded = next.encoded;
        self.user_data = next.user_data;
        self.next = None;
        self.crossfade_attempted = false;
        self.fade_restore_at = Some(fade_ms + CROSSFADE_RESTORE_MARGIN_MS);
        self.lyrics_slot = Arc::new(Mutex::new(LyricsSlot::Idle));
        self.lyrics_announced = false;
        self.lyrics_index = None;
        self.context.sponsorblock.state(&self.key).lock().unwrap_or_else(|e| e.into_inner()).reset_for_track();
        self.context.players.set_current_track(
            &self.key,
            self.track.clone(),
            self.client_encoded.clone(),
            self.user_data.clone(),
        );
        self.sync_shared();
        self.context.sessions.send(
            &self.session_id,
            json!({
                "op": "event",
                "type": "TrackStartEvent",
                "guildId": self.guild_id,
                "track": self.track_json(),
            }),
        );
        info!(
            tag = "player",
            "Crossfaded into \"{}\" in guild {}.",
            self.track.title,
            self.guild_id
        );
    }

    async fn restart_at(&mut self, position: u64) -> Result<(), String> {
        self.cancel_swap();
        self.crossfade_attempted = false;
        self.fade_restore_at = None;
        let (resolved, stream) = self.prepare_source().await?;
        self.finish_pipeline().await;
        let pipeline = start_pipeline(
            &resolved,
            position,
            self.volume,
            &self.context.audio,
            self.context.youtube.auth(),
            stream.as_ref(),
        )
        .await?;
        self.pipeline = Some(pipeline);
        self.base_ms = position;
        self.paused_position = position;
        self.started_at = Instant::now();
        self.next_deadline = Instant::now();
        self.sync_shared();
        Ok(())
    }

    async fn finish_pipeline(&mut self) {
        if let Some(mut pipeline) = self.pipeline.take() {
            pipeline.stop().await;
        }
    }

    async fn pipeline_status(&mut self) -> Option<i32> {
        let pipeline = self.pipeline.as_mut()?;
        let child = pipeline.child.as_mut()?;
        match timeout(Duration::from_millis(750), child.wait()).await {
            Ok(Ok(status)) => status.code(),
            _ => None,
        }
    }

    fn notify_ended(&self) {
        let _ = self
            .guild_tx
            .send(GuildCommand::TrackEnded(self.generation));
    }

    fn stop_requested(&mut self) -> bool {
        let mut stopped = false;
        while let Ok(command) = self.rx.try_recv() {
            if let TrackCommand::Stop { ack, .. } = command {
                stopped = true;
                if let Some(ack) = ack {
                    let _ = ack.send(());
                }
            }
        }
        stopped
    }
}

fn needs_audio_resolution(track: &Track) -> bool {
    // Spotify and Deezer have no playable audio of their own, so the song is
    // found on YouTube.
    matches!(track.source_name.as_str(), "spotify" | "deezer")
        && !track.uri.as_deref().is_some_and(|uri| {
            uri.contains("youtube.com") || uri.contains("youtu.be")
        })
}

pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

#[derive(Debug)]
enum AudioEvent {
    Frame(Vec<u8>),
    End(Option<String>),
}

struct Pipeline {
    events: mpsc::Receiver<AudioEvent>,
    pending: Option<Vec<u8>>,
    /// None for Opus passthrough, where no ffmpeg process exists.
    child: Option<Child>,
    ytdlp: Option<Child>,
    stderr: Arc<Mutex<String>>,
    /// Why the native YouTube downloader gave up, if it did.
    feed_error: Arc<Mutex<String>>,
    /// Holds this pipeline's concurrency slot until the pipeline is dropped.
    _slot: Option<OwnedSemaphorePermit>,
}

/// Spawns a child process, retrying briefly on EAGAIN/EINTR. Under a burst
/// of hundreds of simultaneous players the OS process table can be
/// momentarily full even below the configured stream limit; failing the
/// track instantly (`Resource temporarily unavailable (os error 35)`) was
/// the usual result, while a few hundred ms of backoff lets slots free up.
pub(super) async fn spawn_with_retry(
    mut spawn: impl FnMut() -> std::io::Result<Child>,
    what: &str,
) -> Result<Child, String> {
    let mut waited_ms = 0u64;
    loop {
        match spawn() {
            Ok(child) => return Ok(child),
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                ) && waited_ms < 4_000 =>
            {
                let delay = Duration::from_millis((200 << (waited_ms / 1_000)).min(2_000));
                waited_ms += delay.as_millis() as u64;
                sleep(delay).await;
            }
            Err(error) => return Err(format!("could not start {what}: {error}")),
        }
    }
}

/// True when the configured yt-dlp binary can be found: either an explicit
/// path or a bare command name resolved against PATH.
fn yt_dlp_available(config: &AudioConfig) -> bool {
    let path = config.ytdlp_path.trim();
    if path.is_empty() {
        return false;
    }
    if path.contains('/') {
        return std::path::Path::new(path).is_file();
    }
    match std::env::var("PATH") {
        Ok(paths) => std::env::split_paths(&paths).any(|dir| dir.join(path).is_file()),
        Err(_) => false,
    }
}

/// Global cap on simultaneously running audio pipelines. Each pipeline is
/// an ffmpeg process tree (plus yt-dlp for some modes), so an unbounded
/// number of players exhausts the OS per-user process/thread limit long
/// before the machine runs out of CPU. Excess players wait here instead of
/// failing to spawn; a slot is held for the pipeline's whole lifetime.
static PIPELINE_SLOTS: OnceLock<Arc<Semaphore>> = OnceLock::new();

pub(super) async fn acquire_pipeline_slot(
    config: &AudioConfig,
) -> Result<Option<OwnedSemaphorePermit>, String> {
    let limit = config.max_concurrent_streams;
    if limit == 0 {
        return Ok(None);
    }
    let limit = limit.clamp(1, 100_000);
    let semaphore = PIPELINE_SLOTS.get_or_init(|| Arc::new(Semaphore::new(limit)));
    match timeout(Duration::from_secs(120), semaphore.clone().acquire_owned()).await {
        Ok(Ok(permit)) => Ok(Some(permit)),
        Ok(Err(_)) => Err("audio pipeline slots are closed".to_string()),
        Err(_) => Err(format!(
            "timed out waiting for a free audio pipeline slot (limit {limit}); the node is at capacity - raise audio.max_concurrent_streams in config.toml or reduce simultaneous players"
        )),
    }
}

/// How audio gets into ffmpeg.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StreamMode {
    /// Original Opus packets straight from YouTube to Discord, no ffmpeg and
    /// no re-encode. Needs an Opus format and volume 100. Seeks are done by
    /// skipping packets, so they stay bit-exact too.
    NativeOpus,
    /// WhimsLink downloads YouTube itself, the way NodeLink does (ytstream.rs).
    Native,
    /// yt-dlp downloads and pipes into ffmpeg. Slower, kept as a fallback.
    YtdlpPipe,
    /// ffmpeg opens the source (file or URL) directly.
    Direct,
}

impl Pipeline {
    async fn stop(&mut self) {
        self.events.close();
        if let Some(child) = self.child.as_mut() {
            let _ = child.start_kill();
        }
        if let Some(ytdlp) = self.ytdlp.as_mut() {
            let _ = ytdlp.start_kill();
        }
    }

    /// The real reason a stream stopped, if there is one. A natural end of
    /// track has none.
    fn failure_detail(&self, reader_error: Option<String>) -> Option<String> {
        let feed = self
            .feed_error
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if !feed.is_empty() {
            return Some(feed);
        }
        if let Some(error) = reader_error.filter(|error| !error.is_empty()) {
            return Some(error);
        }
        let stderr = self
            .stderr
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .trim()
            .to_string();
        if stderr.is_empty() {
            None
        } else {
            Some(stderr.chars().take(500).collect())
        }
    }

    /// Like `failure_detail`, but always returns something to show.
    fn error_detail(&self, reader_error: Option<String>) -> String {
        self.failure_detail(reader_error)
            .unwrap_or_else(|| "the audio stream ended unexpectedly".into())
    }
}

async fn spawn_pipeline(
    track: &Track,
    seek_ms: u64,
    volume: u64,
    config: &AudioConfig,
    auth: &Arc<crate::ytstream::YtAuth>,
    mode: StreamMode,
    stream: Option<&StreamSpec>,
) -> Result<Pipeline, String> {
    let source = track.uri.clone().filter(|uri| !uri.is_empty()).unwrap_or_else(|| {
        if track.source_name == "youtube" {
            format!("https://www.youtube.com/watch?v={}", track.identifier)
        } else {
            track.identifier.clone()
        }
    });
    let youtube = is_youtube(track, &source);
    let mode = if youtube { mode } else { StreamMode::Direct };
    let pipe_download = mode != StreamMode::Direct;
    let input = stream.map(|spec| spec.url.clone()).unwrap_or_else(|| source.clone());

    if mode == StreamMode::NativeOpus {
        let video_id = youtube_video_id(track, &source)
            .ok_or("could not work out the YouTube video id")?;
        let feed_error = Arc::new(Mutex::new(String::new()));
        let (frame_tx, mut frame_rx) = mpsc::channel::<Vec<u8>>(32);
        let (tx, events) = mpsc::channel(32);
        tokio::spawn(crate::ytstream::feed_opus(
            auth.clone(),
            video_id,
            frame_tx,
            feed_error.clone(),
            seek_ms,
        ));
        tokio::spawn(async move {
            while let Some(frame) = frame_rx.recv().await {
                if tx.send(AudioEvent::Frame(frame)).await.is_err() {
                    return;
                }
            }
            let _ = tx.send(AudioEvent::End(None)).await;
        });
        return Ok(Pipeline {
            events,
            pending: None,
            child: None,
            ytdlp: None,
            stderr: Arc::new(Mutex::new(String::new())),
            feed_error,
            _slot: None,
        });
    }

    let mut ffmpeg = Command::new(&config.ffmpeg_path);
    ffmpeg
        .kill_on_drop(true)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    ffmpeg.arg("-hide_banner").arg("-loglevel").arg("error");

    if pipe_download {
        ffmpeg.stdin(Stdio::piped());
    } else {
        ffmpeg.stdin(Stdio::null());
        ffmpeg.arg("-nostdin");
        if input.starts_with("http://") || input.starts_with("https://") {
            ffmpeg
                .arg("-reconnect")
                .arg("1")
                .arg("-reconnect_streamed")
                .arg("1")
                .arg("-reconnect_delay_max")
                .arg("5");
            if let Some(spec) = stream.filter(|spec| !spec.headers.is_empty()) {
                let headers: String = spec
                    .headers
                    .iter()
                    .map(|(name, value)| format!("{name}: {value}\r\n"))
                    .collect();
                ffmpeg.arg("-headers").arg(headers);
            }
        }
    }

    // Input-side seeking is fast for files and direct HTTP streams. A yt-dlp
    // pipe is not seekable, so ffmpeg has to decode and discard instead.
    if seek_ms > 0 && !pipe_download {
        ffmpeg
            .arg("-ss")
            .arg(format!("{:.3}", seek_ms as f64 / 1000.0));
    }
    ffmpeg.arg("-i").arg(if pipe_download { "pipe:0" } else { &input });
    if seek_ms > 0 && pipe_download {
        ffmpeg
            .arg("-ss")
            .arg(format!("{:.3}", seek_ms as f64 / 1000.0));
    }

    ffmpeg
        .arg("-vn")
        .arg("-sn")
        .arg("-dn")
        .arg("-map")
        .arg("0:a:0")
        .arg("-ac")
        .arg("2")
        .arg("-ar")
        .arg("48000")
        .arg("-c:a")
        .arg("libopus")
        .arg("-b:a")
        .arg(format!("{}k", config.bitrate_kbps.clamp(32, 512)))
        .arg("-frame_duration")
        .arg("20")
        .arg("-application")
        .arg("audio");
    if volume != 100 {
        ffmpeg
            .arg("-af")
            .arg(format!("volume={:.4}", volume.min(1000) as f64 / 100.0));
    }
    ffmpeg
        .arg("-page_duration")
        .arg("20000")
        .arg("-flush_packets")
        .arg("1")
        .arg("-f")
        .arg("ogg")
        .arg("pipe:1");

    let mut child = spawn_with_retry(|| ffmpeg.spawn(), &config.ffmpeg_path).await?;

    let feed_error = Arc::new(Mutex::new(String::new()));
    let mut ytdlp = None;
    match mode {
        StreamMode::Native => {
            let video_id = youtube_video_id(track, &source)
                .ok_or("could not work out the YouTube video id")?;
            let stdin = child.stdin.take().ok_or("ffmpeg did not provide stdin")?;
            tokio::spawn(crate::ytstream::feed(auth.clone(), video_id, stdin, feed_error.clone()));
        }
        StreamMode::YtdlpPipe => {
            let mut download = Command::new(&config.ytdlp_path);
            download
                .kill_on_drop(true)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .arg("--no-playlist")
                .arg("--no-warnings")
                .arg("--no-progress")
                .arg("--no-update")
                .arg("-f")
                .arg("bestaudio/best")
                .args(&config.ytdlp_args)
                .arg("-o")
                .arg("-")
                .arg(&source);
            let mut download = spawn_with_retry(|| download.spawn(), &config.ytdlp_path).await?;
            let mut output = download
                .stdout
                .take()
                .ok_or("yt-dlp did not provide stdout")?;
            let mut input = child.stdin.take().ok_or("ffmpeg did not provide stdin")?;
            tokio::spawn(async move {
                let _ = tokio::io::copy(&mut output, &mut input).await;
            });
            ytdlp = Some(download);
        }
        StreamMode::Direct | StreamMode::NativeOpus => {}
    }

    let stdout = child
        .stdout
        .take()
        .ok_or("ffmpeg did not provide stdout")?;
    let (tx, events) = mpsc::channel(32);
    tokio::spawn(read_ogg_stream_async(stdout, tx));

    let stderr = Arc::new(Mutex::new(String::new()));
    if let Some(mut child_stderr) = child.stderr.take() {
        let stderr = stderr.clone();
        tokio::spawn(async move {
            let mut buffer = String::new();
            let _ = child_stderr.read_to_string(&mut buffer).await;
            *stderr.lock().unwrap_or_else(|e| e.into_inner()) = buffer;
        });
    }

    Ok(Pipeline {
        events,
        pending: None,
        child: Some(child),
        ytdlp,
        stderr,
        feed_error,
        _slot: None,
    })
}

/// Starts ffmpeg and waits for the first Opus packet. If a direct YouTube URL
/// fails (403 and friends) it retries once with yt-dlp piping the audio.
async fn start_pipeline(
    track: &Track,
    seek_ms: u64,
    volume: u64,
    config: &AudioConfig,
    auth: &Arc<crate::ytstream::YtAuth>,
    stream: Option<&StreamSpec>,
) -> Result<Pipeline, String> {
    // One slot for the whole attempt chain, including fallbacks: retrying a
    // failed mode must never consume a second slot or spawn a second tree.
    // Acquired lazily below, only for modes that actually spawn processes:
    // NativeOpus passthrough has no ffmpeg tree, so capping it at the
    // ffmpeg limit would idle hundreds of players for no resource reason.
    let mut slot: Option<OwnedSemaphorePermit> = None;
    let source = track.uri.clone().filter(|uri| !uri.is_empty()).unwrap_or_default();
    let modes: &[StreamMode] = if stream.is_some() {
        &[StreamMode::Direct]
    } else if is_youtube(track, &source) {
        // Like NodeLink: pass the original Opus through untouched when nothing
        // needs to change the audio, otherwise decode it ourselves. yt-dlp is
        // only the safety net.
        if volume == 100 {
            &[StreamMode::NativeOpus, StreamMode::Native, StreamMode::YtdlpPipe]
        } else {
            &[StreamMode::Native, StreamMode::YtdlpPipe]
        }
    } else {
        &[StreamMode::Direct]
    };
    // yt-dlp is only the safety net; when the configured binary is absent
    // the YtdlpPipe mode can never start, so drop it instead of letting a
    // spawn error masquerade as a playback failure.
    let mut effective: Vec<StreamMode> = modes.to_vec();
    if effective.contains(&StreamMode::YtdlpPipe) && !yt_dlp_available(config) {
        effective.retain(|mode| *mode != StreamMode::YtdlpPipe);
    }
    let modes: &[StreamMode] = &effective;
    let mut failures: Vec<String> = Vec::new();
    for (index, mode) in modes.iter().enumerate() {
        if *mode != StreamMode::NativeOpus && slot.is_none() {
            slot = acquire_pipeline_slot(config).await?;
        }
        let mut pipeline = match spawn_pipeline(track, seek_ms, volume, config, auth, *mode, stream).await {
            Ok(pipeline) => pipeline,
            Err(error) => {
                // A mode that cannot even start (missing ffmpeg/yt-dlp
                // binary, an unusable YouTube id, a config error) is a
                // mode failure: record it and try the next mode instead
                // of aborting the chain and discarding the earlier
                // failures.
                let first_line = error.lines().next().unwrap_or("unknown error").to_string();
                if index + 1 < modes.len() {
                    warn!(
                        tag = "player",
                        "{:?} could not start ({first_line}). Trying {:?}.",
                        mode,
                        modes[index + 1]
                    );
                }
                failures.push(format!("{mode:?}: {first_line}"));
                continue;
            }
        };
        let wait = Duration::from_secs(config.start_timeout_seconds.max(1));
        let failure = match timeout(wait, pipeline.events.recv()).await {
            Ok(Some(AudioEvent::Frame(frame))) => {
                pipeline.pending = Some(frame);
                // The slot moves into the pipeline and is released when the
                // pipeline is dropped at track end/stop.
                pipeline._slot = slot;
                return Ok(pipeline);
            }
            Ok(Some(AudioEvent::End(error))) => pipeline.error_detail(error),
            Ok(None) => "the audio stream closed before producing any sound".to_string(),
            Err(_) => format!("no audio arrived within {}s", config.start_timeout_seconds),
        };
        pipeline.stop().await;
        let first_line = failure.lines().next().unwrap_or("unknown error").to_string();
        if index + 1 < modes.len() {
            warn!(
                tag = "player",
                "{:?} streaming failed ({first_line}). Trying {:?}.",
                mode,
                modes[index + 1]
            );
        }
        failures.push(format!("{mode:?}: {first_line}"));
    }
    // Show every attempt. The last fallback alone usually has the least
    // useful message.
    Err(failures.join(" | "))
}

fn is_youtube(track: &Track, source: &str) -> bool {
    track.source_name.starts_with("youtube")
        || source.contains("youtube.com/")
        || source.contains("youtu.be/")
}

/// Extracts the 11 character video id from a track, its uri, or a YouTube URL.
fn youtube_video_id(track: &Track, source: &str) -> Option<String> {
    let valid = |id: &str| id.len() == 11 && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    if track.source_name.starts_with("youtube") && valid(&track.identifier) {
        return Some(track.identifier.clone());
    }
    if let Some(rest) = source.split("v=").nth(1) {
        let id: String = rest.chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_').collect();
        if valid(&id) {
            return Some(id);
        }
    }
    for marker in ["youtu.be/", "/shorts/", "/embed/", "/live/"] {
        if let Some(rest) = source.split(marker).nth(1) {
            let id: String = rest.chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_').collect();
            if valid(&id) {
                return Some(id);
            }
        }
    }
    None
}

/// Reads Ogg pages and emits complete Opus packets. Ogg framing is simple
/// enough that pulling in a full demuxer is unnecessary: a segment shorter than
/// 255 bytes terminates a packet, while 255 continues it on the next page.
async fn read_ogg_stream_async<R: AsyncRead + Unpin>(
    mut reader: R,
    sender: mpsc::Sender<AudioEvent>,
) {
    let result = read_ogg_packets_async(&mut reader, &sender).await;
    let _ = sender.send(AudioEvent::End(result.err())).await;
}

async fn read_ogg_packets_async<R: AsyncReadExt + Unpin>(
    reader: &mut R,
    sender: &mpsc::Sender<AudioEvent>,
) -> Result<(), String> {
    let mut packet = Vec::new();
    loop {
        let mut header = [0u8; 27];
        if !read_exact_or_eof_async(reader, &mut header).await? {
            return Ok(());
        }
        if &header[..4] != b"OggS" {
            return Err("ffmpeg output was not an Ogg stream".into());
        }
        let segments = header[26] as usize;
        let mut table = [0u8; 255];
        reader
            .read_exact(&mut table[..segments])
            .await
            .map_err(|error| format!("truncated Ogg segment table: {error}"))?;
        let payload_size: usize = table[..segments].iter().map(|size| *size as usize).sum();
        let mut payload = vec![0u8; payload_size];
        reader
            .read_exact(&mut payload)
            .await
            .map_err(|error| format!("truncated Ogg page: {error}"))?;

        let mut offset = 0usize;
        for size in &table[..segments] {
            let size = *size as usize;
            packet.extend_from_slice(&payload[offset..offset + size]);
            offset += size;
            if size < 255 {
                if !packet.is_empty()
                    && !packet.starts_with(b"OpusHead")
                    && !packet.starts_with(b"OpusTags")
                {
                    if sender
                        .send(AudioEvent::Frame(std::mem::take(&mut packet)))
                        .await
                        .is_err()
                    {
                        return Ok(());
                    }
                } else {
                    packet.clear();
                }
            }
            if packet.len() > 1_048_576 {
                return Err("an Ogg packet exceeded 1 MiB".into());
            }
        }
    }
}

/// Returns Ok(false) only for a clean EOF before the first byte.
async fn read_exact_or_eof_async<R: AsyncReadExt + Unpin>(
    reader: &mut R,
    buffer: &mut [u8],
) -> Result<bool, String> {
    let mut offset = 0;
    while offset < buffer.len() {
        match reader.read(&mut buffer[offset..]).await {
            Ok(0) if offset == 0 => return Ok(false),
            Ok(0) => return Err("unexpected end of stream".into()),
            Ok(size) => offset += size,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(format!("audio read failed: {error}")),
        }
    }
    Ok(true)
}

/// Best-effort startup diagnostics. Missing tools are not fatal because the
/// metadata/search API still works without them.
pub async fn check_tools(config: &AudioConfig) -> Vec<String> {
    crate::tools::check_tools(config, false)
        .await
        .into_iter()
        .filter_map(|check| check.warning())
        .collect()
}

#[cfg(test)]
mod tests {
    fn test_pipeline(frames: usize, then_end: bool) -> Pipeline {
        let (tx, events) = mpsc::channel(64);
        for index in 0..frames {
            // 0xFC is a 20 ms Opus packet header.
            tx.try_send(AudioEvent::Frame(vec![0xFC, index as u8])).unwrap();
        }
        if then_end {
            tx.try_send(AudioEvent::End(None)).unwrap();
        }
        // Keep the sender alive so an empty channel reads as "no data yet".
        std::mem::forget(tx);
        Pipeline {
            events,
            pending: None,
            child: None,
            ytdlp: None,
            stderr: Arc::new(Mutex::new(String::new())),
            feed_error: Arc::new(Mutex::new(String::new())),
            _slot: None,
        }
    }

    #[test]
    fn a_new_stream_skips_exactly_the_time_that_passed_while_it_started() {
        let mut pipeline = test_pipeline(10, false);
        let mut aligned = 3_000;
        // The playhead is 100 ms past where the new stream began: 5 frames.
        assert!(align_pipeline(&mut pipeline, &mut aligned, 3_100));
        assert_eq!(aligned, 3_100);
        // The next packet is the sixth one, nothing was lost or repeated.
        assert_eq!(
            pipeline.events.try_recv().ok().map(|e| match e {
                AudioEvent::Frame(f) => f[1],
                AudioEvent::End(_) => 255,
            }),
            Some(5)
        );
    }

    #[test]
    fn an_already_aligned_stream_is_left_alone() {
        let mut pipeline = test_pipeline(3, false);
        let mut aligned = 3_000;
        assert!(align_pipeline(&mut pipeline, &mut aligned, 3_000));
        assert_eq!(aligned, 3_000);
        assert!(pipeline.pending.is_none());
    }

    #[test]
    fn alignment_waits_when_the_new_stream_has_not_delivered_enough_yet() {
        let mut pipeline = test_pipeline(2, false);
        let mut aligned = 0;
        assert!(!align_pipeline(&mut pipeline, &mut aligned, 200));
        // Progress is kept so the next attempt continues from there.
        assert_eq!(aligned, 40);
    }

    #[test]
    fn a_stream_that_already_ended_still_switches() {
        let mut pipeline = test_pipeline(1, true);
        let mut aligned = 0;
        assert!(align_pipeline(&mut pipeline, &mut aligned, 500));
    }

    use super::*;
    use std::io::Cursor;

    fn ogg_page(packets: &[&[u8]], continued: bool) -> Vec<u8> {
        let mut segments = Vec::new();
        let mut payload = Vec::new();
        for (index, packet) in packets.iter().enumerate() {
            let mut left = packet.len();
            payload.extend_from_slice(packet);
            while left >= 255 {
                segments.push(255u8);
                left -= 255;
            }
            // A packet ending on a 255-byte boundary needs a zero terminator,
            // unless it continues on the next page.
            if left < 255 && !(continued && index + 1 == packets.len() && left == 0) {
                segments.push(left as u8);
            }
        }
        let mut page = Vec::new();
        page.extend_from_slice(b"OggS");
        page.push(0);
        page.push(if continued { 1 } else { 0 });
        page.extend_from_slice(&[0u8; 20]);
        page.push(segments.len() as u8);
        page.extend_from_slice(&segments);
        page.extend_from_slice(&payload);
        page
    }

    #[tokio::test]
    async fn ogg_reader_skips_headers_and_splits_packets() {
        let audio = [0xF8u8, 0xFF, 0xFE];
        let mut data = ogg_page(&[b"OpusHead123", b"OpusTags456"], false);
        data.extend_from_slice(&ogg_page(&[&audio, &audio], false));
        let (tx, mut rx) = mpsc::channel(8);
        read_ogg_stream_async(Cursor::new(data), tx).await;
        for _ in 0..2 {
            match rx.recv().await {
                Some(AudioEvent::Frame(frame)) => assert_eq!(frame, audio),
                other => panic!("unexpected event: {other:?}"),
            }
        }
        assert!(matches!(
            rx.recv().await,
            Some(AudioEvent::End(None))
        ));
    }

    #[tokio::test]
    async fn ogg_reader_reassembles_a_packet_across_pages() {
        let long = vec![7u8; 300];
        let first = &long[..255];
        let second = &long[255..];
        let mut data = ogg_page(&[first], true);
        // The second page starts with the remainder of the continued packet.
        let mut continuation = ogg_page(&[second], false);
        continuation[5] = 1;
        data.extend_from_slice(&continuation);
        let (tx, mut rx) = mpsc::channel(4);
        read_ogg_stream_async(Cursor::new(data), tx).await;
        match rx.recv().await {
            Some(AudioEvent::Frame(frame)) => assert_eq!(frame, long),
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[tokio::test]
    async fn garbage_is_an_error_not_a_panic() {
        let (tx, mut rx) = mpsc::channel(4);
        read_ogg_stream_async(Cursor::new(b"not ogg at all".to_vec()), tx).await;
        assert!(matches!(
            rx.recv().await,
            Some(AudioEvent::End(Some(_)))
        ));
    }

    #[test]
    fn lazy_spotify_tracks_are_resolved_but_youtube_tracks_are_not() {
        let mut track = Track {
            identifier: "abc".into(),
            title: "title".into(),
            author: "artist".into(),
            length: 1000,
            is_stream: false,
            uri: Some("https://open.spotify.com/track/abc".into()),
            artwork_url: None,
            isrc: None,
            source_name: "spotify".into(),
        };
        assert!(needs_audio_resolution(&track));
        track.uri = Some("https://www.youtube.com/watch?v=abc".into());
        assert!(!needs_audio_resolution(&track));
    }
}

/// Works out what to actually play for this track: the YouTube match for
/// Spotify and Deezer, a direct stream for SoundCloud, Bandcamp and
/// Audiomack, or the track itself.
async fn prepare_source(context: &PlaybackContext, track: &Track) -> Result<(Track, Option<StreamSpec>), String> {
    if needs_audio_resolution(track) {
        match context.youtube.resolve_spotify_track(track).await {
            Ok(resolved) => return Ok(((*resolved).clone(), None)),
            Err(primary) => {
                if let Some(result) = context.sources.fallback_stream(track, "youtube").await {
                    match result {
                        Ok((fallback_track, spec)) => return Ok((fallback_track, Some(spec))),
                        Err(error) => {
                            warn!(
                                tag = "player",
                                "Fallback chain failed for \"{}\" after YouTube error: {error}",
                                track.title
                            );
                            return Err(format!("{primary}; fallback failed: {error}"));
                        }
                    }
                }
                return Err(primary);
            }
        }
    }
    match context.sources.stream(track).await {
        Some(Ok(spec)) => Ok((track.clone(), Some(spec))),
        Some(Err(error)) => {
            if let Some(result) = context
                .sources
                .fallback_stream(track, &track.source_name)
                .await
            {
                match result {
                    Ok((fallback_track, spec)) => return Ok((fallback_track, Some(spec))),
                    Err(fallback_error) => {
                        warn!(
                            tag = "player",
                            "{} gave no stream ({error}); fallback chain failed: {fallback_error}",
                            track.source_name
                        );
                    }
                }
            }
            // NodeLink falls back to another source when Audiomack will not
            // hand out a stream; keep that behavior even with fallback disabled.
            if track.source_name == "audiomack" || context.sources.fallback_enabled() {
                warn!(
                    tag = "player",
                    "{} gave no stream ({error}). Looking for the song on YouTube.",
                    track.source_name
                );
                if let Ok(resolved) = context.youtube.resolve_spotify_track(track).await {
                    return Ok(((*resolved).clone(), None));
                }
            }
            Err(error)
        }
        None => Ok((track.clone(), None)),
    }
}

/// Advances a freshly started pipeline until its next packet lines up with
/// `now`. Returns false while it needs more frames than it has delivered yet.
fn align_pipeline(pipeline: &mut Pipeline, aligned_ms: &mut u64, now: u64) -> bool {
    while *aligned_ms < now {
        let frame = match pipeline.pending.take() {
            Some(frame) => frame,
            None => match pipeline.events.try_recv() {
                Ok(AudioEvent::Frame(frame)) => frame,
                // The new stream is over already, the caller switches anyway.
                Ok(AudioEvent::End(_)) => return true,
                Err(_) => return false,
            },
        };
        *aligned_ms += crate::voice::opus_duration_ms(&frame).round() as u64;
    }
    true
}
