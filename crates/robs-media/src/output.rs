//! Output session lifecycle management with drift-free monotonic timers and
//! RAII zero-leak cleanup.
//!
//! Specifically addresses two long-standing broadcast reliability pitfalls:
//! - **Timer drift** (OBS #14268): [`MonotonicTimer`] computes elapsed recording
//!   and streaming time directly from [`std::time::Instant`] minus cumulative
//!   paused duration instead of incrementing a counter on a periodic UI timer.
//! - **Session teardown leaks** (OBS #13446): [`RecordingSession`] and
//!   [`OutputManager`] strictly own their muxers, packet interleavers, file
//!   handles, and RTMP sockets with deterministic [`Drop`] finalization so
//!   repeated start/stop cycles leak zero resources.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::error::{MediaError, MediaResult};
use crate::flv_mux::FlvMuxer;
use crate::interleaver::PacketInterleaver;
use crate::mp4_mux::{HybridMp4Config, HybridMp4Muxer, Mp4FinalStats};
use crate::packet::{EncoderPacket, PacketKind};
use crate::replay_buffer::{ReplayBuffer, ReplayBufferConfig};
use crate::rtmp::{RtmpClient, RtmpConfig, RtmpStats};

/// Drift-free monotonic session timer with accurate pause compensation.
///
/// Computes `elapsed()` directly from `Instant::now() - started_at - total_paused`
/// so elapsed time never drifts regardless of scheduler jitter or frame drops.
#[derive(Clone, Debug, Default)]
pub struct MonotonicTimer {
    started_at: Option<Instant>,
    paused_at: Option<Instant>,
    total_paused: Duration,
}

impl MonotonicTimer {
    /// Creates an idle (stopped) timer with zero elapsed time.
    pub fn new() -> Self {
        Self::default()
    }

    /// Starts (or restarts) the timer at the current monotonic instant.
    pub fn start(&mut self) {
        self.start_at(Instant::now());
    }

    /// Starts (or restarts) the timer at an explicit monotonic instant `now`.
    pub fn start_at(&mut self, now: Instant) {
        self.started_at = Some(now);
        self.paused_at = None;
        self.total_paused = Duration::ZERO;
    }

    /// Pauses the timer at the current monotonic instant. No-op if not running
    /// or already paused.
    pub fn pause(&mut self) {
        self.pause_at(Instant::now());
    }

    /// Pauses the timer at an explicit monotonic instant `now`.
    pub fn pause_at(&mut self, now: Instant) {
        if self.started_at.is_some() && self.paused_at.is_none() {
            self.paused_at = Some(now);
        }
    }

    /// Resumes a paused timer at the current monotonic instant, accumulating
    /// the paused interval into `total_paused`.
    pub fn resume(&mut self) {
        self.resume_at(Instant::now());
    }

    /// Resumes a paused timer at an explicit monotonic instant `now`.
    pub fn resume_at(&mut self, now: Instant) {
        if let Some(paused) = self.paused_at.take() {
            self.total_paused += now.saturating_duration_since(paused);
        }
    }

    /// Stops the timer at the current monotonic instant, returning the final
    /// elapsed active duration.
    pub fn stop(&mut self) -> Duration {
        self.stop_at(Instant::now())
    }

    /// Stops the timer at an explicit monotonic instant `now`, returning the
    /// final elapsed active duration.
    pub fn stop_at(&mut self, now: Instant) -> Duration {
        let final_elapsed = self.elapsed_at(now);
        self.started_at = None;
        self.paused_at = None;
        self.total_paused = Duration::ZERO;
        final_elapsed
    }

    /// Returns `true` if the timer has been started (whether running or paused).
    pub fn is_active(&self) -> bool {
        self.started_at.is_some()
    }

    /// Returns `true` if the timer is currently paused.
    pub fn is_paused(&self) -> bool {
        self.paused_at.is_some()
    }

    /// Returns the total active (non-paused) elapsed duration as of now.
    pub fn elapsed(&self) -> Duration {
        self.elapsed_at(Instant::now())
    }

    /// Returns the total active (non-paused) elapsed duration at instant `now`.
    pub fn elapsed_at(&self, now: Instant) -> Duration {
        let Some(started) = self.started_at else {
            return Duration::ZERO;
        };
        let end = self.paused_at.unwrap_or(now);
        end.saturating_duration_since(started)
            .saturating_sub(self.total_paused)
    }

    /// Formats the current elapsed duration as `HH:MM:SS`.
    pub fn format_hms(&self) -> String {
        Self::format_duration_hms(self.elapsed())
    }

    /// Formats an arbitrary [`Duration`] as `HH:MM:SS`.
    pub fn format_duration_hms(duration: Duration) -> String {
        let total_secs = duration.as_secs();
        let hours = total_secs / 3600;
        let minutes = (total_secs % 3600) / 60;
        let seconds = total_secs % 60;
        format!("{hours:02}:{minutes:02}:{seconds:02}")
    }
}

/// Real-time telemetry snapshot for an active recording or streaming output.
#[derive(Clone, Debug, Default)]
pub struct OutputStats {
    /// Whether the output is currently active.
    pub active: bool,
    /// Whether the output is currently paused.
    pub paused: bool,
    /// Active (non-paused) elapsed duration in whole seconds.
    pub elapsed_secs: u64,
    /// Total frames/packets processed.
    pub total_frames: u64,
    /// Total frames dropped due to congestion or backpressure.
    pub dropped_frames: u64,
    /// Cumulative encoded bytes written or transmitted.
    pub total_bytes: u64,
    /// Average bitrate in kilobits per second over the active duration.
    pub bitrate_kbps: f64,
    /// Normalized congestion indicator in `0.0..=1.0`.
    pub congestion: f32,
}

/// Summary returned when a [`RecordingSession`] stops cleanly.
#[derive(Clone, Debug)]
pub struct RecordingSummary {
    /// Filesystem path of the finalized recording.
    pub output_path: PathBuf,
    /// Active (non-paused) duration of the recording.
    pub duration: Duration,
    /// Total packets muxed into the container.
    pub total_frames: u64,
    /// Total encoded packet payload bytes written.
    pub total_bytes: u64,
    /// Named chapter markers recorded with their active timestamps.
    pub chapters: Vec<(String, Duration)>,
    /// Final Hybrid MP4 statistics when recording to MP4/MOV.
    pub mp4_stats: Option<Mp4FinalStats>,
}

/// Underlying container muxer owned by a [`RecordingSession`].
enum RecordingMuxer {
    Mp4(HybridMp4Muxer),
    Flv(FlvMuxer),
}

/// RAII recording session owning a container muxer, packet interleaver, and
/// drift-free [`MonotonicTimer`].
///
/// Calling [`RecordingSession::stop`] flushes all interleaved packets, finalizes
/// the container atomically, and returns a [`RecordingSummary`]. Dropping the
/// session without calling `stop` also flushes and finalizes best-effort so no
/// file handles or buffers ever leak.
pub struct RecordingSession {
    muxer: Option<RecordingMuxer>,
    interleaver: PacketInterleaver,
    timer: MonotonicTimer,
    output_path: PathBuf,
    paused: bool,
    total_frames: u64,
    total_bytes: u64,
    chapters: Vec<(String, Duration)>,
}

impl RecordingSession {
    /// Starts a new crash-resilient Hybrid Fragmented MP4/MOV recording session.
    pub fn start_mp4(path: impl Into<PathBuf>, cfg: HybridMp4Config) -> MediaResult<Self> {
        let output_path = path.into();
        let video_tracks = usize::from(cfg.video.is_some());
        let audio_tracks = cfg.audio_tracks.len();
        let muxer = HybridMp4Muxer::create(&output_path, cfg)?;
        let mut timer = MonotonicTimer::new();
        timer.start();

        Ok(Self {
            muxer: Some(RecordingMuxer::Mp4(muxer)),
            interleaver: PacketInterleaver::new(video_tracks, audio_tracks),
            timer,
            output_path,
            paused: false,
            total_frames: 0,
            total_bytes: 0,
            chapters: Vec::new(),
        })
    }

    /// Starts a new Flash Video (FLV) recording session.
    pub fn start_flv(
        path: impl Into<PathBuf>,
        has_video: bool,
        has_audio: bool,
    ) -> MediaResult<Self> {
        let output_path = path.into();
        let muxer = FlvMuxer::create(&output_path, has_video, has_audio)?;
        let mut timer = MonotonicTimer::new();
        timer.start();

        Ok(Self {
            muxer: Some(RecordingMuxer::Flv(muxer)),
            interleaver: PacketInterleaver::new(usize::from(has_video), usize::from(has_audio)),
            timer,
            output_path,
            paused: false,
            total_frames: 0,
            total_bytes: 0,
            chapters: Vec::new(),
        })
    }

    /// Feeds an encoded audio or video packet into the session's interleaver
    /// and writes any DTS-ready packets to the underlying muxer.
    ///
    /// Packets received while paused are silently discarded.
    pub fn push_packet(&mut self, pkt: EncoderPacket) -> MediaResult<()> {
        if self.paused {
            return Ok(());
        }
        let ready = self.interleaver.push(pkt);
        self.write_packets(ready)
    }

    /// Pauses recording and freezes the monotonic timer.
    pub fn pause(&mut self) {
        if !self.paused {
            self.paused = true;
            self.timer.pause();
        }
    }

    /// Resumes recording and unfreezes the monotonic timer without drift.
    pub fn resume(&mut self) {
        if self.paused {
            self.paused = false;
            self.timer.resume();
        }
    }

    /// Adds a named chapter marker at the current active recording timestamp.
    pub fn add_chapter(&mut self, name: impl Into<String>) {
        let title = name.into();
        let ts = self.timer.elapsed();
        if let Some(RecordingMuxer::Mp4(mp4)) = &mut self.muxer {
            mp4.add_chapter(title.clone(), ts.as_micros().min(i64::MAX as u128) as i64);
        }
        self.chapters.push((title, ts));
    }

    /// Returns a real-time [`OutputStats`] snapshot for this recording.
    pub fn stats(&self) -> OutputStats {
        let elapsed = self.timer.elapsed();
        let secs = elapsed.as_secs_f64();
        let bitrate_kbps = if secs > 0.0 {
            (self.total_bytes as f64 * 8.0) / (secs * 1000.0)
        } else {
            0.0
        };
        OutputStats {
            active: self.muxer.is_some(),
            paused: self.paused,
            elapsed_secs: elapsed.as_secs(),
            total_frames: self.total_frames,
            dropped_frames: 0,
            total_bytes: self.total_bytes,
            bitrate_kbps,
            congestion: 0.0,
        }
    }

    /// Path of the output recording file.
    pub fn output_path(&self) -> &Path {
        &self.output_path
    }

    /// Returns `true` if the recording is currently paused.
    pub fn is_paused(&self) -> bool {
        self.paused
    }

    /// Active (non-paused) elapsed recording duration.
    pub fn elapsed(&self) -> Duration {
        self.timer.elapsed()
    }

    /// Flushes remaining interleaved packets, finalizes the container muxer,
    /// releases all file handles, and returns a [`RecordingSummary`].
    pub fn stop(mut self) -> MediaResult<RecordingSummary> {
        let remaining = self.interleaver.flush();
        self.write_packets(remaining)?;

        let duration = self.timer.stop();
        let mp4_stats = match self.muxer.take() {
            Some(RecordingMuxer::Mp4(mp4)) => Some(mp4.finalize()?),
            Some(RecordingMuxer::Flv(flv)) => {
                flv.finalize()?;
                None
            }
            None => None,
        };

        Ok(RecordingSummary {
            output_path: self.output_path.clone(),
            duration,
            total_frames: self.total_frames,
            total_bytes: self.total_bytes,
            chapters: std::mem::take(&mut self.chapters),
            mp4_stats,
        })
    }

    fn write_packets(&mut self, packets: Vec<EncoderPacket>) -> MediaResult<()> {
        let Some(muxer) = &mut self.muxer else {
            return Err(MediaError::Muxer(
                "recording session muxer has already been finalized".to_owned(),
            ));
        };

        for pkt in packets {
            let pkt_len = pkt.data.len() as u64;
            match muxer {
                RecordingMuxer::Mp4(mp4) => mp4.write_packet(&pkt)?,
                RecordingMuxer::Flv(flv) => flv.write_packet(&pkt)?,
            }
            self.total_frames += 1;
            self.total_bytes += pkt_len;
        }
        Ok(())
    }
}

impl Drop for RecordingSession {
    fn drop(&mut self) {
        if let Some(mut muxer) = self.muxer.take() {
            let remaining = self.interleaver.flush();
            for pkt in remaining {
                match &mut muxer {
                    RecordingMuxer::Mp4(mp4) => {
                        let _ = mp4.write_packet(&pkt);
                    }
                    RecordingMuxer::Flv(flv) => {
                        let _ = flv.write_packet(&pkt);
                    }
                }
            }
            match muxer {
                RecordingMuxer::Mp4(mp4) => {
                    let _ = mp4.finalize();
                }
                RecordingMuxer::Flv(flv) => {
                    let _ = flv.finalize();
                }
            }
        }
        let _ = self.timer.stop();
    }
}

/// High-level coordinator owning concurrent recording, RTMP streaming, and
/// Replay Buffer outputs with RAII lifecycle guarantees.
pub struct OutputManager {
    recording: Option<RecordingSession>,
    streaming: Option<RtmpClient>,
    stream_timer: MonotonicTimer,
    replay_buffer: Option<ReplayBuffer>,
}

impl Default for OutputManager {
    fn default() -> Self {
        Self::new()
    }
}

impl OutputManager {
    /// Creates an idle [`OutputManager`] with no active outputs.
    pub fn new() -> Self {
        Self {
            recording: None,
            streaming: None,
            stream_timer: MonotonicTimer::new(),
            replay_buffer: None,
        }
    }

    /// Starts a Hybrid MP4/MOV recording if no recording is currently active.
    pub fn start_recording_mp4(
        &mut self,
        path: impl Into<PathBuf>,
        cfg: HybridMp4Config,
    ) -> MediaResult<()> {
        if self.recording.is_some() {
            return Err(output_state_err("recording is already active"));
        }
        self.recording = Some(RecordingSession::start_mp4(path, cfg)?);
        Ok(())
    }

    /// Starts an FLV recording if no recording is currently active.
    pub fn start_recording_flv(
        &mut self,
        path: impl Into<PathBuf>,
        has_video: bool,
        has_audio: bool,
    ) -> MediaResult<()> {
        if self.recording.is_some() {
            return Err(output_state_err("recording is already active"));
        }
        self.recording = Some(RecordingSession::start_flv(path, has_video, has_audio)?);
        Ok(())
    }

    /// Pauses the active recording session.
    pub fn pause_recording(&mut self) -> MediaResult<()> {
        let rec = self
            .recording
            .as_mut()
            .ok_or_else(|| output_state_err("no active recording to pause"))?;
        rec.pause();
        Ok(())
    }

    /// Resumes the active recording session.
    pub fn resume_recording(&mut self) -> MediaResult<()> {
        let rec = self
            .recording
            .as_mut()
            .ok_or_else(|| output_state_err("no active recording to resume"))?;
        rec.resume();
        Ok(())
    }

    /// Inserts a named chapter marker into the active recording session.
    pub fn add_recording_chapter(&mut self, name: impl Into<String>) -> MediaResult<()> {
        let rec = self
            .recording
            .as_mut()
            .ok_or_else(|| output_state_err("no active recording for chapter marker"))?;
        rec.add_chapter(name);
        Ok(())
    }

    /// Stops and finalizes the active recording session.
    pub fn stop_recording(&mut self) -> MediaResult<RecordingSummary> {
        let rec = self
            .recording
            .take()
            .ok_or_else(|| output_state_err("no active recording to stop"))?;
        rec.stop()
    }

    /// Connects and starts an RTMP streaming session.
    pub fn start_streaming(&mut self, cfg: &RtmpConfig) -> MediaResult<()> {
        if self.streaming.is_some() {
            return Err(output_state_err("streaming is already active"));
        }
        let client = RtmpClient::connect(cfg)?;
        self.stream_timer.start();
        self.streaming = Some(client);
        Ok(())
    }

    /// Stops the active RTMP streaming session and returns its final stats.
    pub fn stop_streaming(&mut self) -> MediaResult<RtmpStats> {
        let mut client = self
            .streaming
            .take()
            .ok_or_else(|| output_state_err("no active streaming session to stop"))?;
        let stats = client.stats();
        client.close()?;
        let _ = self.stream_timer.stop();
        Ok(stats)
    }

    /// Enables the in-memory Replay Buffer with the given configuration.
    pub fn start_replay_buffer(&mut self, cfg: ReplayBufferConfig) -> MediaResult<()> {
        if self.replay_buffer.is_some() {
            return Err(output_state_err("replay buffer is already active"));
        }
        self.replay_buffer = Some(ReplayBuffer::new(cfg));
        Ok(())
    }

    /// Disables and drops the in-memory Replay Buffer.
    pub fn stop_replay_buffer(&mut self) {
        self.replay_buffer = None;
    }

    /// Fans out an encoded packet to all active outputs (recording, streaming,
    /// and replay buffer).
    pub fn push_packet(&mut self, pkt: EncoderPacket) -> MediaResult<()> {
        if let Some(rb) = &mut self.replay_buffer {
            rb.push_packet(pkt.clone());
        }
        if let Some(client) = &mut self.streaming {
            match pkt.kind {
                PacketKind::Video => client.send_video_packet(&pkt)?,
                PacketKind::Audio => client.send_audio_packet(&pkt)?,
            }
        }
        if let Some(rec) = &mut self.recording {
            rec.push_packet(pkt)?;
        }
        Ok(())
    }

    /// Returns telemetry for the active recording, or default inactive stats.
    pub fn recording_stats(&self) -> OutputStats {
        self.recording
            .as_ref()
            .map(RecordingSession::stats)
            .unwrap_or_default()
    }

    /// Returns telemetry for the active RTMP stream, or default inactive stats.
    pub fn streaming_stats(&self) -> OutputStats {
        let Some(client) = &self.streaming else {
            return OutputStats::default();
        };
        let rs = client.stats();
        let elapsed = self.stream_timer.elapsed();
        let secs = elapsed.as_secs_f64();
        let bitrate_kbps = if secs > 0.0 {
            (rs.total_bytes_sent as f64 * 8.0) / (secs * 1000.0)
        } else {
            0.0
        };
        OutputStats {
            active: rs.connected,
            paused: false,
            elapsed_secs: elapsed.as_secs(),
            total_frames: rs.video_packets_sent + rs.audio_packets_sent,
            dropped_frames: rs.dropped_frames,
            total_bytes: rs.total_bytes_sent,
            bitrate_kbps,
            congestion: rs.congestion,
        }
    }

    /// Returns `true` if a recording session is active.
    pub fn is_recording(&self) -> bool {
        self.recording.is_some()
    }

    /// Returns `true` if an RTMP streaming session is active.
    pub fn is_streaming(&self) -> bool {
        self.streaming.is_some()
    }

    /// Returns `true` if the Replay Buffer is active.
    pub fn is_replay_buffer_active(&self) -> bool {
        self.replay_buffer.is_some()
    }

    /// Cleanly stops all active outputs (recording, streaming, replay buffer).
    pub fn shutdown(&mut self) {
        if let Some(rec) = self.recording.take() {
            let _ = rec.stop();
        }
        if let Some(mut client) = self.streaming.take() {
            let _ = client.close();
        }
        let _ = self.stream_timer.stop();
        self.replay_buffer = None;
    }
}

impl Drop for OutputManager {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn output_state_err(msg: impl Into<String>) -> MediaError {
    MediaError::InvalidConfig(msg.into())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::mp4_mux::{Mp4AudioTrackConfig, Mp4Flavor, Mp4VideoTrackConfig};
    use crate::packet::{AudioCodec, NalPriority, VideoCodec};

    #[test]
    fn monotonic_timer_pause_compensation_and_zero_drift() {
        let mut timer = MonotonicTimer::new();
        assert!(!timer.is_active());
        assert_eq!(timer.elapsed(), Duration::ZERO);
        assert_eq!(timer.format_hms(), "00:00:00");

        let t0 = Instant::now();
        timer.start_at(t0);
        assert!(timer.is_active());
        assert!(!timer.is_paused());

        // 10s running -> elapsed == 10s
        let t1 = t0 + Duration::from_secs(10);
        assert_eq!(timer.elapsed_at(t1), Duration::from_secs(10));

        // Pause for 25s -> elapsed stays frozen at 10s
        timer.pause_at(t1);
        assert!(timer.is_paused());
        assert_eq!(
            timer.elapsed_at(t1 + Duration::from_secs(12)),
            Duration::from_secs(10)
        );
        let t2 = t1 + Duration::from_secs(25);
        timer.resume_at(t2);
        assert!(!timer.is_paused());

        // Run another 3665s (1h 1m 5s) -> total active == 3675s (01:01:15)
        let t3 = t2 + Duration::from_secs(3665);
        assert_eq!(timer.elapsed_at(t3), Duration::from_secs(3675));
        assert_eq!(
            MonotonicTimer::format_duration_hms(timer.elapsed_at(t3)),
            "01:01:15"
        );

        // Second pause of 100s then stop -> exact active duration preserved
        timer.pause_at(t3);
        let t4 = t3 + Duration::from_secs(100);
        assert_eq!(timer.stop_at(t4), Duration::from_secs(3675));
        assert!(!timer.is_active());
        assert_eq!(timer.elapsed_at(t4), Duration::ZERO);
    }

    #[test]
    fn repeated_50x_recording_session_start_stop_cycles() {
        let base_dir = std::env::temp_dir().join(format!(
            "robs_media_output_cycle_test_{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&base_dir).expect("create temp test dir");

        for cycle in 0..50u32 {
            let path = base_dir.join(format!("cycle_{cycle:02}.mp4"));
            let cfg = HybridMp4Config {
                flavor: Mp4Flavor::HybridMp4,
                video: Some(Mp4VideoTrackConfig {
                    codec: VideoCodec::H264,
                    width: 1280,
                    height: 720,
                    fps_num: 30,
                    fps_den: 1,
                    extra_data: vec![0x01, 0x64, 0x00, 0x1F, 0xFF, 0xE1, 0x00, 0x00, 0x01, 0x00, 0x00],
                }),
                audio_tracks: vec![Mp4AudioTrackConfig {
                    codec: AudioCodec::Aac,
                    sample_rate: 48_000,
                    channels: 2,
                    extra_data: vec![0x11, 0x90],
                }],
                creation_time_mac_secs: 0,
                split_max_bytes: None,
                split_max_duration_secs: None,
            };

            let mut session = RecordingSession::start_mp4(&path, cfg)
                .expect("start_mp4 must succeed on every cycle");

            // Push a keyframe + P-frame + audio frame.
            let v0 = EncoderPacket {
                kind: PacketKind::Video,
                data: Arc::from([0x00, 0x00, 0x00, 0x04, 0x65, 0x88, 0x80, 0x40]),
                pts: 0,
                dts: 0,
                timebase_num: 1,
                timebase_den: 1_000_000,
                dts_usec: 0,
                sys_dts_usec: 0,
                keyframe: true,
                priority: NalPriority::Highest,
                drop_priority: NalPriority::Highest,
                track_idx: 0,
            };
            let a0 = EncoderPacket {
                kind: PacketKind::Audio,
                data: Arc::from([0x21, 0x10, 0x04, 0x60]),
                pts: 10_000,
                dts: 10_000,
                timebase_num: 1,
                timebase_den: 1_000_000,
                dts_usec: 10_000,
                sys_dts_usec: 10_000,
                keyframe: true,
                priority: NalPriority::Highest,
                drop_priority: NalPriority::Highest,
                track_idx: 0,
            };
            let v1 = EncoderPacket {
                kind: PacketKind::Video,
                data: Arc::from([0x00, 0x00, 0x00, 0x04, 0x41, 0x9A, 0x12, 0x34]),
                pts: 33_333,
                dts: 33_333,
                timebase_num: 1,
                timebase_den: 1_000_000,
                dts_usec: 33_333,
                sys_dts_usec: 33_333,
                keyframe: false,
                priority: NalPriority::High,
                drop_priority: NalPriority::High,
                track_idx: 0,
            };

            session.push_packet(v0).expect("push v0");
            session.add_chapter(format!("Chapter {cycle}"));
            session.pause();
            assert!(session.is_paused());
            // Packet pushed while paused must be ignored.
            session.push_packet(a0.clone()).expect("ignored while paused");
            session.resume();
            session.push_packet(a0).expect("push a0");
            session.push_packet(v1).expect("push v1");

            let summary = session.stop().expect("stop must finalize cleanly");
            assert_eq!(summary.total_frames, 3);
            assert_eq!(summary.chapters.len(), 1);
            assert!(summary.mp4_stats.is_some());
            assert!(path.exists(), "output file must exist after stop");

            // File handle MUST already be closed so immediate removal succeeds on Windows!
            std::fs::remove_file(&path)
                .expect("file handle must be released with zero leaks on stop");
        }

        let _ = std::fs::remove_dir_all(&base_dir);
    }
}
