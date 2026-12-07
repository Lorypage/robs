//! Cross-track timestamp packet interleaver with keyframe gating and startup
//! synchronization.
//!
//! [`PacketInterleaver`] merges packets from arbitrary video and audio tracks
//! into a single monotonically ordered stream by decode timestamp (`dts_usec`),
//! dropping pre-keyframe video packets, aligning initial timestamps cleanly to
//! zero, preserving negative-PTS priming audio frames, and emitting packets
//! only once opposing tracks have advanced past them.

use std::cmp::Ordering;
use std::collections::VecDeque;

use crate::packet::{EncoderPacket, PacketKind};

/// Per-track synchronization state maintained by [`PacketInterleaver`].
#[derive(Clone, Debug, Default)]
struct TrackState {
    /// For video tracks: whether the first keyframe has been received.
    /// Always `true` for audio tracks once the first packet arrives.
    received_keyframe: bool,
    /// Whether at least one accepted packet has been observed on this track.
    seen: bool,
    /// Base tick offset subtracted from `pts` and `dts` after startup sync.
    tick_offset: i64,
    /// Highest `dts_usec` observed on this track (raw before sync, rebased after sync).
    highest_dts_usec: Option<i64>,
    /// `dts_usec` of the very first accepted packet on this track (raw).
    first_raw_dts_usec: Option<i64>,
}

/// Interleaves video and audio [`EncoderPacket`]s from multiple tracks into a
/// single timestamp-ordered stream.
///
/// # Behavior
///
/// 1. **Keyframe gate**: Initial non-keyframe video packets on each video track
///    are dropped until that track's first keyframe arrives.
/// 2. **Startup sync**: Once every configured video and audio track has received
///    packets and every audio track has reached `highest_dts_usec >= first_video_dts_usec`,
///    per-track PTS/DTS tick offsets and a shared microsecond base are computed
///    so output timestamps start cleanly at `0` (while preserving negative-PTS
///    priming audio packets with `pts <= 0`).
/// 3. **Sorted insertion**: Packets are ordered by ascending `dts_usec`, breaking
///    ties with [`PacketKind::Video`] before [`PacketKind::Audio`], then by
///    ascending `track_idx`.
/// 4. **Safe emission**: [`push`](Self::push) emits all queued packets whose
///    `dts_usec` is strictly less than the highest timestamp of opposing tracks.
#[derive(Clone, Debug)]
pub struct PacketInterleaver {
    num_video_tracks: usize,
    num_audio_tracks: usize,
    video_tracks: Vec<TrackState>,
    audio_tracks: Vec<TrackState>,
    started: bool,
    base_dts_usec: i64,
    queue: VecDeque<EncoderPacket>,
}

impl PacketInterleaver {
    /// Creates a new interleaver configured for `video_tracks` video tracks and
    /// `audio_tracks` audio tracks.
    #[must_use]
    pub fn new(video_tracks: usize, audio_tracks: usize) -> Self {
        Self {
            num_video_tracks: video_tracks,
            num_audio_tracks: audio_tracks,
            video_tracks: vec![TrackState::default(); video_tracks],
            audio_tracks: vec![TrackState::default(); audio_tracks],
            started: false,
            base_dts_usec: 0,
            queue: VecDeque::new(),
        }
    }

    /// Returns the configured number of video tracks.
    #[must_use]
    pub fn num_video_tracks(&self) -> usize {
        self.num_video_tracks
    }

    /// Returns the configured number of audio tracks.
    #[must_use]
    pub fn num_audio_tracks(&self) -> usize {
        self.num_audio_tracks
    }

    /// Returns `true` once startup synchronization has completed and output
    /// offsets have been locked.
    #[must_use]
    pub fn is_started(&self) -> bool {
        self.started
    }

    /// Returns the number of packets currently buffered awaiting opposing tracks.
    #[must_use]
    pub fn queued_len(&self) -> usize {
        self.queue.len()
    }

    /// Resets all track state, offsets, and buffered packets so the interleaver
    /// can be reused for a fresh streaming or recording session.
    pub fn reset(&mut self) {
        for track in &mut self.video_tracks {
            *track = TrackState::default();
        }
        for track in &mut self.audio_tracks {
            *track = TrackState::default();
        }
        self.started = false;
        self.base_dts_usec = 0;
        self.queue.clear();
    }

    /// Pushes a newly encoded packet into the interleaver and returns all
    /// streamable packets that can now be emitted in monotonic timestamp order.
    pub fn push(&mut self, packet: EncoderPacket) -> Vec<EncoderPacket> {
        // Validate track index and enforce per-track video keyframe gate.
        match packet.kind {
            PacketKind::Video => {
                let Some(track) = self.video_tracks.get_mut(packet.track_idx) else {
                    return Vec::new();
                };
                if !track.received_keyframe {
                    if !packet.keyframe {
                        return Vec::new();
                    }
                    track.received_keyframe = true;
                }
            }
            PacketKind::Audio => {
                if packet.track_idx >= self.num_audio_tracks {
                    return Vec::new();
                }
            }
        }

        if !self.started {
            self.record_raw_packet(&packet);
            self.insert_sorted(packet);
            if self.can_start() {
                self.initialize_offsets();
            } else {
                return Vec::new();
            }
        } else {
            let rebased = self.rebase_packet(&packet);
            self.update_rebased_high_water(&rebased);
            self.insert_sorted(rebased);
        }

        self.drain_streamable()
    }

    /// Drains all remaining buffered packets in sorted order during a clean stop.
    pub fn flush(&mut self) -> Vec<EncoderPacket> {
        self.queue.drain(..).collect()
    }

    /// Updates raw high-water and first-seen timestamps while waiting for startup sync.
    fn record_raw_packet(&mut self, packet: &EncoderPacket) {
        let track = match packet.kind {
            PacketKind::Video => &mut self.video_tracks[packet.track_idx],
            PacketKind::Audio => &mut self.audio_tracks[packet.track_idx],
        };
        if !track.seen {
            track.seen = true;
            track.first_raw_dts_usec = Some(packet.dts_usec);
        }
        track.highest_dts_usec = Some(match track.highest_dts_usec {
            Some(prev) => prev.max(packet.dts_usec),
            None => packet.dts_usec,
        });
    }

    /// Returns `true` when all configured tracks have received packets and every
    /// audio track has reached at least the first video keyframe timestamp.
    fn can_start(&self) -> bool {
        if self.num_video_tracks == 0 && self.num_audio_tracks == 0 {
            return false;
        }
        if self.video_tracks.iter().any(|t| !t.seen) {
            return false;
        }
        if self.audio_tracks.iter().any(|t| !t.seen) {
            return false;
        }

        if self.num_video_tracks > 0 && self.num_audio_tracks > 0 {
            let Some(first_video_dts) = self.first_video_dts_usec() else {
                return false;
            };
            // Wait until every audio track has reached at least the first video DTS.
            for audio in &self.audio_tracks {
                match audio.highest_dts_usec {
                    Some(highest) if highest >= first_video_dts => {}
                    _ => return false,
                }
            }
        }

        true
    }

    /// Returns the earliest initial video keyframe `dts_usec` across video tracks.
    fn first_video_dts_usec(&self) -> Option<i64> {
        self.video_tracks
            .iter()
            .filter_map(|t| t.first_raw_dts_usec)
            .min()
    }

    /// Computes per-track PTS/DTS tick offsets and the shared microsecond base,
    /// prunes premature pre-video audio packets (while preserving priming audio
    /// packets with `pts <= 0`), and rebases all buffered packets in place.
    fn initialize_offsets(&mut self) {
        let base_dts_usec = if self.num_video_tracks > 0 {
            self.first_video_dts_usec().unwrap_or(0)
        } else {
            self.audio_tracks
                .iter()
                .filter_map(|t| t.first_raw_dts_usec)
                .min()
                .unwrap_or(0)
        };
        self.base_dts_usec = base_dts_usec;

        // Compute video track tick offsets from each track's first buffered keyframe.
        for (v_idx, track) in self.video_tracks.iter_mut().enumerate() {
            if let Some(first_pkt) = self
                .queue
                .iter()
                .find(|p| p.kind == PacketKind::Video && p.track_idx == v_idx)
            {
                track.tick_offset = first_pkt.dts;
            }
        }

        // Compute audio track tick offsets from the first packet on each audio
        // track at or after `base_dts_usec`.
        for (a_idx, track) in self.audio_tracks.iter_mut().enumerate() {
            let sync_pkt = self
                .queue
                .iter()
                .find(|p| {
                    p.kind == PacketKind::Audio
                        && p.track_idx == a_idx
                        && p.dts_usec >= base_dts_usec
                })
                .or_else(|| {
                    self.queue
                        .iter()
                        .find(|p| p.kind == PacketKind::Audio && p.track_idx == a_idx)
                });

            if let Some(pkt) = sync_pkt {
                track.tick_offset = if pkt.pts <= 0 { 0 } else { pkt.dts };
            }
        }

        // Prune premature audio packets preceding `base_dts_usec`, while
        // preserving priming audio packets whose `pts <= 0` when the track's
        // sync point starts at 0.
        let old_queue = std::mem::take(&mut self.queue);
        for track in &mut self.video_tracks {
            track.highest_dts_usec = None;
        }
        for track in &mut self.audio_tracks {
            track.highest_dts_usec = None;
        }

        for pkt in old_queue {
            if pkt.kind == PacketKind::Audio && pkt.dts_usec < base_dts_usec {
                let tick_offset = self.audio_tracks[pkt.track_idx].tick_offset;
                let is_priming = tick_offset == 0 && pkt.pts <= 0;
                if !is_priming {
                    continue;
                }
            }
            let rebased = self.rebase_packet(&pkt);
            self.update_rebased_high_water(&rebased);
            self.insert_sorted(rebased);
        }

        self.started = true;
    }

    /// Rebases a packet using its track's locked tick offset and shared microsecond base.
    fn rebase_packet(&self, packet: &EncoderPacket) -> EncoderPacket {
        let tick_offset = match packet.kind {
            PacketKind::Video => self.video_tracks[packet.track_idx].tick_offset,
            PacketKind::Audio => self.audio_tracks[packet.track_idx].tick_offset,
        };
        packet.with_rebased_timestamps(tick_offset, tick_offset, self.base_dts_usec)
    }

    /// Updates a track's rebased high-water mark after rebasing a packet.
    fn update_rebased_high_water(&mut self, packet: &EncoderPacket) {
        let track = match packet.kind {
            PacketKind::Video => &mut self.video_tracks[packet.track_idx],
            PacketKind::Audio => &mut self.audio_tracks[packet.track_idx],
        };
        track.highest_dts_usec = Some(match track.highest_dts_usec {
            Some(prev) => prev.max(packet.dts_usec),
            None => packet.dts_usec,
        });
    }

    /// Inserts a packet into `self.queue` maintaining ascending `(dts_usec, kind, track_idx)`
    /// order while preserving FIFO order for ties.
    fn insert_sorted(&mut self, packet: EncoderPacket) {
        let mut idx = self.queue.len();
        while idx > 0 && packet_order(&packet, &self.queue[idx - 1]) == Ordering::Less {
            idx -= 1;
        }
        self.queue.insert(idx, packet);
    }

    /// Returns `true` if `packet` at the front of the queue is safe to emit.
    fn is_streamable(&self, packet: &EncoderPacket) -> bool {
        match packet.kind {
            PacketKind::Video => {
                // Must be strictly earlier than the highest timestamp of every audio track.
                for audio in &self.audio_tracks {
                    match audio.highest_dts_usec {
                        Some(highest) if packet.dts_usec < highest => {}
                        _ => return false,
                    }
                }
                // For multi-video setups, ensure other video tracks have reached at least this DTS.
                for (idx, video) in self.video_tracks.iter().enumerate() {
                    if idx == packet.track_idx {
                        continue;
                    }
                    match video.highest_dts_usec {
                        Some(highest) if packet.dts_usec <= highest => {}
                        _ => return false,
                    }
                }
                true
            }
            PacketKind::Audio => {
                // Must be strictly earlier than the highest timestamp of every video track.
                for video in &self.video_tracks {
                    match video.highest_dts_usec {
                        Some(highest) if packet.dts_usec < highest => {}
                        _ => return false,
                    }
                }
                // For multi-audio setups, ensure other audio tracks have reached at least this DTS.
                for (idx, audio) in self.audio_tracks.iter().enumerate() {
                    if idx == packet.track_idx {
                        continue;
                    }
                    match audio.highest_dts_usec {
                        Some(highest) if packet.dts_usec <= highest => {}
                        _ => return false,
                    }
                }
                true
            }
        }
    }

    /// Pops and returns all streamable packets from the front of the queue.
    fn drain_streamable(&mut self) -> Vec<EncoderPacket> {
        let mut out = Vec::new();
        while let Some(front) = self.queue.front() {
            if self.is_streamable(front) {
                if let Some(pkt) = self.queue.pop_front() {
                    out.push(pkt);
                }
            } else {
                break;
            }
        }
        out
    }
}

/// Comparator enforcing ascending `dts_usec`, with [`PacketKind::Video`] ordered
/// before [`PacketKind::Audio`] on ties, followed by ascending `track_idx`.
fn packet_order(a: &EncoderPacket, b: &EncoderPacket) -> Ordering {
    let kind_rank = |k: PacketKind| match k {
        PacketKind::Video => 0u8,
        PacketKind::Audio => 1u8,
    };

    a.dts_usec
        .cmp(&b.dts_usec)
        .then_with(|| kind_rank(a.kind).cmp(&kind_rank(b.kind)))
        .then_with(|| a.track_idx.cmp(&b.track_idx))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::packet::NalPriority;

    fn make_video(track_idx: usize, pts: i64, dts: i64, dts_usec: i64, keyframe: bool) -> EncoderPacket {
        EncoderPacket {
            data: Arc::from([0x65u8]),
            kind: PacketKind::Video,
            track_idx,
            pts,
            dts,
            timebase_num: 1,
            timebase_den: 30,
            dts_usec,
            sys_dts_usec: dts_usec,
            keyframe,
            priority: if keyframe {
                NalPriority::Highest
            } else {
                NalPriority::High
            },
            drop_priority: if keyframe {
                NalPriority::Highest
            } else {
                NalPriority::High
            },
        }
    }

    fn make_audio(track_idx: usize, pts: i64, dts_usec: i64) -> EncoderPacket {
        EncoderPacket {
            data: Arc::from([0xAAu8]),
            kind: PacketKind::Audio,
            track_idx,
            pts,
            dts: pts,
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
    fn keyframe_gate_drops_initial_non_keyframes() {
        let mut inter = PacketInterleaver::new(1, 0);
        assert!(inter.push(make_video(0, 0, 0, 0, false)).is_empty());
        assert!(inter.push(make_video(0, 1, 1, 33_333, false)).is_empty());
        assert!(!inter.is_started());
        assert_eq!(inter.queued_len(), 0);

        // First keyframe opens gate and rebases to 0.
        let out = inter.push(make_video(0, 2, 2, 66_666, true));
        assert!(inter.is_started());
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].pts, 0);
        assert_eq!(out[0].dts, 0);
        assert_eq!(out[0].dts_usec, 0);

        // Subsequent non-keyframe passes through with rebased timestamps.
        let out2 = inter.push(make_video(0, 3, 3, 99_999, false));
        assert_eq!(out2.len(), 1);
        assert_eq!(out2[0].pts, 1);
        assert_eq!(out2[0].dts, 1);
        assert_eq!(out2[0].dts_usec, 33_333);
    }

    #[test]
    fn startup_sync_rebases_and_prunes_premature_audio() {
        let mut inter = PacketInterleaver::new(1, 1);

        // Audio arrives before the first video keyframe.
        assert!(inter.push(make_audio(0, 0, 0)).is_empty());
        assert!(inter.push(make_audio(0, 1024, 21_333)).is_empty());
        assert!(inter.push(make_audio(0, 2048, 42_666)).is_empty());
        assert!(inter.push(make_audio(0, 3072, 64_000)).is_empty());
        assert!(inter.push(make_audio(0, 4096, 85_333)).is_empty());

        // Non-keyframe video dropped.
        assert!(inter.push(make_video(0, 1, 1, 33_333, false)).is_empty());
        assert!(!inter.is_started());

        // First keyframe arrives at 100_000 us with B-frame CTS offset (+2 ticks).
        assert!(inter.push(make_video(0, 5, 3, 100_000, true)).is_empty());
        // Still waiting because highest audio (85_333) < first video (100_000).
        assert!(!inter.is_started());

        // Audio reaches 106_666 >= 100_000 -> startup sync triggers!
        let emitted = inter.push(make_audio(0, 5120, 106_666));
        assert!(inter.is_started());
        // Video keyframe (rebased dts_usec = 0) < audio (rebased dts_usec = 6_666) emits immediately.
        assert_eq!(emitted.len(), 1);
        assert_eq!(emitted[0].kind, PacketKind::Video);
        assert_eq!(emitted[0].dts, 0);
        assert_eq!(emitted[0].pts, 2); // CTS offset preserved!
        assert_eq!(emitted[0].dts_usec, 0);

        // Next video frame arrives at 133_333 -> rebased 33_333 > audio 6_666 -> audio emits!
        let emitted2 = inter.push(make_video(0, 6, 4, 133_333, false));
        assert_eq!(emitted2.len(), 1);
        assert_eq!(emitted2[0].kind, PacketKind::Audio);
        assert_eq!(emitted2[0].pts, 0);
        assert_eq!(emitted2[0].dts, 0);
        assert_eq!(emitted2[0].dts_usec, 6_666);

        // Flush drains the remaining buffered video frame.
        let tail = inter.flush();
        assert_eq!(tail.len(), 1);
        assert_eq!(tail[0].kind, PacketKind::Video);
        assert_eq!(tail[0].dts_usec, 33_333);
        assert_eq!(inter.queued_len(), 0);
    }

    #[test]
    fn preserves_priming_audio_packets_with_non_positive_pts() {
        let mut inter = PacketInterleaver::new(1, 1);

        // Priming audio packet with pts = -1024 precedes video at t=0.
        assert!(inter.push(make_audio(0, -1024, -21_333)).is_empty());
        assert!(inter.push(make_video(0, 0, 0, 0, true)).is_empty());
        assert!(!inter.is_started());

        // Audio reaches t=0 -> startup sync triggers, priming packet is preserved!
        let out = inter.push(make_audio(0, 0, 0));
        assert!(inter.is_started());
        // Priming audio (-21_333 < video highest 0) emits immediately!
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].kind, PacketKind::Audio);
        assert_eq!(out[0].pts, -1024);
        assert_eq!(out[0].dts, -1024);
        assert_eq!(out[0].dts_usec, -21_333);

        // Next audio at 21_333 lets Video @ 0 emit (Video beats Audio on tie at 0).
        let out2 = inter.push(make_audio(0, 1024, 21_333));
        assert_eq!(out2.len(), 1);
        assert_eq!(out2[0].kind, PacketKind::Video);
        assert_eq!(out2[0].dts_usec, 0);

        // Next video at 33_333 lets Audio @ 0 and Audio @ 21_333 emit in order.
        let out3 = inter.push(make_video(0, 1, 1, 33_333, false));
        assert_eq!(out3.len(), 2);
        assert_eq!(out3[0].kind, PacketKind::Audio);
        assert_eq!(out3[0].pts, 0);
        assert_eq!(out3[1].kind, PacketKind::Audio);
        assert_eq!(out3[1].pts, 1024);
    }

    #[test]
    fn tie_breaking_orders_video_before_audio_and_ascending_tracks() {
        let mut inter = PacketInterleaver::new(1, 2);

        // Push audio track 1, audio track 0, then video all at timestamp 0.
        assert!(inter.push(make_audio(1, 0, 0)).is_empty());
        assert!(inter.push(make_audio(0, 0, 0)).is_empty());
        assert!(inter.push(make_video(0, 0, 0, 0, true)).is_empty());
        assert!(inter.is_started());

        // Advance all tracks so the t=0 packets emit.
        let mut emitted = Vec::new();
        emitted.extend(inter.push(make_audio(1, 1024, 21_333)));
        emitted.extend(inter.push(make_audio(0, 1024, 21_333)));
        emitted.extend(inter.push(make_video(0, 1, 1, 33_333, false)));

        assert!(emitted.len() >= 3);
        assert_eq!((emitted[0].kind, emitted[0].track_idx, emitted[0].dts_usec), (PacketKind::Video, 0, 0));
        assert_eq!((emitted[1].kind, emitted[1].track_idx, emitted[1].dts_usec), (PacketKind::Audio, 0, 0));
        assert_eq!((emitted[2].kind, emitted[2].track_idx, emitted[2].dts_usec), (PacketKind::Audio, 1, 0));

        // Verify full stream monotonicity including flushed tail.
        emitted.extend(inter.flush());
        for pair in emitted.windows(2) {
            assert!(pair[0].dts_usec <= pair[1].dts_usec);
        }
    }

    #[test]
    fn reset_clears_state_for_new_session() {
        let mut inter = PacketInterleaver::new(1, 1);
        inter.push(make_video(0, 10, 10, 500_000, true));
        inter.push(make_audio(0, 5000, 500_000));
        assert!(inter.is_started());

        inter.reset();
        assert!(!inter.is_started());
        assert_eq!(inter.queued_len(), 0);
        // Keyframe gate is re-armed after reset.
        assert!(inter.push(make_video(0, 0, 0, 0, false)).is_empty());
        assert_eq!(inter.queued_len(), 0);
    }

    #[test]
    fn out_of_range_tracks_are_safely_ignored() {
        let mut inter = PacketInterleaver::new(1, 1);
        assert!(inter.push(make_video(5, 0, 0, 0, true)).is_empty());
        assert!(inter.push(make_audio(3, 0, 0)).is_empty());
        assert_eq!(inter.queued_len(), 0);
    }
}
