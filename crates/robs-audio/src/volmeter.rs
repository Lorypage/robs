//! Sample-peak and 5× Whittaker-Shannon true-peak audio volume metering with
//! OBS Studio UI ballistics.
//!
//! [`Volmeter`] measures per-channel RMS magnitude, post-fader peak (either
//! [`PeakMeterType::SamplePeak`] or 5× oversampled [`PeakMeterType::TruePeak`]),
//! and pre-fader input peak, then advances peak decay, 20-second peak hold,
//! 1-second input peak hold, 300 ms VU magnitude integration, 0.5-second idle
//! reset, and 1-second clip latching in [`Volmeter::tick_ballistics`].

use serde::{Deserialize, Serialize};

use crate::buffer::{AudioFrame, MAX_AUDIO_CHANNELS};
use crate::fader::mul_to_db;

/// 4-tap Whittaker-Shannon normalized sinc kernels for 5× oversampling.
///
/// For four consecutive samples `[s0, s1, s2, s3]` located at
/// `x = -1.5, -0.5, +0.5, +1.5`, each row interpolates an inter-sample point
/// at `t = -0.3, -0.1, +0.1, +0.3` respectively.
const TRUE_PEAK_COEFFS: [[f32; 4]; 4] = [
    [-0.155_915, 0.935_489, 0.233_872, -0.103_943], // t = -0.3
    [-0.216_236, 0.756_827, 0.504_551, -0.189_207], // t = -0.1
    [-0.189_207, 0.504_551, 0.756_827, -0.216_236], // t = +0.1
    [-0.103_943, 0.233_872, 0.935_489, -0.155_915], // t = +0.3
];

/// Post-fader peak-hold retention duration in seconds.
const PEAK_HOLD_DURATION_SEC: f32 = 20.0;

/// Pre-fader input peak-hold retention duration in seconds.
const INPUT_PEAK_HOLD_DURATION_SEC: f32 = 1.0;

/// VU magnitude integration time constant in seconds (99% in 300 ms).
const MAGNITUDE_INTEGRATION_TIME_SEC: f32 = 0.3;

/// VU magnitude integration factor paired with [`MAGNITUDE_INTEGRATION_TIME_SEC`].
const MAGNITUDE_INTEGRATION_FACTOR: f32 = 0.99;

/// Duration without new audio frames before meter levels reset to `-inf`.
const IDLE_TIMEOUT_SEC: f32 = 0.5;

/// Duration that a clip indicator remains latched after a `>= 0.0 dB` peak.
const CLIP_LATCH_DURATION_SEC: f32 = 1.0;

/// Lower display floor in decibels for VU magnitude smoothing.
const MINIMUM_LEVEL_DB: f32 = -60.0;

/// Full-scale clip threshold in decibels.
const CLIP_LEVEL_DB: f32 = 0.0;

/// Peak detection algorithm used by [`Volmeter`].
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum PeakMeterType {
    /// Standard sample-peak measurement (`max |x[n]|`).
    #[default]
    SamplePeak,
    /// 5× oversampled 4-tap Whittaker-Shannon sinc true-peak measurement.
    TruePeak,
}

/// Linear decibel peak-decay profile matching OBS Studio's meter presets.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum MeterDecayRate {
    /// Fast decay: 40 dB per 1.7 seconds (`23.53` dB/s).
    #[default]
    Fast,
    /// Medium decay (Type I PPM): 20 dB per 1.7 seconds (`11.76` dB/s).
    Medium,
    /// Slow decay (Type II PPM): 24 dB per 2.8 seconds (`8.57` dB/s).
    Slow,
}

impl MeterDecayRate {
    /// Returns the linear peak decay rate in decibels per second.
    #[must_use]
    pub fn db_per_sec(self) -> f32 {
        match self {
            Self::Fast => 23.53,
            Self::Medium => 11.76,
            Self::Slow => 8.57,
        }
    }
}

/// Instantaneous UI-ready metering readings for a single audio channel.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ChannelMeter {
    /// Smoothed VU RMS magnitude in dBFS.
    pub magnitude_db: f32,
    /// Decaying post-fader peak level in dBFS (or dBTP in true-peak mode).
    pub peak_db: f32,
    /// 20-second post-fader peak-hold level in dBFS (or dBTP).
    pub peak_hold_db: f32,
    /// 1-second pre-fader (unscaled input) peak-hold level in dBFS (or dBTP).
    pub input_peak_db: f32,
    /// Whether the channel has clipped (`>= 0.0 dB`) within the last second.
    pub clipped: bool,
}

/// Snapshot of all active channel readings from a [`Volmeter`].
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct VolmeterSnapshot {
    /// Per-channel meter values in speaker-layout channel order.
    pub channels: Vec<ChannelMeter>,
}

#[derive(Copy, Clone, Debug)]
struct ChannelState {
    prev_samples: [f32; 4],
    current_magnitude_db: f32,
    current_peak_db: f32,
    current_input_peak_db: f32,
    display_magnitude_db: f32,
    display_peak_db: f32,
    display_peak_hold_db: f32,
    peak_hold_elapsed_sec: f32,
    display_input_peak_hold_db: f32,
    input_peak_hold_elapsed_sec: f32,
    clip_latch_remaining_sec: f32,
}

impl ChannelState {
    const fn silent() -> Self {
        Self {
            prev_samples: [0.0; 4],
            current_magnitude_db: f32::NEG_INFINITY,
            current_peak_db: f32::NEG_INFINITY,
            current_input_peak_db: f32::NEG_INFINITY,
            display_magnitude_db: f32::NEG_INFINITY,
            display_peak_db: f32::NEG_INFINITY,
            display_peak_hold_db: f32::NEG_INFINITY,
            peak_hold_elapsed_sec: 0.0,
            display_input_peak_hold_db: f32::NEG_INFINITY,
            input_peak_hold_elapsed_sec: 0.0,
            clip_latch_remaining_sec: 0.0,
        }
    }

    fn reset_levels_for_idle(&mut self) {
        self.current_magnitude_db = f32::NEG_INFINITY;
        self.current_peak_db = f32::NEG_INFINITY;
        self.current_input_peak_db = f32::NEG_INFINITY;
        self.display_magnitude_db = f32::NEG_INFINITY;
        self.display_peak_db = f32::NEG_INFINITY;
        self.display_peak_hold_db = f32::NEG_INFINITY;
        self.peak_hold_elapsed_sec = 0.0;
        self.display_input_peak_hold_db = f32::NEG_INFINITY;
        self.input_peak_hold_elapsed_sec = 0.0;
    }

    fn to_channel_meter(&self) -> ChannelMeter {
        ChannelMeter {
            magnitude_db: self.display_magnitude_db,
            peak_db: self.display_peak_db,
            peak_hold_db: self.display_peak_hold_db,
            input_peak_db: self.display_input_peak_hold_db,
            clipped: self.clip_latch_remaining_sec > 0.0,
        }
    }
}

/// Real-time audio volume meter with sample/true-peak detection and OBS UI ballistics.
#[derive(Clone, Debug)]
pub struct Volmeter {
    peak_type: PeakMeterType,
    decay_rate: MeterDecayRate,
    channel_count: usize,
    idle_elapsed_sec: f32,
    has_received_audio: bool,
    channels: [ChannelState; MAX_AUDIO_CHANNELS],
}

impl Default for Volmeter {
    fn default() -> Self {
        Self::new(PeakMeterType::default(), MeterDecayRate::default())
    }
}

impl Volmeter {
    /// Creates a new [`Volmeter`] with the given peak detection algorithm and decay profile.
    #[must_use]
    pub fn new(peak_type: PeakMeterType, decay_rate: MeterDecayRate) -> Self {
        Self {
            peak_type,
            decay_rate,
            channel_count: 0,
            idle_elapsed_sec: 0.0,
            has_received_audio: false,
            channels: [ChannelState::silent(); MAX_AUDIO_CHANNELS],
        }
    }

    /// Returns the currently configured peak detection mode.
    #[must_use]
    pub fn peak_type(&self) -> PeakMeterType {
        self.peak_type
    }

    /// Returns the currently configured peak decay rate profile.
    #[must_use]
    pub fn decay_rate(&self) -> MeterDecayRate {
        self.decay_rate
    }

    /// Changes the peak detection algorithm (`SamplePeak` or `TruePeak`).
    pub fn set_peak_type(&mut self, peak_type: PeakMeterType) {
        self.peak_type = peak_type;
    }

    /// Changes the linear peak decay rate (`Fast`, `Medium`, or `Slow`).
    pub fn set_decay_rate(&mut self, decay_rate: MeterDecayRate) {
        self.decay_rate = decay_rate;
    }

    /// Analyzes a planar [`AudioFrame`] and updates instantaneous peak, input peak,
    /// and RMS magnitude readings.
    ///
    /// - `volume_mul` scales the post-fader `magnitude_db` and `peak_db` readings.
    /// - When `muted` is `true`, post-fader levels are treated as `0.0` (`-inf` dB)
    ///   while `input_peak_db` continues reflecting the unscaled input peak.
    /// - Immediate attack ballistics (peak attack, hold capture, and clip latching)
    ///   are applied right away so bursts shorter than the UI redraw interval are
    ///   never missed.
    pub fn process(&mut self, frame: &AudioFrame, volume_mul: f32, muted: bool) {
        let nr_channels = frame.channels().min(MAX_AUDIO_CHANNELS);
        self.channel_count = nr_channels;
        self.has_received_audio = true;
        self.idle_elapsed_sec = 0.0;

        let post_gain = if muted || !volume_mul.is_finite() {
            0.0
        } else {
            volume_mul.max(0.0)
        };

        for ch in 0..nr_channels {
            let plane = &frame.planes[ch];
            let samples = &plane[..plane.len().min(frame.frames)];

            let (raw_peak, rms) = match self.peak_type {
                PeakMeterType::SamplePeak => {
                    let (peak, rms) = compute_sample_peak_and_rms(samples);
                    update_prev_samples(&mut self.channels[ch].prev_samples, samples);
                    (peak, rms)
                }
                PeakMeterType::TruePeak => {
                    let peak = compute_true_peak(&mut self.channels[ch].prev_samples, samples);
                    (peak, compute_rms(samples))
                }
            };

            let state = &mut self.channels[ch];
            state.current_magnitude_db = mul_to_db(rms * post_gain);
            state.current_peak_db = mul_to_db(raw_peak * post_gain);
            state.current_input_peak_db = mul_to_db(raw_peak);

            update_channel_ballistics(state, self.decay_rate.db_per_sec(), 0.0);
        }
    }

    /// Advances all UI ballistics by `dt_sec` seconds.
    ///
    /// Applies:
    /// - Linear dB peak decay according to [`MeterDecayRate::db_per_sec`].
    /// - 20-second post-fader peak hold and 1-second pre-fader input peak hold.
    /// - 300 ms VU magnitude smoothing (`displayMag += (cur - displayMag) * (dt / 0.3) * 0.99`).
    /// - 1.0-second clip latch decay.
    /// - 0.5-second idle timeout resetting levels to `-inf` when no frames arrive.
    pub fn tick_ballistics(&mut self, dt_sec: f32) {
        if !dt_sec.is_finite() || dt_sec < 0.0 {
            return;
        }

        let decay_rate = self.decay_rate.db_per_sec();
        for ch in 0..self.channel_count {
            update_channel_ballistics(&mut self.channels[ch], decay_rate, dt_sec);
        }

        if self.has_received_audio {
            self.idle_elapsed_sec += dt_sec;
            if self.idle_elapsed_sec > IDLE_TIMEOUT_SEC {
                for ch in 0..self.channel_count {
                    self.channels[ch].reset_levels_for_idle();
                }
            }
        }
    }

    /// Captures the current per-channel display readings as a [`VolmeterSnapshot`].
    #[must_use]
    pub fn snapshot(&self) -> VolmeterSnapshot {
        let channels = self.channels[..self.channel_count]
            .iter()
            .map(ChannelState::to_channel_meter)
            .collect();
        VolmeterSnapshot { channels }
    }

    /// Resets all metering levels, hold timers, clip latches, idle timers, and
    /// true-peak interpolation history to their silent initial state.
    pub fn reset(&mut self) {
        self.idle_elapsed_sec = 0.0;
        self.has_received_audio = false;
        self.channels = [ChannelState::silent(); MAX_AUDIO_CHANNELS];
    }
}

fn sanitize_sample(sample: f32) -> f32 {
    if sample.is_finite() {
        sample
    } else {
        0.0
    }
}

/// Fused single-pass sample-peak + RMS computation (halves memory reads per audio packet).
fn compute_sample_peak_and_rms(samples: &[f32]) -> (f32, f32) {
    if samples.is_empty() {
        return (0.0, 0.0);
    }
    let mut peak = 0.0_f32;
    let mut sum_sq = 0.0_f64;
    for &sample in samples {
        let s = sanitize_sample(sample);
        let a = s.abs();
        if a > peak {
            peak = a;
        }
        let sf = f64::from(s);
        sum_sq += sf * sf;
    }
    let rms = (sum_sq / samples.len() as f64).sqrt() as f32;
    (peak, rms)
}

fn compute_true_peak(prev_samples: &mut [f32; 4], samples: &[f32]) -> f32 {
    let mut work = *prev_samples;
    let mut peak = 0.0_f32;

    for &sample in samples {
        let s = sanitize_sample(sample);
        peak = peak.max(s.abs());

        work = [work[1], work[2], work[3], s];
        for coeffs in &TRUE_PEAK_COEFFS {
            let interp = work[0] * coeffs[0]
                + work[1] * coeffs[1]
                + work[2] * coeffs[2]
                + work[3] * coeffs[3];
            peak = peak.max(interp.abs());
        }
    }

    *prev_samples = work;
    peak
}

fn update_prev_samples(prev_samples: &mut [f32; 4], samples: &[f32]) {
    let len = samples.len();
    match len {
        0 => {}
        1 => {
            *prev_samples = [
                prev_samples[1],
                prev_samples[2],
                prev_samples[3],
                sanitize_sample(samples[0]),
            ];
        }
        2 => {
            *prev_samples = [
                prev_samples[2],
                prev_samples[3],
                sanitize_sample(samples[0]),
                sanitize_sample(samples[1]),
            ];
        }
        3 => {
            *prev_samples = [
                prev_samples[3],
                sanitize_sample(samples[0]),
                sanitize_sample(samples[1]),
                sanitize_sample(samples[2]),
            ];
        }
        _ => {
            *prev_samples = [
                sanitize_sample(samples[len - 4]),
                sanitize_sample(samples[len - 3]),
                sanitize_sample(samples[len - 2]),
                sanitize_sample(samples[len - 1]),
            ];
        }
    }
}

fn compute_rms(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }

    let mut sum_sq = 0.0_f64;
    for &sample in samples {
        let v = f64::from(sanitize_sample(sample));
        sum_sq += v * v;
    }

    (sum_sq / (samples.len() as f64)).sqrt() as f32
}

fn update_channel_ballistics(ch: &mut ChannelState, decay_db_per_sec: f32, dt_sec: f32) {
    // 1. Post-fader peak: instant attack, linear dB/s decay.
    if ch.current_peak_db >= ch.display_peak_db || ch.display_peak_db.is_nan() {
        ch.display_peak_db = ch.current_peak_db;
    } else if dt_sec > 0.0 {
        let decayed = ch.display_peak_db - decay_db_per_sec * dt_sec;
        ch.display_peak_db = decayed.max(ch.current_peak_db);
    }

    // 2. Post-fader peak hold (20 seconds).
    if ch.current_peak_db >= ch.display_peak_hold_db || !ch.display_peak_hold_db.is_finite() {
        ch.display_peak_hold_db = ch.current_peak_db;
        ch.peak_hold_elapsed_sec = 0.0;
    } else if dt_sec > 0.0 {
        ch.peak_hold_elapsed_sec += dt_sec;
        if ch.peak_hold_elapsed_sec >= PEAK_HOLD_DURATION_SEC {
            ch.display_peak_hold_db = ch.current_peak_db;
            ch.peak_hold_elapsed_sec = 0.0;
        }
    }

    // 3. Pre-fader input peak hold (1 second).
    if ch.current_input_peak_db >= ch.display_input_peak_hold_db
        || !ch.display_input_peak_hold_db.is_finite()
    {
        ch.display_input_peak_hold_db = ch.current_input_peak_db;
        ch.input_peak_hold_elapsed_sec = 0.0;
    } else if dt_sec > 0.0 {
        ch.input_peak_hold_elapsed_sec += dt_sec;
        if ch.input_peak_hold_elapsed_sec >= INPUT_PEAK_HOLD_DURATION_SEC {
            ch.display_input_peak_hold_db = ch.current_input_peak_db;
            ch.input_peak_hold_elapsed_sec = 0.0;
        }
    }

    // 4. VU magnitude smoothing (99% in 300 ms).
    if !ch.display_magnitude_db.is_finite() {
        ch.display_magnitude_db = ch.current_magnitude_db;
    } else if dt_sec > 0.0 {
        let target = if ch.current_magnitude_db.is_finite() {
            ch.current_magnitude_db
        } else {
            MINIMUM_LEVEL_DB
        };
        let alpha = ((dt_sec / MAGNITUDE_INTEGRATION_TIME_SEC) * MAGNITUDE_INTEGRATION_FACTOR)
            .min(1.0);
        let next = ch.display_magnitude_db + (target - ch.display_magnitude_db) * alpha;
        ch.display_magnitude_db = next.clamp(MINIMUM_LEVEL_DB, CLIP_LEVEL_DB);
    }

    // 5. Clip latch (1.0 second when post-fader peak >= 0.0 dB).
    if ch.current_peak_db >= CLIP_LEVEL_DB {
        ch.clip_latch_remaining_sec = CLIP_LATCH_DURATION_SEC;
    } else if dt_sec > 0.0 && ch.clip_latch_remaining_sec > 0.0 {
        ch.clip_latch_remaining_sec = (ch.clip_latch_remaining_sec - dt_sec).max(0.0);
    }
}

#[cfg(test)]
mod tests {
    use std::f32::consts::{FRAC_PI_4, PI};

    use robs_core::types::SpeakerLayout;

    use super::*;
    use crate::fader::db_to_mul;

    fn dc_frame(level: f32, frames: usize, layout: SpeakerLayout) -> AudioFrame {
        let mut frame = AudioFrame::silence(48_000, layout, frames, 0);
        for plane in &mut frame.planes {
            plane.fill(level);
        }
        frame
    }

    #[test]
    fn decay_rate_constants_and_defaults() {
        assert_eq!(PeakMeterType::default(), PeakMeterType::SamplePeak);
        assert_eq!(MeterDecayRate::default(), MeterDecayRate::Fast);
        assert!((MeterDecayRate::Fast.db_per_sec() - 23.53).abs() < 1e-6);
        assert!((MeterDecayRate::Medium.db_per_sec() - 11.76).abs() < 1e-6);
        assert!((MeterDecayRate::Slow.db_per_sec() - 8.57).abs() < 1e-6);
    }

    #[test]
    fn sample_peak_rms_volume_and_mute() {
        let mut meter = Volmeter::new(PeakMeterType::SamplePeak, MeterDecayRate::Fast);

        // Stereo frame: left = 0.5 DC (-6.02 dB), right = 0.25 DC (-12.04 dB).
        let mut frame = AudioFrame::silence(48_000, SpeakerLayout::Stereo, 256, 0);
        frame.planes[0].fill(0.5);
        frame.planes[1].fill(-0.25);

        // Apply -6 dB fader gain (~0.501187).
        let gain = db_to_mul(-6.0);
        meter.process(&frame, gain, false);

        let snap = meter.snapshot();
        assert_eq!(snap.channels.len(), 2);
        assert!((snap.channels[0].peak_db - (mul_to_db(0.5) - 6.0)).abs() < 1e-4);
        assert!((snap.channels[0].magnitude_db - (mul_to_db(0.5) - 6.0)).abs() < 1e-4);
        assert!((snap.channels[0].input_peak_db - mul_to_db(0.5)).abs() < 1e-4);
        assert!(!snap.channels[0].clipped);

        assert!((snap.channels[1].peak_db - (mul_to_db(0.25) - 6.0)).abs() < 1e-4);
        assert!((snap.channels[1].input_peak_db - mul_to_db(0.25)).abs() < 1e-4);

        // Muting silences post-fader peak/magnitude but preserves pre-fader input_peak_db.
        meter.reset();
        meter.process(&frame, 1.0, true);
        let muted_snap = meter.snapshot();
        assert_eq!(muted_snap.channels[0].peak_db, f32::NEG_INFINITY);
        assert_eq!(muted_snap.channels[0].magnitude_db, f32::NEG_INFINITY);
        assert!((muted_snap.channels[0].input_peak_db - mul_to_db(0.5)).abs() < 1e-4);
    }

    #[test]
    fn true_peak_detects_intersample_overshoot_on_45_deg_sine() {
        // A 45°-phase fs/4 (quarter-sample-rate) sine wave has sample values
        // strictly equal to +/-sin(45°) = +/-0.707107 (-3.01 dBFS), while the
        // reconstructed waveform peaks at 1.0 (0 dBTP) between samples.
        let mut frame = AudioFrame::silence(48_000, SpeakerLayout::Mono, 64, 0);
        for (n, sample) in frame.planes[0].iter_mut().enumerate() {
            *sample = (FRAC_PI_4 + (n as f32) * (PI / 2.0)).sin();
        }

        let mut sample_meter = Volmeter::new(PeakMeterType::SamplePeak, MeterDecayRate::Fast);
        let mut true_meter = Volmeter::new(PeakMeterType::TruePeak, MeterDecayRate::Fast);

        sample_meter.process(&frame, 1.0, false);
        true_meter.process(&frame, 1.0, false);

        let sp_db = sample_meter.snapshot().channels[0].peak_db;
        let tp_db = true_meter.snapshot().channels[0].peak_db;

        // Sample peak sits at -3.01 dBFS; 5x sinc true peak detects inter-sample overshoot (> 0 dB).
        assert!((sp_db - (-3.0103)).abs() < 1e-3, "expected ~-3.01 dBFS, got {sp_db}");
        assert!(
            tp_db > sp_db + 3.0,
            "expected true peak ({tp_db} dB) to overshoot sample peak ({sp_db} dB) by > 3 dB"
        );
        assert!(tp_db > 0.0, "expected inter-sample peak > 0 dB, got {tp_db}");

        // Also check Nyquist/4 (fs/8) at 22.5° phase where consecutive samples
        // straddle the crest at cos(22.5°) = 0.9239 (-0.688 dBFS).
        let mut nyq4_frame = AudioFrame::silence(48_000, SpeakerLayout::Mono, 64, 0);
        for (n, sample) in nyq4_frame.planes[0].iter_mut().enumerate() {
            *sample = (PI / 8.0 + (n as f32) * (PI / 4.0)).sin();
        }
        let mut sp_nyq4 = Volmeter::new(PeakMeterType::SamplePeak, MeterDecayRate::Fast);
        let mut tp_nyq4 = Volmeter::new(PeakMeterType::TruePeak, MeterDecayRate::Fast);
        sp_nyq4.process(&nyq4_frame, 1.0, false);
        tp_nyq4.process(&nyq4_frame, 1.0, false);
        assert!(
            tp_nyq4.snapshot().channels[0].peak_db > sp_nyq4.snapshot().channels[0].peak_db + 0.5
        );
    }

    #[test]
    fn true_peak_carries_four_sample_history_across_frames() {
        // Generate a 45°-phase fs/4 sine wave and compare one contiguous 32-sample
        // frame against feeding 3-sample chunks across frame boundaries.
        let total = 32;
        let samples: Vec<f32> = (0..total)
            .map(|n| (FRAC_PI_4 + (n as f32) * (PI / 2.0)).sin())
            .collect();

        let full_frame = AudioFrame::from_interleaved(&samples, 48_000, SpeakerLayout::Mono, 0);
        let mut full_meter = Volmeter::new(PeakMeterType::TruePeak, MeterDecayRate::Fast);
        full_meter.process(&full_frame, 1.0, false);
        let expected_peak = full_meter.snapshot().channels[0].peak_db;

        let mut chunked_meter = Volmeter::new(PeakMeterType::TruePeak, MeterDecayRate::Fast);
        for chunk in samples.chunks(3) {
            let chunk_frame = AudioFrame::from_interleaved(chunk, 48_000, SpeakerLayout::Mono, 0);
            chunked_meter.process(&chunk_frame, 1.0, false);
        }
        let chunked_peak = chunked_meter.snapshot().channels[0].peak_hold_db;

        assert!(
            (chunked_peak - expected_peak).abs() < 1e-5,
            "chunked true peak ({chunked_peak}) diverged from contiguous ({expected_peak})"
        );
    }

    #[test]
    fn peak_decay_peak_hold_and_input_peak_hold_ballistics() {
        let mut meter = Volmeter::new(PeakMeterType::SamplePeak, MeterDecayRate::Medium);
        let loud = dc_frame(db_to_mul(-6.0), 64, SpeakerLayout::Mono);
        let quiet = dc_frame(db_to_mul(-40.0), 64, SpeakerLayout::Mono);

        // Initial loud burst at -6 dB.
        meter.process(&loud, 1.0, false);
        let snap0 = meter.snapshot().channels[0].clone();
        assert!((snap0.peak_db - (-6.0)).abs() < 1e-4);
        assert!((snap0.peak_hold_db - (-6.0)).abs() < 1e-4);
        assert!((snap0.input_peak_db - (-6.0)).abs() < 1e-4);

        // Switch to quiet (-40 dB) and tick 0.5 s in 0.1 s steps (feeding quiet
        // frames to keep the stream active and prevent idle reset).
        for _ in 0..5 {
            meter.process(&quiet, 1.0, false);
            meter.tick_ballistics(0.1);
        }

        let after_half_sec = meter.snapshot().channels[0].clone();
        let expected_decayed = -6.0 - MeterDecayRate::Medium.db_per_sec() * 0.5;
        assert!(
            (after_half_sec.peak_db - expected_decayed).abs() < 1e-3,
            "expected peak {expected_decayed} dB, got {}",
            after_half_sec.peak_db
        );
        // Both holds are still retained at 0.5 s.
        assert!((after_half_sec.peak_hold_db - (-6.0)).abs() < 1e-4);
        assert!((after_half_sec.input_peak_db - (-6.0)).abs() < 1e-4);

        // Advance another 0.6 s (total 1.1 s): input peak hold (1 s) must drop to -40 dB,
        // while 20 s peak hold must remain at -6 dB.
        for _ in 0..6 {
            meter.process(&quiet, 1.0, false);
            meter.tick_ballistics(0.1);
        }
        let after_1_1s = meter.snapshot().channels[0].clone();
        assert!((after_1_1s.input_peak_db - (-40.0)).abs() < 1e-4);
        assert!((after_1_1s.peak_hold_db - (-6.0)).abs() < 1e-4);

        // Advance up to 19.5 s total: 20 s peak hold still retained.
        for _ in 0..184 {
            meter.process(&quiet, 1.0, false);
            meter.tick_ballistics(0.1);
        }
        assert!((meter.snapshot().channels[0].peak_hold_db - (-6.0)).abs() < 1e-4);

        // Cross the 20.0 s mark: peak hold drops to active signal (-40 dB).
        for _ in 0..10 {
            meter.process(&quiet, 1.0, false);
            meter.tick_ballistics(0.1);
        }
        assert!((meter.snapshot().channels[0].peak_hold_db - (-40.0)).abs() < 1e-4);
    }

    #[test]
    fn vu_magnitude_smoothing_matches_obs_formula() {
        let mut meter = Volmeter::new(PeakMeterType::SamplePeak, MeterDecayRate::Fast);
        let initial = dc_frame(db_to_mul(-20.0), 64, SpeakerLayout::Mono);
        let stepped = dc_frame(db_to_mul(-10.0), 64, SpeakerLayout::Mono);

        // First frame initializes display magnitude directly to -20 dB.
        meter.process(&initial, 1.0, false);
        assert!((meter.snapshot().channels[0].magnitude_db - (-20.0)).abs() < 1e-4);

        // Step to -10 dB and tick dt = 0.03 s.
        meter.process(&stepped, 1.0, false);
        meter.tick_ballistics(0.03);

        let expected = -20.0 + (-10.0 - (-20.0)) * (0.03 / 0.3) * 0.99;
        let actual = meter.snapshot().channels[0].magnitude_db;
        assert!(
            (actual - expected).abs() < 1e-4,
            "expected VU magnitude {expected}, got {actual}"
        );
    }

    #[test]
    fn idle_timeout_resets_levels_and_clip_latch_lasts_one_second() {
        let mut meter = Volmeter::new(PeakMeterType::SamplePeak, MeterDecayRate::Fast);
        let clipping = dc_frame(1.0, 64, SpeakerLayout::Mono);
        let quiet = dc_frame(db_to_mul(-30.0), 64, SpeakerLayout::Mono);

        meter.process(&clipping, 1.0, false);
        assert!(meter.snapshot().channels[0].clipped);

        // Feed quiet frames while ticking 0.6 s: clip latch (1.0 s) stays active.
        for _ in 0..6 {
            meter.process(&quiet, 1.0, false);
            meter.tick_ballistics(0.1);
        }
        assert!(meter.snapshot().channels[0].clipped);

        // After 1.0 s total, clip latch clears.
        for _ in 0..4 {
            meter.process(&quiet, 1.0, false);
            meter.tick_ballistics(0.1);
        }
        assert!(!meter.snapshot().channels[0].clipped);

        // Now stop sending audio for > 0.5 s: idle timeout resets levels to -inf.
        meter.tick_ballistics(0.3);
        assert!(meter.snapshot().channels[0].peak_db.is_finite());
        meter.tick_ballistics(0.3);
        let idle_snap = meter.snapshot().channels[0].clone();
        assert_eq!(idle_snap.peak_db, f32::NEG_INFINITY);
        assert_eq!(idle_snap.peak_hold_db, f32::NEG_INFINITY);
        assert_eq!(idle_snap.input_peak_db, f32::NEG_INFINITY);
        assert_eq!(idle_snap.magnitude_db, f32::NEG_INFINITY);
    }

    #[test]
    fn runtime_settings_and_reset() {
        let mut meter = Volmeter::default();
        meter.set_peak_type(PeakMeterType::TruePeak);
        meter.set_decay_rate(MeterDecayRate::Slow);
        assert_eq!(meter.peak_type(), PeakMeterType::TruePeak);
        assert_eq!(meter.decay_rate(), MeterDecayRate::Slow);

        let loud = dc_frame(1.0, 32, SpeakerLayout::Stereo);
        meter.process(&loud, 1.0, false);
        assert!(meter.snapshot().channels[0].clipped);

        meter.reset();
        let snap = meter.snapshot();
        assert_eq!(snap.channels.len(), 2);
        for ch in &snap.channels {
            assert_eq!(ch.peak_db, f32::NEG_INFINITY);
            assert_eq!(ch.peak_hold_db, f32::NEG_INFINITY);
            assert_eq!(ch.input_peak_db, f32::NEG_INFINITY);
            assert_eq!(ch.magnitude_db, f32::NEG_INFINITY);
            assert!(!ch.clipped);
        }
    }
}
