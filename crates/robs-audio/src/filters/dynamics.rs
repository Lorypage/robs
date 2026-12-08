//! Dynamics processing audio filters.
//!
//! Implements all five OBS clean-room dynamics processors:
//!
//! - [`CompressorFilter`] (`"compressor_filter"`) with external sidechain ducking
//! - [`LimiterFilter`] (`"limiter_filter"`)
//! - [`NoiseGateFilter`] (`"noise_gate_filter"`)
//! - [`ExpanderFilter`] (`"expander_filter"`) with RMS and Peak detection
//! - [`UpwardCompressorFilter`] (`"upward_compressor_filter"`) with soft knee and noise-floor rolloff

use std::collections::VecDeque;

use serde::{Deserialize, Serialize};

use crate::buffer::AudioFrame;
use crate::fader::{db_to_mul, mul_to_db};
use crate::filters::AudioFilter;

const DEFAULT_SAMPLE_RATE: u32 = 48_000;
const MS_TO_SEC: f32 = 1.0 / 1000.0;
const LIMITER_ATTACK_MS: f32 = 0.001;
const NOISE_GATE_DECAY_HZ: f32 = 75.0;
const EXPANDER_MAX_ATTEN_DB: f32 = -60.0;
const UPWARD_NOISE_FLOOR_DB: f32 = -60.0;

/// Computes the first-order exponential envelope smoothing coefficient `exp(-1 / (sr * t))`.
#[inline]
fn gain_coefficient(sample_rate: u32, time_seconds: f32) -> f32 {
    if sample_rate == 0 || time_seconds <= 0.0 {
        return 0.0;
    }
    (-1.0 / (sample_rate as f32 * time_seconds)).exp()
}

/// Computes the 10 ms leaky RMS smoothing coefficient `2^(-100 / sample_rate)`.
#[inline]
fn rms_coefficient(sample_rate: u32) -> f32 {
    if sample_rate == 0 {
        return 0.0;
    }
    (-100.0 / sample_rate as f32).exp2()
}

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
// Filter 3: Compressor
// ============================================================================

/// Configuration for [`CompressorFilter`].
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct CompressorConfig {
    /// Compression ratio (`1.0..=32.0`, default `10.0`).
    pub ratio: f32,
    /// Compression threshold in dBFS (`-60.0..=0.0`, default `-18.0`).
    pub threshold_db: f32,
    /// Attack time in milliseconds (`1.0..=500.0`, default `6.0`).
    pub attack_ms: f32,
    /// Release time in milliseconds (`1.0..=1000.0`, default `60.0`).
    pub release_ms: f32,
    /// Makeup output gain in dB (`-32.0..=32.0`, default `0.0`).
    pub output_gain_db: f32,
}

impl Default for CompressorConfig {
    fn default() -> Self {
        Self {
            ratio: 10.0,
            threshold_db: -18.0,
            attack_ms: 6.0,
            release_ms: 60.0,
            output_gain_db: 0.0,
        }
    }
}

impl CompressorConfig {
    /// Returns a copy with every field clamped to its valid OBS range.
    #[must_use]
    pub fn clamped(self) -> Self {
        let def = Self::default();
        Self {
            ratio: sanitize_clamp(self.ratio, 1.0, 32.0, def.ratio),
            threshold_db: sanitize_clamp(self.threshold_db, -60.0, 0.0, def.threshold_db),
            attack_ms: sanitize_clamp(self.attack_ms, 1.0, 500.0, def.attack_ms),
            release_ms: sanitize_clamp(self.release_ms, 1.0, 1000.0, def.release_ms),
            output_gain_db: sanitize_clamp(self.output_gain_db, -32.0, 32.0, def.output_gain_db),
        }
    }
}

/// Downward peak compressor (`id = "compressor_filter"`) with external sidechain ducking.
///
/// Uses a first-order peak envelope detector (`alpha = exp(-1 / (sr * t))`),
/// `slope = 1 - 1 / ratio`, and gain reduction `min(0, slope * (threshold_db - env_db))`
/// followed by makeup `output_gain_db`.
#[derive(Debug, Clone)]
pub struct CompressorFilter {
    config: CompressorConfig,
    sample_rate: u32,
    attack_gain: f32,
    release_gain: f32,
    output_gain: f32,
    slope: f32,
    envelope: f32,
    envelope_buf: Vec<f32>,
    sidechain_active: bool,
    sidechain_queue: Vec<VecDeque<f32>>,
    sidechain_scratch: Vec<Vec<f32>>,
    max_sidechain_frames: usize,
    enabled: bool,
}

impl Default for CompressorFilter {
    fn default() -> Self {
        Self::new(CompressorConfig::default())
    }
}

impl CompressorFilter {
    /// Creates a new [`CompressorFilter`] with the given configuration.
    #[must_use]
    pub fn new(config: CompressorConfig) -> Self {
        let clamped = config.clamped();
        let mut filter = Self {
            config: clamped,
            sample_rate: DEFAULT_SAMPLE_RATE,
            attack_gain: 0.0,
            release_gain: 0.0,
            output_gain: 1.0,
            slope: 0.0,
            envelope: 0.0,
            envelope_buf: Vec::new(),
            sidechain_active: false,
            sidechain_queue: Vec::new(),
            sidechain_scratch: Vec::new(),
            max_sidechain_frames: 1024,
            enabled: true,
        };
        filter.recompute_coefficients(DEFAULT_SAMPLE_RATE);
        filter
    }

    /// Returns the current clamped [`CompressorConfig`].
    #[must_use]
    pub fn config(&self) -> CompressorConfig {
        self.config
    }

    /// Updates the compressor configuration and recomputes DSP coefficients.
    pub fn set_config(&mut self, config: CompressorConfig) {
        self.config = config.clamped();
        self.recompute_coefficients(self.sample_rate);
    }

    /// Returns the latest tracked linear peak envelope value.
    #[must_use]
    pub fn current_envelope(&self) -> f32 {
        self.envelope
    }

    /// Pushes an external sidechain [`AudioFrame`] to drive envelope detection (ducking).
    ///
    /// Once sidechain audio is pushed, subsequent [`AudioFilter::process`] calls compute
    /// gain reduction from the queued sidechain signal rather than the main input signal,
    /// until [`Self::clear_sidechain`] or [`AudioFilter::reset`] is called.
    pub fn push_sidechain(&mut self, sidechain: &AudioFrame) {
        if sidechain.frames == 0 || sidechain.planes.is_empty() {
            return;
        }
        self.sidechain_active = true;
        let channels = sidechain.planes.len();
        if self.sidechain_queue.len() < channels {
            self.sidechain_queue
                .resize_with(channels, VecDeque::new);
        }
        if self.max_sidechain_frames < sidechain.frames {
            self.max_sidechain_frames = sidechain.frames;
        }
        let max_buffered = self.max_sidechain_frames.saturating_mul(2).max(sidechain.frames);

        for (ch, plane) in sidechain.planes.iter().enumerate() {
            let queue = &mut self.sidechain_queue[ch];
            if queue.len() > max_buffered {
                let drop_count = queue.len() - self.max_sidechain_frames;
                queue.drain(..drop_count);
            }
            queue.extend(plane.iter().take(sidechain.frames).copied());
        }
    }

    /// Disables external sidechain ducking and clears all queued sidechain samples.
    pub fn clear_sidechain(&mut self) {
        self.sidechain_active = false;
        for queue in &mut self.sidechain_queue {
            queue.clear();
        }
    }

    /// Returns `true` if external sidechain ducking is active.
    #[must_use]
    pub fn is_sidechain_active(&self) -> bool {
        self.sidechain_active
    }

    fn recompute_coefficients(&mut self, sample_rate: u32) {
        self.sample_rate = sample_rate.max(1);
        self.attack_gain = gain_coefficient(self.sample_rate, self.config.attack_ms * MS_TO_SEC);
        self.release_gain = gain_coefficient(self.sample_rate, self.config.release_ms * MS_TO_SEC);
        self.output_gain = db_to_mul(self.config.output_gain_db);
        self.slope = 1.0 - (1.0 / self.config.ratio);
    }

    fn analyze_envelope_from_planes(&mut self, planes: &[Vec<f32>], num_samples: usize) {
        self.envelope_buf.resize(num_samples, 0.0);
        self.envelope_buf[..num_samples].fill(0.0);

        let attack_gain = self.attack_gain;
        let release_gain = self.release_gain;
        let initial_env = self.envelope;

        for plane in planes {
            let mut env = initial_env;
            for (dst, &sample) in self
                .envelope_buf
                .iter_mut()
                .take(num_samples)
                .zip(plane.iter().take(num_samples))
            {
                let env_in = sample.abs();
                let coeff = if env < env_in {
                    attack_gain
                } else {
                    release_gain
                };
                env = env_in + coeff * (env - env_in);
                if env > *dst {
                    *dst = env;
                }
            }
        }

        if num_samples > 0 {
            self.envelope = self.envelope_buf[num_samples - 1];
        }
    }

    fn pop_sidechain_block(&mut self, num_samples: usize) {
        if self.max_sidechain_frames < num_samples {
            self.max_sidechain_frames = num_samples;
        }
        let channels = self.sidechain_queue.len();
        if self.sidechain_scratch.len() != channels {
            self.sidechain_scratch.resize_with(channels, Vec::new);
        }

        let has_enough = channels > 0
            && self
                .sidechain_queue
                .iter()
                .all(|q| q.len() >= num_samples);

        for (ch, scratch) in self.sidechain_scratch.iter_mut().enumerate() {
            scratch.resize(num_samples, 0.0);
            if has_enough {
                let queue = &mut self.sidechain_queue[ch];
                for dst in scratch.iter_mut().take(num_samples) {
                    *dst = queue.pop_front().unwrap_or(0.0);
                }
            } else {
                scratch[..num_samples].fill(0.0);
            }
        }
    }

    fn apply_compression(&mut self, frame: &mut AudioFrame) {
        let num_samples = frame.frames;
        let slope = self.slope;
        let threshold_db = self.config.threshold_db;
        let threshold_lin = db_to_mul(threshold_db);
        let output_gain = self.output_gain;

        // Convert envelope -> linear gain in place, skipping `log10`/`powf` completely for every
        // sample at or below threshold (the common case during speech/gameplay).
        for env_slot in &mut self.envelope_buf[..num_samples] {
            let env = *env_slot;
            *env_slot = if env <= threshold_lin || slope == 0.0 {
                output_gain
            } else {
                let env_db = mul_to_db(env);
                if env_db.is_finite() {
                    let gain_db = (slope * (threshold_db - env_db)).min(0.0);
                    db_to_mul(gain_db) * output_gain
                } else {
                    output_gain
                }
            };
        }

        // Channel-outer contiguous slice loop enables LLVM SIMD auto-vectorization.
        let gains = &self.envelope_buf[..num_samples];
        for plane in &mut frame.planes {
            let count = plane.len().min(num_samples);
            for (sample, &g) in plane[..count].iter_mut().zip(&gains[..count]) {
                *sample *= g;
            }
        }
    }
}

impl AudioFilter for CompressorFilter {
    fn id(&self) -> &'static str {
        "compressor_filter"
    }

    fn name(&self) -> &'static str {
        "Compressor"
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
            self.recompute_coefficients(frame.sample_rate);
        }

        if self.sidechain_active {
            self.pop_sidechain_block(frame.frames);
            let scratch = std::mem::take(&mut self.sidechain_scratch);
            self.analyze_envelope_from_planes(&scratch, frame.frames);
            self.sidechain_scratch = scratch;
        } else {
            self.analyze_envelope_from_planes(&frame.planes, frame.frames);
        }

        self.apply_compression(frame);
    }

    fn reset(&mut self) {
        self.envelope = 0.0;
        self.envelope_buf.clear();
        self.clear_sidechain();
    }
}

// ============================================================================
// Filter 4: Limiter
// ============================================================================

/// Configuration for [`LimiterFilter`].
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct LimiterConfig {
    /// Ceiling threshold in dBFS (`-60.0..=0.0`, default `-6.0`).
    pub threshold_db: f32,
    /// Release time in milliseconds (`1.0..=1000.0`, default `60.0`).
    pub release_ms: f32,
}

impl Default for LimiterConfig {
    fn default() -> Self {
        Self {
            threshold_db: -6.0,
            release_ms: 60.0,
        }
    }
}

impl LimiterConfig {
    /// Returns a copy with fields clamped to their valid OBS ranges.
    #[must_use]
    pub fn clamped(self) -> Self {
        let def = Self::default();
        Self {
            threshold_db: sanitize_clamp(self.threshold_db, -60.0, 0.0, def.threshold_db),
            release_ms: sanitize_clamp(self.release_ms, 1.0, 1000.0, def.release_ms),
        }
    }
}

/// Fast-attack brickwall peak limiter (`id = "limiter_filter"`).
///
/// Uses a `0.001 ms` attack time constant and infinite compression ratio (`slope = 1.0`)
/// to enforce the configured dBFS ceiling.
#[derive(Debug, Clone)]
pub struct LimiterFilter {
    config: LimiterConfig,
    sample_rate: u32,
    attack_gain: f32,
    release_gain: f32,
    envelope: f32,
    envelope_buf: Vec<f32>,
    enabled: bool,
}

impl Default for LimiterFilter {
    fn default() -> Self {
        Self::new(LimiterConfig::default())
    }
}

impl LimiterFilter {
    /// Creates a new [`LimiterFilter`] with the given configuration.
    #[must_use]
    pub fn new(config: LimiterConfig) -> Self {
        let mut filter = Self {
            config: config.clamped(),
            sample_rate: DEFAULT_SAMPLE_RATE,
            attack_gain: 0.0,
            release_gain: 0.0,
            envelope: 0.0,
            envelope_buf: Vec::new(),
            enabled: true,
        };
        filter.recompute_coefficients(DEFAULT_SAMPLE_RATE);
        filter
    }

    /// Returns the current clamped [`LimiterConfig`].
    #[must_use]
    pub fn config(&self) -> LimiterConfig {
        self.config
    }

    /// Updates the limiter configuration and recomputes ballistics coefficients.
    pub fn set_config(&mut self, config: LimiterConfig) {
        self.config = config.clamped();
        self.recompute_coefficients(self.sample_rate);
    }

    fn recompute_coefficients(&mut self, sample_rate: u32) {
        self.sample_rate = sample_rate.max(1);
        self.attack_gain = gain_coefficient(self.sample_rate, LIMITER_ATTACK_MS * MS_TO_SEC);
        self.release_gain = gain_coefficient(self.sample_rate, self.config.release_ms * MS_TO_SEC);
    }
}

impl AudioFilter for LimiterFilter {
    fn id(&self) -> &'static str {
        "limiter_filter"
    }

    fn name(&self) -> &'static str {
        "Limiter"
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
            self.recompute_coefficients(frame.sample_rate);
        }

        let num_samples = frame.frames;
        self.envelope_buf.resize(num_samples, 0.0);
        self.envelope_buf[..num_samples].fill(0.0);

        let attack_gain = self.attack_gain;
        let release_gain = self.release_gain;
        let initial_env = self.envelope;

        for plane in &frame.planes {
            let mut env = initial_env;
            for (dst, &sample) in self
                .envelope_buf
                .iter_mut()
                .take(num_samples)
                .zip(plane.iter().take(num_samples))
            {
                let env_in = sample.abs();
                let coeff = if env < env_in {
                    attack_gain
                } else {
                    release_gain
                };
                env = env_in + coeff * (env - env_in);
                if env > *dst {
                    *dst = env;
                }
            }
        }
        self.envelope = self.envelope_buf[num_samples - 1];

        // Exact algebraic identity: `10^((threshold_db - 20*log10(env))/20) == ceiling_lin / env`.
        // Eliminates 100% of per-sample `log10` and `powf` calls!
        let ceiling_lin = db_to_mul(self.config.threshold_db);
        let mut any_attenuated = false;
        for env_slot in &mut self.envelope_buf[..num_samples] {
            let env = *env_slot;
            if env > ceiling_lin && env.is_finite() {
                *env_slot = ceiling_lin / env;
                any_attenuated = true;
            } else {
                *env_slot = 1.0;
            }
        }
        if any_attenuated {
            let gains = &self.envelope_buf[..num_samples];
            for plane in &mut frame.planes {
                let count = plane.len().min(num_samples);
                for (sample, &g) in plane[..count].iter_mut().zip(&gains[..count]) {
                    *sample *= g;
                }
            }
        }
    }

    fn reset(&mut self) {
        self.envelope = 0.0;
        self.envelope_buf.clear();
    }
}

// ============================================================================
// Filter 5: Noise Gate
// ============================================================================

/// Configuration for [`NoiseGateFilter`].
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct NoiseGateConfig {
    /// Threshold in dBFS below which the gate closes (`-96.0..=0.0`, default `-32.0`).
    pub close_threshold_db: f32,
    /// Threshold in dBFS above which the gate opens (`-96.0..=0.0`, default `-26.0`).
    pub open_threshold_db: f32,
    /// Linear ramp-open attack time in milliseconds (`0.0..=10000.0`, default `25.0`).
    pub attack_ms: f32,
    /// Duration in milliseconds the gate stays open after falling below close threshold (`0.0..=10000.0`, default `200.0`).
    pub hold_ms: f32,
    /// Linear ramp-closed release time in milliseconds (`0.0..=10000.0`, default `150.0`).
    pub release_ms: f32,
}

impl Default for NoiseGateConfig {
    fn default() -> Self {
        Self {
            close_threshold_db: -32.0,
            open_threshold_db: -26.0,
            attack_ms: 25.0,
            hold_ms: 200.0,
            release_ms: 150.0,
        }
    }
}

impl NoiseGateConfig {
    /// Returns a copy with fields clamped to their valid OBS ranges.
    #[must_use]
    pub fn clamped(self) -> Self {
        let def = Self::default();
        Self {
            close_threshold_db: sanitize_clamp(
                self.close_threshold_db,
                -96.0,
                0.0,
                def.close_threshold_db,
            ),
            open_threshold_db: sanitize_clamp(
                self.open_threshold_db,
                -96.0,
                0.0,
                def.open_threshold_db,
            ),
            attack_ms: sanitize_clamp(self.attack_ms, 0.0, 10_000.0, def.attack_ms),
            hold_ms: sanitize_clamp(self.hold_ms, 0.0, 10_000.0, def.hold_ms),
            release_ms: sanitize_clamp(self.release_ms, 0.0, 10_000.0, def.release_ms),
        }
    }
}

/// Linear-amplitude hysteresis noise gate (`id = "noise_gate_filter"`).
///
/// Tracks peak amplitude across channels with a `1/75 s` linear decay across the
/// hysteresis gap (`open_threshold - close_threshold`) and applies a smooth linear
/// `[0.0, 1.0]` attack/hold/release attenuation ramp.
#[derive(Debug, Clone)]
pub struct NoiseGateFilter {
    config: NoiseGateConfig,
    sample_rate: u32,
    sample_rate_inv: f32,
    open_threshold: f32,
    close_threshold: f32,
    decay_rate: f32,
    attack_rate: f32,
    release_rate: f32,
    hold_time: f32,
    is_open: bool,
    attenuation: f32,
    level: f32,
    held_time: f32,
    enabled: bool,
}

impl Default for NoiseGateFilter {
    fn default() -> Self {
        Self::new(NoiseGateConfig::default())
    }
}

impl NoiseGateFilter {
    /// Creates a new [`NoiseGateFilter`] with the given configuration.
    #[must_use]
    pub fn new(config: NoiseGateConfig) -> Self {
        let mut filter = Self {
            config: config.clamped(),
            sample_rate: DEFAULT_SAMPLE_RATE,
            sample_rate_inv: 1.0 / DEFAULT_SAMPLE_RATE as f32,
            open_threshold: 0.0,
            close_threshold: 0.0,
            decay_rate: 0.0,
            attack_rate: 0.0,
            release_rate: 0.0,
            hold_time: 0.0,
            is_open: false,
            attenuation: 0.0,
            level: 0.0,
            held_time: 0.0,
            enabled: true,
        };
        filter.recompute_coefficients(DEFAULT_SAMPLE_RATE);
        filter
    }

    /// Returns the current clamped [`NoiseGateConfig`].
    #[must_use]
    pub fn config(&self) -> NoiseGateConfig {
        self.config
    }

    /// Updates the noise gate configuration and recomputes rates.
    pub fn set_config(&mut self, config: NoiseGateConfig) {
        self.config = config.clamped();
        self.recompute_coefficients(self.sample_rate);
    }

    /// Returns `true` if the gate is currently latched open.
    #[must_use]
    pub fn is_open(&self) -> bool {
        self.is_open
    }

    /// Returns the current linear attenuation multiplier in `[0.0, 1.0]`.
    #[must_use]
    pub fn attenuation(&self) -> f32 {
        self.attenuation
    }

    fn recompute_coefficients(&mut self, sample_rate: u32) {
        self.sample_rate = sample_rate.max(1);
        let sr = self.sample_rate as f32;
        self.sample_rate_inv = 1.0 / sr;
        self.open_threshold = db_to_mul(self.config.open_threshold_db);
        self.close_threshold = db_to_mul(self.config.close_threshold_db);

        let attack_samples = (self.config.attack_ms * MS_TO_SEC) * sr;
        self.attack_rate = if attack_samples > 0.0 {
            1.0 / attack_samples
        } else {
            1.0
        };

        let release_samples = (self.config.release_ms * MS_TO_SEC) * sr;
        self.release_rate = if release_samples > 0.0 {
            1.0 / release_samples
        } else {
            1.0
        };

        let threshold_diff = (self.open_threshold - self.close_threshold).max(0.0);
        let min_decay_period = (1.0 / NOISE_GATE_DECAY_HZ) * sr;
        self.decay_rate = threshold_diff / min_decay_period;
        self.hold_time = self.config.hold_ms * MS_TO_SEC;
    }
}

impl AudioFilter for NoiseGateFilter {
    fn id(&self) -> &'static str {
        "noise_gate_filter"
    }

    fn name(&self) -> &'static str {
        "Noise Gate"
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
            self.recompute_coefficients(frame.sample_rate);
        }

        let open_threshold = self.open_threshold;
        let close_threshold = self.close_threshold;
        let decay_rate = self.decay_rate;
        let attack_rate = self.attack_rate;
        let release_rate = self.release_rate;
        let hold_time = self.hold_time;
        let sample_rate_inv = self.sample_rate_inv;
        let num_samples = frame.frames;

        for i in 0..num_samples {
            let mut cur_level = 0.0_f32;
            for plane in &frame.planes {
                if let Some(&s) = plane.get(i) {
                    let abs = s.abs();
                    if abs > cur_level {
                        cur_level = abs;
                    }
                }
            }

            if cur_level > open_threshold && !self.is_open {
                self.is_open = true;
            }
            if self.level < close_threshold && self.is_open {
                self.held_time = 0.0;
                self.is_open = false;
            }

            self.level = (self.level.max(cur_level) - decay_rate).max(0.0);

            if self.is_open {
                self.attenuation = (self.attenuation + attack_rate).min(1.0);
            } else {
                self.held_time += sample_rate_inv;
                if self.held_time > hold_time {
                    self.attenuation = (self.attenuation - release_rate).max(0.0);
                }
            }

            let gain = self.attenuation;
            for plane in &mut frame.planes {
                if let Some(sample) = plane.get_mut(i) {
                    *sample *= gain;
                }
            }
        }
    }

    fn reset(&mut self) {
        self.is_open = false;
        self.attenuation = 0.0;
        self.level = 0.0;
        self.held_time = 0.0;
    }
}

// ============================================================================
// Filter 6: Expander
// ============================================================================

/// Envelope detection mode for [`ExpanderFilter`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum DetectorMode {
    /// 10 ms leaky root-mean-square power detector.
    #[default]
    Rms,
    /// Instantaneous absolute peak sample detector.
    Peak,
}

/// Configuration for [`ExpanderFilter`].
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ExpanderConfig {
    /// Expansion ratio (`1.0..=20.0`, default `2.0`).
    pub ratio: f32,
    /// Expansion threshold in dBFS (`-60.0..=0.0`, default `-40.0`).
    pub threshold_db: f32,
    /// Attack time in milliseconds (`1.0..=100.0`, default `10.0`).
    pub attack_ms: f32,
    /// Release time in milliseconds (`1.0..=1000.0`, default `50.0`).
    pub release_ms: f32,
    /// Makeup output gain in dB (`-32.0..=32.0`, default `0.0`).
    pub output_gain_db: f32,
    /// Envelope detector mode (`Rms` or `Peak`, default `DetectorMode::Rms`).
    pub detector: DetectorMode,
}

impl Default for ExpanderConfig {
    fn default() -> Self {
        Self {
            ratio: 2.0,
            threshold_db: -40.0,
            attack_ms: 10.0,
            release_ms: 50.0,
            output_gain_db: 0.0,
            detector: DetectorMode::Rms,
        }
    }
}

impl ExpanderConfig {
    /// Returns a copy with every field clamped to its valid OBS range.
    #[must_use]
    pub fn clamped(self) -> Self {
        let def = Self::default();
        Self {
            ratio: sanitize_clamp(self.ratio, 1.0, 20.0, def.ratio),
            threshold_db: sanitize_clamp(self.threshold_db, -60.0, 0.0, def.threshold_db),
            attack_ms: sanitize_clamp(self.attack_ms, 1.0, 100.0, def.attack_ms),
            release_ms: sanitize_clamp(self.release_ms, 1.0, 1000.0, def.release_ms),
            output_gain_db: sanitize_clamp(self.output_gain_db, -32.0, 32.0, def.output_gain_db),
            detector: self.detector,
        }
    }
}

/// Downward expander (`id = "expander_filter"`).
///
/// Attenuates per-channel signals below `threshold_db` with `slope = 1 - ratio`,
/// capped at `-60 dB` maximum attenuation, using a 10 ms leaky RMS or instantaneous
/// Peak detector and dB-domain attack/release ballistics.
#[derive(Debug, Clone)]
pub struct ExpanderFilter {
    config: ExpanderConfig,
    sample_rate: u32,
    rms_coef: f32,
    attack_gain: f32,
    release_gain: f32,
    output_gain: f32,
    slope: f32,
    runave: Vec<f32>,
    gain_db_state: Vec<f32>,
    enabled: bool,
}

impl Default for ExpanderFilter {
    fn default() -> Self {
        Self::new(ExpanderConfig::default())
    }
}

impl ExpanderFilter {
    /// Creates a new [`ExpanderFilter`] with the given configuration.
    #[must_use]
    pub fn new(config: ExpanderConfig) -> Self {
        let mut filter = Self {
            config: config.clamped(),
            sample_rate: DEFAULT_SAMPLE_RATE,
            rms_coef: 0.0,
            attack_gain: 0.0,
            release_gain: 0.0,
            output_gain: 1.0,
            slope: 0.0,
            runave: Vec::new(),
            gain_db_state: Vec::new(),
            enabled: true,
        };
        filter.recompute_coefficients(DEFAULT_SAMPLE_RATE);
        filter
    }

    /// Returns the current clamped [`ExpanderConfig`].
    #[must_use]
    pub fn config(&self) -> ExpanderConfig {
        self.config
    }

    /// Updates the expander configuration and recomputes DSP coefficients.
    pub fn set_config(&mut self, config: ExpanderConfig) {
        self.config = config.clamped();
        self.recompute_coefficients(self.sample_rate);
    }

    fn recompute_coefficients(&mut self, sample_rate: u32) {
        self.sample_rate = sample_rate.max(1);
        self.rms_coef = rms_coefficient(self.sample_rate);
        self.attack_gain = gain_coefficient(self.sample_rate, self.config.attack_ms * MS_TO_SEC);
        self.release_gain = gain_coefficient(self.sample_rate, self.config.release_ms * MS_TO_SEC);
        self.output_gain = db_to_mul(self.config.output_gain_db);
        self.slope = 1.0 - self.config.ratio;
    }
}

impl AudioFilter for ExpanderFilter {
    fn id(&self) -> &'static str {
        "expander_filter"
    }

    fn name(&self) -> &'static str {
        "Expander"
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
            self.recompute_coefficients(frame.sample_rate);
        }

        let channels = frame.planes.len();
        if self.runave.len() < channels {
            self.runave.resize(channels, 0.0);
        }
        if self.gain_db_state.len() < channels {
            self.gain_db_state.resize(channels, 0.0);
        }

        let rms_coef = self.rms_coef;
        let inv_rms_coef = 1.0 - rms_coef;
        let attack_gain = self.attack_gain;
        let inv_attack_gain = 1.0 - attack_gain;
        let release_gain = self.release_gain;
        let inv_release_gain = 1.0 - release_gain;
        let threshold_db = self.config.threshold_db;
        let slope = self.slope;
        let output_gain = self.output_gain;
        let detector = self.config.detector;
        let num_samples = frame.frames;

        for (ch, plane) in frame.planes.iter_mut().enumerate() {
            let mut runave = self.runave[ch];
            let mut prev_gain_db = self.gain_db_state[ch];

            for sample in plane.iter_mut().take(num_samples) {
                let s = *sample;
                let env = match detector {
                    DetectorMode::Rms => {
                        runave = rms_coef * runave + inv_rms_coef * (s * s);
                        runave.max(0.0).sqrt()
                    }
                    DetectorMode::Peak => {
                        runave = s * s;
                        s.abs()
                    }
                };

                let target_gain_db = if slope == 0.0 {
                    0.0
                } else if env <= 0.0 {
                    EXPANDER_MAX_ATTEN_DB
                } else {
                    let env_db = mul_to_db(env);
                    if env_db.is_finite() {
                        let diff = threshold_db - env_db;
                        if diff > 0.0 {
                            (slope * diff).max(EXPANDER_MAX_ATTEN_DB)
                        } else {
                            0.0
                        }
                    } else {
                        EXPANDER_MAX_ATTEN_DB
                    }
                };

                let smoothed_gain_db = if target_gain_db > prev_gain_db {
                    attack_gain * prev_gain_db + inv_attack_gain * target_gain_db
                } else {
                    release_gain * prev_gain_db + inv_release_gain * target_gain_db
                };
                prev_gain_db = smoothed_gain_db;

                let gain_lin = db_to_mul(smoothed_gain_db.min(0.0)) * output_gain;
                *sample = s * gain_lin;
            }

            self.runave[ch] = runave;
            self.gain_db_state[ch] = prev_gain_db;
        }
    }

    fn reset(&mut self) {
        self.runave.fill(0.0);
        self.gain_db_state.fill(0.0);
    }
}

// ============================================================================
// Filter 7: Upward Compressor
// ============================================================================

/// Configuration for [`UpwardCompressorFilter`].
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct UpwardCompressorConfig {
    /// Upward compression ratio (`0.0..=1.0`, default `0.5`).
    pub ratio: f32,
    /// Threshold in dBFS below which quiet signals are boosted (`-60.0..=0.0`, default `-20.0`).
    pub threshold_db: f32,
    /// Attack time in milliseconds (`1.0..=100.0`, default `10.0`).
    pub attack_ms: f32,
    /// Release time in milliseconds (`1.0..=1000.0`, default `50.0`).
    pub release_ms: f32,
    /// Makeup output gain in dB (`-32.0..=32.0`, default `0.0`).
    pub output_gain_db: f32,
    /// Soft-knee transition width in dB (`0.0..=20.0`, default `10.0`).
    pub knee_width_db: f32,
}

impl Default for UpwardCompressorConfig {
    fn default() -> Self {
        Self {
            ratio: 0.5,
            threshold_db: -20.0,
            attack_ms: 10.0,
            release_ms: 50.0,
            output_gain_db: 0.0,
            knee_width_db: 10.0,
        }
    }
}

impl UpwardCompressorConfig {
    /// Returns a copy with every field clamped to its valid OBS range.
    #[must_use]
    pub fn clamped(self) -> Self {
        let def = Self::default();
        Self {
            ratio: sanitize_clamp(self.ratio, 0.0, 1.0, def.ratio),
            threshold_db: sanitize_clamp(self.threshold_db, -60.0, 0.0, def.threshold_db),
            attack_ms: sanitize_clamp(self.attack_ms, 1.0, 100.0, def.attack_ms),
            release_ms: sanitize_clamp(self.release_ms, 1.0, 1000.0, def.release_ms),
            output_gain_db: sanitize_clamp(self.output_gain_db, -32.0, 32.0, def.output_gain_db),
            knee_width_db: sanitize_clamp(self.knee_width_db, 0.0, 20.0, def.knee_width_db),
        }
    }
}

/// Soft-knee upward compressor (`id = "upward_compressor_filter"`).
///
/// Boosts low-level signals below `threshold_db` using a quadratic soft knee while
/// smoothly rolling off boost toward a `-60 dB` noise floor so silence and floor
/// hiss are not amplified.
#[derive(Debug, Clone)]
pub struct UpwardCompressorFilter {
    config: UpwardCompressorConfig,
    sample_rate: u32,
    rms_coef: f32,
    attack_gain: f32,
    release_gain: f32,
    output_gain: f32,
    slope: f32,
    runave: Vec<f32>,
    gain_db_state: Vec<f32>,
    enabled: bool,
}

impl Default for UpwardCompressorFilter {
    fn default() -> Self {
        Self::new(UpwardCompressorConfig::default())
    }
}

impl UpwardCompressorFilter {
    /// Creates a new [`UpwardCompressorFilter`] with the given configuration.
    #[must_use]
    pub fn new(config: UpwardCompressorConfig) -> Self {
        let mut filter = Self {
            config: config.clamped(),
            sample_rate: DEFAULT_SAMPLE_RATE,
            rms_coef: 0.0,
            attack_gain: 0.0,
            release_gain: 0.0,
            output_gain: 1.0,
            slope: 0.0,
            runave: Vec::new(),
            gain_db_state: Vec::new(),
            enabled: true,
        };
        filter.recompute_coefficients(DEFAULT_SAMPLE_RATE);
        filter
    }

    /// Returns the current clamped [`UpwardCompressorConfig`].
    #[must_use]
    pub fn config(&self) -> UpwardCompressorConfig {
        self.config
    }

    /// Updates the upward compressor configuration and recomputes DSP coefficients.
    pub fn set_config(&mut self, config: UpwardCompressorConfig) {
        self.config = config.clamped();
        self.recompute_coefficients(self.sample_rate);
    }

    fn recompute_coefficients(&mut self, sample_rate: u32) {
        self.sample_rate = sample_rate.max(1);
        self.rms_coef = rms_coefficient(self.sample_rate);
        self.attack_gain = gain_coefficient(self.sample_rate, self.config.attack_ms * MS_TO_SEC);
        self.release_gain = gain_coefficient(self.sample_rate, self.config.release_ms * MS_TO_SEC);
        self.output_gain = db_to_mul(self.config.output_gain_db);
        self.slope = 1.0 - self.config.ratio;
    }

    /// Evaluates the static upward-compression transfer function (gain boost in dB).
    #[inline]
    fn compute_target_gain_db(env: f32, threshold_db: f32, slope: f32, knee: f32) -> f32 {
        if env <= 0.0 || slope <= 0.0 {
            return 0.0;
        }
        let env_db = mul_to_db(env);
        if !env_db.is_finite() || env_db <= UPWARD_NOISE_FLOOR_DB {
            return 0.0;
        }

        let mut diff = threshold_db - env_db;
        if env_db <= (threshold_db + UPWARD_NOISE_FLOOR_DB) * 0.5 {
            diff = (env_db - UPWARD_NOISE_FLOOR_DB).max(0.0);
        }

        let half_knee = knee * 0.5;
        if env_db >= threshold_db + half_knee {
            0.0
        } else if knee <= 0.0 || env_db <= threshold_db - half_knee {
            (slope * diff).max(0.0)
        } else {
            let k = diff + half_knee;
            (slope * (k * k) / (2.0 * knee)).max(0.0)
        }
    }
}

impl AudioFilter for UpwardCompressorFilter {
    fn id(&self) -> &'static str {
        "upward_compressor_filter"
    }

    fn name(&self) -> &'static str {
        "Upward Compressor"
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
            self.recompute_coefficients(frame.sample_rate);
        }

        let channels = frame.planes.len();
        if self.runave.len() < channels {
            self.runave.resize(channels, 0.0);
        }
        if self.gain_db_state.len() < channels {
            self.gain_db_state.resize(channels, 0.0);
        }

        let rms_coef = self.rms_coef;
        let inv_rms_coef = 1.0 - rms_coef;
        let attack_gain = self.attack_gain;
        let inv_attack_gain = 1.0 - attack_gain;
        let release_gain = self.release_gain;
        let inv_release_gain = 1.0 - release_gain;
        let threshold_db = self.config.threshold_db;
        let slope = self.slope;
        let knee = self.config.knee_width_db;
        let output_gain = self.output_gain;
        let num_samples = frame.frames;

        for (ch, plane) in frame.planes.iter_mut().enumerate() {
            let mut runave = self.runave[ch];
            let mut prev_gain_db = self.gain_db_state[ch].max(0.0);

            for sample in plane.iter_mut().take(num_samples) {
                let s = *sample;
                runave = rms_coef * runave + inv_rms_coef * (s * s);
                let env = runave.max(0.0).sqrt();

                let target_gain_db =
                    Self::compute_target_gain_db(env, threshold_db, slope, knee);

                let smoothed_gain_db = if target_gain_db > prev_gain_db {
                    attack_gain * prev_gain_db + inv_attack_gain * target_gain_db
                } else {
                    release_gain * prev_gain_db + inv_release_gain * target_gain_db
                };
                prev_gain_db = smoothed_gain_db.max(0.0);

                *sample = s * db_to_mul(prev_gain_db) * output_gain;
            }

            self.runave[ch] = runave;
            self.gain_db_state[ch] = prev_gain_db;
        }
    }

    fn reset(&mut self) {
        self.runave.fill(0.0);
        self.gain_db_state.fill(0.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use robs_core::types::SpeakerLayout;

    fn dc_frame(sr: u32, layout: SpeakerLayout, frames: usize, amp: f32) -> AudioFrame {
        let mut f = AudioFrame::silence(sr, layout, frames, 0);
        for plane in &mut f.planes {
            plane.fill(amp);
        }
        f
    }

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

    fn rms(plane: &[f32]) -> f32 {
        if plane.is_empty() {
            return 0.0;
        }
        let sum_sq: f32 = plane.iter().map(|&x| x * x).sum();
        (sum_sq / plane.len() as f32).sqrt()
    }

    #[test]
    fn compressor_reduces_gain_above_threshold_and_passes_below() {
        let mut comp = CompressorFilter::new(CompressorConfig {
            ratio: 4.0,
            threshold_db: -20.0,
            attack_ms: 1.0,
            release_ms: 50.0,
            output_gain_db: 0.0,
        });
        assert_eq!(comp.id(), "compressor_filter");

        // Below threshold (-30 dB): unity pass-through.
        let quiet_amp = db_to_mul(-30.0);
        let mut quiet = dc_frame(48_000, SpeakerLayout::Stereo, 1024, quiet_amp);
        comp.process(&mut quiet);
        let tail_quiet = quiet.planes[0][1023];
        assert!(
            (tail_quiet - quiet_amp).abs() < 1e-5,
            "below threshold should be untouched: got {tail_quiet}, expected {quiet_amp}"
        );

        // Above threshold (-4 dB, 16 dB over -20 dB threshold at 4:1 -> -16 dB output -> 12 dB reduction).
        comp.reset();
        let loud_amp = db_to_mul(-4.0);
        let mut loud = dc_frame(48_000, SpeakerLayout::Stereo, 4096, loud_amp);
        comp.process(&mut loud);
        let out_db = mul_to_db(loud.planes[0][4095].abs());
        let expected_db = -20.0 + (-4.0 - -20.0) / 4.0; // -16.0 dB
        assert!(
            (out_db - expected_db).abs() < 0.25,
            "expected ~{expected_db} dB, got {out_db} dB"
        );
    }

    #[test]
    fn compressor_sidechain_ducks_quiet_main_signal() {
        let mut comp = CompressorFilter::new(CompressorConfig {
            ratio: 10.0,
            threshold_db: -20.0,
            attack_ms: 1.0,
            release_ms: 50.0,
            output_gain_db: 0.0,
        });

        let main_amp = db_to_mul(-30.0);
        let sidechain_loud = dc_frame(48_000, SpeakerLayout::Mono, 2048, db_to_mul(-2.0));
        comp.push_sidechain(&sidechain_loud);
        assert!(comp.is_sidechain_active());

        let mut main = dc_frame(48_000, SpeakerLayout::Stereo, 2048, main_amp);
        comp.process(&mut main);

        // Sidechain is 18 dB over threshold at 10:1 -> ~16.2 dB attenuation on main signal.
        let main_out_db = mul_to_db(main.planes[0][2047].abs());
        assert!(
            main_out_db < -44.0,
            "expected strong sidechain ducking below -44 dB, got {main_out_db} dB"
        );

        // Clearing sidechain restores self-detection (below threshold -> untouched).
        comp.reset();
        assert!(!comp.is_sidechain_active());
        let mut main2 = dc_frame(48_000, SpeakerLayout::Stereo, 1024, main_amp);
        comp.process(&mut main2);
        assert!((main2.planes[0][1023] - main_amp).abs() < 1e-5);
    }

    #[test]
    fn compressor_ratio_one_on_silence_produces_no_nan() {
        let mut comp = CompressorFilter::new(CompressorConfig {
            ratio: 1.0,
            ..CompressorConfig::default()
        });
        let mut silence = AudioFrame::silence(48_000, SpeakerLayout::Stereo, 256, 0);
        comp.process(&mut silence);
        for plane in &silence.planes {
            for &s in plane {
                assert!(s.is_finite());
                assert_eq!(s, 0.0);
            }
        }
    }

    #[test]
    fn limiter_enforces_ceiling_strictly() {
        let threshold_db = -6.0;
        let ceiling = db_to_mul(threshold_db);
        let mut limiter = LimiterFilter::new(LimiterConfig {
            threshold_db,
            release_ms: 60.0,
        });
        assert_eq!(limiter.id(), "limiter_filter");

        // Feed a hot 0 dBFS (amp = 1.0) sine wave.
        let mut hot = sine_frame(48_000, SpeakerLayout::Stereo, 4096, 1000.0, 1.0, 0);
        limiter.process(&mut hot);

        let max_peak = hot.planes[0]
            .iter()
            .fold(0.0_f32, |acc, &s| acc.max(s.abs()));
        assert!(
            max_peak <= ceiling + 1e-3,
            "limiter exceeded ceiling {ceiling}: peak={max_peak}"
        );
        assert!(
            max_peak >= ceiling * 0.9,
            "limiter over-attenuated hot signal: peak={max_peak}, ceiling={ceiling}"
        );

        // Below ceiling (-12 dB) should pass untouched after reset.
        limiter.reset();
        let quiet_amp = db_to_mul(-12.0);
        let mut quiet = dc_frame(48_000, SpeakerLayout::Mono, 512, quiet_amp);
        limiter.process(&mut quiet);
        assert!((quiet.planes[0][511] - quiet_amp).abs() < 1e-5);
    }

    #[test]
    fn noise_gate_hysteresis_open_hold_and_close() {
        let mut gate = NoiseGateFilter::new(NoiseGateConfig {
            close_threshold_db: -32.0,
            open_threshold_db: -26.0,
            attack_ms: 10.0,
            hold_ms: 50.0,
            release_ms: 20.0,
        });
        assert_eq!(gate.id(), "noise_gate_filter");

        // 1. Signal in hysteresis band (-29 dB) while gate is closed must NOT open the gate.
        let mid_amp = db_to_mul(-29.0);
        let mut mid = dc_frame(48_000, SpeakerLayout::Stereo, 2048, mid_amp);
        gate.process(&mut mid);
        assert!(!gate.is_open());
        assert_eq!(gate.attenuation(), 0.0);
        assert_eq!(mid.planes[0][2047], 0.0);

        // 2. Signal above open threshold (-20 dB) opens the gate and ramps attenuation to 1.0.
        let loud_amp = db_to_mul(-20.0);
        let mut loud = dc_frame(48_000, SpeakerLayout::Stereo, 2048, loud_amp);
        gate.process(&mut loud);
        assert!(gate.is_open());
        assert!((gate.attenuation() - 1.0).abs() < 1e-5);
        assert!((loud.planes[0][2047] - loud_amp).abs() < 1e-5);

        // 3. Dropping back into the hysteresis band (-29 dB, still above -32 dB close threshold)
        //    must KEEP the gate open!
        let mut mid2 = dc_frame(48_000, SpeakerLayout::Stereo, 2048, mid_amp);
        gate.process(&mut mid2);
        assert!(gate.is_open());
        assert!((gate.attenuation() - 1.0).abs() < 1e-5);

        // 4. Dropping below close threshold (-50 dB) eventually closes the gate after decay + hold + release.
        let quiet_amp = db_to_mul(-50.0);
        // Decay takes ~13.3 ms (640 samples), hold 50 ms (2400), release 20 ms (960) -> total ~4000 samples.
        let mut quiet = dc_frame(48_000, SpeakerLayout::Stereo, 8000, quiet_amp);
        gate.process(&mut quiet);
        assert!(!gate.is_open());
        assert_eq!(gate.attenuation(), 0.0);
        assert_eq!(quiet.planes[0][7999], 0.0);
    }

    #[test]
    fn expander_attenuates_below_threshold_in_rms_and_peak_modes() {
        for mode in [DetectorMode::Rms, DetectorMode::Peak] {
            let mut exp = ExpanderFilter::new(ExpanderConfig {
                ratio: 3.0,
                threshold_db: -30.0,
                attack_ms: 5.0,
                release_ms: 10.0,
                output_gain_db: 0.0,
                detector: mode,
            });
            assert_eq!(exp.id(), "expander_filter");

            // Above threshold (-15 dB): passes near unity.
            let loud_amp = db_to_mul(-15.0);
            let mut loud = dc_frame(48_000, SpeakerLayout::Stereo, 4096, loud_amp);
            exp.process(&mut loud);
            let loud_out_db = mul_to_db(loud.planes[0][4095].abs());
            assert!(
                (loud_out_db - -15.0).abs() < 0.3,
                "{mode:?}: above threshold altered: {loud_out_db} dB"
            );

            // Below threshold (-40 dB -> 10 dB below threshold, slope = 1 - 3 = -2 -> -20 dB reduction -> -60 dB out).
            exp.reset();
            let quiet_amp = db_to_mul(-40.0);
            let mut quiet = dc_frame(48_000, SpeakerLayout::Stereo, 8192, quiet_amp);
            exp.process(&mut quiet);
            let quiet_out_db = mul_to_db(quiet.planes[0][8191].abs());
            assert!(
                (quiet_out_db - -60.0).abs() < 0.5,
                "{mode:?}: expected ~-60 dB, got {quiet_out_db} dB"
            );
        }
    }

    #[test]
    fn upward_compressor_boosts_quiet_signal_and_spares_loud_and_noise_floor() {
        let mut up = UpwardCompressorFilter::new(UpwardCompressorConfig {
            ratio: 0.5,
            threshold_db: -20.0,
            attack_ms: 5.0,
            release_ms: 20.0,
            output_gain_db: 0.0,
            knee_width_db: 10.0,
        });
        assert_eq!(up.id(), "upward_compressor_filter");

        // 1. Quiet signal at -30 dB (below threshold - knee/2 = -25 dB, above rolloff -40 dB):
        //    slope = 0.5, diff = 10 dB -> +5 dB boost -> -25 dB output.
        let quiet_amp = db_to_mul(-30.0);
        let mut quiet = dc_frame(48_000, SpeakerLayout::Stereo, 8192, quiet_amp);
        up.process(&mut quiet);
        let quiet_out_db = mul_to_db(quiet.planes[0][8191].abs());
        assert!(
            (quiet_out_db - -25.0).abs() < 0.4,
            "expected ~-25 dB boosted output, got {quiet_out_db} dB"
        );

        // 2. Loud signal at -6 dB (above threshold + knee/2 = -15 dB): untouched (~-6 dB).
        up.reset();
        let loud_amp = db_to_mul(-6.0);
        let mut loud = dc_frame(48_000, SpeakerLayout::Stereo, 4096, loud_amp);
        up.process(&mut loud);
        let loud_out_db = mul_to_db(loud.planes[0][4095].abs());
        assert!(
            (loud_out_db - -6.0).abs() < 0.2,
            "expected untouched -6 dB, got {loud_out_db} dB"
        );

        // 3. Very quiet noise floor at -70 dB (below -60 dB rolloff): zero boost!
        up.reset();
        let floor_amp = db_to_mul(-70.0);
        let mut floor = dc_frame(48_000, SpeakerLayout::Mono, 4096, floor_amp);
        up.process(&mut floor);
        let floor_out_rms = rms(&floor.planes[0][2048..]);
        let floor_out_db = mul_to_db(floor_out_rms);
        assert!(
            (floor_out_db - -70.0).abs() < 0.2,
            "noise floor below -60 dB must not be boosted, got {floor_out_db} dB"
        );
    }
}
