//! Controllable media playback source (`media_source`).
//!
//! [`MediaSource`] implements a complete controllable media state machine
//! supporting play, pause, restart, stop, seeking, variable playback speed
//! (`1%..=200%`), looping, activate-to-restart, and close-when-inactive
//! semantics, together with pure-Rust audio file decoding (MP3, M4A/AAC, WAV,
//! FLAC, OGG/Vorbis, PCM) powered by `symphonia`.
//!
//! Audio-only files (such as `.mp3`, `.m4a`, `.wav`, `.flac`, `.ogg`, `.aac`)
//! decode real planar `f32` [`SourceAudioPacket`] chunks on demand in
//! [`SourceRuntime::tick`] and intentionally return `None` from
//! [`SourceRuntime::video_frame`] so background music tracks never cover other
//! scene layers with an opaque placeholder box. When a synthetic timeline or
//! video-oriented file has no externally supplied frame, a live RGBA8 preview
//! frame with a transport emblem and progress bar is synthesized.

use std::collections::VecDeque;
use std::fmt;
use std::fs::File;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use robs_core::properties::{PathStyle, PropertySchema};
use robs_core::settings::Settings;
use robs_core::types::{MediaState, SourceCaps, SpeakerLayout};
use symphonia::core::audio::SampleBuffer;
use symphonia::core::codecs::{CODEC_TYPE_NULL, Decoder, DecoderOptions};
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;
use symphonia::core::units::Time;
use tracing::{debug, warn};

use crate::traits::{SourceAudioPacket, SourceDescriptor, SourceRuntime, VideoFrameRgba};

/// Stable source type identifier for [`MediaSource`].
pub const MEDIA_SOURCE_TYPE_ID: &str = "media_source";

/// Default human-readable display name for [`MediaSource`].
pub const MEDIA_SOURCE_DISPLAY_NAME: &str = "Media Source";

/// Default playback speed percentage (`100%` = real-time).
pub const DEFAULT_SPEED_PERCENT: u32 = 100;

/// Minimum allowed playback speed percentage.
pub const MIN_SPEED_PERCENT: u32 = 1;

/// Maximum allowed playback speed percentage.
pub const MAX_SPEED_PERCENT: u32 = 200;

/// Default preview frame width when a local video file is configured without explicit dimensions.
pub const DEFAULT_PREVIEW_WIDTH: u32 = 1280;

/// Default preview frame height when a local video file is configured without explicit dimensions.
pub const DEFAULT_PREVIEW_HEIGHT: u32 = 720;

/// Minimum allowed synthetic timeline dimension in pixels.
pub const MIN_DIMENSION: u32 = 1;

/// Maximum allowed synthetic timeline dimension in pixels.
pub const MAX_DIMENSION: u32 = 4096;

/// Known audio-only file extensions that must never synthesize an opaque video placeholder box.
const AUDIO_ONLY_EXTENSIONS: &[&str] = &[
    "mp3", "m4a", "wav", "wave", "flac", "ogg", "oga", "aac", "opus", "wma", "aiff", "aif", "caf",
    "alac",
];

/// Known video container extensions that may carry a video stream alongside audio.
const VIDEO_CONTAINER_EXTENSIONS: &[&str] = &[
    "mp4", "m4v", "mkv", "mov", "webm", "flv", "ts", "m2ts", "avi", "wmv", "mpg", "mpeg", "ogv",
];

/// Maximum loop wrap iterations permitted inside a single `tick` to guard against empty files.
const MAX_LOOP_WRAPS_PER_TICK: usize = 4;

/// Maximum `dt_sec` step processed per tick for audio decoding (prevents runaway memory spikes).
const MAX_AUDIO_TICK_SEC: f64 = 10.0;

/// Streaming pure-Rust `symphonia` audio decoder state for a local media file.
struct SymphoniaAudioStream {
    path: PathBuf,
    format: Box<dyn FormatReader>,
    decoder: Box<dyn Decoder>,
    track_id: u32,
    sample_rate: u32,
    layout: SpeakerLayout,
    channel_count: usize,
    duration_ms: u64,
    source_planes: Vec<VecDeque<f32>>,
    sample_buf: Option<SampleBuffer<f32>>,
    src_pos_frac: f64,
    source_frames_consumed: f64,
    emitted_output_frames: u64,
    output_sample_accum: f64,
    eof_reached: bool,
}

impl SymphoniaAudioStream {
    /// Probes and opens `path` for streaming planar `f32` PCM decoding.
    fn open(path: &Path) -> Result<Self, String> {
        let file = File::open(path).map_err(|err| format!("failed to open audio file: {err}"))?;
        let mss = MediaSourceStream::new(Box::new(file), Default::default());

        let mut hint = Hint::new();
        if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
            hint.with_extension(ext);
        }

        let probed = symphonia::default::get_probe()
            .format(
                &hint,
                mss,
                &FormatOptions::default(),
                &MetadataOptions::default(),
            )
            .map_err(|err| format!("symphonia probe failed: {err}"))?;

        let format = probed.format;

        // Find the first decodable audio track (skipping video/cover-art tracks in MP4/M4A).
        let mut selected = None;
        for track in format.tracks() {
            if track.codec_params.codec == CODEC_TYPE_NULL {
                continue;
            }
            if let Ok(decoder) =
                symphonia::default::get_codecs().make(&track.codec_params, &DecoderOptions::default())
            {
                selected = Some((track, decoder));
                break;
            }
        }

        let Some((track, decoder)) = selected else {
            return Err("no supported audio track found".to_owned());
        };

        let track_id = track.id;
        let sample_rate = track.codec_params.sample_rate.unwrap_or(48_000).max(1);
        let raw_channels = track
            .codec_params
            .channels
            .map(|c| c.count())
            .unwrap_or(2);
        let layout = speaker_layout_for_channels(raw_channels);
        let channel_count = layout.channels();

        let duration_ms = match (track.codec_params.n_frames, track.codec_params.time_base) {
            (Some(n_frames), Some(tb)) => {
                let time = tb.calc_time(n_frames);
                time.seconds
                    .saturating_mul(1000)
                    .saturating_add((time.frac * 1000.0).round() as u64)
            }
            (Some(n_frames), None) => {
                ((u128::from(n_frames) * 1000) / u128::from(sample_rate)) as u64
            }
            _ => 0,
        };

        let source_planes = (0..channel_count).map(|_| VecDeque::new()).collect();

        Ok(Self {
            path: path.to_path_buf(),
            format,
            decoder,
            track_id,
            sample_rate,
            layout,
            channel_count,
            duration_ms,
            source_planes,
            sample_buf: None,
            src_pos_frac: 0.0,
            source_frames_consumed: 0.0,
            emitted_output_frames: 0,
            output_sample_accum: 0.0,
            eof_reached: false,
        })
    }

    /// Reopens the underlying container and decoder from the start of the file.
    fn reopen_from_start(&mut self) -> bool {
        match Self::open(&self.path) {
            Ok(fresh) => {
                self.format = fresh.format;
                self.decoder = fresh.decoder;
                self.track_id = fresh.track_id;
                self.sample_rate = fresh.sample_rate;
                self.layout = fresh.layout;
                self.channel_count = fresh.channel_count;
                if self.duration_ms == 0 {
                    self.duration_ms = fresh.duration_ms;
                }
                self.source_planes = (0..self.channel_count).map(|_| VecDeque::new()).collect();
                self.sample_buf = None;
                self.src_pos_frac = 0.0;
                self.source_frames_consumed = 0.0;
                self.eof_reached = false;
                true
            }
            Err(err) => {
                warn!(path = %self.path.display(), error = %err, "MediaSource failed to reopen audio stream");
                self.eof_reached = true;
                false
            }
        }
    }

    /// Seeks the stream to `position_ms`, falling back to reopen + skip when the container
    /// does not support native seeking.
    fn seek_ms(&mut self, position_ms: u64) {
        for plane in &mut self.source_planes {
            plane.clear();
        }
        self.src_pos_frac = 0.0;
        self.eof_reached = false;

        let target_frames =
            ((u128::from(position_ms) * u128::from(self.sample_rate)) / 1000) as u64;

        let time = Time::new(
            position_ms / 1000,
            (position_ms % 1000) as f64 / 1000.0,
        );
        let seek_ok = self
            .format
            .seek(
                SeekMode::Accurate,
                SeekTo::Time {
                    time,
                    track_id: Some(self.track_id),
                },
            )
            .or_else(|_| {
                self.format.seek(
                    SeekMode::Coarse,
                    SeekTo::Time {
                        time,
                        track_id: Some(self.track_id),
                    },
                )
            })
            .is_ok();

        if seek_ok {
            self.decoder.reset();
            self.source_frames_consumed = target_frames as f64;
            return;
        }

        // Fallback for non-seekable containers: reopen from start and skip `target_frames`.
        if !self.reopen_from_start() {
            return;
        }
        let mut remaining = target_frames as usize;
        while remaining > 0 && !self.eof_reached {
            if self.buffered_frames() == 0 {
                self.decode_next_packet();
                if self.buffered_frames() == 0 {
                    break;
                }
            }
            let drop_n = remaining.min(self.buffered_frames());
            self.drop_source_frames(drop_n);
            remaining -= drop_n;
            self.source_frames_consumed += drop_n as f64;
        }
    }

    /// Returns the number of decoded source frames currently queued in `source_planes`.
    #[inline]
    fn buffered_frames(&self) -> usize {
        self.source_planes.first().map_or(0, VecDeque::len)
    }

    /// Discards `count` frames from the front of every buffered channel plane.
    fn drop_source_frames(&mut self, count: usize) {
        for plane in &mut self.source_planes {
            let n = count.min(plane.len());
            plane.drain(..n);
        }
    }

    /// Decodes packets until at least `min_frames` are buffered or EOF is reached.
    fn ensure_buffered(&mut self, min_frames: usize) {
        while self.buffered_frames() < min_frames && !self.eof_reached {
            self.decode_next_packet();
        }
    }

    /// Decodes a single packet belonging to `self.track_id` and appends planar `f32` samples.
    fn decode_next_packet(&mut self) {
        loop {
            let packet = match self.format.next_packet() {
                Ok(pkt) => pkt,
                Err(SymphoniaError::IoError(err)) if err.kind() == ErrorKind::UnexpectedEof => {
                    self.eof_reached = true;
                    return;
                }
                Err(SymphoniaError::ResetRequired) => {
                    self.decoder.reset();
                    continue;
                }
                Err(err) => {
                    debug!(path = %self.path.display(), error = %err, "MediaSource audio demux ended");
                    self.eof_reached = true;
                    return;
                }
            };

            if packet.track_id() != self.track_id {
                continue;
            }

            match self.decoder.decode(&packet) {
                Ok(decoded) => {
                    let frames = decoded.frames();
                    if frames == 0 {
                        continue;
                    }
                    let spec = *decoded.spec();
                    let decoded_channels = spec.channels.count();
                    if decoded_channels == 0 {
                        continue;
                    }
                    if spec.rate > 0 {
                        self.sample_rate = spec.rate;
                    }

                    let need_new_buf = match &self.sample_buf {
                        Some(buf) => buf.capacity() < decoded.capacity() * decoded_channels,
                        None => true,
                    };
                    if need_new_buf {
                        self.sample_buf =
                            Some(SampleBuffer::<f32>::new(decoded.capacity() as u64, spec));
                    }
                    let sample_buf = self
                        .sample_buf
                        .as_mut()
                        .expect("sample_buf initialized above");
                    sample_buf.copy_planar_ref(decoded);
                    let samples = sample_buf.samples();

                    // Append planar samples, adapting channel count to `self.channel_count`
                    // so every emitted packet strictly matches `self.layout.channels()`.
                    if decoded_channels >= self.channel_count {
                        for c in 0..self.channel_count {
                            let start = c * frames;
                            let end = start + frames;
                            if let Some(slice) = samples.get(start..end) {
                                self.source_planes[c].extend(slice.iter().copied());
                            }
                        }
                    } else {
                        // Broadcast mono/fewer channels across target planes.
                        for c in 0..self.channel_count {
                            let src_c = c.min(decoded_channels - 1);
                            let start = src_c * frames;
                            let end = start + frames;
                            if let Some(slice) = samples.get(start..end) {
                                self.source_planes[c].extend(slice.iter().copied());
                            }
                        }
                    }
                    return;
                }
                Err(SymphoniaError::DecodeError(msg)) => {
                    debug!(path = %self.path.display(), error = msg, "MediaSource skipped corrupt audio frame");
                    continue;
                }
                Err(SymphoniaError::IoError(err)) if err.kind() == ErrorKind::UnexpectedEof => {
                    self.eof_reached = true;
                    return;
                }
                Err(SymphoniaError::ResetRequired) => {
                    self.decoder.reset();
                    continue;
                }
                Err(err) => {
                    warn!(path = %self.path.display(), error = %err, "MediaSource audio decode error");
                    self.eof_reached = true;
                    return;
                }
            }
        }
    }

    /// Generates planar `f32` audio for `dt_sec` at `speed_percent`, returning the produced
    /// packet (if any) and whether playback reached non-looping EOF.
    fn produce_audio(
        &mut self,
        dt_sec: f64,
        speed_percent: u32,
        looping: bool,
    ) -> (Option<SourceAudioPacket>, bool) {
        let clamped_dt = dt_sec.min(MAX_AUDIO_TICK_SEC);
        self.output_sample_accum += clamped_dt * f64::from(self.sample_rate);
        let target_out_frames = (self.output_sample_accum + 1e-4).floor() as usize;
        self.output_sample_accum = (self.output_sample_accum - target_out_frames as f64).max(0.0);

        if target_out_frames == 0 {
            return (None, false);
        }

        let speed_ratio = f64::from(speed_percent) / 100.0;
        let mut out_planes: Vec<Vec<f32>> = (0..self.channel_count)
            .map(|_| Vec::with_capacity(target_out_frames))
            .collect();

        let mut produced = 0usize;
        let mut wraps = 0usize;
        let mut reached_end = false;

        while produced < target_out_frames {
            let remaining = target_out_frames - produced;
            if speed_percent == DEFAULT_SPEED_PERCENT {
                // Fast 1:1 path: drain directly from planar source buffers.
                self.ensure_buffered(remaining);
                let avail = self.buffered_frames();
                if avail == 0 {
                    if looping && wraps < MAX_LOOP_WRAPS_PER_TICK {
                        wraps += 1;
                        self.seek_ms(0);
                        self.ensure_buffered(remaining);
                        if self.buffered_frames() == 0 {
                            reached_end = true;
                            break;
                        }
                        continue;
                    }
                    reached_end = true;
                    break;
                }

                let take = remaining.min(avail);
                for (dst, src) in out_planes.iter_mut().zip(self.source_planes.iter_mut()) {
                    dst.extend(src.drain(..take));
                }
                produced += take;
                self.source_frames_consumed += take as f64;
            } else {
                // Variable-speed linear-interpolated resampling.
                let needed_src = ((remaining as f64) * speed_ratio + self.src_pos_frac).ceil()
                    as usize
                    + 2;
                self.ensure_buffered(needed_src);
                let avail = self.buffered_frames();

                if avail == 0 {
                    if looping && wraps < MAX_LOOP_WRAPS_PER_TICK {
                        wraps += 1;
                        self.seek_ms(0);
                        self.ensure_buffered(2);
                        if self.buffered_frames() == 0 {
                            reached_end = true;
                            break;
                        }
                        continue;
                    }
                    reached_end = true;
                    break;
                }

                let mut step_out = 0usize;
                while step_out < remaining {
                    let idx0 = self.src_pos_frac.floor() as usize;
                    if idx0 >= self.buffered_frames() {
                        break;
                    }
                    let idx1 = idx0 + 1;
                    if idx1 >= self.buffered_frames() && !self.eof_reached {
                        // Need one more lookahead sample before interpolating.
                        break;
                    }
                    let frac = (self.src_pos_frac - idx0 as f64) as f32;
                    for (dst, src) in out_planes.iter_mut().zip(self.source_planes.iter()) {
                        let s0 = src[idx0];
                        let s1 = if idx1 < src.len() { src[idx1] } else { s0 };
                        dst.push(s0 + (s1 - s0) * frac);
                    }
                    self.src_pos_frac += speed_ratio;
                    self.source_frames_consumed += speed_ratio;
                    step_out += 1;
                    produced += 1;

                    let advance = self.src_pos_frac.floor() as usize;
                    if advance > 0 {
                        let drop_n = advance.min(self.buffered_frames());
                        self.drop_source_frames(drop_n);
                        self.src_pos_frac -= drop_n as f64;
                    }
                }

                if step_out == 0 {
                    if self.eof_reached {
                        // Drain any leftover fractional residue and trigger EOF/loop handling.
                        let leftover = self.buffered_frames();
                        if leftover > 0 {
                            self.drop_source_frames(leftover);
                        }
                        self.src_pos_frac = 0.0;
                    } else {
                        self.decode_next_packet();
                    }
                }
            }
        }

        if reached_end && !looping && self.duration_ms == 0 {
            let computed_ms = ((self.source_frames_consumed * 1000.0)
                / f64::from(self.sample_rate))
                .round() as u64;
            self.duration_ms = computed_ms;
        }

        let packet = if produced > 0 {
            let timestamp_ns = (u128::from(self.emitted_output_frames) * 1_000_000_000u128
                / u128::from(self.sample_rate)) as u64;
            self.emitted_output_frames = self.emitted_output_frames.saturating_add(produced as u64);
            Some(SourceAudioPacket {
                planes: out_planes,
                frames: produced,
                sample_rate: self.sample_rate,
                layout: self.layout,
                timestamp_ns,
            })
        } else {
            None
        };

        (packet, reached_end && !looping)
    }

    /// Returns the current source cursor position in milliseconds based on consumed source frames.
    #[inline]
    fn cursor_ms_f64(&self) -> f64 {
        (self.source_frames_consumed * 1000.0) / f64::from(self.sample_rate)
    }
}

/// Maps a raw decoded channel count to the matching [`SpeakerLayout`].
#[inline]
const fn speaker_layout_for_channels(channels: usize) -> SpeakerLayout {
    match channels {
        1 => SpeakerLayout::Mono,
        2 => SpeakerLayout::Stereo,
        3 => SpeakerLayout::Surround2_1,
        4 => SpeakerLayout::Surround4_0,
        5 => SpeakerLayout::Surround4_1,
        6 => SpeakerLayout::Surround5_1,
        8 => SpeakerLayout::Surround7_1,
        _ => SpeakerLayout::Stereo,
    }
}

/// Returns `true` if `path` has a known audio-only file extension (`.mp3`, `.m4a`, `.wav`, etc.).
fn is_audio_only_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            AUDIO_ONLY_EXTENSIONS
                .iter()
                .any(|allowed| ext.eq_ignore_ascii_case(allowed))
        })
}

/// Returns `true` if `path` has a known video container file extension (`.mp4`, `.mkv`, etc.).
fn is_video_container_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            VIDEO_CONTAINER_EXTENSIONS
                .iter()
                .any(|allowed| ext.eq_ignore_ascii_case(allowed))
        })
}

/// Controllable local media playback source with pure-Rust audio decoding and
/// deterministic synthetic timeline support.
pub struct MediaSource {
    local_file: String,
    looping: bool,
    speed_percent: u32,
    restart_on_activate: bool,
    close_when_inactive: bool,

    state: MediaState,
    has_media: bool,
    audio_only: bool,
    showing: bool,
    closed_by_inactivity: bool,

    duration_ms: u64,
    cursor_ms: u64,
    cursor_frac_ms: f64,

    width: u32,
    height: u32,
    generation: u64,
    last_preview_key: Option<(u32, u32, MediaState, usize)>,
    external_frame: Option<VideoFrameRgba>,
    preview_frame: Option<VideoFrameRgba>,

    audio_stream: Option<SymphoniaAudioStream>,
    pending_audio: Vec<SourceAudioPacket>,
}

impl fmt::Debug for MediaSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MediaSource")
            .field("local_file", &self.local_file)
            .field("looping", &self.looping)
            .field("speed_percent", &self.speed_percent)
            .field("restart_on_activate", &self.restart_on_activate)
            .field("close_when_inactive", &self.close_when_inactive)
            .field("state", &self.state)
            .field("has_media", &self.has_media)
            .field("audio_only", &self.audio_only)
            .field("showing", &self.showing)
            .field("closed_by_inactivity", &self.closed_by_inactivity)
            .field("duration_ms", &self.duration_ms)
            .field("cursor_ms", &self.cursor_ms)
            .field("width", &self.width)
            .field("height", &self.height)
            .field("has_audio_stream", &self.audio_stream.is_some())
            .field("pending_audio_packets", &self.pending_audio.len())
            .finish()
    }
}

impl Clone for MediaSource {
    fn clone(&self) -> Self {
        let mut cloned_stream = if self.audio_stream.is_some() && !self.local_file.is_empty() {
            SymphoniaAudioStream::open(Path::new(&self.local_file)).ok()
        } else {
            None
        };
        if let Some(stream) = &mut cloned_stream
            && self.cursor_ms > 0
        {
            stream.seek_ms(self.cursor_ms);
        }
        Self {
            local_file: self.local_file.clone(),
            looping: self.looping,
            speed_percent: self.speed_percent,
            restart_on_activate: self.restart_on_activate,
            close_when_inactive: self.close_when_inactive,
            state: self.state,
            has_media: self.has_media,
            audio_only: self.audio_only,
            showing: self.showing,
            closed_by_inactivity: self.closed_by_inactivity,
            duration_ms: self.duration_ms,
            cursor_ms: self.cursor_ms,
            cursor_frac_ms: self.cursor_frac_ms,
            width: self.width,
            height: self.height,
            generation: self.generation,
            last_preview_key: self.last_preview_key,
            external_frame: self.external_frame.clone(),
            preview_frame: self.preview_frame.clone(),
            audio_stream: cloned_stream,
            pending_audio: self.pending_audio.clone(),
        }
    }
}

impl MediaSource {
    /// Creates a new idle [`MediaSource`] with default settings and [`MediaState::None`].
    #[must_use]
    pub fn new() -> Self {
        Self {
            local_file: String::new(),
            looping: false,
            speed_percent: DEFAULT_SPEED_PERCENT,
            restart_on_activate: true,
            close_when_inactive: false,
            state: MediaState::None,
            has_media: false,
            audio_only: false,
            showing: true,
            closed_by_inactivity: false,
            duration_ms: 0,
            cursor_ms: 0,
            cursor_frac_ms: 0.0,
            width: DEFAULT_PREVIEW_WIDTH,
            height: DEFAULT_PREVIEW_HEIGHT,
            generation: 0,
            last_preview_key: None,
            external_frame: None,
            preview_frame: None,
            audio_stream: None,
            pending_audio: Vec::new(),
        }
    }

    /// Creates a new [`MediaSource`] and immediately applies `settings`.
    #[must_use]
    pub fn with_settings(settings: &Settings) -> Self {
        let mut src = Self::new();
        src.apply_settings(settings);
        src
    }

    /// Returns the static [`SourceDescriptor`] advertising this source type.
    #[must_use]
    pub const fn descriptor() -> SourceDescriptor {
        SourceDescriptor {
            type_id: MEDIA_SOURCE_TYPE_ID,
            display_name: MEDIA_SOURCE_DISPLAY_NAME,
            caps: SourceCaps::VIDEO
                .union(SourceCaps::AUDIO)
                .union(SourceCaps::CONTROLLABLE_MEDIA),
            description: "Controllable local media playback source with pure-Rust audio decoding and transport state machine.",
        }
    }

    /// Returns the current [`MediaState`] of the playback state machine.
    #[must_use]
    pub const fn state(&self) -> MediaState {
        self.state
    }

    /// Returns the total media timeline duration in milliseconds (`0` if unknown/unloaded).
    #[must_use]
    pub const fn duration_ms(&self) -> u64 {
        self.duration_ms
    }

    /// Returns the current playback cursor position in milliseconds.
    #[must_use]
    pub const fn cursor_ms(&self) -> u64 {
        self.cursor_ms
    }

    /// Returns the configured local file path string.
    #[must_use]
    pub fn local_file(&self) -> &str {
        &self.local_file
    }

    /// Returns `true` if the currently configured media is audio-only (no video frame emitted).
    #[must_use]
    pub const fn is_audio_only(&self) -> bool {
        self.audio_only
    }

    /// Returns whether playback wraps back to the beginning upon reaching the end.
    #[must_use]
    pub const fn looping(&self) -> bool {
        self.looping
    }

    /// Returns the configured playback speed percentage in `1..=200`.
    #[must_use]
    pub const fn speed_percent(&self) -> u32 {
        self.speed_percent
    }

    /// Returns whether playback restarts from `0 ms` when the source becomes visible.
    #[must_use]
    pub const fn restart_on_activate(&self) -> bool {
        self.restart_on_activate
    }

    /// Returns whether resources and playback close when the source becomes hidden.
    #[must_use]
    pub const fn close_when_inactive(&self) -> bool {
        self.close_when_inactive
    }

    /// Loads a deterministic synthetic timeline of `duration_ms` milliseconds and
    /// `(width, height)` pixel resolution for testing or offline preview playback.
    ///
    /// Transitions immediately to [`MediaState::Playing`] when `duration_ms > 0`
    /// (or [`MediaState::Ended`] when `duration_ms == 0`) and renders the initial
    /// live playback preview frame.
    pub fn load_synthetic_timeline(&mut self, duration_ms: u64, width: u32, height: u32) {
        self.width = width.clamp(MIN_DIMENSION, MAX_DIMENSION);
        self.height = height.clamp(MIN_DIMENSION, MAX_DIMENSION);
        self.duration_ms = duration_ms;
        self.cursor_ms = 0;
        self.cursor_frac_ms = 0.0;
        self.has_media = true;
        self.audio_only = false;
        self.closed_by_inactivity = false;
        self.external_frame = None;
        self.audio_stream = None;
        self.pending_audio.clear();
        self.state = if duration_ms > 0 {
            MediaState::Playing
        } else {
            MediaState::Ended
        };
        self.render_preview_frame();
    }

    /// Supplies an externally decoded RGBA8 frame to display instead of the synthesized preview.
    pub fn set_external_frame(&mut self, mut frame: VideoFrameRgba) {
        self.generation = self.generation.saturating_add(1);
        frame.generation = self.generation;
        self.width = frame.width.max(1);
        self.height = frame.height.max(1);
        self.external_frame = Some(frame);
    }

    /// Clears any externally decoded frame, reverting to the live synthesized preview frame
    /// (unless this source is audio-only).
    pub fn clear_external_frame(&mut self) {
        self.external_frame = None;
        if self.has_media && !self.closed_by_inactivity && !self.audio_only {
            self.render_preview_frame();
        }
    }

    /// Starts or resumes playback.
    ///
    /// If the media is currently [`MediaState::Ended`], the cursor is rewound to
    /// `0 ms` before entering [`MediaState::Playing`].
    pub fn play(&mut self) {
        if !self.has_media {
            return;
        }
        self.closed_by_inactivity = false;
        if self.audio_stream.is_none() && !self.local_file.is_empty() {
            self.try_open_audio_stream();
        }
        if self.state == MediaState::Ended {
            self.cursor_ms = 0;
            self.cursor_frac_ms = 0.0;
            if let Some(stream) = &mut self.audio_stream {
                stream.seek_ms(0);
                stream.output_sample_accum = 0.0;
            }
        }
        if self.duration_ms == 0 && self.local_file.is_empty() {
            self.state = MediaState::Ended;
        } else {
            self.state = MediaState::Playing;
        }
        if self.external_frame.is_none() && !self.audio_only {
            self.render_preview_frame();
        }
    }

    /// Pauses playback at the current cursor position if currently playing, opening, or buffering.
    pub fn pause(&mut self) {
        if matches!(
            self.state,
            MediaState::Playing | MediaState::Opening | MediaState::Buffering
        ) {
            self.state = MediaState::Paused;
            if self.external_frame.is_none() && !self.audio_only {
                self.render_preview_frame();
            }
        }
    }

    /// Rewinds the playback cursor to `0 ms` and starts playback.
    pub fn restart(&mut self) {
        if !self.has_media {
            return;
        }
        self.closed_by_inactivity = false;
        self.cursor_ms = 0;
        self.cursor_frac_ms = 0.0;
        self.pending_audio.clear();
        if self.audio_stream.is_none() && !self.local_file.is_empty() {
            self.try_open_audio_stream();
        }
        if let Some(stream) = &mut self.audio_stream {
            stream.seek_ms(0);
            stream.output_sample_accum = 0.0;
        }
        self.state = if self.duration_ms == 0 && self.local_file.is_empty() {
            MediaState::Ended
        } else {
            MediaState::Playing
        };
        if self.external_frame.is_none() && !self.audio_only {
            self.render_preview_frame();
        }
    }

    /// Stops playback and resets the cursor to `0 ms`.
    pub fn stop(&mut self) {
        if !self.has_media {
            return;
        }
        self.cursor_ms = 0;
        self.cursor_frac_ms = 0.0;
        self.pending_audio.clear();
        if let Some(stream) = &mut self.audio_stream {
            stream.seek_ms(0);
            stream.output_sample_accum = 0.0;
        }
        self.state = MediaState::Stopped;
        if self.external_frame.is_none() && !self.closed_by_inactivity && !self.audio_only {
            self.render_preview_frame();
        }
    }

    /// Seeks the playback cursor to `position_ms`, clamped to `0..=duration_ms`.
    ///
    /// Seeking strictly before the end while in [`MediaState::Ended`] transitions
    /// to [`MediaState::Paused`] so playback can be resumed from the target position.
    pub fn seek_ms(&mut self, position_ms: u64) {
        if !self.has_media {
            return;
        }
        let clamped = if self.duration_ms > 0 {
            position_ms.min(self.duration_ms)
        } else if self.audio_stream.is_some() {
            position_ms
        } else {
            0
        };
        self.cursor_ms = clamped;
        self.cursor_frac_ms = clamped as f64;
        self.pending_audio.clear();
        if let Some(stream) = &mut self.audio_stream {
            stream.seek_ms(clamped);
            stream.output_sample_accum = 0.0;
        }
        if self.state == MediaState::Ended && (self.duration_ms == 0 || clamped < self.duration_ms) {
            self.state = MediaState::Paused;
        }
        if self.external_frame.is_none() && !self.closed_by_inactivity && !self.audio_only {
            self.render_preview_frame();
        }
    }

    /// Attempts to open `self.local_file` with `symphonia` for pure-Rust audio decoding.
    fn try_open_audio_stream(&mut self) {
        let path = Path::new(&self.local_file);
        if !path.is_file() {
            debug!(path = %self.local_file, "MediaSource local_file does not exist on disk");
            self.audio_stream = None;
            return;
        }

        match SymphoniaAudioStream::open(path) {
            Ok(stream) => {
                debug!(
                    path = %self.local_file,
                    sample_rate = stream.sample_rate,
                    channels = stream.channel_count,
                    duration_ms = stream.duration_ms,
                    "MediaSource opened pure-Rust symphonia audio stream"
                );
                if stream.duration_ms > 0 {
                    self.duration_ms = stream.duration_ms;
                }
                if !is_video_container_extension(path) {
                    self.audio_only = true;
                    self.preview_frame = None;
                    self.last_preview_key = None;
                }
                self.audio_stream = Some(stream);
            }
            Err(err) => {
                warn!(path = %self.local_file, error = %err, "MediaSource could not decode audio stream");
                self.audio_stream = None;
            }
        }
    }

    fn render_preview_frame(&mut self) {
        if self.audio_only {
            self.preview_frame = None;
            self.last_preview_key = None;
            return;
        }
        let progress = if self.duration_ms > 0 {
            (self.cursor_frac_ms / self.duration_ms as f64).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let w = self.width as usize;
        let margin_x = (w / 16).min(w / 4);
        let bar_w = w.saturating_sub(margin_x).saturating_sub(margin_x);
        let filled_w = ((progress * bar_w as f64).round() as usize).min(bar_w);
        let key = (self.width, self.height, self.state, filled_w);
        if self.preview_frame.is_some() && self.last_preview_key == Some(key) {
            return;
        }
        self.last_preview_key = Some(key);
        self.generation = self.generation.saturating_add(1);
        let data = render_media_preview(self.width, self.height, self.state, progress);
        self.preview_frame = Some(VideoFrameRgba {
            width: self.width,
            height: self.height,
            data,
            generation: self.generation,
        });
    }
}

impl Default for MediaSource {
    fn default() -> Self {
        Self::new()
    }
}

impl SourceRuntime for MediaSource {
    fn type_id(&self) -> &'static str {
        MEDIA_SOURCE_TYPE_ID
    }

    fn display_name(&self) -> &'static str {
        MEDIA_SOURCE_DISPLAY_NAME
    }

    fn caps(&self) -> SourceCaps {
        SourceCaps::VIDEO | SourceCaps::AUDIO | SourceCaps::CONTROLLABLE_MEDIA
    }

    fn property_schema(&self) -> PropertySchema {
        PropertySchema::builder()
            .path(
                "local_file",
                "Local File",
                PathStyle::FileOpen,
                "Media Files (*.mp4 *.mkv *.mov *.webm *.flv *.ts *.mp3 *.m4a *.aac *.wav *.ogg *.flac);;All Files (*.*)",
                "",
            )
            .tooltip("Path to a local audio or video media file.")
            .bool("looping", "Loop")
            .tooltip("Automatically restart playback from the beginning upon reaching the end.")
            .int_slider(
                "speed_percent",
                "Speed",
                i64::from(MIN_SPEED_PERCENT),
                i64::from(MAX_SPEED_PERCENT),
                1,
            )
            .suffix("%")
            .tooltip("Playback speed as a percentage of real-time (1%–200%).")
            .bool(
                "restart_on_activate",
                "Restart playback when source becomes active",
            )
            .tooltip("Rewind and start playback whenever this source becomes visible.")
            .bool("close_when_inactive", "Close file when inactive")
            .tooltip("Stop playback and release frame buffers while this source is hidden.")
            .build()
    }

    fn default_settings(&self) -> Settings {
        let mut settings = Settings::new();
        settings.set_default_str("local_file", "");
        settings.set_default_bool("looping", false);
        settings.set_default_i64("speed_percent", i64::from(DEFAULT_SPEED_PERCENT));
        settings.set_default_bool("restart_on_activate", true);
        settings.set_default_bool("close_when_inactive", false);
        settings
    }

    fn apply_settings(&mut self, settings: &Settings) {
        let local_file = if settings.contains_key("local_file") {
            settings.get_string("local_file")
        } else {
            String::new()
        };
        let looping = if settings.contains_key("looping") {
            settings.get_bool("looping")
        } else {
            false
        };
        let speed_percent = if settings.contains_key("speed_percent") {
            settings
                .get_i64("speed_percent")
                .clamp(i64::from(MIN_SPEED_PERCENT), i64::from(MAX_SPEED_PERCENT)) as u32
        } else {
            DEFAULT_SPEED_PERCENT
        };
        let restart_on_activate = if settings.contains_key("restart_on_activate") {
            settings.get_bool("restart_on_activate")
        } else {
            true
        };
        let close_when_inactive = if settings.contains_key("close_when_inactive") {
            settings.get_bool("close_when_inactive")
        } else {
            false
        };

        let file_changed = local_file != self.local_file;
        self.local_file = local_file;
        self.looping = looping;
        self.speed_percent = speed_percent;
        self.restart_on_activate = restart_on_activate;
        self.close_when_inactive = close_when_inactive;

        if file_changed {
            self.external_frame = None;
            self.audio_stream = None;
            self.pending_audio.clear();
            self.cursor_ms = 0;
            self.cursor_frac_ms = 0.0;
            self.duration_ms = 0;
            if self.local_file.is_empty() {
                self.has_media = false;
                self.audio_only = false;
                self.state = MediaState::None;
                self.closed_by_inactivity = false;
                self.preview_frame = None;
                self.last_preview_key = None;
            } else {
                self.has_media = true;
                self.audio_only = is_audio_only_extension(Path::new(&self.local_file));
                self.closed_by_inactivity = !self.showing && self.close_when_inactive;
                if self.closed_by_inactivity {
                    self.state = MediaState::Stopped;
                    self.preview_frame = None;
                    self.last_preview_key = None;
                } else {
                    self.try_open_audio_stream();
                    self.state = MediaState::Playing;
                    if self.audio_only {
                        self.preview_frame = None;
                        self.last_preview_key = None;
                    } else {
                        self.render_preview_frame();
                    }
                }
            }
        }
    }

    fn tick(&mut self, dt_sec: f32) {
        if !dt_sec.is_finite() || dt_sec <= 0.0 {
            return;
        }
        if !self.has_media || self.closed_by_inactivity || self.state != MediaState::Playing {
            return;
        }

        if let Some(stream) = &mut self.audio_stream {
            let (packet, reached_end) =
                stream.produce_audio(f64::from(dt_sec), self.speed_percent, self.looping);
            if let Some(pkt) = packet {
                self.pending_audio.push(pkt);
            }
            if stream.duration_ms > 0 && self.duration_ms == 0 {
                self.duration_ms = stream.duration_ms;
            }
            if reached_end {
                if self.duration_ms > 0 {
                    self.cursor_frac_ms = self.duration_ms as f64;
                    self.cursor_ms = self.duration_ms;
                } else {
                    self.cursor_frac_ms = stream.cursor_ms_f64();
                    self.cursor_ms = self.cursor_frac_ms.round() as u64;
                    self.duration_ms = self.cursor_ms;
                }
                self.state = MediaState::Ended;
            } else {
                let raw_ms = stream.cursor_ms_f64();
                if self.duration_ms > 0 && self.looping {
                    let dur = self.duration_ms as f64;
                    self.cursor_frac_ms = raw_ms.rem_euclid(dur);
                    self.cursor_ms = (self.cursor_frac_ms.floor() as u64)
                        .min(self.duration_ms.saturating_sub(1));
                } else if self.duration_ms > 0 {
                    self.cursor_frac_ms = raw_ms.min(self.duration_ms as f64);
                    self.cursor_ms = (self.cursor_frac_ms.floor() as u64).min(self.duration_ms);
                } else {
                    self.cursor_frac_ms = raw_ms;
                    self.cursor_ms = raw_ms.floor() as u64;
                }
            }
        } else {
            let delta_ms = f64::from(dt_sec) * 1000.0 * (f64::from(self.speed_percent) / 100.0);
            self.cursor_frac_ms += delta_ms;

            if self.duration_ms > 0 {
                let dur = self.duration_ms as f64;
                if self.cursor_frac_ms >= dur {
                    if self.looping {
                        self.cursor_frac_ms = self.cursor_frac_ms.rem_euclid(dur);
                        self.cursor_ms = (self.cursor_frac_ms.floor() as u64)
                            .min(self.duration_ms.saturating_sub(1));
                    } else {
                        self.cursor_frac_ms = dur;
                        self.cursor_ms = self.duration_ms;
                        self.state = MediaState::Ended;
                    }
                } else {
                    self.cursor_ms = self.cursor_frac_ms.floor() as u64;
                }
            } else {
                self.cursor_ms = self.cursor_frac_ms.floor() as u64;
            }
        }

        if self.external_frame.is_none() && !self.audio_only {
            self.render_preview_frame();
        }
    }

    fn video_frame(&self) -> Option<&VideoFrameRgba> {
        if self.closed_by_inactivity {
            return None;
        }
        if let Some(ext) = self.external_frame.as_ref() {
            return Some(ext);
        }
        if self.audio_only {
            return None;
        }
        self.preview_frame.as_ref()
    }

    fn drain_audio(&mut self) -> Vec<SourceAudioPacket> {
        std::mem::take(&mut self.pending_audio)
    }

    fn set_showing(&mut self, showing: bool) {
        let was_showing = self.showing;
        self.showing = showing;
        if was_showing == showing || !self.has_media {
            return;
        }

        if showing {
            let was_closed = self.closed_by_inactivity;
            self.closed_by_inactivity = false;
            if was_closed && !self.local_file.is_empty() {
                self.try_open_audio_stream();
            }
            if self.restart_on_activate {
                self.restart();
            } else if was_closed {
                self.play();
            }
        } else if self.close_when_inactive {
            self.closed_by_inactivity = true;
            self.state = MediaState::Stopped;
            self.cursor_ms = 0;
            self.cursor_frac_ms = 0.0;
            self.preview_frame = None;
            self.last_preview_key = None;
            self.external_frame = None;
            self.audio_stream = None;
            self.pending_audio.clear();
        }
    }

    fn media_play(&mut self) {
        self.play();
    }

    fn media_pause(&mut self) {
        self.pause();
    }

    fn media_restart(&mut self) {
        self.restart();
    }

    fn media_stop(&mut self) {
        self.stop();
    }

    fn media_seek_ms(&mut self, position_ms: u64) {
        self.seek_ms(position_ms);
    }

    fn media_duration_ms(&self) -> Option<u64> {
        self.has_media.then_some(self.duration_ms)
    }

    fn media_cursor_ms(&self) -> Option<u64> {
        self.has_media.then_some(self.cursor_ms)
    }

    fn media_is_playing(&self) -> bool {
        self.state == MediaState::Playing
    }
}

/// Renders a live studio preview frame depicting the playback state emblem and progress bar.
fn render_media_preview(width: u32, height: u32, state: MediaState, progress: f64) -> Vec<u8> {
    let w = width as usize;
    let h = height as usize;
    let mut data = vec![0u8; w * h * 4];

    // 1. Subtle vertical dark slate gradient backdrop.
    for y in 0..h {
        let t = if h > 1 {
            (y as f32) / ((h - 1) as f32)
        } else {
            0.0
        };
        let r = (24.0 - 10.0 * t) as u8;
        let g = (29.0 - 12.0 * t) as u8;
        let b = (40.0 - 16.0 * t) as u8;
        let row_start = y * w * 4;
        for x in 0..w {
            let idx = row_start + x * 4;
            data[idx] = r;
            data[idx + 1] = g;
            data[idx + 2] = b;
            data[idx + 3] = 255;
        }
    }

    // 2. Centered transport state emblem when dimensions are large enough.
    if w >= 12 && h >= 12 {
        draw_state_emblem(&mut data, w, h, state);
    }

    // 3. Bottom progress bar track, filled progress segment, and playhead knob.
    let margin_x = (w / 16).min(w / 4);
    let bar_x0 = margin_x;
    let bar_x1 = w.saturating_sub(margin_x);
    let bar_w = bar_x1.saturating_sub(bar_x0);

    if bar_w > 0 {
        let bar_h = (h / 18).max(1).min(h);
        let bar_y1 = h.saturating_sub((h / 14).min(h.saturating_sub(bar_h)));
        let bar_y0 = bar_y1.saturating_sub(bar_h);

        let fill_color = match state {
            MediaState::Playing => [56, 160, 255, 255],
            MediaState::Paused => [242, 184, 48, 255],
            MediaState::Stopped => [140, 148, 164, 255],
            MediaState::Ended => [76, 198, 148, 255],
            MediaState::Error => [230, 72, 72, 255],
            _ => [110, 120, 140, 255],
        };
        let track_color = [52, 58, 74, 255];
        let filled_w = ((progress.clamp(0.0, 1.0) * bar_w as f64).round() as usize).min(bar_w);

        for y in bar_y0..bar_y1 {
            for dx in 0..bar_w {
                let color = if dx < filled_w {
                    fill_color
                } else {
                    track_color
                };
                set_pixel(&mut data, w, bar_x0 + dx, y, color);
            }
        }

        // Crisp white playhead indicator at the progress edge.
        let head_x = (bar_x0 + filled_w).min(bar_x1.saturating_sub(1));
        let head_half = (bar_h / 3).max(1);
        let hx0 = head_x.saturating_sub(head_half).max(bar_x0);
        let hx1 = (head_x + head_half + 1).min(bar_x1);
        for y in bar_y0..bar_y1 {
            for x in hx0..hx1 {
                set_pixel(&mut data, w, x, y, [255, 255, 255, 255]);
            }
        }
    }

    data
}

fn draw_state_emblem(data: &mut [u8], w: usize, h: usize, state: MediaState) {
    let size = (w.min(h) / 5).max(6);
    let cx = w / 2;
    let cy = (h * 45) / 100;
    let half = size / 2;
    let x0 = cx.saturating_sub(half);
    let y0 = cy.saturating_sub(half);

    match state {
        MediaState::Playing => {
            // Right-pointing play triangle.
            let color = [96, 214, 134, 255];
            for dy in 0..size {
                let y = y0 + dy;
                if y >= h {
                    continue;
                }
                let dist_from_mid = dy.abs_diff(half);
                let span = size.saturating_sub(dist_from_mid * 2);
                for dx in 0..span {
                    let x = x0 + dx;
                    if x < w {
                        set_pixel(data, w, x, y, color);
                    }
                }
            }
        }
        MediaState::Paused => {
            // Two vertical pause bars.
            let color = [242, 184, 48, 255];
            let bar_w = (size / 3).max(2);
            let right_x0 = x0 + size.saturating_sub(bar_w);
            for dy in 0..size {
                let y = y0 + dy;
                if y >= h {
                    continue;
                }
                for dx in 0..bar_w {
                    if x0 + dx < w {
                        set_pixel(data, w, x0 + dx, y, color);
                    }
                    if right_x0 + dx < w {
                        set_pixel(data, w, right_x0 + dx, y, color);
                    }
                }
            }
        }
        MediaState::Stopped => {
            // Solid stop square.
            let color = [196, 92, 92, 255];
            for dy in 0..size {
                let y = y0 + dy;
                if y >= h {
                    continue;
                }
                for dx in 0..size {
                    let x = x0 + dx;
                    if x < w {
                        set_pixel(data, w, x, y, color);
                    }
                }
            }
        }
        _ => {
            // Hollow outline square for Ended / Opening / Buffering / Error.
            let color = [132, 174, 224, 255];
            let border = (size / 6).max(1);
            for dy in 0..size {
                let y = y0 + dy;
                if y >= h {
                    continue;
                }
                for dx in 0..size {
                    let x = x0 + dx;
                    if x < w
                        && (dx < border
                            || dy < border
                            || dx >= size - border
                            || dy >= size - border)
                    {
                        set_pixel(data, w, x, y, color);
                    }
                }
            }
        }
    }
}

#[inline]
fn set_pixel(data: &mut [u8], width: usize, x: usize, y: usize, rgba: [u8; 4]) {
    let idx = (y * width + x) * 4;
    data[idx..idx + 4].copy_from_slice(&rgba);
}

#[cfg(test)]
mod tests {
    use std::f64::consts::TAU;
    use std::sync::atomic::{AtomicU64, Ordering};

    use robs_core::properties::{NumberStyle, PropertyKind};

    use super::*;

    fn unique_temp_file(name: &str) -> PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        std::env::temp_dir().join(format!("robs_media_{pid}_{id}_{name}"))
    }

    /// Writes a standard uncompressed 16-bit PCM WAV file containing a deterministic sine wave.
    fn write_test_wav(path: &Path, sample_rate: u32, channels: u16, frames: usize, freq_hz: f64) {
        let bits_per_sample: u16 = 16;
        let block_align = channels * (bits_per_sample / 8);
        let byte_rate = sample_rate * u32::from(block_align);
        let data_bytes = (frames * usize::from(block_align)) as u32;
        let riff_size = 36u32 + data_bytes;

        let mut buf = Vec::with_capacity((44 + data_bytes) as usize);
        buf.extend_from_slice(b"RIFF");
        buf.extend_from_slice(&riff_size.to_le_bytes());
        buf.extend_from_slice(b"WAVE");
        buf.extend_from_slice(b"fmt ");
        buf.extend_from_slice(&16u32.to_le_bytes()); // PCM fmt chunk size
        buf.extend_from_slice(&1u16.to_le_bytes()); // AudioFormat = 1 (PCM)
        buf.extend_from_slice(&channels.to_le_bytes());
        buf.extend_from_slice(&sample_rate.to_le_bytes());
        buf.extend_from_slice(&byte_rate.to_le_bytes());
        buf.extend_from_slice(&block_align.to_le_bytes());
        buf.extend_from_slice(&bits_per_sample.to_le_bytes());
        buf.extend_from_slice(b"data");
        buf.extend_from_slice(&data_bytes.to_le_bytes());

        for i in 0..frames {
            let phase = TAU * freq_hz * (i as f64) / f64::from(sample_rate);
            let sample = (phase.sin() * 0.5 * f64::from(i16::MAX)) as i16;
            for _ in 0..channels {
                buf.extend_from_slice(&sample.to_le_bytes());
            }
        }
        std::fs::write(path, &buf).expect("write test WAV");
    }

    #[test]
    fn defaults_caps_and_property_schema() {
        let src = MediaSource::new();
        assert_eq!(src.type_id(), "media_source");
        assert_eq!(src.display_name(), "Media Source");
        assert_eq!(
            src.caps(),
            SourceCaps::VIDEO | SourceCaps::AUDIO | SourceCaps::CONTROLLABLE_MEDIA
        );
        assert_eq!(MediaSource::descriptor().caps, src.caps());
        assert_eq!(src.state(), MediaState::None);
        assert_eq!(src.duration_ms(), 0);
        assert_eq!(src.cursor_ms(), 0);
        assert_eq!(src.local_file(), "");
        assert!(!src.looping());
        assert_eq!(src.speed_percent(), 100);
        assert!(src.restart_on_activate());
        assert!(!src.close_when_inactive());
        assert!(src.video_frame().is_none());

        let defaults = src.default_settings();
        assert_eq!(defaults.get_str("local_file"), "");
        assert!(!defaults.get_bool("looping"));
        assert_eq!(defaults.get_i64("speed_percent"), 100);
        assert!(defaults.get_bool("restart_on_activate"));
        assert!(!defaults.get_bool("close_when_inactive"));

        let schema = src.property_schema();
        assert!(matches!(
            schema.find("local_file").expect("local_file").kind,
            PropertyKind::Path {
                style: PathStyle::FileOpen,
                ..
            }
        ));
        assert_eq!(
            schema.find("speed_percent").expect("speed_percent").kind,
            PropertyKind::Int {
                min: 1,
                max: 200,
                step: 1,
                style: NumberStyle::Slider,
                suffix: Some("%".into()),
            }
        );
        assert!(schema.find("looping").is_some());
        assert!(schema.find("restart_on_activate").is_some());
        assert!(schema.find("close_when_inactive").is_some());
    }

    #[test]
    fn synthetic_timeline_playback_speed_looping_and_controls() {
        let mut src = MediaSource::new();
        src.load_synthetic_timeline(10_000, 160, 90);
        assert_eq!(src.state(), MediaState::Playing);
        assert_eq!(src.duration_ms(), 10_000);
        assert_eq!(src.cursor_ms(), 0);

        let frame_start = src.video_frame().expect("preview frame").clone();
        assert!(frame_start.is_valid());
        assert_eq!(frame_start.width, 160);
        assert_eq!(frame_start.height, 90);

        // Advance 2.5 seconds at 100% speed -> 2500 ms.
        src.tick(2.5);
        assert_eq!(src.cursor_ms(), 2_500);
        assert_eq!(src.state(), MediaState::Playing);
        let frame_mid = src.video_frame().expect("preview frame").clone();
        assert!(frame_mid.generation > frame_start.generation);
        assert_ne!(
            frame_start.data, frame_mid.data,
            "progress bar visual should advance with cursor"
        );

        // Pause freezes cursor even across ticks.
        src.pause();
        assert_eq!(src.state(), MediaState::Paused);
        src.tick(5.0);
        assert_eq!(src.cursor_ms(), 2_500);

        // Increase speed to 200% and resume.
        let mut settings = src.default_settings();
        settings.set_i64("speed_percent", 200);
        src.apply_settings(&settings);
        assert_eq!(src.speed_percent(), 200);

        src.play();
        assert_eq!(src.state(), MediaState::Playing);
        src.tick(2.0); // 2s * 200% = 4000 ms -> 6500 ms.
        assert_eq!(src.cursor_ms(), 6_500);

        // Non-looping reaches Ended at duration_ms.
        src.tick(5.0);
        assert_eq!(src.cursor_ms(), 10_000);
        assert_eq!(src.state(), MediaState::Ended);

        // Play from Ended rewinds to 0 and resumes Playing.
        src.play();
        assert_eq!(src.state(), MediaState::Playing);
        assert_eq!(src.cursor_ms(), 0);

        // Enable looping and wrap past end.
        settings.set_bool("looping", true);
        settings.set_i64("speed_percent", 100);
        src.apply_settings(&settings);
        src.tick(12.5); // 12500 ms % 10000 ms = 2500 ms.
        assert_eq!(src.state(), MediaState::Playing);
        assert_eq!(src.cursor_ms(), 2_500);

        // Seek clamps to duration_ms and stop resets cursor to 0.
        src.seek_ms(99_999);
        assert_eq!(src.cursor_ms(), 10_000);
        src.stop();
        assert_eq!(src.state(), MediaState::Stopped);
        assert_eq!(src.cursor_ms(), 0);

        // Restart transitions Stopped -> Playing from 0.
        src.restart();
        assert_eq!(src.state(), MediaState::Playing);
        assert_eq!(src.cursor_ms(), 0);
    }

    #[test]
    fn seek_from_ended_transitions_to_paused() {
        let mut src = MediaSource::new();
        src.load_synthetic_timeline(4_000, 80, 45);
        src.tick(5.0);
        assert_eq!(src.state(), MediaState::Ended);
        assert_eq!(src.cursor_ms(), 4_000);

        src.seek_ms(1_500);
        assert_eq!(src.cursor_ms(), 1_500);
        assert_eq!(src.state(), MediaState::Paused);
    }

    #[test]
    fn showing_transitions_respect_restart_and_close_when_inactive() {
        let mut src = MediaSource::new();
        let mut settings = src.default_settings();
        settings.set_bool("restart_on_activate", true);
        settings.set_bool("close_when_inactive", true);
        src.apply_settings(&settings);

        src.load_synthetic_timeline(10_000, 64, 36);
        src.tick(3.0);
        assert_eq!(src.cursor_ms(), 3_000);
        assert!(src.video_frame().is_some());

        // Hiding with close_when_inactive stops and releases the preview frame.
        src.set_showing(false);
        assert_eq!(src.state(), MediaState::Stopped);
        assert_eq!(src.cursor_ms(), 0);
        assert!(src.video_frame().is_none());

        // Re-showing restarts playback and restores the preview frame.
        src.set_showing(true);
        assert_eq!(src.state(), MediaState::Playing);
        assert_eq!(src.cursor_ms(), 0);
        assert!(src.video_frame().is_some());
    }

    #[test]
    fn external_frame_overrides_preview_until_cleared() {
        let mut src = MediaSource::new();
        src.load_synthetic_timeline(5_000, 64, 36);

        let mut ext = VideoFrameRgba::new_zeroed(4, 4, 0);
        ext.data[0..4].copy_from_slice(&[11, 22, 33, 255]);
        src.set_external_frame(ext);

        let current = src.video_frame().expect("external frame");
        assert_eq!(current.width, 4);
        assert_eq!(current.pixel(0, 0), Some([11, 22, 33, 255]));

        src.clear_external_frame();
        let restored = src.video_frame().expect("restored preview frame");
        assert_eq!(restored.width, 4);
        assert_eq!(restored.height, 4);
    }

    #[test]
    fn local_file_setting_and_speed_clamping() {
        let mut src = MediaSource::new();
        let mut settings = Settings::new();
        settings.set_str("local_file", "/videos/demo.mp4");
        settings.set_i64("speed_percent", 500);
        src.apply_settings(&settings);

        assert_eq!(src.local_file(), "/videos/demo.mp4");
        assert_eq!(src.speed_percent(), MAX_SPEED_PERCENT);
        assert_eq!(src.state(), MediaState::Playing);
        assert!(src.video_frame().is_some());

        // Clearing local_file resets back to MediaState::None.
        settings.set_str("local_file", "");
        settings.set_i64("speed_percent", 0);
        src.apply_settings(&settings);
        assert_eq!(src.speed_percent(), MIN_SPEED_PERCENT);
        assert_eq!(src.state(), MediaState::None);
        assert!(src.video_frame().is_none());
    }

    #[test]
    fn symphonia_wav_decodes_real_pcm_audio_and_omits_video_placeholder() {
        let wav_path = unique_temp_file("tone.wav");
        // 0.5 second @ 48 kHz stereo = 24,000 frames.
        write_test_wav(&wav_path, 48_000, 2, 24_000, 440.0);

        let mut src = MediaSource::new();
        let mut settings = src.default_settings();
        settings.set_str("local_file", wav_path.to_string_lossy());
        src.apply_settings(&settings);

        assert!(src.is_audio_only());
        assert_eq!(src.duration_ms(), 500);
        assert_eq!(src.state(), MediaState::Playing);
        // CRITICAL: audio-only files must NOT synthesize an opaque placeholder box.
        assert!(src.video_frame().is_none());

        // Tick 100 ms -> ~4800 stereo f32 frames with real non-zero sine samples.
        src.tick(0.1);
        let packets = src.drain_audio();
        assert_eq!(packets.len(), 1);
        let pkt = &packets[0];
        assert!(pkt.is_valid());
        assert_eq!(pkt.sample_rate, 48_000);
        assert_eq!(pkt.layout, SpeakerLayout::Stereo);
        assert_eq!(pkt.frames, 4_800);
        assert_eq!(pkt.timestamp_ns, 0);
        let peak = pkt.planes[0]
            .iter()
            .fold(0.0f32, |acc, &s| acc.max(s.abs()));
        assert!(
            peak > 0.45 && peak <= 0.55,
            "expected ~0.5 amplitude sine wave, got peak={peak}"
        );
        assert!(src.video_frame().is_none());

        // Pause halts audio generation.
        src.pause();
        src.tick(0.1);
        assert!(src.drain_audio().is_empty());

        // Seek to 250 ms and resume at 200% speed -> finishes remaining 250 ms in 0.15 s wall time.
        src.seek_ms(250);
        assert_eq!(src.cursor_ms(), 250);
        settings.set_i64("speed_percent", 200);
        src.apply_settings(&settings);
        src.play();
        src.tick(0.2);
        let packets2 = src.drain_audio();
        assert!(!packets2.is_empty());
        assert!(packets2[0].is_valid());
        assert_eq!(src.state(), MediaState::Ended);

        // Looping wraps seamlessly past EOF and keeps emitting audio.
        settings.set_bool("looping", true);
        settings.set_i64("speed_percent", 100);
        src.apply_settings(&settings);
        src.restart();
        src.tick(0.75); // 750 ms > 500 ms duration -> wraps back into file.
        assert_eq!(src.state(), MediaState::Playing);
        let loop_packets = src.drain_audio();
        assert_eq!(loop_packets.len(), 1);
        assert_eq!(loop_packets[0].frames, 36_000);
        assert!(loop_packets[0].is_valid());
        assert!(src.cursor_ms() >= 200 && src.cursor_ms() <= 300);

        let _ = std::fs::remove_file(&wav_path);
    }

    #[test]
    fn audio_only_missing_or_corrupt_files_never_panic_or_render_placeholder() {
        let mut src = MediaSource::new();
        let mut settings = src.default_settings();

        for ext in ["mp3", "m4a", "wav", "flac", "ogg", "aac"] {
            settings.set_str("local_file", format!("/nonexistent/musica.{ext}"));
            src.apply_settings(&settings);
            assert!(src.is_audio_only(), "expected audio_only for .{ext}");
            assert!(
                src.video_frame().is_none(),
                "audio-only .{ext} must not return a video frame"
            );
            src.tick(0.05);
            assert!(src.drain_audio().is_empty());
        }

        // Corrupt audio file on disk must also be handled gracefully without panicking.
        let corrupt = unique_temp_file("corrupt.wav");
        std::fs::write(&corrupt, b"not a valid riff wav payload").expect("write corrupt wav");
        settings.set_str("local_file", corrupt.to_string_lossy());
        src.apply_settings(&settings);
        assert!(src.is_audio_only());
        assert!(src.video_frame().is_none());
        src.tick(0.1);
        assert!(src.drain_audio().is_empty());
        let _ = std::fs::remove_file(&corrupt);
    }

    #[test]
    fn source_runtime_transport_methods_drive_media_source() {
        let mut src = MediaSource::new();
        let rt: &mut dyn SourceRuntime = &mut src;
        assert_eq!(rt.media_duration_ms(), None);
        assert_eq!(rt.media_cursor_ms(), None);
        assert!(!rt.media_is_playing());
        assert_eq!(rt.media_slide_status(), None);

        src.load_synthetic_timeline(6_000, 64, 36);
        let rt: &mut dyn SourceRuntime = &mut src;
        assert_eq!(rt.media_duration_ms(), Some(6_000));
        assert_eq!(rt.media_cursor_ms(), Some(0));
        assert!(rt.media_is_playing());

        rt.tick(1.5);
        assert_eq!(rt.media_cursor_ms(), Some(1_500));

        rt.media_pause();
        assert!(!rt.media_is_playing());
        rt.tick(2.0);
        assert_eq!(rt.media_cursor_ms(), Some(1_500));

        rt.media_seek_ms(3_000);
        assert_eq!(rt.media_cursor_ms(), Some(3_000));

        rt.media_play();
        assert!(rt.media_is_playing());
        rt.tick(0.5);
        assert_eq!(rt.media_cursor_ms(), Some(3_500));

        rt.media_stop();
        assert!(!rt.media_is_playing());
        assert_eq!(rt.media_cursor_ms(), Some(0));

        rt.media_restart();
        assert!(rt.media_is_playing());
        assert_eq!(rt.media_cursor_ms(), Some(0));
    }
}
