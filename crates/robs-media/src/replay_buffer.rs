//! Clean-room GOP-aligned circular Replay Buffer.
//!
//! Continuously caches recent encoded video and audio packets in a bounded [`VecDeque`] while
//! guaranteeing two strict invariants:
//! 1. Whenever non-empty, the buffer **always begins on a video keyframe** (IDR), so saved
//!    replays decode cleanly from frame 0 without visual corruption.
//! 2. Eviction removes entire Groups of Pictures (from the front keyframe up to, but not
//!    including, the next video keyframe) whenever duration exceeds `max_time_secs` OR total
//!    cached bytes exceed `max_size_mb`, while always preserving at least 2 keyframes once
//!    at least 2 keyframes have been buffered.

use std::collections::{HashMap, VecDeque};
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::error::{MediaError, MediaResult};
use crate::mp4_mux::{HybridMp4Config, HybridMp4Muxer, Mp4FinalStats};
use crate::packet::{EncoderPacket, PacketKind};

/// Retention limits for [`ReplayBuffer`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplayBufferConfig {
    /// Maximum replay duration to retain, in seconds (`0` disables the time cap).
    pub max_time_secs: u32,
    /// Maximum memory footprint to retain, in mebibytes (`0` disables the byte cap).
    pub max_size_mb: u32,
}

impl Default for ReplayBufferConfig {
    fn default() -> Self {
        Self {
            max_time_secs: 15,
            max_size_mb: 500,
        }
    }
}

/// GOP-aligned circular buffer of recent [`EncoderPacket`]s with one-shot Hybrid MP4 saving.
#[derive(Clone, Debug)]
pub struct ReplayBuffer {
    config: ReplayBufferConfig,
    packets: VecDeque<EncoderPacket>,
    total_bytes: usize,
    keyframe_count: usize,
    duration_usec: i64,
}

impl ReplayBuffer {
    /// Creates a new empty [`ReplayBuffer`] with the specified `config`.
    pub fn new(config: ReplayBufferConfig) -> Self {
        Self {
            config,
            packets: VecDeque::new(),
            total_bytes: 0,
            keyframe_count: 0,
            duration_usec: 0,
        }
    }

    /// Creates a new empty [`ReplayBuffer`] with the default configuration (15 s, 500 MB).
    pub fn with_default_config() -> Self {
        Self::new(ReplayBufferConfig::default())
    }

    /// Returns the active [`ReplayBufferConfig`].
    pub fn config(&self) -> &ReplayBufferConfig {
        &self.config
    }

    /// Updates the retention configuration and immediately purges excess GOPs if needed.
    pub fn set_config(&mut self, config: ReplayBufferConfig) {
        self.config = config;
        self.purge_oldest_gops();
    }

    /// Appends an encoded packet to the circular buffer and purges oldest GOPs as needed.
    ///
    /// Leading packets arriving before the very first video keyframe are discarded so the buffer
    /// strictly satisfies the invariant of always starting on a video keyframe.
    pub fn push(&mut self, pkt: EncoderPacket) {
        let is_video_kf = pkt.kind == PacketKind::Video && pkt.keyframe;

        // Guarantee the buffer always starts on a video keyframe.
        if self.packets.is_empty() && !is_video_kf {
            return;
        }

        self.total_bytes = self.total_bytes.saturating_add(pkt.size());
        if is_video_kf {
            self.keyframe_count += 1;
        }
        self.packets.push_back(pkt);
        self.recompute_duration();
        self.purge_oldest_gops();
    }

    /// Convenience alias for [`Self::push`].
    pub fn push_packet(&mut self, pkt: EncoderPacket) {
        self.push(pkt);
    }

    /// Evicts complete oldest GOPs while duration exceeds `max_time_secs` or memory exceeds
    /// `max_size_mb`, always preserving at least 2 keyframes and keeping a video keyframe at front.
    fn purge_oldest_gops(&mut self) {
        let max_time_usec: i64 = (self.config.max_time_secs as i64).saturating_mul(1_000_000);
        let max_bytes: usize = (self.config.max_size_mb as usize).saturating_mul(1024 * 1024);

        while self.keyframe_count > 2 {
            let exceeds_time = max_time_usec > 0 && self.duration_usec > max_time_usec;
            let exceeds_bytes = max_bytes > 0 && self.total_bytes > max_bytes;
            if !exceeds_time && !exceeds_bytes {
                break;
            }

            // Pop the leading video keyframe of the oldest GOP.
            if let Some(front) = self.packets.pop_front() {
                self.total_bytes = self.total_bytes.saturating_sub(front.size());
                if front.kind == PacketKind::Video && front.keyframe {
                    self.keyframe_count = self.keyframe_count.saturating_sub(1);
                }
            }

            // Pop all remaining packets belonging to that GOP until the next video keyframe.
            while let Some(front) = self.packets.front() {
                if front.kind == PacketKind::Video && front.keyframe {
                    break;
                }
                if let Some(evicted) = self.packets.pop_front() {
                    self.total_bytes = self.total_bytes.saturating_sub(evicted.size());
                }
            }

            self.recompute_duration();
        }
    }

    /// Recomputes cached duration in microseconds from the front packet to the newest packet.
    fn recompute_duration(&mut self) {
        let first_usec = self
            .packets
            .iter()
            .find(|p| p.kind == PacketKind::Video)
            .map(|p| p.dts_usec);
        let last_usec = self
            .packets
            .iter()
            .rev()
            .find(|p| p.kind == PacketKind::Video)
            .map(|p| p.dts_usec);

        self.duration_usec = match (first_usec, last_usec) {
            (Some(first), Some(last)) => last.saturating_sub(first).max(0),
            _ => 0,
        };
    }

    /// Snapshots all buffered packets with rebased timestamps sorted stably by `dts_usec`.
    ///
    /// - Video packets are rebased relative to the first video packet's PTS (preserving each
    ///   frame's `pts - dts` composition time offset) and first video `dts_usec`.
    /// - Audio packets on each track are rebased relative to that track's first audio packet DTS
    ///   and `dts_usec`.
    pub fn snapshot_rebased(&self) -> Vec<EncoderPacket> {
        if self.packets.is_empty() {
            return Vec::new();
        }

        // First video packet establishes the video PTS & dts_usec baseline.
        let first_video = self
            .packets
            .iter()
            .find(|p| p.kind == PacketKind::Video);

        let (video_pts_offset, video_dts_usec_offset) = match first_video {
            Some(v) => (v.pts, v.dts_usec),
            None => (0, 0),
        };

        // Per-track first audio packet establishes each audio track's DTS & dts_usec baseline.
        let mut audio_offsets: HashMap<usize, (i64, i64)> = HashMap::new();
        for pkt in &self.packets {
            if pkt.kind == PacketKind::Audio {
                audio_offsets
                    .entry(pkt.track_idx)
                    .or_insert((pkt.dts, pkt.dts_usec));
            }
        }

        let mut rebased: Vec<EncoderPacket> = Vec::with_capacity(self.packets.len());
        for pkt in &self.packets {
            let shifted = match pkt.kind {
                PacketKind::Video => pkt.with_rebased_timestamps(
                    video_pts_offset,
                    video_pts_offset,
                    video_dts_usec_offset,
                ),
                PacketKind::Audio => {
                    let (a_dts_off, a_usec_off) = audio_offsets
                        .get(&pkt.track_idx)
                        .copied()
                        .unwrap_or((0, 0));
                    pkt.with_rebased_timestamps(a_dts_off, a_dts_off, a_usec_off)
                }
            };
            rebased.push(shifted);
        }

        rebased.sort_by_key(|p| p.dts_usec);
        rebased
    }

    /// Muxes the rebased replay snapshot into a finalized Hybrid MP4/MOV file at `path`.
    pub fn save_to_mp4(
        &self,
        path: &Path,
        mp4_cfg: HybridMp4Config,
    ) -> MediaResult<Mp4FinalStats> {
        let snapshot = self.snapshot_rebased();
        if snapshot.is_empty() {
            return Err(MediaError::Muxer(
                "cannot save replay buffer: buffer is empty".into(),
            ));
        }

        let mut muxer = HybridMp4Muxer::create(path, mp4_cfg)?;
        for pkt in &snapshot {
            muxer.write_packet(pkt)?;
        }
        muxer.finalize()
    }

    /// Returns the total number of packets currently buffered.
    pub fn packet_count(&self) -> usize {
        self.packets.len()
    }

    /// Returns the total payload size in bytes currently buffered.
    pub fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    /// Returns the number of video keyframes currently buffered.
    pub fn keyframe_count(&self) -> usize {
        self.keyframe_count
    }

    /// Returns the buffered replay duration in seconds.
    pub fn duration_secs(&self) -> f64 {
        self.duration_usec as f64 / 1_000_000.0
    }

    /// Returns the buffered replay duration in microseconds.
    pub fn duration_usec(&self) -> i64 {
        self.duration_usec
    }

    /// Returns `true` if no packets are currently buffered.
    pub fn is_empty(&self) -> bool {
        self.packets.is_empty()
    }

    /// Clears all buffered packets and resets accounting counters to zero.
    pub fn clear(&mut self) {
        self.packets.clear();
        self.total_bytes = 0;
        self.keyframe_count = 0;
        self.duration_usec = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mp4_mux::{Mp4AudioTrackConfig, Mp4Flavor, Mp4VideoTrackConfig};
    use crate::packet::{AudioCodec, NalPriority, VideoCodec};
    use std::fs;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};

    static REPLAY_TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_replay_path(label: &str) -> std::path::PathBuf {
        let id = REPLAY_TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "robs_replay_test_{}_{}_{}.mp4",
            label,
            std::process::id(),
            id
        ))
    }

    fn make_video(frame_idx: i64, cts_frames: i64, keyframe: bool, size: usize) -> EncoderPacket {
        let dts_usec = frame_idx * 1_000_000 / 30;
        EncoderPacket {
            data: Arc::from(vec![0x55u8; size].into_boxed_slice()),
            kind: PacketKind::Video,
            track_idx: 0,
            pts: frame_idx + cts_frames,
            dts: frame_idx,
            timebase_num: 1,
            timebase_den: 30,
            dts_usec,
            sys_dts_usec: dts_usec,
            keyframe,
            priority: if keyframe { NalPriority::Highest } else { NalPriority::High },
            drop_priority: if keyframe { NalPriority::Highest } else { NalPriority::Low },
        }
    }

    fn make_audio(track_idx: usize, sample_pos: i64, size: usize) -> EncoderPacket {
        let dts_usec = sample_pos * 1_000_000 / 48_000;
        EncoderPacket {
            data: Arc::from(vec![0xAAu8; size].into_boxed_slice()),
            kind: PacketKind::Audio,
            track_idx,
            pts: sample_pos,
            dts: sample_pos,
            timebase_num: 1,
            timebase_den: 48_000,
            dts_usec,
            sys_dts_usec: dts_usec,
            keyframe: true,
            priority: NalPriority::Highest,
            drop_priority: NalPriority::Highest,
        }
    }

    #[test]
    fn default_config_matches_obs_defaults() {
        let cfg = ReplayBufferConfig::default();
        assert_eq!(cfg.max_time_secs, 15);
        assert_eq!(cfg.max_size_mb, 500);
    }

    #[test]
    fn drops_leading_non_keyframes_until_first_keyframe() {
        let mut rb = ReplayBuffer::with_default_config();
        rb.push(make_audio(0, 0, 128));
        rb.push(make_video(0, 0, false, 256));
        assert!(rb.is_empty());
        assert_eq!(rb.packet_count(), 0);
        assert_eq!(rb.total_bytes(), 0);

        rb.push(make_video(1, 0, true, 512));
        assert_eq!(rb.packet_count(), 1);
        assert_eq!(rb.keyframe_count(), 1);
        assert_eq!(rb.total_bytes(), 512);
    }

    #[test]
    fn gop_aligned_time_eviction_preserves_front_keyframe_and_min_two_keyframes() {
        let mut rb = ReplayBuffer::new(ReplayBufferConfig {
            max_time_secs: 4,
            max_size_mb: 500,
        });

        // Push 5 GOPs of 2 seconds each (60 frames per GOP at 30 fps) + interleaved audio
        for gop in 0..5i64 {
            for f in 0..60i64 {
                let frame = gop * 60 + f;
                rb.push(make_video(frame, 0, f == 0, 100));
                if f % 2 == 0 {
                    let audio_sample = frame * 48_000 / 30;
                    rb.push(make_audio(0, audio_sample, 50));
                }
            }
            // Invariant: front packet is ALWAYS a video keyframe!
            let front = rb.packets.front().unwrap();
            assert_eq!(front.kind, PacketKind::Video);
            assert!(front.keyframe);
        }

        // Total pushed = 10s, max_time_secs = 4s -> oldest GOPs evicted, >= 2 keyframes kept
        assert!(rb.keyframe_count() >= 2);
        assert!(rb.duration_secs() <= 4.1);
        let front = rb.packets.front().unwrap();
        assert_eq!(front.kind, PacketKind::Video);
        assert!(front.keyframe);
        assert!(front.dts_usec >= 4_000_000, "oldest GOPs should have been evicted");

        // Even with a tiny max_time_secs (1s < 2s GOP), at least 2 keyframes are preserved!
        rb.set_config(ReplayBufferConfig {
            max_time_secs: 1,
            max_size_mb: 500,
        });
        assert_eq!(rb.keyframe_count(), 2);
        let front = rb.packets.front().unwrap();
        assert_eq!(front.kind, PacketKind::Video);
        assert!(front.keyframe);
    }

    #[test]
    fn gop_aligned_size_eviction_respects_max_size_mb() {
        let mut rb = ReplayBuffer::new(ReplayBufferConfig {
            max_time_secs: 300,
            max_size_mb: 1, // 1 MiB cap
        });

        // Push 4 GOPs, each ~450 KB (total ~1.8 MiB > 1 MiB)
        for gop in 0..4i64 {
            let base = gop * 30;
            rb.push(make_video(base, 0, true, 300_000));
            rb.push(make_video(base + 1, 0, false, 150_000));
        }

        // At least 1 GOP evicted; remaining <= 1 MiB with >= 2 keyframes and front == keyframe
        assert!(rb.total_bytes() <= 1024 * 1024);
        assert_eq!(rb.keyframe_count(), 2);
        let front = rb.packets.front().unwrap();
        assert_eq!(front.kind, PacketKind::Video);
        assert!(front.keyframe);
    }

    #[test]
    fn snapshot_rebased_shifts_video_pts_and_per_track_audio_dts_and_sorts() {
        let mut rb = ReplayBuffer::with_default_config();

        // Start stream at t = 120 seconds (frame 3600 at 30 fps)
        let base_frame = 3600i64;
        rb.push(make_video(base_frame, 1, true, 64)); // pts = 3601, dts = 3600 (cts = +1)
        rb.push(make_audio(0, 5_760_000, 32)); // track 0 at 120.0s
        rb.push(make_audio(1, 5_761_024, 32)); // track 1 slightly later
        rb.push(make_video(base_frame + 1, -1, false, 64)); // pts = 3600, dts = 3601 (cts = -1)
        rb.push(make_audio(0, 5_761_024, 32));
        rb.push(make_audio(1, 5_762_048, 32));

        let snap = rb.snapshot_rebased();
        assert_eq!(snap.len(), 6);

        // Verify sorted non-decreasing by dts_usec
        for w in snap.windows(2) {
            assert!(w[0].dts_usec <= w[1].dts_usec);
        }

        // First video packet has pts == 0, dts == -1 (preserving original cts = +1), dts_usec == 0
        let v_pkts: Vec<&EncoderPacket> =
            snap.iter().filter(|p| p.kind == PacketKind::Video).collect();
        assert_eq!(v_pkts[0].pts, 0);
        assert_eq!(v_pkts[0].dts, -1);
        assert_eq!(v_pkts[0].pts - v_pkts[0].dts, 1);
        assert_eq!(v_pkts[0].dts_usec, 0);
        assert_eq!(v_pkts[1].pts - v_pkts[1].dts, -1);

        // Track 0 audio starts at dts == 0, second packet at dts == 1024
        let a0: Vec<&EncoderPacket> = snap
            .iter()
            .filter(|p| p.kind == PacketKind::Audio && p.track_idx == 0)
            .collect();
        assert_eq!(a0[0].dts, 0);
        assert_eq!(a0[1].dts, 1024);

        // Track 1 audio independently rebased to start at dts == 0, second at 1024
        let a1: Vec<&EncoderPacket> = snap
            .iter()
            .filter(|p| p.kind == PacketKind::Audio && p.track_idx == 1)
            .collect();
        assert_eq!(a1[0].dts, 0);
        assert_eq!(a1[1].dts, 1024);
    }

    #[test]
    fn save_to_mp4_produces_valid_finalized_hybrid_mp4() {
        let mut rb = ReplayBuffer::with_default_config();

        // Empty replay buffer fails cleanly
        let empty_path = temp_replay_path("empty");
        let cfg = HybridMp4Config {
            flavor: Mp4Flavor::HybridMp4,
            video: Some(Mp4VideoTrackConfig {
                width: 1280,
                height: 720,
                fps_num: 30,
                fps_den: 1,
                codec: VideoCodec::H264,
                extra_data: vec![0x01, 0x64, 0x00, 0x1F, 0xFF, 0xE0, 0x00],
            }),
            audio_tracks: vec![Mp4AudioTrackConfig {
                sample_rate: 48_000,
                channels: 2,
                codec: AudioCodec::Aac,
                extra_data: vec![0x11, 0x90],
            }],
            creation_time_mac_secs: 3_800_000_000,
            split_max_bytes: None,
            split_max_duration_secs: None,
        };
        assert!(rb.save_to_mp4(&empty_path, cfg.clone()).is_err());

        // Populate 2 GOPs starting at 30 seconds
        for gop in 0..2i64 {
            for f in 0..30i64 {
                let frame = 900 + gop * 30 + f;
                rb.push(make_video(frame, 0, f == 0, 200));
                if f % 3 == 0 {
                    rb.push(make_audio(0, frame * 48_000 / 30, 64));
                }
            }
        }

        let path = temp_replay_path("saved");
        let stats = rb.save_to_mp4(&path, cfg).unwrap();
        assert!(stats.soft_remuxed);
        assert_eq!(stats.fragments_written, 2);
        assert_eq!(stats.packets_written as usize, rb.packet_count());

        let file_bytes = fs::read(&path).unwrap();
        assert_eq!(&file_bytes[4..8], b"ftyp");
        assert_eq!(&file_bytes[8..12], b"isom");
        assert_eq!(&file_bytes[32..36], b"mdat");

        rb.clear();
        assert!(rb.is_empty());
        assert_eq!(rb.total_bytes(), 0);
        assert_eq!(rb.keyframe_count(), 0);
        assert_eq!(rb.duration_usec(), 0);

        let _ = fs::remove_file(&path);
    }
}
