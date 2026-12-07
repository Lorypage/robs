//! Clean-room planar audio channel remixer and cubic Hermite sample-rate converter.
//!
//! [`AudioResampler`] transforms incoming [`AudioFrame`]s of arbitrary sample rate
//! and [`SpeakerLayout`] into a fixed target `(sample_rate, speaker_layout)` suitable
//! for the mixing engine:
//!
//! - **Zero-work bypass:** When the incoming frame already matches the target sample
//!   rate and speaker layout, it is passed through directly without interpolation.
//! - **Channel remixing:** Supports mono upmixing (routing mono to every non-LFE
//!   channel at unity gain with `LFE = 0.0`), multichannel-to-mono downmixing
//!   (averaging all non-LFE channels), and stereo ↔ surround channel mapping.
//! - **Sample-rate conversion:** Uses streaming 4-point Catmull-Rom (cubic Hermite)
//!   interpolation with continuous fractional phase and 3-sample lookback history
//!   across calls, avoiding clicks or phase jumps at buffer boundaries.

use std::f32::consts::FRAC_1_SQRT_2;

use robs_core::types::SpeakerLayout;

use crate::buffer::AudioFrame;

/// Semantic speaker role for a discrete channel plane within a [`SpeakerLayout`].
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum SpeakerRole {
    FrontLeft,
    FrontRight,
    FrontCenter,
    Lfe,
    RearLeft,
    RearRight,
    RearCenter,
    SideLeft,
    SideRight,
}

/// Returns the ordered speaker roles for a given [`SpeakerLayout`].
fn layout_roles(layout: SpeakerLayout) -> &'static [SpeakerRole] {
    use SpeakerRole::{
        FrontCenter, FrontLeft, FrontRight, Lfe, RearCenter, RearLeft, RearRight, SideLeft,
        SideRight,
    };
    match layout {
        SpeakerLayout::Mono => &[FrontCenter],
        SpeakerLayout::Unknown | SpeakerLayout::Stereo => &[FrontLeft, FrontRight],
        SpeakerLayout::Surround2_1 => &[FrontLeft, FrontRight, Lfe],
        SpeakerLayout::Surround4_0 => &[FrontLeft, FrontRight, RearLeft, RearRight],
        SpeakerLayout::Surround4_1 => &[FrontLeft, FrontRight, FrontCenter, Lfe, RearCenter],
        SpeakerLayout::Surround5_1 => &[
            FrontLeft,
            FrontRight,
            FrontCenter,
            Lfe,
            RearLeft,
            RearRight,
        ],
        SpeakerLayout::Surround7_1 => &[
            FrontLeft,
            FrontRight,
            FrontCenter,
            Lfe,
            RearLeft,
            RearRight,
            SideLeft,
            SideRight,
        ],
    }
}

/// Stateful audio channel remixer and cubic Hermite (Catmull-Rom) sample-rate converter.
#[derive(Clone, Debug)]
pub struct AudioResampler {
    target_rate: u32,
    target_layout: SpeakerLayout,
    last_in_rate: u32,
    last_in_layout: Option<SpeakerLayout>,
    /// Fractional read cursor within the current input frame, carried across calls.
    phase: f64,
    /// Last three remixed input samples per target channel (`[x[-3], x[-2], x[-1]]`).
    history: Vec<[f32; 3]>,
    /// Whether `history` has been primed with at least one non-empty input frame.
    primed: bool,
}

impl AudioResampler {
    /// Creates a new [`AudioResampler`] targeting `(target_rate, target_layout)`.
    #[must_use]
    pub fn new(target_rate: u32, target_layout: SpeakerLayout) -> Self {
        let channels = target_layout.channels();
        Self {
            target_rate,
            target_layout,
            last_in_rate: 0,
            last_in_layout: None,
            phase: 0.0,
            history: vec![[0.0; 3]; channels],
            primed: false,
        }
    }

    /// Returns the target sample rate in Hz.
    #[must_use]
    pub fn target_rate(&self) -> u32 {
        self.target_rate
    }

    /// Returns the target [`SpeakerLayout`].
    #[must_use]
    pub fn target_layout(&self) -> SpeakerLayout {
        self.target_layout
    }

    /// Resets the internal fractional phase and interpolation lookback history.
    pub fn reset(&mut self) {
        self.last_in_rate = 0;
        self.last_in_layout = None;
        self.phase = 0.0;
        for hist in &mut self.history {
            *hist = [0.0; 3];
        }
        self.primed = false;
    }

    /// Converts `input` into the target `(sample_rate, speaker_layout)`.
    ///
    /// - When `input.sample_rate == target_rate` and `input.layout == target_layout`
    ///   (with matching channel plane count), returns a direct clone with no
    ///   resampling latency or distortion.
    /// - When only the channel layout differs, performs channel remixing without
    ///   interpolating samples.
    /// - When the sample rate differs, performs channel remixing followed by
    ///   streaming 4-point Catmull-Rom cubic Hermite interpolation with phase
    ///   continuity across calls.
    #[must_use]
    pub fn process(&mut self, input: &AudioFrame) -> AudioFrame {
        let target_channels = self.target_layout.channels();

        if input.frames == 0 || input.sample_rate == 0 || self.target_rate == 0 {
            return AudioFrame::silence(
                self.target_rate,
                self.target_layout,
                0,
                input.timestamp_ns,
            );
        }

        // Fast bypass when both rate and layout already match.
        if input.sample_rate == self.target_rate
            && input.layout == self.target_layout
            && input.planes.len() == target_channels
        {
            if self.last_in_rate != input.sample_rate
                || self.last_in_layout != Some(input.layout)
            {
                self.reset();
                self.last_in_rate = input.sample_rate;
                self.last_in_layout = Some(input.layout);
            }
            return input.clone();
        }

        // Reset interpolation state if the upstream format changed dynamically.
        if self.last_in_rate != input.sample_rate || self.last_in_layout != Some(input.layout) {
            self.reset();
            self.last_in_rate = input.sample_rate;
            self.last_in_layout = Some(input.layout);
        }

        // Step 1: Remix channels into the target speaker layout.
        let remixed_planes = remix_planes(input, self.target_layout);

        // Step 2: If sample rates match, skip interpolation altogether.
        if input.sample_rate == self.target_rate {
            return AudioFrame {
                planes: remixed_planes,
                frames: input.frames,
                sample_rate: self.target_rate,
                layout: self.target_layout,
                timestamp_ns: input.timestamp_ns,
            };
        }

        // Step 3: Streaming Catmull-Rom cubic Hermite resampling.
        let in_frames = input.frames;
        let step = f64::from(input.sample_rate) / f64::from(self.target_rate);

        // Prime lookback history on the very first block with the initial sample
        // so constant/DC inputs stay flat without an artificial zero-to-DC dip.
        if !self.primed {
            for (ch, plane) in remixed_planes.iter().enumerate() {
                let first = plane.first().copied().unwrap_or(0.0);
                self.history[ch] = [first, first, first];
            }
            self.primed = true;
        }

        // Precompute output frame count for exact allocation.
        let in_frames_f = in_frames as f64;
        const BOUNDARY_EPS: f64 = 1e-9;
        let out_frames = if self.phase < in_frames_f - BOUNDARY_EPS {
            ((in_frames_f - BOUNDARY_EPS - self.phase) / step).ceil() as usize
        } else {
            0
        };

        let mut out_planes = vec![Vec::with_capacity(out_frames); target_channels];
        let mut out_idx = 0usize;

        // Virtual stream layout per channel:
        //   idx 0, 1, 2       -> history[ch][0..3]
        //   idx 3..(3+in_len) -> remixed_planes[ch][0..in_len]
        // At `pos = 1.0 + cursor` with `cursor in [0, in_frames)`,
        // `k = floor(pos)` lies in `1..=in_frames`, so `k-1..=k+2` is always in bounds.
        let end_cursor = loop {
            let cursor = self.phase + (out_idx as f64) * step;
            if cursor >= in_frames_f - BOUNDARY_EPS {
                break cursor;
            }

            let pos = 1.0 + cursor;
            let k = pos.floor() as usize;
            let t = (pos - k as f64) as f32;

            for ch in 0..target_channels {
                let hist = &self.history[ch];
                let plane = &remixed_planes[ch];
                let y0 = virtual_sample(hist, plane, k - 1);
                let y1 = virtual_sample(hist, plane, k);
                let y2 = virtual_sample(hist, plane, k + 1);
                let y3 = virtual_sample(hist, plane, k + 2);
                out_planes[ch].push(catmull_rom(y0, y1, y2, y3, t));
            }

            out_idx += 1;
        };

        // Advance phase relative to the next incoming block (snap tiny negative drift to 0.0).
        self.phase = (end_cursor - in_frames_f).max(0.0);

        // Shift the last 3 samples of the virtual stream into `history` for continuity.
        for ch in 0..target_channels {
            let hist = &mut self.history[ch];
            let plane = &remixed_planes[ch];
            let next_hist = [
                virtual_sample(hist, plane, in_frames),
                virtual_sample(hist, plane, in_frames + 1),
                virtual_sample(hist, plane, in_frames + 2),
            ];
            *hist = next_hist;
        }

        let actual_frames = out_planes.first().map_or(0, Vec::len);
        AudioFrame {
            planes: out_planes,
            frames: actual_frames,
            sample_rate: self.target_rate,
            layout: self.target_layout,
            timestamp_ns: input.timestamp_ns,
        }
    }
}

/// Reads sample `idx` from the virtual concatenation `[history[0..3], plane[0..]]`.
#[inline]
fn virtual_sample(history: &[f32; 3], plane: &[f32], idx: usize) -> f32 {
    if idx < 3 {
        history[idx]
    } else {
        plane.get(idx - 3).copied().unwrap_or(0.0)
    }
}

/// Evaluates a 4-point Catmull-Rom cubic Hermite spline between `y1` (`t = 0`)
/// and `y2` (`t = 1`) using neighbor points `y0` and `y3`.
#[inline]
fn catmull_rom(y0: f32, y1: f32, y2: f32, y3: f32, t: f32) -> f32 {
    let c0 = y1;
    let c1 = 0.5 * (y2 - y0);
    let c2 = y0 - 2.5 * y1 + 2.0 * y2 - 0.5 * y3;
    let c3 = 0.5 * (y3 - y0) + 1.5 * (y1 - y2);
    ((c3 * t + c2) * t + c1) * t + c0
}

/// Remixes planar audio channels from `input.layout` into `target_layout`.
fn remix_planes(input: &AudioFrame, target_layout: SpeakerLayout) -> Vec<Vec<f32>> {
    let frames = input.frames;
    let in_layout = input.layout;
    let out_channels = target_layout.channels();

    // Fast path: identical effective layout and matching plane count.
    if in_layout == target_layout && input.planes.len() == out_channels {
        return input
            .planes
            .iter()
            .map(|p| {
                if p.len() >= frames {
                    p[..frames].to_vec()
                } else {
                    let mut v = p.clone();
                    v.resize(frames, 0.0);
                    v
                }
            })
            .collect();
    }

    let mut out = vec![vec![0.0_f32; frames]; out_channels];
    if frames == 0 || input.planes.is_empty() {
        return out;
    }

    // Case 1: Mono -> Multichannel (route mono at 1.0 to all non-LFE channels, LFE = 0.0).
    if in_layout == SpeakerLayout::Mono || input.planes.len() == 1 {
        let src = &input.planes[0];
        let count = src.len().min(frames);
        let lfe = target_layout.lfe_index();
        for (ch, dst) in out.iter_mut().enumerate() {
            if lfe == Some(ch) {
                dst.fill(0.0);
            } else {
                dst[..count].copy_from_slice(&src[..count]);
            }
        }
        return out;
    }

    // Case 2: Multichannel -> Mono (average all non-LFE channels).
    if target_layout == SpeakerLayout::Mono {
        let lfe = in_layout.lfe_index();
        let non_lfe: Vec<&Vec<f32>> = input
            .planes
            .iter()
            .enumerate()
            .filter(|(ch, _)| lfe != Some(*ch))
            .map(|(_, p)| p)
            .collect();

        if !non_lfe.is_empty() {
            let inv = 1.0 / (non_lfe.len() as f32);
            let dst = &mut out[0];
            for i in 0..frames {
                let mut sum = 0.0_f32;
                for plane in &non_lfe {
                    sum += plane.get(i).copied().unwrap_or(0.0);
                }
                dst[i] = sum * inv;
            }
        }
        return out;
    }

    // Case 3: General stereo <-> surround and surround <-> surround role-based mapping.
    let in_roles = layout_roles(in_layout);
    let out_roles = layout_roles(target_layout);

    let find_out = |role: SpeakerRole| out_roles.iter().position(|&r| r == role);

    for (in_ch, &role) in in_roles.iter().enumerate() {
        let Some(src) = input.planes.get(in_ch) else {
            continue;
        };
        let count = src.len().min(frames);

        if let Some(dst_ch) = find_out(role) {
            // Direct 1:1 speaker match.
            let dst = &mut out[dst_ch];
            for i in 0..count {
                dst[i] += src[i];
            }
            continue;
        }

        // Fold down unmatched surround channels cleanly.
        match role {
            SpeakerRole::FrontCenter => {
                // Fold center equally into FrontLeft and FrontRight at -3 dB.
                if let Some(fl) = find_out(SpeakerRole::FrontLeft) {
                    for i in 0..count {
                        out[fl][i] += src[i] * FRAC_1_SQRT_2;
                    }
                }
                if let Some(fr) = find_out(SpeakerRole::FrontRight) {
                    for i in 0..count {
                        out[fr][i] += src[i] * FRAC_1_SQRT_2;
                    }
                }
            }
            SpeakerRole::RearLeft => {
                if let Some(fl) = find_out(SpeakerRole::FrontLeft) {
                    for i in 0..count {
                        out[fl][i] += src[i] * FRAC_1_SQRT_2;
                    }
                }
            }
            SpeakerRole::RearRight => {
                if let Some(fr) = find_out(SpeakerRole::FrontRight) {
                    for i in 0..count {
                        out[fr][i] += src[i] * FRAC_1_SQRT_2;
                    }
                }
            }
            SpeakerRole::RearCenter => {
                if let (Some(rl), Some(rr)) = (
                    find_out(SpeakerRole::RearLeft),
                    find_out(SpeakerRole::RearRight),
                ) {
                    for i in 0..count {
                        let s = src[i] * FRAC_1_SQRT_2;
                        out[rl][i] += s;
                        out[rr][i] += s;
                    }
                } else {
                    if let Some(fl) = find_out(SpeakerRole::FrontLeft) {
                        for i in 0..count {
                            out[fl][i] += src[i] * 0.5;
                        }
                    }
                    if let Some(fr) = find_out(SpeakerRole::FrontRight) {
                        for i in 0..count {
                            out[fr][i] += src[i] * 0.5;
                        }
                    }
                }
            }
            SpeakerRole::SideLeft => {
                let target = find_out(SpeakerRole::RearLeft)
                    .or_else(|| find_out(SpeakerRole::FrontLeft));
                if let Some(ch) = target {
                    for i in 0..count {
                        out[ch][i] += src[i] * FRAC_1_SQRT_2;
                    }
                }
            }
            SpeakerRole::SideRight => {
                let target = find_out(SpeakerRole::RearRight)
                    .or_else(|| find_out(SpeakerRole::FrontRight));
                if let Some(ch) = target {
                    for i in 0..count {
                        out[ch][i] += src[i] * FRAC_1_SQRT_2;
                    }
                }
            }
            SpeakerRole::Lfe => {
                // LFE is intentionally omitted when the target layout has no LFE channel.
            }
            SpeakerRole::FrontLeft | SpeakerRole::FrontRight => {}
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use std::f32::consts::TAU;

    use super::*;

    #[test]
    fn bypass_when_rate_and_layout_match() {
        let mut resampler = AudioResampler::new(48_000, SpeakerLayout::Stereo);
        let input = AudioFrame::from_interleaved(
            &[0.1, -0.2, 0.3, -0.4, 0.5, -0.6],
            48_000,
            SpeakerLayout::Stereo,
            12_345,
        );
        let output = resampler.process(&input);
        assert_eq!(output, input);
    }

    #[test]
    fn mono_to_stereo_and_surround_upmix() {
        let mono = AudioFrame::from_interleaved(
            &[0.25, -0.5, 0.75],
            48_000,
            SpeakerLayout::Mono,
            999,
        );

        // Mono -> Stereo copies mono to both L and R at unity gain.
        let mut to_stereo = AudioResampler::new(48_000, SpeakerLayout::Stereo);
        let stereo = to_stereo.process(&mono);
        assert_eq!(stereo.layout, SpeakerLayout::Stereo);
        assert_eq!(stereo.frames, 3);
        assert_eq!(stereo.planes[0], vec![0.25, -0.5, 0.75]);
        assert_eq!(stereo.planes[1], vec![0.25, -0.5, 0.75]);

        // Mono -> 5.1 routes mono to all non-LFE channels at 1.0 and sets LFE (index 3) to 0.0.
        let mut to_5_1 = AudioResampler::new(48_000, SpeakerLayout::Surround5_1);
        let surround = to_5_1.process(&mono);
        assert_eq!(surround.layout, SpeakerLayout::Surround5_1);
        assert_eq!(surround.channels(), 6);
        for ch in 0..6 {
            if Some(ch) == SpeakerLayout::Surround5_1.lfe_index() {
                assert_eq!(surround.planes[ch], vec![0.0, 0.0, 0.0]);
            } else {
                assert_eq!(surround.planes[ch], vec![0.25, -0.5, 0.75]);
            }
        }
    }

    #[test]
    fn multichannel_to_mono_averages_non_lfe_only() {
        // 5.1 frame: L=0.5, R=0.5, C=0.5, LFE=100.0 (must be excluded), RL=0.0, RR=0.0
        // Average of 5 non-LFE channels = 1.5 / 5 = 0.3.
        let surround = AudioFrame::from_interleaved(
            &[0.5, 0.5, 0.5, 100.0, 0.0, 0.0],
            48_000,
            SpeakerLayout::Surround5_1,
            0,
        );
        let mut to_mono = AudioResampler::new(48_000, SpeakerLayout::Mono);
        let mono = to_mono.process(&surround);
        assert_eq!(mono.layout, SpeakerLayout::Mono);
        assert_eq!(mono.channels(), 1);
        assert_eq!(mono.frames, 1);
        assert!((mono.planes[0][0] - 0.3).abs() < 1e-6);
    }

    #[test]
    fn stereo_to_surround_and_back_mapping() {
        let stereo = AudioFrame::from_interleaved(
            &[0.8, -0.4, 0.2, 0.6],
            48_000,
            SpeakerLayout::Stereo,
            0,
        );

        let mut to_5_1 = AudioResampler::new(48_000, SpeakerLayout::Surround5_1);
        let s51 = to_5_1.process(&stereo);
        assert_eq!(s51.planes[0], vec![0.8, 0.2]);
        assert_eq!(s51.planes[1], vec![-0.4, 0.6]);
        for ch in 2..6 {
            assert_eq!(s51.planes[ch], vec![0.0, 0.0]);
        }

        // Round-trip back to stereo preserves L and R identically.
        let mut to_stereo = AudioResampler::new(48_000, SpeakerLayout::Stereo);
        let back = to_stereo.process(&s51);
        assert_eq!(back.planes[0], vec![0.8, 0.2]);
        assert_eq!(back.planes[1], vec![-0.4, 0.6]);

        // Downmixing 5.1 with center & rear energy folds them at -3 dB.
        let full_51 = AudioFrame::from_interleaved(
            &[0.2, 0.1, 0.4, 0.9, 0.2, 0.3],
            48_000,
            SpeakerLayout::Surround5_1,
            0,
        );
        let down = to_stereo.process(&full_51);
        let expected_l = 0.2 + 0.4 * FRAC_1_SQRT_2 + 0.2 * FRAC_1_SQRT_2;
        let expected_r = 0.1 + 0.4 * FRAC_1_SQRT_2 + 0.3 * FRAC_1_SQRT_2;
        assert!((down.planes[0][0] - expected_l).abs() < 1e-6);
        assert!((down.planes[1][0] - expected_r).abs() < 1e-6);
    }

    #[test]
    fn resample_44100_to_48000_preserves_sine_frequency_and_chunk_continuity() {
        let in_rate = 44_100_u32;
        let out_rate = 48_000_u32;
        let freq_hz = 1_000.0_f32;
        let total_in_frames = 44_100_usize; // exactly 1.0 second

        // Build 1 second of 1 kHz stereo sine at 44.1 kHz.
        let mut full_left = Vec::with_capacity(total_in_frames);
        let mut full_right = Vec::with_capacity(total_in_frames);
        for n in 0..total_in_frames {
            let phase = TAU * freq_hz * (n as f32) / (in_rate as f32);
            full_left.push(0.5 * phase.sin());
            full_right.push(-0.5 * phase.sin());
        }

        // Process in streaming 512-frame chunks.
        let mut resampler = AudioResampler::new(out_rate, SpeakerLayout::Stereo);
        let mut out_left = Vec::new();
        let mut out_right = Vec::new();
        for chunk_start in (0..total_in_frames).step_by(512) {
            let chunk_end = (chunk_start + 512).min(total_in_frames);
            let frame = AudioFrame {
                planes: vec![
                    full_left[chunk_start..chunk_end].to_vec(),
                    full_right[chunk_start..chunk_end].to_vec(),
                ],
                frames: chunk_end - chunk_start,
                sample_rate: in_rate,
                layout: SpeakerLayout::Stereo,
                timestamp_ns: 0,
            };
            let resampled = resampler.process(&frame);
            assert_eq!(resampled.sample_rate, out_rate);
            assert_eq!(resampled.layout, SpeakerLayout::Stereo);
            out_left.extend_from_slice(&resampled.planes[0]);
            out_right.extend_from_slice(&resampled.planes[1]);
        }

        // Exact 1-second output count should be within +-1 sample of 48,000.
        assert!(
            (out_left.len() as isize - 48_000).abs() <= 1,
            "expected ~48000 samples, got {}",
            out_left.len()
        );

        // Verify waveform continuity across chunk boundaries and accurate 1 kHz tone
        // via zero-crossing count (1000 Hz over 0.9 s = ~900 positive-going crossings).
        let slice = &out_left[2400..45_600]; // 0.9 s interior window
        let positive_crossings = slice
            .windows(2)
            .filter(|w| w[0] <= 0.0 && w[1] > 0.0)
            .count();
        assert!(
            (positive_crossings as isize - 900).abs() <= 2,
            "expected ~900 rising zero-crossings for 1 kHz over 0.9 s, got {positive_crossings}"
        );

        // Verify right channel remains the exact negation of left channel and bounded amplitude.
        for (&l, &r) in out_left.iter().zip(out_right.iter()) {
            assert!((l + r).abs() < 1e-5);
            assert!(l.abs() <= 0.51);
        }

        // Verify streaming chunked output matches one-shot full-frame output sample-for-sample.
        let mut oneshot = AudioResampler::new(out_rate, SpeakerLayout::Stereo);
        let full_frame = AudioFrame {
            planes: vec![full_left, full_right],
            frames: total_in_frames,
            sample_rate: in_rate,
            layout: SpeakerLayout::Stereo,
            timestamp_ns: 0,
        };
        let full_out = oneshot.process(&full_frame);
        assert_eq!(full_out.frames, out_left.len());
        for (a, b) in full_out.planes[0].iter().zip(out_left.iter()) {
            assert!((a - b).abs() < 1e-5, "chunk boundary discontinuity: {a} vs {b}");
        }
    }

    #[test]
    fn dc_signal_preserved_and_reset_clears_state() {
        let mut resampler = AudioResampler::new(48_000, SpeakerLayout::Mono);
        let mut dc = AudioFrame::silence(44_100, SpeakerLayout::Mono, 441, 0);
        dc.planes[0].fill(0.75);

        let out = resampler.process(&dc);
        assert_eq!(out.frames, 480);
        for &s in &out.planes[0] {
            assert!((s - 0.75).abs() < 1e-5, "DC drift: {s}");
        }

        // Reset should yield identical output on a fresh run.
        resampler.reset();
        let out2 = resampler.process(&dc);
        assert_eq!(out, out2);
    }

    #[test]
    fn empty_and_zero_rate_inputs_return_empty_frames() {
        let mut resampler = AudioResampler::new(48_000, SpeakerLayout::Stereo);
        let empty = AudioFrame::silence(44_100, SpeakerLayout::Mono, 0, 500);
        let out = resampler.process(&empty);
        assert_eq!(out.frames, 0);
        assert_eq!(out.sample_rate, 48_000);
        assert_eq!(out.layout, SpeakerLayout::Stereo);
        assert_eq!(out.timestamp_ns, 500);

        let zero_rate = AudioFrame::silence(0, SpeakerLayout::Mono, 128, 700);
        let out_zero = resampler.process(&zero_rate);
        assert_eq!(out_zero.frames, 0);
    }
}
