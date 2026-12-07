//! Core domain types for audio, video, compositing, sources, and scene geometry.
//!
//! These value types are shared across the engine, compositing pipeline, audio
//! mixer, persistence layer, and plugin interfaces.

use bitflags::bitflags;
use glam::Vec2;
use serde::{Deserialize, Serialize};

use crate::error::{Result, RobsError};

/// Channel layout for an audio stream or mixer bus.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SpeakerLayout {
    /// Unspecified layout; treated as 2-channel stereo for buffer sizing.
    Unknown,
    /// Single-channel monaural audio (`C`).
    Mono,
    /// Standard two-channel stereo (`L, R`).
    #[default]
    Stereo,
    /// Stereo plus low-frequency effects (`L, R, LFE`).
    Surround2_1,
    /// Quadraphonic surround (`L, R, RL, RR`).
    Surround4_0,
    /// Quadraphonic plus low-frequency effects (`L, R, RL, LFE, RR` or `L, R, C, LFE, ...`).
    Surround4_1,
    /// Six-channel 5.1 surround (`L, R, C, LFE, RL, RR`).
    Surround5_1,
    /// Eight-channel 7.1 surround (`L, R, C, LFE, RL, RR, SL, SR`).
    Surround7_1,
}

impl SpeakerLayout {
    /// Returns the number of discrete channels in this layout.
    #[must_use]
    pub const fn channels(self) -> usize {
        match self {
            Self::Unknown => 2,
            Self::Mono => 1,
            Self::Stereo => 2,
            Self::Surround2_1 => 3,
            Self::Surround4_0 => 4,
            Self::Surround4_1 => 5,
            Self::Surround5_1 => 6,
            Self::Surround7_1 => 8,
        }
    }

    /// Returns the zero-based channel index of the LFE (subwoofer) channel, if present.
    #[must_use]
    pub const fn lfe_index(self) -> Option<usize> {
        match self {
            Self::Surround2_1 => Some(2),
            Self::Surround4_1 | Self::Surround5_1 | Self::Surround7_1 => Some(3),
            Self::Unknown | Self::Mono | Self::Stereo | Self::Surround4_0 => None,
        }
    }

    /// Returns a human-readable label describing this speaker layout.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Unknown => "Unknown",
            Self::Mono => "Mono",
            Self::Stereo => "Stereo",
            Self::Surround2_1 => "2.1",
            Self::Surround4_0 => "4.0",
            Self::Surround4_1 => "4.1",
            Self::Surround5_1 => "5.1",
            Self::Surround7_1 => "7.1",
        }
    }
}

/// Global audio configuration for the mixing engine.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioInfo {
    /// Audio sample rate in Hertz (e.g. `48000` or `44100`).
    pub sample_rate: u32,
    /// Speaker channel layout used by the mixer.
    pub speakers: SpeakerLayout,
}

impl Default for AudioInfo {
    fn default() -> Self {
        Self {
            sample_rate: 48_000,
            speakers: SpeakerLayout::Stereo,
        }
    }
}

/// Pixel / chroma subsampling format for video frames and textures.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ColorFormat {
    /// 8-bit 4:2:0 semi-planar YUV (Y plane followed by interleaved UV plane).
    #[default]
    Nv12,
    /// 8-bit 4:2:0 planar YUV (separate Y, U, and V planes).
    I420,
    /// 8-bit 4:4:4 planar YUV (full-resolution Y, U, and V planes).
    I444,
    /// 8-bit per channel packed RGBA.
    Rgba,
    /// 8-bit per channel packed BGRA.
    Bgra,
    /// 10-bit 4:2:0 semi-planar YUV stored in the upper bits of 16-bit words.
    P010,
    /// 10-bit 4:2:0 planar YUV stored in 16-bit words.
    I010,
    /// 16-bit 4:2:2 semi-planar YUV (Y plane followed by interleaved UV plane).
    P216,
    /// 16-bit 4:4:4 semi-planar YUV (Y plane followed by interleaved UV plane).
    P416,
}

/// Frame rate entry mode used in Video settings.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum FpsType {
    /// Common preset frame rate (e.g. `60`, `59.94`, `30`, `29.97`, `24 NTSC`).
    #[default]
    Common,
    /// Arbitrary positive integer frame rate (`fps_num / 1`).
    Integer,
    /// Explicit rational frame rate (`fps_num / fps_den`).
    Fractional,
}

/// Decay speed for audio peak/magnitude meters in the Audio Mixer dock.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MeterDecayRate {
    /// Fast ballistics (`23.53 dB/s`, OBS Studio default).
    #[default]
    Fast,
    /// Medium ballistics (`11.76 dB/s`, PPM Type I).
    Medium,
    /// Slow ballistics (`8.57 dB/s`, PPM Type II).
    Slow,
}

/// Peak detection algorithm used by audio meters.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PeakMeterType {
    /// Standard per-sample peak detection (lower CPU cost).
    #[default]
    SamplePeak,
    /// Oversampled ITU-R BS.1770 true-peak detection (detects inter-sample peaks).
    TruePeak,
}

/// Operating-system scheduling priority class for the Studio process.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ProcessPriority {
    /// High priority class (above normal user processes).
    High,
    /// Above-normal priority class.
    AboveNormal,
    /// Standard OS default priority class.
    #[default]
    Normal,
    /// Below-normal priority class.
    BelowNormal,
    /// Background / idle priority class.
    Idle,
}

/// Focus policy governing when global hotkeys are active.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum HotkeyFocusType {
    /// Never disable hotkeys regardless of window focus.
    #[default]
    NeverDisable,
    /// Disable hotkeys while the main Studio window has focus.
    DisableInFocus,
    /// Disable hotkeys while the main Studio window does not have focus.
    DisableOutOfFocus,
}

/// IP address family preference for outbound streaming sockets.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum IpFamily {
    /// Allow both IPv4 and IPv6 connections.
    #[default]
    Both,
    /// Restrict streaming sockets to IPv4 addresses only.
    Ipv4Only,
    /// Restrict streaming sockets to IPv6 addresses only.
    Ipv6Only,
}

/// Visual spacing and padding density for the Studio user interface.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum UiDensity {
    /// Legacy OBS compact spacing without modern Yami padding.
    Classic,
    /// Tighter control heights and margins for dense layouts.
    Compact,
    /// Standard OBS Studio Yami spacing and control heights.
    #[default]
    Normal,
    /// Generous padding for high-DPI or touch-friendly workflows.
    Comfortable,
}

/// Trigger condition for automatic recording file splitting in Advanced output mode.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SplitFileMode {
    /// Split recording files automatically after a fixed elapsed duration.
    #[default]
    Time,
    /// Split recording files automatically after reaching a target file size.
    Size,
    /// Split recording files only when manually triggered via hotkey or UI action.
    Manual,
}

/// Recording pipeline backend selected in Advanced output mode.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum AdvancedRecType {
    /// Standard OBS muxer + video/audio encoder pipeline.
    #[default]
    Standard,
    /// Custom FFmpeg container/URL output pipeline.
    CustomFfmpeg,
}

/// Color accessibility preset for selection outlines and audio mixer meters.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum AccessibilityPreset {
    /// Standard OBS Studio Yami color palette.
    #[default]
    Default,
    /// High-contrast color-blind-friendly palette (deuteranopia/protanopia safe).
    ColorBlind,
    /// User-customized RGB overrides for individual UI and meter colors.
    Custom,
}

/// Color primaries and transfer characteristics for video pipelines.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ColorSpace {
    /// Standard sRGB (BT.709 primaries with sRGB transfer function).
    Srgb,
    /// ITU-R BT.601 standard-definition color space.
    Bt601,
    /// ITU-R BT.709 high-definition color space.
    #[default]
    Bt709,
    /// Extended-gamut / extended-range ITU-R BT.709 color space.
    Bt709Extended,
    /// Linear floating-point scRGB color space.
    ScRgb,
    /// ITU-R BT.2100 HDR with Perceptual Quantizer (ST 2084) transfer function.
    Bt2100Pq,
    /// ITU-R BT.2100 HDR with Hybrid Log-Gamma transfer function.
    Bt2100Hlg,
}

/// Quantization range of color component values.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ColorRange {
    /// Limited / broadcast range (e.g. 16–235 luma, 16–240 chroma for 8-bit).
    #[default]
    Partial,
    /// Full quantization range (e.g. 0–255 for 8-bit).
    Full,
}

/// Resampling filter used when scaling between base and output resolutions or drawing items.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ScaleType {
    /// Disable scaling filter (direct 1:1 copy or default sampler).
    Disable,
    /// Nearest-neighbor point sampling.
    Point,
    /// Bilinear interpolation.
    Bilinear,
    /// 16-sample bicubic interpolation.
    #[default]
    Bicubic,
    /// 36-sample Lanczos windowed-sinc interpolation.
    Lanczos,
    /// Weighted box / area averaging filter for sharp downscaling.
    Area,
}

/// Compositing blend mode applied when rendering a scene item.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum BlendMode {
    /// Standard alpha-over compositing.
    #[default]
    Normal,
    /// Adds source color onto destination color.
    Additive,
    /// Subtracts source color from destination color.
    Subtract,
    /// Inverse-multiply screen blend (`1 - (1 - a) * (1 - b)`).
    Screen,
    /// Multiplies source and destination colors.
    Multiply,
    /// Keeps the per-channel maximum of source and destination.
    Lighten,
    /// Keeps the per-channel minimum of source and destination.
    Darken,
}

/// Color-space handling mode used during alpha blending.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum BlendMethod {
    /// Standard gamma-correct / pipeline-default blending.
    #[default]
    Default,
    /// Perform blending directly in non-linear sRGB space without conversion.
    SrgbOff,
}

/// Deinterlacing algorithm applied to interlaced video sources.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum DeinterlaceMode {
    /// Do not deinterlace.
    #[default]
    Disable,
    /// Discard one field and double scanlines (1x frame rate).
    Discard,
    /// Alternate fields at 2x frame rate without interpolation.
    Retro,
    /// Vertically blend adjacent fields (1x frame rate).
    Blend,
    /// Vertically blend adjacent fields at 2x frame rate.
    Blend2x,
    /// Linearly interpolate missing scanlines (1x frame rate).
    Linear,
    /// Linearly interpolate missing scanlines at 2x frame rate.
    Linear2x,
    /// Motion-adaptive YADIF deinterlacing (1x frame rate).
    Yadif,
    /// Motion-adaptive YADIF deinterlacing at 2x frame rate.
    Yadif2x,
}

/// Audio monitoring routing mode for a source.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum MonitoringType {
    /// Do not send audio to the monitoring device.
    #[default]
    None,
    /// Route audio only to the monitoring device (mute on stream/recording output).
    MonitorOnly,
    /// Route audio to both the monitoring device and stream/recording output.
    MonitorAndOutput,
}

/// Broad classification of a source node within the engine.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum SourceKind {
    /// Leaf input source (e.g. display capture, camera, media file, color source).
    #[default]
    Input,
    /// Processing filter attached to another source.
    Filter,
    /// Transition blending between two scenes or sources.
    Transition,
    /// Scene container holding positioned child items.
    Scene,
    /// Logical group of scene items sharing a parent transform.
    Group,
}

bitflags! {
    /// Capability flags advertised by a source implementation.
    #[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
    pub struct SourceCaps: u32 {
        /// Source produces video output.
        const VIDEO = 1 << 0;
        /// Source produces audio output.
        const AUDIO = 1 << 1;
        /// Source pushes frames asynchronously from a background thread.
        const ASYNC = 1 << 2;
        /// Convenience combination of [`Self::VIDEO`] and [`Self::ASYNC`].
        const ASYNC_VIDEO = (1 << 0) | (1 << 2);
        /// Source implements custom GPU draw commands rather than standard texture blitting.
        const CUSTOM_DRAW = 1 << 3;
        /// Source composites its own audio output directly.
        const COMPOSITE = 1 << 4;
        /// Source mixes audio sub-sources internally.
        const SUBMIX = 1 << 5;
        /// Source accepts mouse and keyboard interaction events.
        const INTERACTION = 1 << 6;
        /// Source should be referenced rather than deep-copied when duplicating scenes.
        const DO_NOT_DUPLICATE = 1 << 7;
        /// Source exposes playback controls (play, pause, stop, seek).
        const CONTROLLABLE_MEDIA = 1 << 8;
        /// Source textures are authored in sRGB space and require linear conversion.
        const SRGB = 1 << 9;
    }
}

/// Playback state for controllable media sources.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum MediaState {
    /// No media loaded or state not applicable.
    #[default]
    None,
    /// Media is actively playing.
    Playing,
    /// Media source is opening or initializing.
    Opening,
    /// Playback is temporarily stalled while buffering data.
    Buffering,
    /// Playback is paused.
    Paused,
    /// Playback has been explicitly stopped.
    Stopped,
    /// Playback reached the end of the media stream.
    Ended,
    /// Media encountered a playback or decoding error.
    Error,
}

/// Scaling strategy used when transitioning between sources of differing sizes.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum TransitionScaleType {
    /// Use the larger of the two dimensions without distorting aspect ratio.
    MaxOnly,
    /// Preserve aspect ratio while fitting within the transition canvas.
    #[default]
    Aspect,
    /// Stretch sources to completely fill the transition canvas.
    Stretch,
}

bitflags! {
    /// Anchor alignment flags used for scene items and bounding boxes.
    #[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
    pub struct Alignment: u32 {
        /// Centered along both axes when no directional edge flags are set.
        const CENTER = 0;
        /// Aligned to the left edge.
        const LEFT = 1 << 0;
        /// Aligned to the right edge.
        const RIGHT = 1 << 1;
        /// Aligned to the top edge.
        const TOP = 1 << 2;
        /// Aligned to the bottom edge.
        const BOTTOM = 1 << 3;
        /// Aligned to the top-left corner.
        const TOP_LEFT = (1 << 2) | (1 << 0);
        /// Aligned to the top-right corner.
        const TOP_RIGHT = (1 << 2) | (1 << 1);
        /// Aligned to the bottom-left corner.
        const BOTTOM_LEFT = (1 << 3) | (1 << 0);
        /// Aligned to the bottom-right corner.
        const BOTTOM_RIGHT = (1 << 3) | (1 << 1);
    }
}

impl Default for Alignment {
    fn default() -> Self {
        Self::TOP_LEFT
    }
}

impl Alignment {
    /// Converts alignment flags into a normalized `(x, y)` anchor offset in `[0.0, 1.0]`.
    ///
    /// - Horizontal: `LEFT` -> `0.0`, `RIGHT` -> `1.0`, neither or both -> `0.5`.
    /// - Vertical: `TOP` -> `0.0`, `BOTTOM` -> `1.0`, neither or both -> `0.5`.
    #[must_use]
    pub fn normalized_offset(self) -> Vec2 {
        let left = self.contains(Self::LEFT);
        let right = self.contains(Self::RIGHT);
        let x = match (left, right) {
            (true, false) => 0.0,
            (false, true) => 1.0,
            _ => 0.5,
        };

        let top = self.contains(Self::TOP);
        let bottom = self.contains(Self::BOTTOM);
        let y = match (top, bottom) {
            (true, false) => 0.0,
            (false, true) => 1.0,
            _ => 0.5,
        };

        Vec2::new(x, y)
    }
}

/// Bounding-box fitting mode applied to a scene item.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum BoundsType {
    /// No bounding box constraint; item uses its explicit scale.
    #[default]
    None,
    /// Stretch item non-uniformly to exactly fill the bounding box.
    Stretch,
    /// Scale uniformly to fit entirely inside the bounding box (letterbox/pillarbox).
    ScaleInner,
    /// Scale uniformly to completely cover the bounding box (may overflow).
    ScaleOuter,
    /// Scale uniformly to match the bounding box width.
    ScaleToWidth,
    /// Scale uniformly to match the bounding box height.
    ScaleToHeight,
    /// Scale down uniformly only if the item exceeds the bounding box dimensions.
    MaxOnly,
}

/// Pixel-space edge crop applied to a scene item before scaling.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Crop {
    /// Pixels cropped from the left edge.
    pub left: i32,
    /// Pixels cropped from the top edge.
    pub top: i32,
    /// Pixels cropped from the right edge.
    pub right: i32,
    /// Pixels cropped from the bottom edge.
    pub bottom: i32,
}

impl Crop {
    /// Returns `true` if all four crop insets are zero.
    #[must_use]
    pub const fn is_zero(&self) -> bool {
        self.left == 0 && self.top == 0 && self.right == 0 && self.bottom == 0
    }
}

/// Returns the default GPU renderer backend label for [`VideoInfo::renderer`].
fn default_renderer_name() -> String {
    "wgpu (Auto)".to_owned()
}

/// Global video canvas, scaling, timing, and color configuration.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VideoInfo {
    /// Base compositing canvas width in pixels.
    pub base_width: u32,
    /// Base compositing canvas height in pixels.
    pub base_height: u32,
    /// Scaled output width in pixels.
    pub output_width: u32,
    /// Scaled output height in pixels.
    pub output_height: u32,
    /// Frame rate numerator (frames).
    pub fps_num: u32,
    /// Frame rate denominator (seconds).
    pub fps_den: u32,
    /// Frame rate selection mode (`Common`, `Integer`, or `Fractional`).
    #[serde(default)]
    pub fps_type: FpsType,
    /// Resampling filter used when downscaling/upscaling base to output.
    pub scale_type: ScaleType,
    /// Output pixel format sent to encoders.
    pub color_format: ColorFormat,
    /// Output color space / transfer specification.
    pub color_space: ColorSpace,
    /// Output quantization range.
    pub color_range: ColorRange,
    /// Reference SDR white level in nits (`cd/m²`) for HDR tone-mapping.
    pub sdr_white_level: f32,
    /// Nominal HDR peak luminance in nits (`cd/m²`).
    pub hdr_nominal_peak_level: f32,
    /// Selected graphics renderer backend label (e.g. `"wgpu (Auto)"`).
    #[serde(default = "default_renderer_name")]
    pub renderer: String,
}

impl Default for VideoInfo {
    fn default() -> Self {
        Self {
            base_width: 1920,
            base_height: 1080,
            output_width: 1920,
            output_height: 1080,
            fps_num: 60,
            fps_den: 1,
            fps_type: FpsType::Common,
            scale_type: ScaleType::Bicubic,
            color_format: ColorFormat::Nv12,
            color_space: ColorSpace::Bt709,
            color_range: ColorRange::Partial,
            sdr_white_level: 300.0,
            hdr_nominal_peak_level: 1000.0,
            renderer: default_renderer_name(),
        }
    }
}

impl VideoInfo {
    /// Returns the configured frame rate in frames per second, or `0.0` if `fps_den == 0`.
    #[must_use]
    pub fn fps(&self) -> f64 {
        if self.fps_den == 0 {
            0.0
        } else {
            f64::from(self.fps_num) / f64::from(self.fps_den)
        }
    }

    /// Returns the duration of a single frame in nanoseconds, or `0` if either FPS component is zero.
    #[must_use]
    pub fn frame_interval_ns(&self) -> u64 {
        if self.fps_num == 0 || self.fps_den == 0 {
            return 0;
        }
        let ns = (u128::from(self.fps_den) * 1_000_000_000u128) / u128::from(self.fps_num);
        u64::try_from(ns).unwrap_or(u64::MAX)
    }

    /// Validates dimensions, frame rate, and HDR/SDR luminance parameters.
    ///
    /// # Errors
    ///
    /// Returns [`RobsError::InvalidArgument`] if any dimension or frame rate component is zero,
    /// or if either luminance level is non-finite or non-positive.
    pub fn validate(&self) -> Result<()> {
        if self.base_width == 0 || self.base_height == 0 {
            return Err(RobsError::InvalidArgument(format!(
                "base resolution must be non-zero, got {}x{}",
                self.base_width, self.base_height
            )));
        }
        if self.output_width == 0 || self.output_height == 0 {
            return Err(RobsError::InvalidArgument(format!(
                "output resolution must be non-zero, got {}x{}",
                self.output_width, self.output_height
            )));
        }
        if self.fps_num == 0 || self.fps_den == 0 {
            return Err(RobsError::InvalidArgument(format!(
                "frame rate rational must be non-zero, got {}/{}",
                self.fps_num, self.fps_den
            )));
        }
        if !self.sdr_white_level.is_finite() || self.sdr_white_level <= 0.0 {
            return Err(RobsError::InvalidArgument(format!(
                "sdr_white_level must be finite and positive, got {}",
                self.sdr_white_level
            )));
        }
        if !self.hdr_nominal_peak_level.is_finite() || self.hdr_nominal_peak_level <= 0.0 {
            return Err(RobsError::InvalidArgument(format!(
                "hdr_nominal_peak_level must be finite and positive, got {}",
                self.hdr_nominal_peak_level
            )));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn speaker_layout_channels_lfe_and_labels() {
        let cases = [
            (SpeakerLayout::Unknown, 2, None, "Unknown"),
            (SpeakerLayout::Mono, 1, None, "Mono"),
            (SpeakerLayout::Stereo, 2, None, "Stereo"),
            (SpeakerLayout::Surround2_1, 3, Some(2), "2.1"),
            (SpeakerLayout::Surround4_0, 4, None, "4.0"),
            (SpeakerLayout::Surround4_1, 5, Some(3), "4.1"),
            (SpeakerLayout::Surround5_1, 6, Some(3), "5.1"),
            (SpeakerLayout::Surround7_1, 8, Some(3), "7.1"),
        ];

        assert_eq!(SpeakerLayout::default(), SpeakerLayout::Stereo);
        for (layout, channels, lfe, label) in cases {
            assert_eq!(layout.channels(), channels);
            assert_eq!(layout.lfe_index(), lfe);
            assert_eq!(layout.label(), label);
            if let Some(idx) = lfe {
                assert!(idx < channels, "LFE index must lie within channel count");
            }
        }
    }

    #[test]
    fn audio_info_default_and_serde() {
        let info = AudioInfo::default();
        assert_eq!(info.sample_rate, 48_000);
        assert_eq!(info.speakers, SpeakerLayout::Stereo);

        let json = serde_json::to_string(&info).expect("serialize");
        let back: AudioInfo = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(back, info);
    }

    #[test]
    fn enum_defaults_match_contract() {
        assert_eq!(ColorFormat::default(), ColorFormat::Nv12);
        assert_eq!(ColorSpace::default(), ColorSpace::Bt709);
        assert_eq!(ColorRange::default(), ColorRange::Partial);
        assert_eq!(ScaleType::default(), ScaleType::Bicubic);
        assert_eq!(BlendMode::default(), BlendMode::Normal);
        assert_eq!(BlendMethod::default(), BlendMethod::Default);
        assert_eq!(DeinterlaceMode::default(), DeinterlaceMode::Disable);
        assert_eq!(MonitoringType::default(), MonitoringType::None);
        assert_eq!(SourceKind::default(), SourceKind::Input);
        assert_eq!(MediaState::default(), MediaState::None);
        assert_eq!(TransitionScaleType::default(), TransitionScaleType::Aspect);
        assert_eq!(BoundsType::default(), BoundsType::None);
        assert_eq!(Alignment::default(), Alignment::TOP_LEFT);
        assert_eq!(SourceCaps::default(), SourceCaps::empty());
        assert_eq!(FpsType::default(), FpsType::Common);
        assert_eq!(MeterDecayRate::default(), MeterDecayRate::Fast);
        assert_eq!(PeakMeterType::default(), PeakMeterType::SamplePeak);
        assert_eq!(ProcessPriority::default(), ProcessPriority::Normal);
        assert_eq!(HotkeyFocusType::default(), HotkeyFocusType::NeverDisable);
        assert_eq!(IpFamily::default(), IpFamily::Both);
        assert_eq!(UiDensity::default(), UiDensity::Normal);
        assert_eq!(SplitFileMode::default(), SplitFileMode::Time);
        assert_eq!(AdvancedRecType::default(), AdvancedRecType::Standard);
        assert_eq!(AccessibilityPreset::default(), AccessibilityPreset::Default);
    }

    #[test]
    fn source_caps_bit_values_and_combinations() {
        assert_eq!(SourceCaps::VIDEO.bits(), 1 << 0);
        assert_eq!(SourceCaps::AUDIO.bits(), 1 << 1);
        assert_eq!(SourceCaps::ASYNC.bits(), 1 << 2);
        assert_eq!(SourceCaps::ASYNC_VIDEO, SourceCaps::VIDEO | SourceCaps::ASYNC);
        assert_eq!(SourceCaps::CUSTOM_DRAW.bits(), 1 << 3);
        assert_eq!(SourceCaps::COMPOSITE.bits(), 1 << 4);
        assert_eq!(SourceCaps::SUBMIX.bits(), 1 << 5);
        assert_eq!(SourceCaps::INTERACTION.bits(), 1 << 6);
        assert_eq!(SourceCaps::DO_NOT_DUPLICATE.bits(), 1 << 7);
        assert_eq!(SourceCaps::CONTROLLABLE_MEDIA.bits(), 1 << 8);
        assert_eq!(SourceCaps::SRGB.bits(), 1 << 9);

        let caps = SourceCaps::ASYNC_VIDEO | SourceCaps::AUDIO | SourceCaps::SRGB;
        assert!(caps.contains(SourceCaps::VIDEO));
        assert!(caps.contains(SourceCaps::ASYNC));
        assert!(caps.contains(SourceCaps::AUDIO));
        assert!(!caps.contains(SourceCaps::CUSTOM_DRAW));

        let json = serde_json::to_string(&caps).expect("serialize");
        let back: SourceCaps = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(back, caps);
    }

    #[test]
    fn alignment_normalized_offsets() {
        assert_eq!(Alignment::TOP_LEFT.normalized_offset(), Vec2::new(0.0, 0.0));
        assert_eq!(Alignment::TOP.normalized_offset(), Vec2::new(0.5, 0.0));
        assert_eq!(Alignment::TOP_RIGHT.normalized_offset(), Vec2::new(1.0, 0.0));
        assert_eq!(Alignment::LEFT.normalized_offset(), Vec2::new(0.0, 0.5));
        assert_eq!(Alignment::CENTER.normalized_offset(), Vec2::new(0.5, 0.5));
        assert_eq!(Alignment::RIGHT.normalized_offset(), Vec2::new(1.0, 0.5));
        assert_eq!(Alignment::BOTTOM_LEFT.normalized_offset(), Vec2::new(0.0, 1.0));
        assert_eq!(Alignment::BOTTOM.normalized_offset(), Vec2::new(0.5, 1.0));
        assert_eq!(Alignment::BOTTOM_RIGHT.normalized_offset(), Vec2::new(1.0, 1.0));

        // Opposing flags cancel back to centered along that axis.
        let both_x = Alignment::LEFT | Alignment::RIGHT | Alignment::TOP;
        assert_eq!(both_x.normalized_offset(), Vec2::new(0.5, 0.0));
        let both_y = Alignment::TOP | Alignment::BOTTOM | Alignment::RIGHT;
        assert_eq!(both_y.normalized_offset(), Vec2::new(1.0, 0.5));
    }

    #[test]
    fn crop_is_zero() {
        let zero = Crop::default();
        assert!(zero.is_zero());

        assert!(!Crop { left: 1, ..zero }.is_zero());
        assert!(!Crop { top: -2, ..zero }.is_zero());
        assert!(!Crop { right: 4, ..zero }.is_zero());
        assert!(!Crop { bottom: 8, ..zero }.is_zero());
    }

    #[test]
    fn video_info_defaults_timing_and_validation() {
        let v = VideoInfo::default();
        assert_eq!(v.base_width, 1920);
        assert_eq!(v.base_height, 1080);
        assert_eq!(v.output_width, 1920);
        assert_eq!(v.output_height, 1080);
        assert_eq!(v.fps_num, 60);
        assert_eq!(v.fps_den, 1);
        assert_eq!(v.fps_type, FpsType::Common);
        assert_eq!(v.scale_type, ScaleType::Bicubic);
        assert_eq!(v.color_format, ColorFormat::Nv12);
        assert_eq!(v.color_space, ColorSpace::Bt709);
        assert_eq!(v.color_range, ColorRange::Partial);
        assert_eq!(v.sdr_white_level, 300.0);
        assert_eq!(v.hdr_nominal_peak_level, 1000.0);
        assert_eq!(v.renderer, "wgpu (Auto)");

        assert!(v.validate().is_ok());
        assert!((v.fps() - 60.0).abs() < 1e-12);
        assert_eq!(v.frame_interval_ns(), 16_666_666);

        // NTSC 59.94 fps (60000 / 1001).
        let ntsc = VideoInfo {
            fps_num: 60_000,
            fps_den: 1001,
            ..VideoInfo::default()
        };
        assert!(ntsc.validate().is_ok());
        assert!((ntsc.fps() - (60_000.0 / 1001.0)).abs() < 1e-12);
        assert_eq!(ntsc.frame_interval_ns(), 16_683_333);

        // Zero FPS components return 0 without panicking.
        let zero_den = VideoInfo {
            fps_den: 0,
            ..VideoInfo::default()
        };
        assert_eq!(zero_den.fps(), 0.0);
        assert_eq!(zero_den.frame_interval_ns(), 0);
        assert!(matches!(zero_den.validate(), Err(RobsError::InvalidArgument(_))));

        let zero_num = VideoInfo {
            fps_num: 0,
            ..VideoInfo::default()
        };
        assert_eq!(zero_num.fps(), 0.0);
        assert_eq!(zero_num.frame_interval_ns(), 0);
        assert!(matches!(zero_num.validate(), Err(RobsError::InvalidArgument(_))));
    }

    #[test]
    fn video_info_validation_rejects_invalid_fields() {
        let base_w = VideoInfo { base_width: 0, ..VideoInfo::default() };
        let base_h = VideoInfo { base_height: 0, ..VideoInfo::default() };
        let out_w = VideoInfo { output_width: 0, ..VideoInfo::default() };
        let out_h = VideoInfo { output_height: 0, ..VideoInfo::default() };
        let sdr_zero = VideoInfo { sdr_white_level: 0.0, ..VideoInfo::default() };
        let sdr_nan = VideoInfo { sdr_white_level: f32::NAN, ..VideoInfo::default() };
        let hdr_neg = VideoInfo { hdr_nominal_peak_level: -10.0, ..VideoInfo::default() };
        let hdr_inf = VideoInfo { hdr_nominal_peak_level: f32::INFINITY, ..VideoInfo::default() };

        for invalid in [base_w, base_h, out_w, out_h, sdr_zero, sdr_nan, hdr_neg, hdr_inf] {
            assert!(matches!(invalid.validate(), Err(RobsError::InvalidArgument(_))));
        }
    }

    #[test]
    fn video_info_serde_roundtrip() {
        let info = VideoInfo {
            base_width: 2560,
            base_height: 1440,
            output_width: 1920,
            output_height: 1080,
            fps_num: 120,
            fps_den: 1,
            fps_type: FpsType::Integer,
            scale_type: ScaleType::Lanczos,
            color_format: ColorFormat::P416,
            color_space: ColorSpace::Bt2100Pq,
            color_range: ColorRange::Full,
            sdr_white_level: 203.0,
            hdr_nominal_peak_level: 4000.0,
            renderer: "wgpu (Vulkan)".to_owned(),
        };
        let json = serde_json::to_string(&info).expect("serialize");
        let back: VideoInfo = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(back, info);

        // Verify legacy VideoInfo payloads missing `fps_type` and `renderer` deserialize cleanly.
        let legacy_json = r#"{
            "base_width": 1920,
            "base_height": 1080,
            "output_width": 1280,
            "output_height": 720,
            "fps_num": 60,
            "fps_den": 1,
            "scale_type": "Bicubic",
            "color_format": "P216",
            "color_space": "Bt709",
            "color_range": "Partial",
            "sdr_white_level": 300.0,
            "hdr_nominal_peak_level": 1000.0
        }"#;
        let legacy: VideoInfo = serde_json::from_str(legacy_json).expect("deserialize legacy");
        assert_eq!(legacy.fps_type, FpsType::Common);
        assert_eq!(legacy.renderer, "wgpu (Auto)");
        assert_eq!(legacy.color_format, ColorFormat::P216);
    }

    #[test]
    fn settings_enums_serde_roundtrip() {
        let payload = (
            FpsType::Fractional,
            ColorFormat::P216,
            ColorFormat::P416,
            MeterDecayRate::Slow,
            PeakMeterType::TruePeak,
            ProcessPriority::AboveNormal,
            HotkeyFocusType::DisableOutOfFocus,
            IpFamily::Ipv4Only,
            UiDensity::Compact,
            SplitFileMode::Manual,
            AdvancedRecType::CustomFfmpeg,
            AccessibilityPreset::ColorBlind,
        );
        let json = serde_json::to_string(&payload).expect("serialize enums");
        let decoded: (
            FpsType,
            ColorFormat,
            ColorFormat,
            MeterDecayRate,
            PeakMeterType,
            ProcessPriority,
            HotkeyFocusType,
            IpFamily,
            UiDensity,
            SplitFileMode,
            AdvancedRecType,
            AccessibilityPreset,
        ) = serde_json::from_str(&json).expect("deserialize enums");
        assert_eq!(decoded, payload);
    }
}
