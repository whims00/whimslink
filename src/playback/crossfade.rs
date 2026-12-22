// whimslink/src/playback/crossfade.rs
//
// Crossfading between two tracks, modelled on NodeLink: the client sends the
// upcoming track as `nextTrack`, and shortly before the current one ends the
// two are blended into one stream.
//
// How it works: two ffmpeg processes decode the end of the current track and
// the start of the next one to raw PCM. A mixer blends them with the chosen
// fade curve and feeds a third ffmpeg that encodes the result as Opus. That
// stream then replaces the playing one (the same seamless swap the volume
// change uses), and afterwards playback goes back to the untouched Opus
// passthrough.

use super::{
    acquire_pipeline_slot, is_youtube, read_ogg_stream_async, spawn_with_retry,
    youtube_video_id, AudioEvent, Pipeline,
};
use crate::config::AudioConfig;
use crate::sources::{common::StreamSpec, track::Track};
use serde::Deserialize;
use serde_json::Value;
use std::{
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    process::{Child, ChildStdout, Command},
    sync::mpsc,
    time::timeout,
};

/// One 20 ms frame of 48 kHz stereo 16 bit audio.
pub const SAMPLES_PER_FRAME: usize = 960 * 2;
const FRAME_BYTES: usize = SAMPLES_PER_FRAME * 2;
const FRAME_MS: u64 = 20;

const MAX_DURATION_MS: u64 = 30_000;
const MIN_DURATION_MS: u64 = 500;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum FadeCurve {
    Linear,
    #[default]
    #[serde(alias = "sine")]
    Sinusoidal,
}

impl FadeCurve {
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "linear" => Some(Self::Linear),
            "sine" | "sinusoidal" => Some(Self::Sinusoidal),
            _ => None,
        }
    }

    /// Gains for (outgoing, incoming) at `progress` 0..1 through the fade.
    /// Sinusoidal keeps the loudness steady (equal power), linear dips in
    /// the middle.
    pub fn gains(self, progress: f32) -> (f32, f32) {
        let p = progress.clamp(0.0, 1.0);
        match self {
            Self::Linear => (1.0 - p, p),
            Self::Sinusoidal => {
                let angle = p * std::f32::consts::FRAC_PI_2;
                (angle.cos(), angle.sin())
            }
        }
    }
}

/// Crossfade settings, from `config.toml` and per player.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub enabled: bool,
    #[serde(rename = "duration_ms")]
    pub duration_ms: u64,
    pub curve: FadeCurve,
}

impl Default for Settings {
    fn default() -> Self {
        Self { enabled: false, duration_ms: 5_000, curve: FadeCurve::Sinusoidal }
    }
}

impl Settings {
    /// Reads the `crossfade` object of a player update, like NodeLink's
    /// `{ enabled, duration, curve }`. Missing or odd values get safe defaults.
    pub fn from_request(value: &Value) -> Option<Self> {
        let object = value.as_object()?;
        let duration = object
            .get("duration")
            .and_then(Value::as_f64)
            .filter(|n| n.is_finite())
            .map(|n| n.round().clamp(0.0, MAX_DURATION_MS as f64) as u64)
            .unwrap_or(5_000);
        Some(Self {
            enabled: object.get("enabled").and_then(Value::as_bool) == Some(true),
            duration_ms: duration,
            curve: object
                .get("curve")
                .and_then(Value::as_str)
                .and_then(FadeCurve::parse)
                .unwrap_or_default(),
        })
    }

    pub fn active(&self) -> bool {
        self.enabled && self.duration_ms >= MIN_DURATION_MS
    }
}

/// Where the fade sits in the outgoing track.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Plan {
    /// Position in the outgoing track where the fade starts.
    pub start_ms: u64,
    pub duration_ms: u64,
}

impl Plan {
    /// The fade is the last `duration` of the track, never longer than half of
    /// it. Live streams and unknown lengths cannot be faded out.
    pub fn for_track(length_ms: i64, settings: &Settings) -> Option<Plan> {
        if !settings.active() || length_ms <= 0 || length_ms == crate::sources::track::STREAM_LENGTH {
            return None;
        }
        let length = length_ms as u64;
        let duration = settings.duration_ms.min(length / 2);
        if duration < MIN_DURATION_MS {
            return None;
        }
        Some(Plan { start_ms: length - duration, duration_ms: duration })
    }

    pub fn frames(&self) -> usize {
        (self.duration_ms / FRAME_MS) as usize
    }
}

/// Blends one frame. A missing side counts as silence. `volume` is the
/// player's volume as a factor (1.0 = unchanged).
pub fn mix_frame(outgoing: Option<&[i16]>, incoming: Option<&[i16]>, gain_out: f32, gain_in: f32, volume: f32) -> Vec<i16> {
    let mut out = vec![0i16; SAMPLES_PER_FRAME];
    for (index, sample) in out.iter_mut().enumerate() {
        let a = outgoing.and_then(|f| f.get(index)).copied().unwrap_or(0) as f32;
        let b = incoming.and_then(|f| f.get(index)).copied().unwrap_or(0) as f32;
        let mixed = (a * gain_out + b * gain_in) * volume;
        *sample = mixed.round().clamp(i16::MIN as f32, i16::MAX as f32) as i16;
    }
    out
}

fn frame_to_bytes(frame: &[i16]) -> Vec<u8> {
    frame.iter().flat_map(|sample| sample.to_le_bytes()).collect()
}

/// A track decoded to raw PCM.
pub struct Decoder {
    // Kept so the process is killed when the decoder is dropped.
    _child: Child,
    stdout: ChildStdout,
    pub feed_error: Arc<Mutex<String>>,
}

impl Decoder {
    /// The next 20 ms of audio, a short last frame padded with silence, or
    /// `None` at the end.
    pub async fn read_frame(&mut self) -> Option<Vec<i16>> {
        read_pcm_frame(&mut self.stdout).await
    }
}

pub async fn read_pcm_frame<R: AsyncRead + Unpin>(reader: &mut R) -> Option<Vec<i16>> {
    let mut buffer = vec![0u8; FRAME_BYTES];
    let mut filled = 0;
    while filled < FRAME_BYTES {
        match reader.read(&mut buffer[filled..]).await {
            Ok(0) | Err(_) => break,
            Ok(read) => filled += read,
        }
    }
    if filled == 0 {
        return None;
    }
    Some(buffer.chunks_exact(2).map(|pair| i16::from_le_bytes([pair[0], pair[1]])).collect())
}

/// What to decode: a track, from `seek_ms`, with the stream the source gave.
pub struct Leg<'a> {
    pub track: &'a Track,
    pub seek_ms: u64,
    pub stream: Option<&'a StreamSpec>,
}

pub async fn spawn_decoder(
    leg: &Leg<'_>,
    config: &AudioConfig,
    auth: &Arc<crate::ytstream::YtAuth>,
) -> Result<Decoder, String> {
    let source = leg.track.uri.clone().filter(|uri| !uri.is_empty()).unwrap_or_default();
    let youtube = leg.stream.is_none() && is_youtube(leg.track, &source);
    let input = leg.stream.map(|spec| spec.url.clone()).unwrap_or_else(|| source.clone());

    let mut ffmpeg = Command::new(&config.ffmpeg_path);
    ffmpeg
        .kill_on_drop(true)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .arg("-hide_banner")
        .arg("-loglevel")
        .arg("error");
    if youtube {
        ffmpeg.stdin(Stdio::piped());
    } else {
        ffmpeg.stdin(Stdio::null()).arg("-nostdin");
        if input.starts_with("http://") || input.starts_with("https://") {
            ffmpeg.args(["-reconnect", "1", "-reconnect_streamed", "1", "-reconnect_delay_max", "5"]);
            if let Some(spec) = leg.stream.filter(|spec| !spec.headers.is_empty()) {
                let headers: String = spec.headers.iter().map(|(n, v)| format!("{n}: {v}\r\n")).collect();
                ffmpeg.arg("-headers").arg(headers);
            }
        }
    }
    let seek = format!("{:.3}", leg.seek_ms as f64 / 1000.0);
    if leg.seek_ms > 0 && !youtube {
        ffmpeg.arg("-ss").arg(&seek);
    }
    ffmpeg.arg("-i").arg(if youtube { "pipe:0" } else { &input });
    if leg.seek_ms > 0 && youtube {
        // A pipe cannot be seeked, so ffmpeg decodes and discards instead.
        ffmpeg.arg("-ss").arg(&seek);
    }
    ffmpeg.args(["-vn", "-sn", "-dn", "-map", "0:a:0", "-ac", "2", "-ar", "48000", "-f", "s16le", "pipe:1"]);

    let mut child = spawn_with_retry(|| ffmpeg.spawn(), &config.ffmpeg_path).await?;
    let feed_error = Arc::new(Mutex::new(String::new()));
    if youtube {
        let video_id = youtube_video_id(leg.track, &source).ok_or("could not work out the YouTube video id")?;
        let stdin = child.stdin.take().ok_or("ffmpeg did not provide stdin")?;
        tokio::spawn(crate::ytstream::feed(auth.clone(), video_id, stdin, feed_error.clone()));
    }
    let stdout = child.stdout.take().ok_or("ffmpeg did not provide stdout")?;
    Ok(Decoder { _child: child, stdout, feed_error })
}

/// Blends the outgoing stream into the incoming one and writes raw PCM.
/// After the fade only the incoming track plays, at the player's volume.
pub async fn mix_streams<W: AsyncWrite + Unpin>(
    outgoing: &mut Decoder,
    incoming: &mut Decoder,
    fade_frames: usize,
    curve: FadeCurve,
    volume: f32,
    out: &mut W,
) -> Result<(), String> {
    let write = |frame: Vec<i16>| frame_to_bytes(&frame);
    let mut incoming_frames = 0u64;
    for index in 0..fade_frames {
        let a = outgoing.read_frame().await;
        let b = incoming.read_frame().await;
        if a.is_none() && b.is_none() {
            break;
        }
        if b.is_some() {
            incoming_frames += 1;
        }
        let progress = (index as f32 + 0.5) / fade_frames as f32;
        let (mut gain_out, mut gain_in) = curve.gains(progress);
        // If one side runs dry there is nothing to blend with, so the other
        // plays at full level instead of dipping.
        if a.is_none() {
            gain_in = 1.0;
        }
        if b.is_none() {
            gain_out = 1.0;
        }
        let frame = mix_frame(a.as_deref(), b.as_deref(), gain_out, gain_in, volume);
        out.write_all(&write(frame)).await.map_err(|error| format!("encoder closed: {error}"))?;
    }
    while let Some(frame) = incoming.read_frame().await {
        incoming_frames += 1;
        let frame = mix_frame(None, Some(&frame), 0.0, 1.0, volume);
        out.write_all(&write(frame)).await.map_err(|error| format!("encoder closed: {error}"))?;
    }
    if incoming_frames == 0 {
        let reason = incoming.feed_error.lock().unwrap_or_else(|e| e.into_inner()).clone();
        return Err(if reason.is_empty() { "the next track produced no audio".into() } else { reason });
    }
    Ok(())
}

async fn spawn_encoder(config: &AudioConfig) -> Result<Child, String> {
    let mut encoder = Command::new(&config.ffmpeg_path);
    encoder
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .args(["-hide_banner", "-loglevel", "error", "-f", "s16le", "-ar", "48000", "-ac", "2", "-i", "pipe:0"])
        .args(["-c:a", "libopus", "-b:a"])
        .arg(format!("{}k", config.bitrate_kbps.clamp(32, 512)))
        .args(["-frame_duration", "20", "-application", "audio", "-page_duration", "20000", "-flush_packets", "1", "-f", "ogg", "pipe:1"]);
    spawn_with_retry(|| encoder.spawn(), &config.ffmpeg_path).await
}

/// Builds the blended stream: the outgoing leg decoded from the start of the
/// fade, the incoming leg from its start. Waits for the first packet so a
/// next track that cannot be played is found out before anything switches.
pub(super) async fn build_pipeline(
    outgoing: Leg<'_>,
    incoming: Leg<'_>,
    plan: &Plan,
    volume: u64,
    curve: FadeCurve,
    config: &AudioConfig,
    auth: &Arc<crate::ytstream::YtAuth>,
) -> Result<Pipeline, String> {
    let slot = acquire_pipeline_slot(config).await?;
    let mut decoder_out = spawn_decoder(&outgoing, config, auth).await?;
    let mut decoder_in = spawn_decoder(&incoming, config, auth).await?;
    let mut encoder = spawn_encoder(config).await?;
    let mut stdin = encoder.stdin.take().ok_or("ffmpeg did not provide stdin")?;
    let stdout = encoder.stdout.take().ok_or("ffmpeg did not provide stdout")?;

    let (tx, mut events) = mpsc::channel(32);
    tokio::spawn(read_ogg_stream_async(stdout, tx.clone()));
    drop(tx);

    let feed_error = Arc::new(Mutex::new(String::new()));
    let error_slot = feed_error.clone();
    let frames = plan.frames();
    let gain = volume.min(1000) as f32 / 100.0;
    tokio::spawn(async move {
        if let Err(error) = mix_streams(&mut decoder_out, &mut decoder_in, frames, curve, gain, &mut stdin).await {
            *error_slot.lock().unwrap_or_else(|e| e.into_inner()) = error;
        }
        // Closing the pipe is what tells the encoder the track is over.
        let _ = stdin.shutdown().await;
    });

    let wait = Duration::from_secs(config.start_timeout_seconds.max(1));
    let pending = match timeout(wait, events.recv()).await {
        Ok(Some(AudioEvent::Frame(frame))) => frame,
        Ok(_) => {
            let reason = feed_error.lock().unwrap_or_else(|e| e.into_inner()).clone();
            return Err(if reason.is_empty() { "the crossfade stream ended before producing audio".into() } else { reason });
        }
        Err(_) => return Err(format!("the crossfade stream produced no audio within {}s", config.start_timeout_seconds)),
    };
    Ok(Pipeline {
        events,
        pending: Some(pending),
        child: Some(encoder),
        ytdlp: None,
        stderr: Arc::new(Mutex::new(String::new())),
        feed_error,
        _slot: slot,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(frequency: f32, frames: usize, amplitude: f32) -> Vec<Vec<i16>> {
        (0..frames)
            .map(|frame| {
                (0..SAMPLES_PER_FRAME)
                    .map(|index| {
                        let n = (frame * 960 + index / 2) as f32;
                        ((n / 48_000.0 * frequency * std::f32::consts::TAU).sin() * amplitude * i16::MAX as f32) as i16
                    })
                    .collect()
            })
            .collect()
    }

    /// Signal power at one frequency (Goertzel), left channel only.
    fn power_at(frames: &[Vec<i16>], frequency: f32) -> f32 {
        let samples: Vec<f32> = frames.iter().flat_map(|f| f.iter().step_by(2).map(|s| *s as f32 / 32768.0)).collect();
        let k = 2.0 * (std::f32::consts::TAU * frequency / 48_000.0).cos();
        let (mut s1, mut s2) = (0.0f32, 0.0f32);
        for sample in &samples {
            let s = sample + k * s1 - s2;
            s2 = s1;
            s1 = s;
        }
        (s1 * s1 + s2 * s2 - k * s1 * s2) / (samples.len() as f32).powi(2)
    }

    #[test]
    fn curves_start_at_one_side_and_end_at_the_other() {
        for curve in [FadeCurve::Linear, FadeCurve::Sinusoidal] {
            let (out0, in0) = curve.gains(0.0);
            let (out1, in1) = curve.gains(1.0);
            assert!((out0 - 1.0).abs() < 1e-6 && in0.abs() < 1e-6, "{curve:?} start");
            assert!(out1.abs() < 1e-6 && (in1 - 1.0).abs() < 1e-6, "{curve:?} end");
        }
    }

    #[test]
    fn the_sinusoidal_curve_keeps_the_loudness_steady_and_linear_dips() {
        let power = |curve: FadeCurve, p: f32| {
            let (a, b) = curve.gains(p);
            a * a + b * b
        };
        assert!((power(FadeCurve::Sinusoidal, 0.5) - 1.0).abs() < 1e-5);
        assert!((power(FadeCurve::Sinusoidal, 0.3) - 1.0).abs() < 1e-5);
        assert!(power(FadeCurve::Linear, 0.5) < 0.6);
        assert_eq!(FadeCurve::parse("Sine"), Some(FadeCurve::Sinusoidal));
        assert_eq!(FadeCurve::parse("bogus"), None);
    }

    #[test]
    fn mixing_scales_adds_and_never_wraps() {
        let loud = vec![i16::MAX; SAMPLES_PER_FRAME];
        let mixed = mix_frame(Some(&loud), Some(&loud), 1.0, 1.0, 1.0);
        assert!(mixed.iter().all(|s| *s == i16::MAX), "clipping clamps instead of overflowing");
        let half = mix_frame(Some(&vec![1000; SAMPLES_PER_FRAME]), None, 0.5, 0.0, 2.0);
        assert_eq!(half[0], 1000);
        let silent = mix_frame(None, None, 1.0, 1.0, 1.0);
        assert!(silent.iter().all(|s| *s == 0));
    }

    #[test]
    fn the_fade_is_the_end_of_the_track_but_never_more_than_half() {
        let settings = Settings { enabled: true, duration_ms: 5_000, curve: FadeCurve::Sinusoidal };
        assert_eq!(Plan::for_track(200_000, &settings), Some(Plan { start_ms: 195_000, duration_ms: 5_000 }));
        // A 6 second track fades over 3 seconds at most.
        assert_eq!(Plan::for_track(6_000, &settings), Some(Plan { start_ms: 3_000, duration_ms: 3_000 }));
        assert_eq!(Plan::for_track(0, &settings), None);
        assert_eq!(Plan::for_track(crate::sources::track::STREAM_LENGTH, &settings), None);
        assert_eq!(Plan::for_track(200_000, &Settings { enabled: false, ..settings }), None);
        assert_eq!(Plan::for_track(200_000, &Settings { duration_ms: 100, ..settings }), None);
        assert_eq!(Plan { start_ms: 0, duration_ms: 5_000 }.frames(), 250);
    }

    #[test]
    fn requests_are_read_like_nodelinks_crossfade_object() {
        let settings = Settings::from_request(&serde_json::json!({"enabled": true, "duration": 8000, "curve": "linear"})).unwrap();
        assert_eq!(settings, Settings { enabled: true, duration_ms: 8_000, curve: FadeCurve::Linear });
        let clamped = Settings::from_request(&serde_json::json!({"enabled": true, "duration": 999999})).unwrap();
        assert_eq!(clamped.duration_ms, 30_000);
        let defaults = Settings::from_request(&serde_json::json!({"enabled": true})).unwrap();
        assert_eq!((defaults.duration_ms, defaults.curve), (5_000, FadeCurve::Sinusoidal));
        assert!(!Settings::from_request(&serde_json::json!({})).unwrap().enabled);
        assert!(Settings::from_request(&serde_json::json!("nope")).is_none());
    }

    #[tokio::test]
    async fn pcm_frames_are_read_whole_with_a_short_tail_padded() {
        let bytes: Vec<u8> = (0..FRAME_BYTES + 100).map(|i| (i % 251) as u8).collect();
        let mut reader = &bytes[..];
        let first = read_pcm_frame(&mut reader).await.unwrap();
        assert_eq!(first.len(), SAMPLES_PER_FRAME);
        let second = read_pcm_frame(&mut reader).await.unwrap();
        assert_eq!(second.len(), SAMPLES_PER_FRAME);
        assert_eq!(second[60], 0, "the missing part of the last frame is silence");
        assert!(read_pcm_frame(&mut reader).await.is_none());
    }

    fn have_ffmpeg() -> bool {
        std::process::Command::new("ffmpeg").arg("-version").output().is_ok()
    }

    /// Writes a sine wave file with ffmpeg and returns a track pointing at it.
    fn tone_file(name: &str, frequency: u32, seconds: u32) -> Track {
        let path = std::env::temp_dir().join(format!("whimslink-xf-{}-{name}.wav", std::process::id()));
        let status = std::process::Command::new("ffmpeg")
            .args(["-y", "-hide_banner", "-loglevel", "error", "-f", "lavfi", "-i"])
            .arg(format!("sine=frequency={frequency}:sample_rate=48000:duration={seconds}"))
            .args(["-ac", "2"])
            .arg(&path)
            .status()
            .expect("ffmpeg runs");
        assert!(status.success());
        Track {
            identifier: name.into(),
            title: name.into(),
            author: "test".into(),
            length: seconds as i64 * 1000,
            is_stream: false,
            uri: Some(path.to_string_lossy().into_owned()),
            artwork_url: None,
            isrc: None,
            source_name: "local".into(),
        }
    }

    #[tokio::test]
    async fn real_audio_files_blend_from_one_pitch_into_the_other() {
        if !have_ffmpeg() {
            eprintln!("ffmpeg is not installed, skipping");
            return;
        }
        let config = AudioConfig::default();
        let old = tone_file("old", 440, 4);
        let new = tone_file("new", 880, 4);
        // The old track's last second is blended with the new track's first.
        let plan = Plan { start_ms: 3_000, duration_ms: 1_000 };
        let mut decoder_old = spawn_decoder(&Leg { track: &old, seek_ms: plan.start_ms, stream: None }, &config, &std::sync::Arc::new(crate::ytstream::YtAuth::default())).await.unwrap();
        let mut decoder_new = spawn_decoder(&Leg { track: &new, seek_ms: 0, stream: None }, &config, &std::sync::Arc::new(crate::ytstream::YtAuth::default())).await.unwrap();
        let mut pcm: Vec<u8> = Vec::new();
        mix_streams(&mut decoder_old, &mut decoder_new, plan.frames(), FadeCurve::Sinusoidal, 1.0, &mut pcm)
            .await
            .unwrap();

        // 1 s of fade followed by the other 3 s of the new track: 4 s in total.
        let frames: Vec<Vec<i16>> = pcm
            .chunks_exact(FRAME_BYTES)
            .map(|chunk| chunk.chunks_exact(2).map(|p| i16::from_le_bytes([p[0], p[1]])).collect())
            .collect();
        assert!((frames.len() as i64 - 200).abs() <= 3, "got {} frames", frames.len());
        let start = &frames[..8];
        let middle = &frames[21..29];
        let end = &frames[60..];
        assert!(power_at(start, 440.0) > power_at(start, 880.0) * 4.0, "the fade starts as the old track");
        assert!(power_at(middle, 440.0) > 0.0 && power_at(middle, 880.0) > 0.0, "both are audible mid fade");
        assert!(power_at(end, 880.0) > power_at(end, 440.0) * 50.0, "afterwards only the new track plays");
    }

    #[tokio::test]
    async fn the_blended_stream_comes_out_as_opus_packets_of_the_right_length() {
        if !have_ffmpeg() {
            return;
        }
        let config = AudioConfig::default();
        let old = tone_file("old2", 440, 4);
        let new = tone_file("new2", 880, 4);
        let plan = Plan { start_ms: 3_000, duration_ms: 1_000 };
        let mut pipeline = build_pipeline(
            Leg { track: &old, seek_ms: plan.start_ms, stream: None },
            Leg { track: &new, seek_ms: 0, stream: None },
            &plan,
            100,
            FadeCurve::Sinusoidal,
            &config,
            &std::sync::Arc::new(crate::ytstream::YtAuth::default()),
        )
        .await
        .expect("pipeline");
        // The first packet was already read to prove the stream works.
        let mut packets = usize::from(pipeline.pending.take().is_some());
        while let Some(event) = pipeline.events.recv().await {
            match event {
                AudioEvent::Frame(_) => packets += 1,
                AudioEvent::End(error) => {
                    assert!(error.is_none(), "{error:?}");
                    break;
                }
            }
        }
        assert!((packets as i64 - 200).abs() <= 6, "got {packets} packets for about 4 s");
    }

    #[tokio::test]
    async fn a_next_track_that_cannot_be_decoded_fails_before_anything_switches() {
        if !have_ffmpeg() {
            return;
        }
        let config = AudioConfig { start_timeout_seconds: 5, ..AudioConfig::default() };
        let old = tone_file("old3", 440, 4);
        let missing = Track { uri: Some("/nonexistent/file.mp3".into()), ..old.clone() };
        let plan = Plan { start_ms: 3_000, duration_ms: 1_000 };
        let result = build_pipeline(
            Leg { track: &old, seek_ms: plan.start_ms, stream: None },
            Leg { track: &missing, seek_ms: 0, stream: None },
            &plan,
            100,
            FadeCurve::Linear,
            &config,
            &std::sync::Arc::new(crate::ytstream::YtAuth::default()),
        )
        .await;
        // The old track still has audio, so the stream starts, but the next
        // track gave nothing and the mixer reports it.
        match result {
            Ok(mut pipeline) => {
                let mut failed = false;
                while let Some(event) = pipeline.events.recv().await {
                    if matches!(event, AudioEvent::End(_)) {
                        failed = !pipeline.feed_error.lock().unwrap().is_empty();
                        break;
                    }
                }
                assert!(failed, "the missing next track must be reported");
            }
            Err(_) => {}
        }
    }

    /// A running player on real audio: the real guild and track tasks, with a
    /// fake voice connection that records what is sent to Discord.
    struct Harness {
        state: Arc<crate::AppState>,
        credentials: crate::voice::VoiceCredentials,
        sent: Arc<Mutex<Vec<std::time::Instant>>>,
        events: mpsc::UnboundedReceiver<axum::extract::ws::Message>,
        started: std::time::Instant,
    }

    const GUILD: &str = "123456789012345678";

    impl Harness {
        fn new() -> Self {
            use crate::voice::{VoiceCommand, VoiceCredentials};
            let state = crate::test_state();
            let (event_tx, events) = mpsc::unbounded_channel();
            state.sessions.create("sess", "42", event_tx);
            let credentials = VoiceCredentials {
                guild_id: GUILD.into(),
                lavalink_session: "sess".into(),
                voice_session: "v".into(),
                channel_id: "1".into(),
                user_id: "42".into(),
                token: "t".into(),
                endpoint: "e".into(),
            };
            let mut voice_rx = state.voice.register_fake(credentials.clone());
            let sent = Arc::new(Mutex::new(Vec::new()));
            let recorder = sent.clone();
            tokio::spawn(async move {
                while let Some(command) = voice_rx.recv().await {
                    if let VoiceCommand::Opus(_) = command {
                        recorder.lock().unwrap().push(std::time::Instant::now());
                    }
                }
            });
            Self { state, credentials, sent, events, started: std::time::Instant::now() }
        }

        fn update(&self, track: &Track, explicit: bool, next: Option<&Track>, crossfade: Settings, volume: u64) {
            use crate::playback::{PlaybackContext, PlaybackRequest};
            use crate::players::NextSlot;
            let state = &self.state;
            let context = PlaybackContext {
                youtube: state.youtube.clone(),
                sessions: state.sessions.clone(),
                voice: state.voice.clone(),
                players: state.players.clone(),
                audio: AudioConfig::default(),
                sponsorblock: state.sponsorblock.clone(),
                lyrics: state.lyrics.clone(),
                sources: state.sources.clone(),
            };
            state.playback.update(
                "sess",
                GUILD,
                context,
                PlaybackRequest {
                    encoded: Some(track.encode()),
                    track: Some(track.clone()),
                    user_data: serde_json::json!({}),
                    next: next.map(|next| NextSlot {
                        encoded: next.encode(),
                        track: next.clone(),
                        user_data: serde_json::json!({"queuedBy": "test"}),
                    }),
                    crossfade,
                    explicit_track: explicit,
                    position_ms: None,
                    volume,
                    paused: false,
                    voice: Some(self.credentials.clone()),
                },
            );
        }

        /// Events (type, "title userData", seconds since start) up to and
        /// including the end of the track called `last`.
        async fn events_until_end_of(&mut self, last: &str) -> Vec<(String, String, f64)> {
            let mut events = Vec::new();
            loop {
                let message = tokio::time::timeout(Duration::from_secs(15), self.events.recv())
                    .await
                    .expect("events keep coming")
                    .expect("session open");
                let axum::extract::ws::Message::Text(text) = message else { continue };
                let value: Value = serde_json::from_str(&text).unwrap();
                if value["op"] != "event" {
                    continue;
                }
                let kind = value["type"].as_str().unwrap().to_string();
                let title = value["track"]["info"]["title"].as_str().unwrap_or("").to_string();
                let user_data = value["track"]["userData"].to_string();
                events.push((kind.clone(), format!("{title} {user_data}"), self.started.elapsed().as_secs_f64()));
                if kind == "TrackEndEvent" && title == last {
                    return events;
                }
            }
        }

        /// (packets sent, longest pause between two of them)
        async fn audio_stats(&self) -> (usize, Duration) {
            tokio::time::sleep(Duration::from_millis(100)).await;
            let times = self.sent.lock().unwrap();
            let longest = times.windows(2).map(|pair| pair[1].duration_since(pair[0])).max().unwrap_or_default();
            (times.len(), longest)
        }
    }

    /// The whole feature on real audio: two 4 s tone files, a 1 s crossfade.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_queued_track_takes_over_with_a_crossfade_and_the_client_hears_about_it() {
        if !have_ffmpeg() {
            return;
        }
        let mut harness = Harness::new();
        let first = tone_file("e2e-a", 440, 4);
        let second = tone_file("e2e-b", 880, 4);
        let fade = Settings { enabled: true, duration_ms: 1_000, curve: FadeCurve::Sinusoidal };
        harness.update(&first, true, Some(&second), fade, 100);

        let events = harness.events_until_end_of("e2e-b").await;
        let names: Vec<(&str, &str)> = events.iter().map(|(k, t, _)| (k.as_str(), t.split(' ').next().unwrap())).collect();
        assert_eq!(
            names,
            [
                ("TrackStartEvent", "e2e-a"),
                ("TrackEndEvent", "e2e-a"),
                ("TrackStartEvent", "e2e-b"),
                ("TrackEndEvent", "e2e-b"),
            ],
            "{events:?}"
        );
        // The first track hands over when the 1 s fade starts, 3 s in.
        assert!((2.4..4.4).contains(&events[1].2), "handover at {:.2}s", events[1].2);
        assert!((events[2].2 - events[1].2).abs() < 0.3, "the end and the start are one handover");
        // The second track reports the userData it was queued with.
        assert!(events[2].1.contains("queuedBy"), "{}", events[2].1);
        // It plays for its remaining 3 s after the fade, so about 7 s overall.
        assert!((6.0..9.5).contains(&events[3].2), "finished at {:.2}s", events[3].2);

        // Playback never stalled during the blend or the switch back.
        let (packets, longest) = harness.audio_stats().await;
        assert!(packets > 300, "only {packets} packets reached Discord");
        assert!(longest < Duration::from_millis(400), "playback stalled for {longest:?} during the crossfade");
    }

    /// Changing the volume mid-song must not restart or interrupt it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn changing_the_volume_mid_song_keeps_playing_without_a_gap_or_restart() {
        if !have_ffmpeg() {
            return;
        }
        let mut harness = Harness::new();
        let song = tone_file("e2e-vol", 440, 6);
        let off = Settings::default();
        harness.update(&song, true, None, off, 100);
        tokio::time::sleep(Duration::from_millis(1_500)).await;
        // Like Shoukaku's setGlobalVolume: the same track, no new play.
        harness.update(&song, false, None, off, 60);

        let events = harness.events_until_end_of("e2e-vol").await;
        let names: Vec<&str> = events.iter().map(|(k, _, _)| k.as_str()).collect();
        assert_eq!(names, ["TrackStartEvent", "TrackEndEvent"], "no restart, no extra events: {events:?}");
        // A 6 s song ends after about 6 s even though the stream was swapped.
        assert!((5.4..7.5).contains(&events[1].2), "finished at {:.2}s", events[1].2);
        let (packets, longest) = harness.audio_stats().await;
        assert!((280..=330).contains(&packets), "{packets} packets for a 6 s song");
        assert!(longest < Duration::from_millis(400), "playback stalled for {longest:?} when the volume changed");
    }

    #[test]
    fn a_blended_tone_moves_from_one_pitch_to_the_other() {
        // 1 second fade between 440 Hz and 880 Hz, mixed frame by frame.
        let a = tone(440.0, 50, 0.5);
        let b = tone(880.0, 50, 0.5);
        let mixed: Vec<Vec<i16>> = (0..50)
            .map(|i| {
                let (go, gi) = FadeCurve::Sinusoidal.gains((i as f32 + 0.5) / 50.0);
                mix_frame(Some(&a[i]), Some(&b[i]), go, gi, 1.0)
            })
            .collect();
        let early = &mixed[..10];
        let middle = &mixed[20..30];
        let late = &mixed[40..];
        assert!(power_at(early, 440.0) > power_at(early, 880.0) * 4.0, "starts as the old track");
        assert!(power_at(late, 880.0) > power_at(late, 440.0) * 4.0, "ends as the new track");
        let (low, high) = (power_at(middle, 440.0), power_at(middle, 880.0));
        assert!(low > 0.0 && high > 0.0 && (low / high) < 4.0 && (high / low) < 4.0, "both are audible in the middle");
    }
}
