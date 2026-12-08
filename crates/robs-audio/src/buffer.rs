//! Non-interleaved planar `f32` audio frame buffers and timing helpers.
//!
//! All internal mixing, filtering, and metering in `robs-audio` operates on
//! non-interleaved planar floating-point (`f32`) audio frames with nominal
//! full-scale amplitude in `[-1.0, 1.0]`.

use std::f32::consts::FRAC_PI_2;

use robs_core::types::SpeakerLayout;

/// Maximum number of independent audio output tracks supported by the mixer.
pub const MAX_AUDIO_TRACKS: usize = 6;

/// Maximum number of discrete audio channels per frame (7.1 surround).
pub const MAX_AUDIO_CHANNELS: usize = 8;

/// Standard audio mixing quantum in sample frames per tick.
pub const AUDIO_FRAME_SIZE: usize = 1024;

/// Non-interleaved planar `f32` audio frame buffer.
///
/// Each channel occupies a contiguous `Vec<f32>` plane in [`Self::planes`].
/// For a well-formed frame, `planes.len() == layout.channels()` and each plane
/// has length `frames`.
#[derive(Clone, Debug, PartialEq)]
pub struct AudioFrame {
    /// Non-interleaved planar `f32` audio samples (`[channel][frame]`).
    pub planes: Vec<Vec<f32>>,
    /// Number of sample frames per channel plane.
    pub frames: usize,
    /// Sample rate in Hz (for example `48_000` or `44_100`).
    pub sample_rate: u32,
    /// Speaker channel layout describing the ordering and count of planes.
    pub layout: SpeakerLayout,
    /// Presentation timestamp of the first sample frame in nanoseconds.
    pub timestamp_ns: u64,
}

impl AudioFrame {
    /// Creates a zero-filled (silent) planar audio frame.
    #[must_use]
    pub fn silence(
        sample_rate: u32,
        layout: SpeakerLayout,
        frames: usize,
        timestamp_ns: u64,
    ) -> Self {
        let channels = layout.channels();
        Self {
            planes: vec![vec![0.0_f32; frames]; channels],
            frames,
            sample_rate,
            layout,
            timestamp_ns,
        }
    }

    /// Constructs a planar [`AudioFrame`] by deinterleaving packed `f32` samples.
    ///
    /// Samples are expected in frame-major channel order
    /// (`[ch0_f0, ch1_f0, ..., ch0_f1, ch1_f1, ...]`). Any trailing samples that
    /// do not form a complete multi-channel frame are ignored.
    #[must_use]
    pub fn from_interleaved(
        samples: &[f32],
        sample_rate: u32,
        layout: SpeakerLayout,
        timestamp_ns: u64,
    ) -> Self {
        let channels = layout.channels();
        if channels == 0 {
            return Self {
                planes: Vec::new(),
                frames: 0,
                sample_rate,
                layout,
                timestamp_ns,
            };
        }

        let frames = samples.len() / channels;
        let mut planes = vec![vec![0.0_f32; frames]; channels];

        for (frame_idx, chunk) in samples.chunks_exact(channels).enumerate() {
            for (ch, &sample) in chunk.iter().enumerate() {
                planes[ch][frame_idx] = sample;
            }
        }

        Self {
            planes,
            frames,
            sample_rate,
            layout,
            timestamp_ns,
        }
    }

    /// Interleaves all planar channels into a single frame-major `Vec<f32>`.
    #[must_use]
    pub fn to_interleaved(&self) -> Vec<f32> {
        let channels = self.channels();
        if channels == 0 || self.frames == 0 {
            return Vec::new();
        }

        let mut interleaved = Vec::with_capacity(channels * self.frames);
        for frame_idx in 0..self.frames {
            for plane in &self.planes {
                interleaved.push(plane.get(frame_idx).copied().unwrap_or(0.0));
            }
        }
        interleaved
    }

    /// Returns the number of channel planes stored in this frame.
    #[must_use]
    pub fn channels(&self) -> usize {
        self.planes.len()
    }

    /// Zeroes all samples in every channel plane in place without reallocating.
    pub fn clear(&mut self) {
        for plane in &mut self.planes {
            plane.fill(0.0);
        }
    }

    /// Returns the playback duration of this frame in nanoseconds.
    #[must_use]
    pub fn duration_ns(&self) -> u64 {
        audio_frames_to_ns(self.sample_rate, self.frames)
    }

    /// Accumulates `other * gain` into `self` in place.
    ///
    /// Mixes up to `min(self.channels(), other.channels())` channel planes and
    /// `min(self.frames, other.frames)` sample frames. Non-finite or zero gains
    /// are treated as a no-op to prevent contaminating the mix bus.
    pub fn mix_add(&mut self, other: &AudioFrame, gain: f32) {
        if gain == 0.0 || !gain.is_finite() {
            return;
        }

        let channel_count = self.planes.len().min(other.planes.len());
        let max_frames = self.frames.min(other.frames);

        for ch in 0..channel_count {
            let dst = &mut self.planes[ch];
            let src = &other.planes[ch];
            let count = dst.len().min(src.len()).min(max_frames);
            for (d, &s) in dst[..count].iter_mut().zip(&src[..count]) {
                *d += s * gain;
            }
        }
    }

    /// Resets `self` in place to silence with `frames` samples per channel and `timestamp_ns`,
    /// reusing all existing channel `Vec` allocations when layout and frame count match.
    pub fn reset_to_silence(
        &mut self,
        sample_rate: u32,
        layout: SpeakerLayout,
        frames: usize,
        timestamp_ns: u64,
    ) {
        self.sample_rate = sample_rate;
        self.layout = layout;
        self.frames = frames;
        self.timestamp_ns = timestamp_ns;
        let channels = layout.channels();
        if self.planes.len() != channels {
            self.planes.resize_with(channels, || vec![0.0_f32; frames]);
        }
        for plane in &mut self.planes {
            if plane.len() == frames {
                plane.fill(0.0);
            } else {
                plane.clear();
                plane.resize(frames, 0.0);
            }
        }
    }

    /// Replaces `NaN` and infinite samples with `0.0` and clamps all finite
    /// samples to the nominal full-scale range `[-1.0, 1.0]`.
    pub fn clamp_and_sanitize(&mut self) {
        for plane in &mut self.planes {
            for sample in plane.iter_mut() {
                if sample.is_finite() {
                    *sample = sample.clamp(-1.0, 1.0);
                } else {
                    *sample = 0.0;
                }
            }
        }
    }

    /// Applies OBS Studio's constant-power sine-law stereo balance in place.
    ///
    /// `balance` ranges from `0.0` (hard left) through `0.5` (center) to `1.0`
    /// (hard right):
    /// - `left  *= sin((1.0 - balance) * pi / 2)`
    /// - `right *= sin(balance * pi / 2)`
    ///
    /// This method is a no-op if [`Self::layout`] is not [`SpeakerLayout::Stereo`],
    /// if fewer than two planes are present, if `balance` is non-finite, or if
    /// `balance` lies within the center dead-zone `[0.49, 0.51]`.
    pub fn apply_balance_sine_law(&mut self, balance: f32) {
        if self.layout != SpeakerLayout::Stereo || self.planes.len() < 2 || !balance.is_finite() {
            return;
        }

        let balance = balance.clamp(0.0, 1.0);
        if (0.49..=0.51).contains(&balance) {
            return;
        }

        let left_gain = ((1.0 - balance) * FRAC_PI_2).sin();
        let right_gain = (balance * FRAC_PI_2).sin();

        let (left_slice, right_slice) = self.planes.split_at_mut(1);
        let left = &mut left_slice[0];
        let right = &mut right_slice[0];
        let count = left.len().min(right.len()).min(self.frames);

        for i in 0..count {
            left[i] *= left_gain;
            right[i] *= right_gain;
        }
    }

    /// Downmixes all channels to mono in place by writing the arithmetic mean
    /// across channels back into every channel plane.
    ///
    /// This matches OBS's "Mono" force-downmix behavior while keeping the
    /// frame's speaker layout and plane count unchanged.
    pub fn downmix_to_mono_in_place(&mut self) {
        let channels = self.planes.len();
        if channels <= 1 || self.frames == 0 {
            return;
        }

        let count = self
            .planes
            .iter()
            .map(Vec::len)
            .min()
            .unwrap_or(0)
            .min(self.frames);
        let inv_channels = 1.0 / (channels as f32);

        for i in 0..count {
            let mut sum = 0.0_f32;
            for plane in &self.planes {
                sum += plane[i];
            }
            let mono = sum * inv_channels;
            for plane in &mut self.planes {
                plane[i] = mono;
            }
        }
    }
}

/// Converts an audio frame count at `sample_rate` Hz to nanoseconds.
///
/// Returns `0` when `sample_rate == 0`. Uses 128-bit intermediate arithmetic to
/// avoid overflow.
#[must_use]
pub fn audio_frames_to_ns(sample_rate: u32, frames: usize) -> u64 {
    if sample_rate == 0 {
        return 0;
    }
    let ns = (frames as u128 * 1_000_000_000u128) / u128::from(sample_rate);
    u64::try_from(ns).unwrap_or(u64::MAX)
}

/// Converts a duration in nanoseconds to a whole number of audio sample frames
/// at `sample_rate` Hz.
///
/// Returns `0` when `sample_rate == 0`. Uses 128-bit intermediate arithmetic to
/// avoid overflow.
#[must_use]
pub fn ns_to_audio_frames(sample_rate: u32, ns: u64) -> usize {
    if sample_rate == 0 {
        return 0;
    }
    let frames = (u128::from(ns) * u128::from(sample_rate)) / 1_000_000_000u128;
    usize::try_from(frames).unwrap_or(usize::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn silence_clear_and_duration() {
        let mut frame = AudioFrame::silence(48_000, SpeakerLayout::Stereo, AUDIO_FRAME_SIZE, 1_000);
        assert_eq!(frame.channels(), 2);
        assert_eq!(frame.frames, AUDIO_FRAME_SIZE);
        assert_eq!(frame.timestamp_ns, 1_000);
        assert_eq!(frame.duration_ns(), 21_333_333);
        assert!(frame.planes.iter().all(|p| p.len() == AUDIO_FRAME_SIZE));
        assert!(frame.planes.iter().flatten().all(|&s| s == 0.0));

        frame.planes[0][0] = 0.75;
        frame.planes[1][1023] = -0.5;
        frame.clear();
        assert!(frame.planes.iter().flatten().all(|&s| s == 0.0));
    }

    #[test]
    fn interleaved_round_trip_and_partial_trailing_samples() {
        let interleaved = vec![
            0.1, -0.1, 0.2, -0.2, 0.3, -0.3, // frame 0 (6ch)
            0.4, -0.4, 0.5, -0.5, 0.6, -0.6, // frame 1 (6ch)
        ];
        let frame = AudioFrame::from_interleaved(
            &interleaved,
            48_000,
            SpeakerLayout::Surround5_1,
            42_000,
        );
        assert_eq!(frame.channels(), 6);
        assert_eq!(frame.frames, 2);
        assert_eq!(frame.planes[0], vec![0.1, 0.4]);
        assert_eq!(frame.planes[5], vec![-0.3, -0.6]);
        assert_eq!(frame.to_interleaved(), interleaved);

        // Trailing partial frame is safely ignored.
        let partial = vec![0.25, -0.25, 0.5, -0.5, 0.99];
        let stereo = AudioFrame::from_interleaved(&partial, 44_100, SpeakerLayout::Stereo, 0);
        assert_eq!(stereo.frames, 2);
        assert_eq!(stereo.to_interleaved(), vec![0.25, -0.25, 0.5, -0.5]);
    }

    #[test]
    fn frame_ns_conversions_and_edge_cases() {
        assert_eq!(audio_frames_to_ns(0, 1024), 0);
        assert_eq!(ns_to_audio_frames(0, 1_000_000_000), 0);

        assert_eq!(audio_frames_to_ns(48_000, 48_000), 1_000_000_000);
        assert_eq!(ns_to_audio_frames(48_000, 1_000_000_000), 48_000);
        assert_eq!(audio_frames_to_ns(44_100, 44_100), 1_000_000_000);
        assert_eq!(ns_to_audio_frames(44_100, 1_000_000_000), 44_100);

        // Overflow safety on huge inputs.
        assert_eq!(ns_to_audio_frames(48_000, u64::MAX), ((u128::from(u64::MAX) * 48_000u128) / 1_000_000_000u128) as usize);
    }

    #[test]
    fn mix_add_scales_and_accumulates() {
        let mut dst = AudioFrame::from_interleaved(
            &[0.2, 0.4, -0.2, -0.4],
            48_000,
            SpeakerLayout::Stereo,
            0,
        );
        let src = AudioFrame::from_interleaved(
            &[0.5, -0.5, 1.0, 0.5],
            48_000,
            SpeakerLayout::Stereo,
            0,
        );

        dst.mix_add(&src, 0.5);
        assert!((dst.planes[0][0] - 0.45).abs() < 1e-6);
        assert!((dst.planes[1][0] - 0.15).abs() < 1e-6);
        assert!((dst.planes[0][1] - 0.30).abs() < 1e-6);
        assert!((dst.planes[1][1] - (-0.15)).abs() < 1e-6);

        // Non-finite or zero gain must not modify dst.
        let before = dst.clone();
        dst.mix_add(&src, 0.0);
        dst.mix_add(&src, f32::NAN);
        dst.mix_add(&src, f32::INFINITY);
        assert_eq!(dst, before);
    }

    #[test]
    fn clamp_and_sanitize_replaces_non_finite_and_clamps() {
        let mut frame = AudioFrame::silence(48_000, SpeakerLayout::Stereo, 5, 0);
        frame.planes[0] = vec![f32::NAN, f32::INFINITY, f32::NEG_INFINITY, 2.5, -3.0];
        frame.planes[1] = vec![-1.0, -0.25, 0.0, 0.75, 1.0];

        frame.clamp_and_sanitize();
        assert_eq!(frame.planes[0], vec![0.0, 0.0, 0.0, 1.0, -1.0]);
        assert_eq!(frame.planes[1], vec![-1.0, -0.25, 0.0, 0.75, 1.0]);
    }

    #[test]
    fn balance_sine_law_dead_zone_extremes_and_constant_power() {
        // Center dead-zone [0.49, 0.51] must be an exact no-op.
        for center_bal in [0.49_f32, 0.50, 0.51] {
            let mut frame = AudioFrame::from_interleaved(
                &[0.8, 0.6, -0.4, 0.2],
                48_000,
                SpeakerLayout::Stereo,
                0,
            );
            let original = frame.clone();
            frame.apply_balance_sine_law(center_bal);
            assert_eq!(frame, original);
        }

        // Hard left (0.0): left unity, right silenced.
        let mut hard_left = AudioFrame::from_interleaved(&[0.8, 0.6], 48_000, SpeakerLayout::Stereo, 0);
        hard_left.apply_balance_sine_law(0.0);
        assert!((hard_left.planes[0][0] - 0.8).abs() < 1e-6);
        assert!(hard_left.planes[1][0].abs() < 1e-6);

        // Hard right (1.0): left silenced, right unity.
        let mut hard_right = AudioFrame::from_interleaved(&[0.8, 0.6], 48_000, SpeakerLayout::Stereo, 0);
        hard_right.apply_balance_sine_law(1.0);
        assert!(hard_right.planes[0][0].abs() < 1e-6);
        assert!((hard_right.planes[1][0] - 0.6).abs() < 1e-6);

        // Constant-power invariant: L_gain^2 + R_gain^2 == 1.0.
        for bal in [0.1_f32, 0.25, 0.75, 0.9] {
            let mut unit = AudioFrame::from_interleaved(&[1.0, 1.0], 48_000, SpeakerLayout::Stereo, 0);
            unit.apply_balance_sine_law(bal);
            let l = unit.planes[0][0];
            let r = unit.planes[1][0];
            assert!((l * l + r * r - 1.0).abs() < 1e-5, "constant power failed at balance={bal}");
            if bal < 0.5 {
                assert!(l > r);
            } else {
                assert!(r > l);
            }
        }

        // Non-stereo layouts are unaffected.
        let mut mono = AudioFrame::from_interleaved(&[0.7, -0.3], 48_000, SpeakerLayout::Mono, 0);
        let mono_orig = mono.clone();
        mono.apply_balance_sine_law(0.0);
        assert_eq!(mono, mono_orig);

        let mut surround = AudioFrame::silence(48_000, SpeakerLayout::Surround5_1, 2, 0);
        surround.planes[0] = vec![0.5, -0.5];
        surround.planes[1] = vec![0.25, -0.25];
        let surround_orig = surround.clone();
        surround.apply_balance_sine_law(1.0);
        assert_eq!(surround, surround_orig);
    }

    #[test]
    fn downmix_to_mono_in_place_averages_all_channels() {
        let mut stereo = AudioFrame::from_interleaved(
            &[1.0, 0.0, 0.6, -0.2, -0.4, -0.8],
            48_000,
            SpeakerLayout::Stereo,
            0,
        );
        stereo.downmix_to_mono_in_place();
        let expected = [0.5_f32, 0.2, -0.6];
        for (i, &exp) in expected.iter().enumerate() {
            assert!((stereo.planes[0][i] - exp).abs() < 1e-6);
            assert!((stereo.planes[1][i] - exp).abs() < 1e-6);
        }

        // 5.1 downmix copies 6-channel arithmetic mean to every plane.
        let mut surround = AudioFrame::from_interleaved(
            &[0.6, 0.3, 0.9, 0.0, 0.3, 0.3],
            48_000,
            SpeakerLayout::Surround5_1,
            0,
        );
        surround.downmix_to_mono_in_place();
        for plane in &surround.planes {
            assert!((plane[0] - 0.4).abs() < 1e-6);
        }

        // Mono frame stays unchanged.
        let mut mono = AudioFrame::from_interleaved(&[0.42, -0.17], 48_000, SpeakerLayout::Mono, 0);
        let mono_orig = mono.clone();
        mono.downmix_to_mono_in_place();
        assert_eq!(mono, mono_orig);
    }
}
