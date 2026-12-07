//! Built-in clean-room OBS audio DSP filters and composable filter chains.
//!
//! This module provides the [`AudioFilter`] trait, the ordered [`AudioFilterChain`]
//! processor, and all nine built-in pure-Rust audio filters:
//!
//! - [`GainFilter`] (`gain_filter`) — linear dB gain adjustment
//! - [`InvertPolarityFilter`] (`invert_polarity_filter`) — phase/polarity inversion
//! - [`CompressorFilter`] (`compressor_filter`) — downward peak compressor with sidechain ducking
//! - [`LimiterFilter`] (`limiter_filter`) — fast-attack brickwall peak limiter
//! - [`NoiseGateFilter`] (`noise_gate_filter`) — linear-amplitude hysteresis noise gate
//! - [`ExpanderFilter`] (`expander_filter`) — RMS/Peak downward expander
//! - [`UpwardCompressorFilter`] (`upward_compressor_filter`) — soft-knee upward compressor with noise-floor rolloff
//! - [`ThreeBandEqFilter`] (`basic_eq_filter`) — 4-pole 800 Hz / 5 kHz three-band equalizer
//! - [`SpectralNoiseSuppressFilter`] (`noise_suppress_filter`) — pure-Rust multi-band adaptive Wiener noise suppressor

pub mod dynamics;
pub mod eq;
pub mod gain;

use crate::buffer::AudioFrame;

pub use dynamics::{
    CompressorConfig, CompressorFilter, DetectorMode, ExpanderConfig, ExpanderFilter,
    LimiterConfig, LimiterFilter, NoiseGateConfig, NoiseGateFilter, UpwardCompressorConfig,
    UpwardCompressorFilter,
};
pub use eq::{
    SpectralNoiseSuppressConfig, SpectralNoiseSuppressFilter, ThreeBandEqConfig, ThreeBandEqFilter,
};
pub use gain::{GainConfig, GainFilter, InvertPolarityConfig, InvertPolarityFilter};

/// Common interface implemented by all real-time audio DSP filters.
///
/// Filters operate in-place on planar `f32` [`AudioFrame`] buffers and must be
/// safe to move to the audio mixing thread (`Send`).
pub trait AudioFilter: Send {
    /// Returns the stable machine identifier for this filter type (e.g. `"compressor_filter"`).
    fn id(&self) -> &'static str;

    /// Returns the human-readable display name for this filter type.
    fn name(&self) -> &'static str;

    /// Returns `true` if this filter is currently active during processing.
    fn is_enabled(&self) -> bool;

    /// Enables or disables this filter. Disabled filters act as a transparent bypass.
    fn set_enabled(&mut self, enabled: bool);

    /// Processes an [`AudioFrame`] in-place.
    ///
    /// Implementations should return immediately without modifying `frame` when
    /// disabled or when `frame.frames == 0`.
    fn process(&mut self, frame: &mut AudioFrame);

    /// Resets all internal DSP state (envelopes, delay lines, adaptive noise floors,
    /// and sidechain buffers) back to silence.
    fn reset(&mut self);
}

/// Ordered sequence of [`AudioFilter`] stages applied serially to an [`AudioFrame`].
#[derive(Default)]
pub struct AudioFilterChain {
    filters: Vec<Box<dyn AudioFilter>>,
}

impl AudioFilterChain {
    /// Creates a new, empty audio filter chain.
    #[must_use]
    pub fn new() -> Self {
        Self {
            filters: Vec::new(),
        }
    }

    /// Appends a filter to the end of the chain.
    pub fn push(&mut self, filter: Box<dyn AudioFilter>) {
        self.filters.push(filter);
    }

    /// Removes and returns the filter at `index`, or `None` if `index` is out of bounds.
    pub fn remove(&mut self, index: usize) -> Option<Box<dyn AudioFilter>> {
        if index < self.filters.len() {
            Some(self.filters.remove(index))
        } else {
            None
        }
    }

    /// Moves the filter at index `from` to index `to`, preserving the relative order of
    /// all other filters.
    ///
    /// Returns `true` if both indices were in bounds, or `false` if either index was invalid.
    pub fn move_filter(&mut self, from: usize, to: usize) -> bool {
        let len = self.filters.len();
        if from >= len || to >= len {
            return false;
        }
        if from != to {
            let filter = self.filters.remove(from);
            self.filters.insert(to, filter);
        }
        true
    }

    /// Runs every enabled filter in the chain in order against `frame`.
    pub fn process(&mut self, frame: &mut AudioFrame) {
        if frame.frames == 0 {
            return;
        }
        for filter in &mut self.filters {
            if filter.is_enabled() {
                filter.process(frame);
            }
        }
    }

    /// Returns the number of filters currently in the chain.
    #[must_use]
    pub fn len(&self) -> usize {
        self.filters.len()
    }

    /// Returns `true` if the chain contains no filters.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.filters.is_empty()
    }

    /// Returns an iterator over shared references to the boxed filters in execution order.
    pub fn iter(&self) -> std::slice::Iter<'_, Box<dyn AudioFilter>> {
        self.filters.iter()
    }

    /// Returns an iterator over mutable references to the boxed filters in execution order.
    pub fn iter_mut(&mut self) -> std::slice::IterMut<'_, Box<dyn AudioFilter>> {
        self.filters.iter_mut()
    }

    /// Returns a shared reference to the filter at `index`, if present.
    #[must_use]
    pub fn get(&self, index: usize) -> Option<&dyn AudioFilter> {
        self.filters.get(index).map(|f| f.as_ref())
    }

    /// Returns a mutable reference to the filter at `index`, if present.
    pub fn get_mut(&mut self, index: usize) -> Option<&mut (dyn AudioFilter + 'static)> {
        self.filters.get_mut(index).map(|f| &mut **f)
    }

    /// Removes all filters from the chain.
    pub fn clear(&mut self) {
        self.filters.clear();
    }

    /// Resets internal DSP state on every filter in the chain.
    pub fn reset_all(&mut self) {
        for filter in &mut self.filters {
            filter.reset();
        }
    }
}

impl std::fmt::Debug for AudioFilterChain {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let ids: Vec<&'static str> = self.filters.iter().map(|flt| flt.id()).collect();
        f.debug_struct("AudioFilterChain")
            .field("filters", &ids)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use robs_core::types::SpeakerLayout;

    fn constant_frame(value: f32, frames: usize) -> AudioFrame {
        let mut frame = AudioFrame::silence(48_000, SpeakerLayout::Stereo, frames, 0);
        for plane in &mut frame.planes {
            plane.fill(value);
        }
        frame
    }

    #[test]
    fn chain_push_remove_move_and_iter() {
        let mut chain = AudioFilterChain::new();
        assert!(chain.is_empty());
        assert_eq!(chain.len(), 0);

        chain.push(Box::new(GainFilter::from_db(6.0)));
        chain.push(Box::new(InvertPolarityFilter::new()));
        chain.push(Box::new(LimiterFilter::default()));
        assert_eq!(chain.len(), 3);
        assert!(!chain.is_empty());

        let ids: Vec<&str> = chain.iter().map(|f| f.id()).collect();
        assert_eq!(
            ids,
            vec!["gain_filter", "invert_polarity_filter", "limiter_filter"]
        );

        assert!(chain.move_filter(2, 0));
        let ids_after_move: Vec<&str> = chain.iter().map(|f| f.id()).collect();
        assert_eq!(
            ids_after_move,
            vec!["limiter_filter", "gain_filter", "invert_polarity_filter"]
        );

        // Out-of-bounds move returns false without mutating.
        assert!(!chain.move_filter(0, 10));
        assert!(!chain.move_filter(10, 0));

        let removed = chain.remove(1).expect("filter at index 1");
        assert_eq!(removed.id(), "gain_filter");
        assert_eq!(chain.len(), 2);
        assert!(chain.remove(5).is_none());
    }

    #[test]
    fn chain_runs_only_enabled_filters_in_order() {
        let mut chain = AudioFilterChain::new();
        let mut disabled_gain = GainFilter::from_db(12.0);
        disabled_gain.set_enabled(false);

        chain.push(Box::new(GainFilter::from_db(-6.0)));
        chain.push(Box::new(disabled_gain));
        chain.push(Box::new(InvertPolarityFilter::new()));

        let mut frame = constant_frame(0.5, 64);
        chain.process(&mut frame);

        let expected = -0.5 * crate::fader::db_to_mul(-6.0);
        for plane in &frame.planes {
            for &sample in plane {
                assert!(
                    (sample - expected).abs() < 1e-5,
                    "expected {expected}, got {sample}"
                );
            }
        }
    }

    #[test]
    fn chain_reset_all_clears_stateful_filters() {
        let mut chain = AudioFilterChain::new();
        chain.push(Box::new(CompressorFilter::default()));
        chain.push(Box::new(NoiseGateFilter::default()));

        let mut loud = constant_frame(0.9, 256);
        chain.process(&mut loud);
        chain.reset_all();

        let mut quiet = constant_frame(0.001, 16);
        chain.process(&mut quiet);
        // After reset, noise gate starts closed, so quiet signal is silenced.
        for plane in &quiet.planes {
            for &s in plane {
                assert!(s.abs() < 1e-6);
            }
        }
    }
}
