//! Gain and polarity inversion audio filters.
//!
//! Implements OBS's [`GainFilter`] (`"gain_filter"`) and [`InvertPolarityFilter`]
//! (`"invert_polarity_filter"`).

use serde::{Deserialize, Serialize};

use crate::buffer::AudioFrame;
use crate::fader::db_to_mul;
use crate::filters::AudioFilter;

/// Minimum allowed gain in decibels (`-30.0 dB`).
pub const GAIN_MIN_DB: f32 = -30.0;

/// Maximum allowed gain in decibels (`+30.0 dB`).
pub const GAIN_MAX_DB: f32 = 30.0;

/// Configuration for [`GainFilter`].
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct GainConfig {
    /// Gain amount in decibels, clamped to [`GAIN_MIN_DB`]..=[`GAIN_MAX_DB`] (`-30.0..=30.0`).
    pub db: f32,
}

impl Default for GainConfig {
    fn default() -> Self {
        Self { db: 0.0 }
    }
}

impl GainConfig {
    /// Returns a copy of this configuration with `db` clamped to `[-30.0, 30.0]`.
    #[must_use]
    pub fn clamped(self) -> Self {
        let db = if self.db.is_finite() {
            self.db.clamp(GAIN_MIN_DB, GAIN_MAX_DB)
        } else {
            0.0
        };
        Self { db }
    }
}

/// Linear gain filter (`id = "gain_filter"`).
///
/// Multiplies every sample across every channel by `db_to_mul(config.db)`.
#[derive(Debug, Clone)]
pub struct GainFilter {
    config: GainConfig,
    gain_mul: f32,
    enabled: bool,
}

impl Default for GainFilter {
    fn default() -> Self {
        Self::new(GainConfig::default())
    }
}

impl GainFilter {
    /// Creates a new [`GainFilter`] with the given configuration.
    #[must_use]
    pub fn new(config: GainConfig) -> Self {
        let clamped = config.clamped();
        Self {
            config: clamped,
            gain_mul: db_to_mul(clamped.db),
            enabled: true,
        }
    }

    /// Convenience constructor creating a [`GainFilter`] from a dB value.
    #[must_use]
    pub fn from_db(db: f32) -> Self {
        Self::new(GainConfig { db })
    }

    /// Returns the current clamped [`GainConfig`].
    #[must_use]
    pub fn config(&self) -> GainConfig {
        self.config
    }

    /// Updates the filter configuration, clamping `db` to `[-30.0, 30.0]`.
    pub fn set_config(&mut self, config: GainConfig) {
        let clamped = config.clamped();
        self.config = clamped;
        self.gain_mul = db_to_mul(clamped.db);
    }

    /// Sets the gain in decibels, clamped to `[-30.0, 30.0]`.
    pub fn set_db(&mut self, db: f32) {
        self.set_config(GainConfig { db });
    }

    /// Returns the precomputed linear multiplier (`db_to_mul(config.db)`).
    #[must_use]
    pub fn gain_linear(&self) -> f32 {
        self.gain_mul
    }
}

impl AudioFilter for GainFilter {
    fn id(&self) -> &'static str {
        "gain_filter"
    }

    fn name(&self) -> &'static str {
        "Gain"
    }

    fn is_enabled(&self) -> bool {
        self.enabled
    }

    fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
    }

    fn process(&mut self, frame: &mut AudioFrame) {
        if !self.enabled || frame.frames == 0 {
            return;
        }
        let mul = self.gain_mul;
        let frames = frame.frames;
        for plane in &mut frame.planes {
            for sample in plane.iter_mut().take(frames) {
                *sample *= mul;
            }
        }
    }

    fn reset(&mut self) {
        // Stateless filter; nothing to reset.
    }
}

/// Configuration for [`InvertPolarityFilter`] (marker struct; polarity inversion has no parameters).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InvertPolarityConfig;

/// Polarity inversion filter (`id = "invert_polarity_filter"`).
///
/// Multiplies every sample across every channel by `-1.0`.
#[derive(Debug, Clone)]
pub struct InvertPolarityFilter {
    enabled: bool,
}

impl Default for InvertPolarityFilter {
    fn default() -> Self {
        Self::new()
    }
}

impl InvertPolarityFilter {
    /// Creates a new enabled [`InvertPolarityFilter`].
    #[must_use]
    pub fn new() -> Self {
        Self { enabled: true }
    }

    /// Creates a new [`InvertPolarityFilter`] from an [`InvertPolarityConfig`].
    #[must_use]
    pub fn from_config(_config: InvertPolarityConfig) -> Self {
        Self::new()
    }
}

impl AudioFilter for InvertPolarityFilter {
    fn id(&self) -> &'static str {
        "invert_polarity_filter"
    }

    fn name(&self) -> &'static str {
        "Invert Polarity"
    }

    fn is_enabled(&self) -> bool {
        self.enabled
    }

    fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
    }

    fn process(&mut self, frame: &mut AudioFrame) {
        if !self.enabled || frame.frames == 0 {
            return;
        }
        let frames = frame.frames;
        for plane in &mut frame.planes {
            for sample in plane.iter_mut().take(frames) {
                *sample *= -1.0;
            }
        }
    }

    fn reset(&mut self) {
        // Stateless filter; nothing to reset.
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use robs_core::types::SpeakerLayout;

    fn make_frame(samples: &[f32], layout: SpeakerLayout) -> AudioFrame {
        let mut frame = AudioFrame::silence(48_000, layout, samples.len(), 0);
        for (ch, plane) in frame.planes.iter_mut().enumerate() {
            let scale = 1.0 / (ch as f32 + 1.0);
            for (dst, &src) in plane.iter_mut().zip(samples.iter()) {
                *dst = src * scale;
            }
        }
        frame
    }

    #[test]
    fn gain_accuracy_positive_negative_and_unity() {
        let input = [0.25_f32, -0.5, 0.0, 0.125];

        // Unity 0 dB leaves samples unchanged.
        let mut unity = GainFilter::default();
        assert_eq!(unity.id(), "gain_filter");
        let mut f0 = make_frame(&input, SpeakerLayout::Stereo);
        let orig = f0.planes.clone();
        unity.process(&mut f0);
        assert_eq!(f0.planes, orig);

        // +6.0206 dB approximately doubles amplitude.
        let mut boost = GainFilter::from_db(6.020_6);
        let mut f_boost = make_frame(&input, SpeakerLayout::Stereo);
        boost.process(&mut f_boost);
        for (ch, plane) in f_boost.planes.iter().enumerate() {
            for (i, &s) in plane.iter().enumerate() {
                assert!(
                    (s - orig[ch][i] * 2.0).abs() < 1e-4,
                    "ch {ch} idx {i}: got {s}, expected {}",
                    orig[ch][i] * 2.0
                );
            }
        }

        // -6.0206 dB approximately halves amplitude.
        let mut cut = GainFilter::from_db(-6.020_6);
        let mut f_cut = make_frame(&input, SpeakerLayout::Stereo);
        cut.process(&mut f_cut);
        for (ch, plane) in f_cut.planes.iter().enumerate() {
            for (i, &s) in plane.iter().enumerate() {
                assert!(
                    (s - orig[ch][i] * 0.5).abs() < 1e-4,
                    "ch {ch} idx {i}: got {s}, expected {}",
                    orig[ch][i] * 0.5
                );
            }
        }
    }

    #[test]
    fn gain_clamps_range_and_respects_enabled() {
        let high = GainFilter::from_db(99.0);
        assert_eq!(high.config().db, GAIN_MAX_DB);

        let low = GainFilter::from_db(-99.0);
        assert_eq!(low.config().db, GAIN_MIN_DB);

        let nan = GainFilter::from_db(f32::NAN);
        assert_eq!(nan.config().db, 0.0);

        let mut disabled = GainFilter::from_db(12.0);
        disabled.set_enabled(false);
        let mut frame = make_frame(&[0.2, -0.4], SpeakerLayout::Mono);
        let orig = frame.planes.clone();
        disabled.process(&mut frame);
        assert_eq!(frame.planes, orig);
    }

    #[test]
    fn invert_polarity_negates_and_is_involution() {
        let mut inv = InvertPolarityFilter::new();
        assert_eq!(inv.id(), "invert_polarity_filter");

        let mut frame = make_frame(&[0.5, -0.25, 0.0, 1.0], SpeakerLayout::Surround5_1);
        let orig = frame.planes.clone();

        inv.process(&mut frame);
        for (ch, plane) in frame.planes.iter().enumerate() {
            for (i, &s) in plane.iter().enumerate() {
                assert_eq!(s, -orig[ch][i]);
            }
        }

        // Applying twice restores the original signal identically.
        inv.process(&mut frame);
        for (ch, plane) in frame.planes.iter().enumerate() {
            for (i, &s) in plane.iter().enumerate() {
                assert_eq!(s, orig[ch][i]);
            }
        }
    }

    #[test]
    fn empty_frames_do_not_panic() {
        let mut empty = AudioFrame::silence(48_000, SpeakerLayout::Stereo, 0, 0);
        let mut gain = GainFilter::from_db(6.0);
        let mut inv = InvertPolarityFilter::new();
        gain.process(&mut empty);
        inv.process(&mut empty);
        assert_eq!(empty.frames, 0);
    }
}
