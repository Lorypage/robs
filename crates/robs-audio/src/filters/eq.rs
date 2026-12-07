//! Spectral and equalization audio filters.
//!
//! Implements OBS's [`ThreeBandEqFilter`] (`"basic_eq_filter"`) and the clean-room
//! pure-Rust [`SpectralNoiseSuppressFilter`] (`"noise_suppress_filter"`).

use std::f32::consts::PI;

use serde::{Deserialize, Serialize};

use crate::buffer::AudioFrame;
use crate::fader::db_to_mul;
use crate::filters::AudioFilter;

const DEFAULT_SAMPLE_RATE: u32 = 48_000;

/// Sanitizes a potentially non-finite float to `fallback`, then clamps to `[min, max]`.
#[inline]
fn sanitize_clamp(val: f32, min: f32, max: f32, fallback: f32) -> f32 {
    if val.is_finite() {
        val.clamp(min, max)
    } else {
        fallback
    }
}

// ============================================================================
// Filter 8: 3-Band Equalizer
// ============================================================================

/// Low-band crossover frequency in Hertz (`800 Hz`).
pub const EQ_LOW_CROSSOVER_HZ: f32 = 800.0;

/// High-band crossover frequency in Hertz (`5000 Hz`).
pub const EQ_HIGH_CROSSOVER_HZ: f32 = 5000.0;

/// Minimum allowed EQ band gain in decibels (`-20.0 dB`).
pub const EQ_MIN_DB: f32 = -20.0;

/// Maximum allowed EQ band gain in decibels (`+20.0 dB`).
pub const EQ_MAX_DB: f32 = 20.0;

/// Anti-denormal DC offset epsilon (`1 / (2^32 - 1)`), matching OBS's 3-band EQ.
const EQ_EPSILON: f32 = 1.0 / 4_294_967_295.0;

/// Configuration for [`ThreeBandEqFilter`].
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ThreeBandEqConfig {
    /// Low-band gain in dB (`-20.0..=20.0`, default `0.0`), below 800 Hz.
    pub low_db: f32,
    /// Mid-band gain in dB (`-20.0..=20.0`, default `0.0`), 800 Hz to 5 kHz.
    pub mid_db: f32,
    /// High-band gain in dB (`-20.0..=20.0`, default `0.0`), above 5 kHz.
    pub high_db: f32,
}

impl Default for ThreeBandEqConfig {
    fn default() -> Self {
        Self {
            low_db: 0.0,
            mid_db: 0.0,
            high_db: 0.0,
        }
    }
}

impl ThreeBandEqConfig {
    /// Returns a copy with all band gains clamped to `[-20.0, 20.0]` dB.
    #[must_use]
    pub fn clamped(self) -> Self {
        Self {
            low_db: sanitize_clamp(self.low_db, EQ_MIN_DB, EQ_MAX_DB, 0.0),
            mid_db: sanitize_clamp(self.mid_db, EQ_MIN_DB, EQ_MAX_DB, 0.0),
            high_db: sanitize_clamp(self.high_db, EQ_MIN_DB, EQ_MAX_DB, 0.0),
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct EqChannelState {
    lf_delay: [f32; 4],
    hf_delay: [f32; 4],
    sample_delay: [f32; 3],
}

/// Three-band equalizer (`id = "basic_eq_filter"`).
///
/// Implements OBS's 4-pole cascaded one-pole crossover at `800 Hz` and `5000 Hz`
/// with 3-sample phase-delay compensation and anti-denormal epsilon injection.
/// When all three bands are at `0.0 dB`, the filter sums to an exact 3-sample delayed
/// pass-through.
#[derive(Debug, Clone)]
pub struct ThreeBandEqFilter {
    config: ThreeBandEqConfig,
    sample_rate: u32,
    lf: f32,
    hf: f32,
    low_gain: f32,
    mid_gain: f32,
    high_gain: f32,
    channels: Vec<EqChannelState>,
    enabled: bool,
}

impl Default for ThreeBandEqFilter {
    fn default() -> Self {
        Self::new(ThreeBandEqConfig::default())
    }
}

impl ThreeBandEqFilter {
    /// Creates a new [`ThreeBandEqFilter`] with the given configuration.
    #[must_use]
    pub fn new(config: ThreeBandEqConfig) -> Self {
        let mut filter = Self {
            config: config.clamped(),
            sample_rate: DEFAULT_SAMPLE_RATE,
            lf: 0.0,
            hf: 0.0,
            low_gain: 1.0,
            mid_gain: 1.0,
            high_gain: 1.0,
            channels: Vec::new(),
            enabled: true,
        };
        filter.recompute_gains();
        filter.recompute_frequencies(DEFAULT_SAMPLE_RATE);
        filter
    }

    /// Returns the current clamped [`ThreeBandEqConfig`].
    #[must_use]
    pub fn config(&self) -> ThreeBandEqConfig {
        self.config
    }

    /// Updates the EQ band gains, clamping each to `[-20.0, 20.0]` dB.
    pub fn set_config(&mut self, config: ThreeBandEqConfig) {
        self.config = config.clamped();
        self.recompute_gains();
    }

    fn recompute_gains(&mut self) {
        self.low_gain = db_to_mul(self.config.low_db);
        self.mid_gain = db_to_mul(self.config.mid_db);
        self.high_gain = db_to_mul(self.config.high_db);
    }

    fn recompute_frequencies(&mut self, sample_rate: u32) {
        self.sample_rate = sample_rate.max(1);
        let sr = self.sample_rate as f32;
        self.lf = (2.0 * (PI * (EQ_LOW_CROSSOVER_HZ / sr).min(0.49)).sin()).clamp(0.0, 1.99);
        self.hf = (2.0 * (PI * (EQ_HIGH_CROSSOVER_HZ / sr).min(0.49)).sin()).clamp(0.0, 1.99);
    }

    #[inline]
    fn process_sample(
        lf: f32,
        hf: f32,
        low_gain: f32,
        mid_gain: f32,
        high_gain: f32,
        c: &mut EqChannelState,
        sample: f32,
    ) -> f32 {
        c.lf_delay[0] += lf * (sample - c.lf_delay[0]) + EQ_EPSILON;
        c.lf_delay[1] += lf * (c.lf_delay[0] - c.lf_delay[1]);
        c.lf_delay[2] += lf * (c.lf_delay[1] - c.lf_delay[2]);
        c.lf_delay[3] += lf * (c.lf_delay[2] - c.lf_delay[3]);
        let low = c.lf_delay[3];

        c.hf_delay[0] += hf * (sample - c.hf_delay[0]) + EQ_EPSILON;
        c.hf_delay[1] += hf * (c.hf_delay[0] - c.hf_delay[1]);
        c.hf_delay[2] += hf * (c.hf_delay[1] - c.hf_delay[2]);
        c.hf_delay[3] += hf * (c.hf_delay[2] - c.hf_delay[3]);

        let delayed = c.sample_delay[2];
        let high = delayed - c.hf_delay[3];
        let mid = delayed - (high + low);

        c.sample_delay[2] = c.sample_delay[1];
        c.sample_delay[1] = c.sample_delay[0];
        c.sample_delay[0] = sample;

        low * low_gain + mid * mid_gain + high * high_gain
    }
}

impl AudioFilter for ThreeBandEqFilter {
    fn id(&self) -> &'static str {
        "basic_eq_filter"
    }

    fn name(&self) -> &'static str {
        "3-Band Equalizer"
    }

    fn is_enabled(&self) -> bool {
        self.enabled
    }

    fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
    }

    fn process(&mut self, frame: &mut AudioFrame) {
        if !self.enabled || frame.frames == 0 || frame.planes.is_empty() {
            return;
        }
        if frame.sample_rate != self.sample_rate && frame.sample_rate > 0 {
            self.recompute_frequencies(frame.sample_rate);
        }

        let num_channels = frame.planes.len();
        if self.channels.len() < num_channels {
            self.channels.resize(num_channels, EqChannelState::default());
        }

        let lf = self.lf;
        let hf = self.hf;
        let low_gain = self.low_gain;
        let mid_gain = self.mid_gain;
        let high_gain = self.high_gain;
        let num_samples = frame.frames;

        for (ch, plane) in frame.planes.iter_mut().enumerate() {
            let state = &mut self.channels[ch];
            for sample in plane.iter_mut().take(num_samples) {
                *sample = Self::process_sample(
                    lf, hf, low_gain, mid_gain, high_gain, state, *sample,
                );
            }
        }
    }

    fn reset(&mut self) {
        for ch in &mut self.channels {
            *ch = EqChannelState::default();
        }
    }
}

// ============================================================================
// Filter 9: Clean-Room Pure-Rust Multi-Band Adaptive Wiener Noise Suppression
// ============================================================================

/// Number of complementary frequency bands in [`SpectralNoiseSuppressFilter`].
const NUM_NOISE_BANDS: usize = 8;

/// Split frequencies in Hertz defining the 8 complementary bands.
const NOISE_SPLIT_FREQS_HZ: [f32; NUM_NOISE_BANDS - 1] = [
    150.0, 350.0, 700.0, 1400.0, 2800.0, 5600.0, 11200.0,
];

/// Number of minimum-statistics sub-windows (4 × 50 ms = 200 ms tracking horizon).
const MIN_STAT_BLOCKS: usize = 4;

/// Number of 10 ms analysis hops per minimum-statistics sub-window.
const HOPS_PER_MIN_BLOCK: usize = 5;

/// Minimum allowed suppression depth in dB (`-60.0 dB`).
pub const NOISE_SUPPRESS_MIN_DB: f32 = -60.0;

/// Maximum allowed suppression depth in dB (`0.0 dB`, bypass).
pub const NOISE_SUPPRESS_MAX_DB: f32 = 0.0;

/// Upper ceiling for automatic ambient noise floor estimation (-24 dBFS power).
/// Signals consistently above this ceiling are treated as desired speech/tone rather
/// than background noise.
const NOISE_CEILING_POWER: f32 = 3.981_071_7e-3; // 10^(-24/10)

/// Minimum numerical noise floor power (`-100 dBFS`) to prevent division by zero.
const NOISE_MIN_POWER: f32 = 1e-10;

/// Decision-directed a priori SNR smoothing factor (Ephraim-Malah).
const DD_ALPHA: f32 = 0.90;

/// Configuration for [`SpectralNoiseSuppressFilter`].
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SpectralNoiseSuppressConfig {
    /// Maximum attenuation depth in dB (`-60.0..=0.0`, default `-30.0`).
    pub suppress_level_db: f32,
    /// Per-frame noise floor adaptation rate (`0.001..=0.5`, default `0.05`).
    pub noise_floor_adapt_rate: f32,
}

impl Default for SpectralNoiseSuppressConfig {
    fn default() -> Self {
        Self {
            suppress_level_db: -30.0,
            noise_floor_adapt_rate: 0.05,
        }
    }
}

impl SpectralNoiseSuppressConfig {
    /// Returns a copy with all parameters clamped to valid ranges.
    #[must_use]
    pub fn clamped(self) -> Self {
        let def = Self::default();
        Self {
            suppress_level_db: sanitize_clamp(
                self.suppress_level_db,
                NOISE_SUPPRESS_MIN_DB,
                NOISE_SUPPRESS_MAX_DB,
                def.suppress_level_db,
            ),
            noise_floor_adapt_rate: sanitize_clamp(
                self.noise_floor_adapt_rate,
                0.001,
                0.5,
                def.noise_floor_adapt_rate,
            ),
        }
    }
}

#[derive(Debug, Clone)]
struct NoiseBandState {
    /// Short-term exponentially smoothed signal power.
    sig_power: f32,
    /// Adaptive noise floor power estimate.
    noise_power: f32,
    /// Whether the noise floor has been seeded from observed audio.
    initialized: bool,
    /// Previous frame's Wiener gain for decision-directed a priori SNR estimation.
    prev_wiener_gain: f32,
    /// Previous frame's posterior SNR.
    prev_snr_post: f32,
    /// Target linear gain computed on the latest 10 ms analysis hop.
    target_gain: f32,
    /// Sample-smoothed linear gain currently applied to this band.
    smooth_gain: f32,
    /// Circular sub-window minimums for minimum-statistics noise floor tracking.
    min_blocks: [f32; MIN_STAT_BLOCKS],
    /// Current sub-window running minimum.
    current_block_min: f32,
    /// Index of active sub-window.
    min_block_idx: usize,
    /// Hops elapsed in the active sub-window.
    hops_in_block: usize,
}

impl Default for NoiseBandState {
    fn default() -> Self {
        Self {
            sig_power: 0.0,
            noise_power: NOISE_MIN_POWER,
            initialized: false,
            prev_wiener_gain: 1.0,
            prev_snr_post: 1.0,
            target_gain: 1.0,
            smooth_gain: 1.0,
            min_blocks: [f32::INFINITY; MIN_STAT_BLOCKS],
            current_block_min: f32::INFINITY,
            min_block_idx: 0,
            hops_in_block: 0,
        }
    }
}

impl NoiseBandState {
    fn update_hop(&mut self, adapt_rate: f32, min_gain: f32) {
        let p = self.sig_power.max(NOISE_MIN_POWER);

        if !self.initialized {
            // Seed directly on quiet ambient noise, but avoid misclassifying an
            // immediately-present loud tone/speech burst as background noise.
            self.noise_power = if p <= NOISE_CEILING_POWER {
                p
            } else {
                1e-6_f32.min(p)
            };
            self.initialized = true;
        }

        // Update minimum-statistics sliding sub-windows.
        if p < self.current_block_min {
            self.current_block_min = p;
        }
        self.hops_in_block += 1;
        if self.hops_in_block >= HOPS_PER_MIN_BLOCK {
            self.min_blocks[self.min_block_idx] = self.current_block_min;
            self.min_block_idx = (self.min_block_idx + 1) % MIN_STAT_BLOCKS;
            self.current_block_min = f32::INFINITY;
            self.hops_in_block = 0;
        }

        let mut local_min = self.current_block_min;
        for &bmin in &self.min_blocks {
            if bmin < local_min {
                local_min = bmin;
            }
        }
        if !local_min.is_finite() {
            local_min = p;
        }

        // Asymmetric noise floor adaptation:
        // - Drop quickly when signal falls below the current noise estimate.
        // - Rise at `adapt_rate` when signal is stationary near the floor or the
        //   minimum-statistics floor itself has risen below the ambient noise ceiling.
        // - Freeze during high-SNR speech/tone bursts.
        if p < self.noise_power {
            let fast_down = (adapt_rate * 4.0).min(0.5);
            self.noise_power += fast_down * (p - self.noise_power);
        } else if p <= NOISE_CEILING_POWER {
            let ratio = p / self.noise_power.max(NOISE_MIN_POWER);
            if ratio <= 3.5 {
                self.noise_power += adapt_rate * (p - self.noise_power);
            } else if local_min > self.noise_power * 1.1 {
                let target = local_min.min(NOISE_CEILING_POWER);
                self.noise_power += adapt_rate * (target - self.noise_power);
            } else {
                // High-SNR transient below ceiling: adapt very slowly.
                self.noise_power += (adapt_rate * 0.02) * (local_min.min(p) - self.noise_power);
            }
        } else if local_min <= NOISE_CEILING_POWER && local_min > self.noise_power {
            self.noise_power += (adapt_rate * 0.05) * (local_min - self.noise_power);
        }

        self.noise_power = self.noise_power.clamp(NOISE_MIN_POWER, NOISE_CEILING_POWER);

        // Decision-directed a priori SNR estimation + Wiener gain rule.
        let snr_post = (p / self.noise_power).max(0.0);
        let snr_prio = DD_ALPHA * (self.prev_wiener_gain * self.prev_wiener_gain * self.prev_snr_post)
            + (1.0 - DD_ALPHA) * (snr_post - 1.0).max(0.0);

        // Apply slight over-subtraction bias (beta = 1.5) for crisp stationary noise rejection.
        let wiener = if snr_prio <= 0.0 {
            0.0
        } else {
            (snr_prio / (snr_prio + 1.5)).clamp(0.0, 1.0)
        };

        self.prev_wiener_gain = wiener;
        self.prev_snr_post = snr_post;
        self.target_gain = wiener.max(min_gain);
    }
}

#[derive(Debug, Clone)]
struct NoiseSuppressChannel {
    /// Integrator states for the 7 cascaded TPT one-pole complementary crossover splits.
    split_states: [f32; NUM_NOISE_BANDS - 1],
    /// Per-band noise estimator and Wiener gain states.
    bands: [NoiseBandState; NUM_NOISE_BANDS],
    /// Sample counter for fixed 10 ms analysis hops.
    hop_counter: usize,
}

impl Default for NoiseSuppressChannel {
    fn default() -> Self {
        Self {
            split_states: [0.0; NUM_NOISE_BANDS - 1],
            bands: std::array::from_fn(|_| NoiseBandState::default()),
            hop_counter: 0,
        }
    }
}

/// Clean-room pure-Rust multi-band adaptive Wiener noise suppressor
/// (`id = "noise_suppress_filter"`).
///
/// Splits each channel into 8 zero-latency, amplitude- and power-complementary
/// frequency bands via topology-preserving transform (TPT) one-pole crossovers,
/// tracks each band's ambient noise floor with asymmetric minimum-statistics
/// estimation, and applies decision-directed Wiener attenuation smoothly per sample.
///
/// Requires zero external C/Speex/RNNoise dependencies.
#[derive(Debug, Clone)]
pub struct SpectralNoiseSuppressFilter {
    config: SpectralNoiseSuppressConfig,
    sample_rate: u32,
    min_gain: f32,
    split_k: [f32; NUM_NOISE_BANDS - 1],
    sig_power_alpha: f32,
    gain_attack_alpha: f32,
    gain_release_alpha: f32,
    hop_samples: usize,
    channels: Vec<NoiseSuppressChannel>,
    enabled: bool,
}

impl Default for SpectralNoiseSuppressFilter {
    fn default() -> Self {
        Self::new(SpectralNoiseSuppressConfig::default())
    }
}

impl SpectralNoiseSuppressFilter {
    /// Creates a new [`SpectralNoiseSuppressFilter`] with the given configuration.
    #[must_use]
    pub fn new(config: SpectralNoiseSuppressConfig) -> Self {
        let clamped = config.clamped();
        let mut filter = Self {
            config: clamped,
            sample_rate: DEFAULT_SAMPLE_RATE,
            min_gain: db_to_mul(clamped.suppress_level_db),
            split_k: [0.0; NUM_NOISE_BANDS - 1],
            sig_power_alpha: 0.0,
            gain_attack_alpha: 0.0,
            gain_release_alpha: 0.0,
            hop_samples: 480,
            channels: Vec::new(),
            enabled: true,
        };
        filter.recompute_sample_rate(DEFAULT_SAMPLE_RATE);
        filter
    }

    /// Returns the current clamped [`SpectralNoiseSuppressConfig`].
    #[must_use]
    pub fn config(&self) -> SpectralNoiseSuppressConfig {
        self.config
    }

    /// Updates the noise suppression configuration.
    pub fn set_config(&mut self, config: SpectralNoiseSuppressConfig) {
        self.config = config.clamped();
        self.min_gain = db_to_mul(self.config.suppress_level_db);
    }

    fn recompute_sample_rate(&mut self, sample_rate: u32) {
        self.sample_rate = sample_rate.max(1);
        let sr = self.sample_rate as f32;

        for (i, &freq) in NOISE_SPLIT_FREQS_HZ.iter().enumerate() {
            let norm = (freq / sr).clamp(0.0001, 0.45);
            let g = (PI * norm).tan();
            self.split_k[i] = g / (1.0 + g);
        }

        // 10 ms signal power smoother, 4 ms gain attack, 25 ms gain release.
        self.sig_power_alpha = (-1.0 / (sr * 0.010)).exp();
        self.gain_attack_alpha = (-1.0 / (sr * 0.004)).exp();
        self.gain_release_alpha = (-1.0 / (sr * 0.025)).exp();
        self.hop_samples = ((self.sample_rate as usize) / 100).max(1);
    }
}

impl AudioFilter for SpectralNoiseSuppressFilter {
    fn id(&self) -> &'static str {
        "noise_suppress_filter"
    }

    fn name(&self) -> &'static str {
        "Noise Suppression"
    }

    fn is_enabled(&self) -> bool {
        self.enabled
    }

    fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
    }

    fn process(&mut self, frame: &mut AudioFrame) {
        if !self.enabled || frame.frames == 0 || frame.planes.is_empty() {
            return;
        }
        if frame.sample_rate != self.sample_rate && frame.sample_rate > 0 {
            self.recompute_sample_rate(frame.sample_rate);
        }

        // 0 dB suppression is an exact unity pass-through.
        if self.config.suppress_level_db >= 0.0 {
            return;
        }

        let num_channels = frame.planes.len();
        if self.channels.len() < num_channels {
            self.channels
                .resize_with(num_channels, NoiseSuppressChannel::default);
        }

        let split_k = self.split_k;
        let sig_alpha = self.sig_power_alpha;
        let inv_sig_alpha = 1.0 - sig_alpha;
        let atk_alpha = self.gain_attack_alpha;
        let inv_atk_alpha = 1.0 - atk_alpha;
        let rel_alpha = self.gain_release_alpha;
        let inv_rel_alpha = 1.0 - rel_alpha;
        let adapt_rate = self.config.noise_floor_adapt_rate;
        let min_gain = self.min_gain;
        let hop_samples = self.hop_samples;
        let num_samples = frame.frames;

        for (ch, plane) in frame.planes.iter_mut().enumerate() {
            let state = &mut self.channels[ch];

            for sample in plane.iter_mut().take(num_samples) {
                let mut rem = *sample;
                let mut band_samples = [0.0_f32; NUM_NOISE_BANDS];

                // Decompose into 8 strictly complementary bands: sum(band_samples) == *sample.
                for b in 0..(NUM_NOISE_BANDS - 1) {
                    let s = state.split_states[b];
                    let v = (rem - s) * split_k[b];
                    let lp = v + s;
                    state.split_states[b] = lp + v;
                    band_samples[b] = lp;
                    rem -= lp;
                }
                band_samples[NUM_NOISE_BANDS - 1] = rem;

                // Update per-band short-term power.
                for b in 0..NUM_NOISE_BANDS {
                    let bs = band_samples[b];
                    let band = &mut state.bands[b];
                    band.sig_power = sig_alpha * band.sig_power + inv_sig_alpha * (bs * bs);
                }

                // Periodically update noise floor estimates & Wiener target gains (~10 ms hop).
                state.hop_counter += 1;
                if state.hop_counter >= hop_samples {
                    state.hop_counter = 0;
                    for band in &mut state.bands {
                        band.update_hop(adapt_rate, min_gain);
                    }
                }

                // Smoothly apply per-band Wiener gains and recombine.
                let mut out = 0.0_f32;
                for b in 0..NUM_NOISE_BANDS {
                    let band = &mut state.bands[b];
                    let target = band.target_gain;
                    if target > band.smooth_gain {
                        band.smooth_gain = atk_alpha * band.smooth_gain + inv_atk_alpha * target;
                    } else {
                        band.smooth_gain = rel_alpha * band.smooth_gain + inv_rel_alpha * target;
                    }
                    out += band_samples[b] * band.smooth_gain;
                }

                *sample = out;
            }
        }
    }

    fn reset(&mut self) {
        for ch in &mut self.channels {
            *ch = NoiseSuppressChannel::default();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fader::mul_to_db;
    use robs_core::types::SpeakerLayout;

    fn sine_frame(
        sr: u32,
        layout: SpeakerLayout,
        frames: usize,
        freq_hz: f32,
        amp: f32,
        start_sample: usize,
    ) -> AudioFrame {
        let mut f = AudioFrame::silence(sr, layout, frames, 0);
        let step = std::f32::consts::TAU * freq_hz / sr as f32;
        for i in 0..frames {
            let v = ((start_sample + i) as f32 * step).sin() * amp;
            for plane in &mut f.planes {
                plane[i] = v;
            }
        }
        f
    }

    /// Deterministic LCG pseudo-random broadband noise generator in `[-amp, +amp]`.
    fn fill_noise(frame: &mut AudioFrame, amp: f32, seed: &mut u64) {
        for i in 0..frame.frames {
            *seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            let unit = ((*seed >> 33) as f32 / (u32::MAX >> 1) as f32) * 2.0 - 1.0;
            let val = unit * amp;
            for plane in &mut frame.planes {
                plane[i] = val;
            }
        }
    }

    fn rms(slice: &[f32]) -> f32 {
        if slice.is_empty() {
            return 0.0;
        }
        let sum_sq: f32 = slice.iter().map(|&x| x * x).sum();
        (sum_sq / slice.len() as f32).sqrt()
    }

    fn measure_eq_gain_db(config: ThreeBandEqConfig, freq_hz: f32) -> f32 {
        let sr = 48_000;
        let frames = 8192;
        let mut eq = ThreeBandEqFilter::new(config);
        let mut frame = sine_frame(sr, SpeakerLayout::Mono, frames, freq_hz, 0.5, 0);
        let in_rms = rms(&frame.planes[0][2048..]);
        eq.process(&mut frame);
        let out_rms = rms(&frame.planes[0][2048..]);
        mul_to_db(out_rms / in_rms)
    }

    #[test]
    fn three_band_eq_flat_is_exact_three_sample_delay() {
        let mut eq = ThreeBandEqFilter::default();
        assert_eq!(eq.id(), "basic_eq_filter");

        let mut frame = AudioFrame::silence(48_000, SpeakerLayout::Stereo, 64, 0);
        for i in 0..64 {
            let v = (i as f32 * 0.1).sin();
            frame.planes[0][i] = v;
            frame.planes[1][i] = -v;
        }
        let orig = frame.planes.clone();
        eq.process(&mut frame);

        for i in 3..64 {
            assert!(
                (frame.planes[0][i] - orig[0][i - 3]).abs() < 1e-6,
                "idx {i}: expected {}, got {}",
                orig[0][i - 3],
                frame.planes[0][i]
            );
            assert!(
                (frame.planes[1][i] - orig[1][i - 3]).abs() < 1e-6,
                "ch1 idx {i}: expected {}, got {}",
                orig[1][i - 3],
                frame.planes[1][i]
            );
        }
    }

    #[test]
    fn three_band_eq_frequency_selectivity_100hz_2khz_10khz() {
        // 1. Boost low band (+12 dB): strongly boosts 100 Hz, minimal effect on 2 kHz and 10 kHz.
        let low_cfg = ThreeBandEqConfig {
            low_db: 12.0,
            mid_db: 0.0,
            high_db: 0.0,
        };
        let low_at_100 = measure_eq_gain_db(low_cfg, 100.0);
        let low_at_2k = measure_eq_gain_db(low_cfg, 2000.0);
        let low_at_10k = measure_eq_gain_db(low_cfg, 10_000.0);
        assert!(
            low_at_100 > 9.0,
            "low boost should strongly boost 100 Hz, got {low_at_100} dB"
        );
        assert!(
            low_at_100 > low_at_2k + 6.0 && low_at_100 > low_at_10k + 8.0,
            "low boost not selective: 100Hz={low_at_100}, 2kHz={low_at_2k}, 10kHz={low_at_10k}"
        );

        // 2. Boost mid band (+12 dB): strongly boosts 2 kHz, minimal effect on 100 Hz and 10 kHz.
        let mid_cfg = ThreeBandEqConfig {
            low_db: 0.0,
            mid_db: 12.0,
            high_db: 0.0,
        };
        let mid_at_100 = measure_eq_gain_db(mid_cfg, 100.0);
        let mid_at_2k = measure_eq_gain_db(mid_cfg, 2000.0);
        let mid_at_10k = measure_eq_gain_db(mid_cfg, 10_000.0);
        assert!(
            mid_at_2k > 8.0,
            "mid boost should strongly boost 2 kHz, got {mid_at_2k} dB"
        );
        assert!(
            mid_at_2k > mid_at_100 + 4.5 && mid_at_2k > mid_at_10k + 5.0,
            "mid boost not selective: 100Hz={mid_at_100}, 2kHz={mid_at_2k}, 10kHz={mid_at_10k}"
        );

        // 3. Boost high band (+12 dB): strongly boosts 10 kHz, minimal effect on 100 Hz and 2 kHz.
        let high_cfg = ThreeBandEqConfig {
            low_db: 0.0,
            mid_db: 0.0,
            high_db: 12.0,
        };
        let high_at_100 = measure_eq_gain_db(high_cfg, 100.0);
        let high_at_2k = measure_eq_gain_db(high_cfg, 2000.0);
        let high_at_10k = measure_eq_gain_db(high_cfg, 10_000.0);
        assert!(
            high_at_10k > 9.0,
            "high boost should strongly boost 10 kHz, got {high_at_10k} dB"
        );
        assert!(
            high_at_10k > high_at_100 + 8.0 && high_at_10k > high_at_2k + 6.0,
            "high boost not selective: 100Hz={high_at_100}, 2kHz={high_at_2k}, 10kHz={high_at_10k}"
        );
    }

    #[test]
    fn noise_suppress_attenuates_steady_noise_while_preserving_speech_tone() {
        let mut ns = SpectralNoiseSuppressFilter::new(SpectralNoiseSuppressConfig {
            suppress_level_db: -30.0,
            noise_floor_adapt_rate: 0.05,
        });
        assert_eq!(ns.id(), "noise_suppress_filter");

        let sr = 48_000;
        let block = 1024;
        let noise_amp = 0.015; // ~-41 dBFS RMS broadband noise
        let mut seed = 0x1234_5678_9ABC_DEF0_u64;

        // 1. Feed ~0.6 s of steady low-level broadband noise and measure attenuation on the tail.
        let mut in_noise_rms = 0.0_f32;
        let mut out_noise_rms = 0.0_f32;
        for _ in 0..30 {
            let mut frame = AudioFrame::silence(sr, SpeakerLayout::Stereo, block, 0);
            fill_noise(&mut frame, noise_amp, &mut seed);
            in_noise_rms = rms(&frame.planes[0]);
            ns.process(&mut frame);
            out_noise_rms = rms(&frame.planes[0]);
        }

        let noise_attenuation_db = mul_to_db(out_noise_rms / in_noise_rms);
        assert!(
            noise_attenuation_db < -18.0,
            "expected strong steady noise attenuation (< -18 dB), got {noise_attenuation_db} dB"
        );

        // 2. Now inject a high-SNR 1 kHz tone (-10 dBFS peak) on top of the noise:
        //    the tone should be preserved with minimal attenuation!
        let tone_amp = 0.3;
        let mut sample_cursor = 0;
        let mut in_tone_rms = 0.0_f32;
        let mut out_tone_rms = 0.0_f32;
        for _ in 0..10 {
            let mut frame = sine_frame(sr, SpeakerLayout::Stereo, block, 1000.0, tone_amp, sample_cursor);
            let mut noise_layer = AudioFrame::silence(sr, SpeakerLayout::Stereo, block, 0);
            fill_noise(&mut noise_layer, noise_amp, &mut seed);
            for ch in 0..2 {
                for i in 0..block {
                    frame.planes[ch][i] += noise_layer.planes[ch][i];
                }
            }
            sample_cursor += block;
            in_tone_rms = rms(&frame.planes[0]);
            ns.process(&mut frame);
            out_tone_rms = rms(&frame.planes[0]);
        }

        let tone_gain_db = mul_to_db(out_tone_rms / in_tone_rms);
        assert!(
            tone_gain_db > -2.5,
            "high-SNR tone should be preserved (> -2.5 dB), got {tone_gain_db} dB"
        );
    }

    #[test]
    fn noise_suppress_zero_db_is_unity_passthrough() {
        let mut ns = SpectralNoiseSuppressFilter::new(SpectralNoiseSuppressConfig {
            suppress_level_db: 0.0,
            noise_floor_adapt_rate: 0.05,
        });
        let mut frame = sine_frame(48_000, SpeakerLayout::Stereo, 512, 440.0, 0.25, 0);
        let orig = frame.planes.clone();
        ns.process(&mut frame);
        assert_eq!(frame.planes, orig);
    }
}
