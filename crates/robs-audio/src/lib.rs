//! Clean-room multi-track planar `f32` audio engine for ROBS.
//!
//! `robs-audio` provides deterministic, hardware-independent audio DSP and
//! mixing primitives matching OBS Studio's audio architecture:
//!
//! - [`buffer`]: Non-interleaved planar `f32` [`AudioFrame`]s, mixing constants
//!   (`6` tracks, up to `8` channels / 7.1 surround, `1024`-frame mixing quantum),
//!   sine-law balance, mono downmix, and timestamp/frame conversions.
//! - [`fader`]: Linear ↔ decibel conversions and Cubic, IEC 60-268-18, and
//!   Logarithmic fader deflection curves.
//! - [`volmeter`]: Sample-peak and 5× Whittaker-Shannon oversampled true-peak
//!   volume metering with RMS VU integration, peak holds, clip latching, and
//!   Fast/Medium/Slow decay ballistics.
//! - [`filters`]: Built-in pure-Rust real-time DSP audio filters and [`AudioFilterChain`].
//! - [`resampler`]: Speaker-layout channel remixer and streaming Catmull-Rom
//!   cubic Hermite sample-rate converter.
//! - [`mixer`]: Six-track [`AudioMixer`] with per-source resampling, filtering,
//!   timestamp drift smoothing, sync offset, push-to-mute/talk, monitoring, and
//!   per-source volmeters.

#![warn(missing_docs)]

pub mod buffer;
pub mod fader;
pub mod filters;
pub mod mixer;
pub mod resampler;
pub mod volmeter;

pub use buffer::{
    AUDIO_FRAME_SIZE, AudioFrame, MAX_AUDIO_CHANNELS, MAX_AUDIO_TRACKS, audio_frames_to_ns,
    ns_to_audio_frames,
};
pub use fader::{FaderCurve, db_to_mul, mul_to_db};
pub use filters::{AudioFilter, AudioFilterChain};
pub use mixer::{AudioMixer, MixedAudioTick, SourceMixerConfig, generate_sine_frame};
pub use resampler::AudioResampler;
pub use volmeter::{ChannelMeter, MeterDecayRate, PeakMeterType, Volmeter, VolmeterSnapshot};
