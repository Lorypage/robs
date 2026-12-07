//! SMPTE HD color-bar test pattern video and reference sine-tone audio source (`test_pattern`).
//!
//! [`TestPatternSource`] renders a crisp 7-bar SMPTE color pattern with lower
//! castellated chroma sub-bars and a PLUGE luminance strip. When animation is
//! enabled, a vertical sweep line and bouncing indicator box move smoothly over
//! the pattern on each [`SourceRuntime::tick`]. When `tone_enabled` is active,
//! phase-continuous 48 kHz stereo sine [`SourceAudioPacket`]s are synthesized
//! and drained via [`SourceRuntime::drain_audio`].

use std::f64::consts::TAU;

use robs_core::properties::PropertySchema;
use robs_core::settings::Settings;
use robs_core::types::{SourceCaps, SpeakerLayout};

use crate::traits::{SourceAudioPacket, SourceDescriptor, SourceRuntime, VideoFrameRgba};

/// Stable source type identifier for [`TestPatternSource`].
pub const TEST_PATTERN_TYPE_ID: &str = "test_pattern";

/// Default human-readable display name for [`TestPatternSource`].
pub const TEST_PATTERN_DISPLAY_NAME: &str = "Test Pattern";

/// Default frame width in pixels.
pub const DEFAULT_WIDTH: u32 = 1280;

/// Default frame height in pixels.
pub const DEFAULT_HEIGHT: u32 = 720;

/// Minimum allowed frame dimension in pixels.
pub const MIN_DIMENSION: u32 = 1;

/// Maximum allowed frame dimension in pixels.
pub const MAX_DIMENSION: u32 = 4096;

/// Fixed sample rate in Hertz used for synthesized test-tone packets.
pub const TONE_SAMPLE_RATE: u32 = 48_000;

/// Default test-tone frequency in Hertz (`A4`).
pub const DEFAULT_TONE_FREQ_HZ: f64 = 440.0;

/// Minimum allowed test-tone frequency in Hertz.
pub const MIN_TONE_FREQ_HZ: f64 = 20.0;

/// Maximum allowed test-tone frequency in Hertz.
pub const MAX_TONE_FREQ_HZ: f64 = 20_000.0;

/// Default test-tone linear amplitude in `[0.0, 1.0]`.
pub const DEFAULT_TONE_VOLUME: f64 = 0.15;

/// Standard 75% SMPTE HD 7-bar colors in premultiplied RGBA8:
/// White, Yellow, Cyan, Green, Magenta, Red, Blue.
const MAIN_BARS: [[u8; 4]; 7] = [
    [191, 191, 191, 255], // White (75%)
    [191, 191, 0, 255],   // Yellow
    [0, 191, 191, 255],   // Cyan
    [0, 191, 0, 255],     // Green
    [191, 0, 191, 255],   // Magenta
    [191, 0, 0, 255],     // Red
    [0, 0, 191, 255],     // Blue
];

/// Middle castellated reverse-chroma sub-bars aligned with [`MAIN_BARS`].
const CASTELLATION_BARS: [[u8; 4]; 7] = [
    [0, 0, 191, 255],     // Blue
    [19, 19, 19, 255],    // Black
    [191, 0, 191, 255],   // Magenta
    [19, 19, 19, 255],    // Black
    [0, 191, 191, 255],   // Cyan
    [19, 19, 19, 255],    // Black
    [191, 191, 191, 255], // White
];

/// SMPTE HD test pattern video source with optional animated overlays and stereo reference tone.
#[derive(Clone, Debug)]
pub struct TestPatternSource {
    width: u32,
    height: u32,
    animate: bool,
    tone_enabled: bool,
    tone_freq_hz: f64,
    tone_volume: f64,
    elapsed_sec: f64,
    phase_rad: f64,
    sample_accumulator: f64,
    audio_frames_emitted: u64,
    static_backdrop: Vec<u8>,
    frame: VideoFrameRgba,
    pending_audio: Vec<SourceAudioPacket>,
}

impl TestPatternSource {
    /// Creates a new [`TestPatternSource`] with default settings (`1280x720`, `animate = true`,
    /// `tone_enabled = false`, `440 Hz`, volume `0.15`) and renders the initial frame.
    #[must_use]
    pub fn new() -> Self {
        Self::with_settings(&Settings::new())
    }

    /// Creates a new [`TestPatternSource`] configured from `settings`.
    #[must_use]
    pub fn with_settings(settings: &Settings) -> Self {
        let cfg = resolve_settings(settings);
        let static_backdrop = build_smpte_backdrop(cfg.width, cfg.height);
        let mut frame = VideoFrameRgba {
            width: cfg.width,
            height: cfg.height,
            data: static_backdrop.clone(),
            generation: 1,
        };
        if cfg.animate {
            draw_animation_overlays(&mut frame.data, cfg.width, cfg.height, 0.0);
        }
        Self {
            width: cfg.width,
            height: cfg.height,
            animate: cfg.animate,
            tone_enabled: cfg.tone_enabled,
            tone_freq_hz: cfg.tone_freq_hz,
            tone_volume: cfg.tone_volume,
            elapsed_sec: 0.0,
            phase_rad: 0.0,
            sample_accumulator: 0.0,
            audio_frames_emitted: 0,
            static_backdrop,
            frame,
            pending_audio: Vec::new(),
        }
    }

    /// Returns the static [`SourceDescriptor`] advertising this source type.
    #[must_use]
    pub const fn descriptor() -> SourceDescriptor {
        SourceDescriptor {
            type_id: TEST_PATTERN_TYPE_ID,
            display_name: TEST_PATTERN_DISPLAY_NAME,
            caps: SourceCaps::VIDEO
                .union(SourceCaps::AUDIO)
                .union(SourceCaps::SRGB),
            description: "Renders an SMPTE HD color-bar pattern with optional motion overlay and stereo sine tone.",
        }
    }

    /// Returns the configured frame width in pixels.
    #[must_use]
    pub const fn width(&self) -> u32 {
        self.width
    }

    /// Returns the configured frame height in pixels.
    #[must_use]
    pub const fn height(&self) -> u32 {
        self.height
    }

    /// Returns whether animated overlays (sweep line and bouncing indicator) are enabled.
    #[must_use]
    pub const fn animate(&self) -> bool {
        self.animate
    }

    /// Returns whether stereo sine-tone synthesis is enabled.
    #[must_use]
    pub const fn tone_enabled(&self) -> bool {
        self.tone_enabled
    }

    /// Returns the configured sine-tone frequency in Hertz.
    #[must_use]
    pub const fn tone_freq_hz(&self) -> f64 {
        self.tone_freq_hz
    }

    /// Returns the configured sine-tone linear amplitude in `[0.0, 1.0]`.
    #[must_use]
    pub const fn tone_volume(&self) -> f64 {
        self.tone_volume
    }

    fn rebuild_frame(&mut self) {
        self.frame.width = self.width;
        self.frame.height = self.height;
        self.frame.data.clear();
        self.frame.data.extend_from_slice(&self.static_backdrop);
        if self.animate {
            draw_animation_overlays(&mut self.frame.data, self.width, self.height, self.elapsed_sec);
        }
        self.frame.generation = self.frame.generation.saturating_add(1);
    }

    fn synthesize_tone(&mut self, dt_sec: f64) {
        self.sample_accumulator += dt_sec * f64::from(TONE_SAMPLE_RATE);
        let frames = (self.sample_accumulator + 1e-4).floor() as usize;
        self.sample_accumulator = (self.sample_accumulator - frames as f64).max(0.0);
        if frames == 0 {
            return;
        }

        let timestamp_ns = (u128::from(self.audio_frames_emitted) * 1_000_000_000u128
            / u128::from(TONE_SAMPLE_RATE)) as u64;
        self.audio_frames_emitted = self.audio_frames_emitted.saturating_add(frames as u64);

        let phase_inc = TAU * self.tone_freq_hz / f64::from(TONE_SAMPLE_RATE);
        let amplitude = self.tone_volume;
        let mut left = Vec::with_capacity(frames);
        let mut right = Vec::with_capacity(frames);

        for _ in 0..frames {
            let sample = (self.phase_rad.sin() * amplitude) as f32;
            left.push(sample);
            right.push(sample);
            self.phase_rad += phase_inc;
            if self.phase_rad >= TAU {
                self.phase_rad -= TAU;
            }
        }

        self.pending_audio.push(SourceAudioPacket {
            planes: vec![left, right],
            frames,
            sample_rate: TONE_SAMPLE_RATE,
            layout: SpeakerLayout::Stereo,
            timestamp_ns,
        });
    }
}

impl Default for TestPatternSource {
    fn default() -> Self {
        Self::new()
    }
}

impl SourceRuntime for TestPatternSource {
    fn type_id(&self) -> &'static str {
        TEST_PATTERN_TYPE_ID
    }

    fn display_name(&self) -> &'static str {
        TEST_PATTERN_DISPLAY_NAME
    }

    fn caps(&self) -> SourceCaps {
        SourceCaps::VIDEO | SourceCaps::AUDIO | SourceCaps::SRGB
    }

    fn property_schema(&self) -> PropertySchema {
        PropertySchema::builder()
            .int("width", "Width", i64::from(MIN_DIMENSION), i64::from(MAX_DIMENSION), 1)
            .suffix("px")
            .tooltip("Width of the SMPTE test pattern frame in pixels.")
            .int("height", "Height", i64::from(MIN_DIMENSION), i64::from(MAX_DIMENSION), 1)
            .suffix("px")
            .tooltip("Height of the SMPTE test pattern frame in pixels.")
            .bool("animate", "Animate")
            .tooltip("Draws a moving sweep line and bouncing indicator box over the bars.")
            .bool("tone_enabled", "Enable Test Tone")
            .tooltip("Generates a phase-continuous 48 kHz stereo sine reference tone.")
            .float("tone_freq_hz", "Tone Frequency", MIN_TONE_FREQ_HZ, MAX_TONE_FREQ_HZ, 1.0)
            .suffix("Hz")
            .tooltip("Frequency of the synthesized reference sine wave.")
            .float_slider("tone_volume", "Tone Volume", 0.0, 1.0, 0.01)
            .tooltip("Linear amplitude of the synthesized reference sine wave.")
            .build()
    }

    fn default_settings(&self) -> Settings {
        let mut settings = Settings::new();
        settings.set_default_i64("width", i64::from(DEFAULT_WIDTH));
        settings.set_default_i64("height", i64::from(DEFAULT_HEIGHT));
        settings.set_default_bool("animate", true);
        settings.set_default_bool("tone_enabled", false);
        settings.set_default_f64("tone_freq_hz", DEFAULT_TONE_FREQ_HZ);
        settings.set_default_f64("tone_volume", DEFAULT_TONE_VOLUME);
        settings
    }

    fn apply_settings(&mut self, settings: &Settings) {
        let cfg = resolve_settings(settings);
        let size_changed = cfg.width != self.width || cfg.height != self.height;
        let animate_changed = cfg.animate != self.animate;

        if !cfg.tone_enabled && self.tone_enabled {
            self.sample_accumulator = 0.0;
        }

        self.width = cfg.width;
        self.height = cfg.height;
        self.animate = cfg.animate;
        self.tone_enabled = cfg.tone_enabled;
        self.tone_freq_hz = cfg.tone_freq_hz;
        self.tone_volume = cfg.tone_volume;

        if size_changed {
            self.static_backdrop = build_smpte_backdrop(self.width, self.height);
        }
        if size_changed || animate_changed {
            self.rebuild_frame();
        }
    }

    fn tick(&mut self, dt_sec: f32) {
        if !dt_sec.is_finite() || dt_sec <= 0.0 {
            return;
        }
        let dt = f64::from(dt_sec).min(10.0);

        if self.animate {
            self.elapsed_sec += dt;
            self.rebuild_frame();
        }
        if self.tone_enabled {
            self.synthesize_tone(dt);
        }
    }

    fn video_frame(&self) -> Option<&VideoFrameRgba> {
        Some(&self.frame)
    }

    fn drain_audio(&mut self) -> Vec<SourceAudioPacket> {
        std::mem::take(&mut self.pending_audio)
    }
}

struct ResolvedConfig {
    width: u32,
    height: u32,
    animate: bool,
    tone_enabled: bool,
    tone_freq_hz: f64,
    tone_volume: f64,
}

fn resolve_settings(settings: &Settings) -> ResolvedConfig {
    let width = if settings.contains_key("width") {
        settings
            .get_i64("width")
            .clamp(i64::from(MIN_DIMENSION), i64::from(MAX_DIMENSION)) as u32
    } else {
        DEFAULT_WIDTH
    };
    let height = if settings.contains_key("height") {
        settings
            .get_i64("height")
            .clamp(i64::from(MIN_DIMENSION), i64::from(MAX_DIMENSION)) as u32
    } else {
        DEFAULT_HEIGHT
    };
    let animate = if settings.contains_key("animate") {
        settings.get_bool("animate")
    } else {
        true
    };
    let tone_enabled = if settings.contains_key("tone_enabled") {
        settings.get_bool("tone_enabled")
    } else {
        false
    };
    let tone_freq_hz = if settings.contains_key("tone_freq_hz") {
        let v = settings.get_f64("tone_freq_hz");
        if v.is_finite() {
            v.clamp(MIN_TONE_FREQ_HZ, MAX_TONE_FREQ_HZ)
        } else {
            DEFAULT_TONE_FREQ_HZ
        }
    } else {
        DEFAULT_TONE_FREQ_HZ
    };
    let tone_volume = if settings.contains_key("tone_volume") {
        let v = settings.get_f64("tone_volume");
        if v.is_finite() {
            v.clamp(0.0, 1.0)
        } else {
            DEFAULT_TONE_VOLUME
        }
    } else {
        DEFAULT_TONE_VOLUME
    };

    ResolvedConfig {
        width,
        height,
        animate,
        tone_enabled,
        tone_freq_hz,
        tone_volume,
    }
}

/// Renders the static SMPTE HD 7-bar pattern, middle castellation sub-bars,
/// and bottom PLUGE luminance sub-bars into a tightly packed RGBA8 buffer.
fn build_smpte_backdrop(width: u32, height: u32) -> Vec<u8> {
    let w = width as usize;
    let h = height as usize;
    let mut data = vec![0u8; w * h * 4];

    // Region splits: ~67% main 7 bars, ~8% castellation sub-bars, ~25% bottom PLUGE sub-bars.
    let main_end = (h * 2) / 3;
    let cast_end = (main_end + (h * 8) / 100).min(h);

    // Precompute one prototype row for each of the three vertical bands and copy per scanline.
    let mut main_row = vec![0u8; w * 4];
    let mut cast_row = vec![0u8; w * 4];
    let mut bottom_row = vec![0u8; w * 4];

    for x in 0..w {
        let bar_idx = ((x * 7) / w).min(6);
        main_row[x * 4..x * 4 + 4].copy_from_slice(&MAIN_BARS[bar_idx]);
        cast_row[x * 4..x * 4 + 4].copy_from_slice(&CASTELLATION_BARS[bar_idx]);
        bottom_row[x * 4..x * 4 + 4].copy_from_slice(&bottom_pluge_color(x, w));
    }

    for y in 0..h {
        let row_src = if y < main_end {
            &main_row
        } else if y < cast_end {
            &cast_row
        } else {
            &bottom_row
        };
        let dst_start = y * w * 4;
        data[dst_start..dst_start + w * 4].copy_from_slice(row_src);
    }

    data
}

/// Computes the pixel color along the bottom SMPTE sub-bar strip (`-I`, White, `+Q`, Black, PLUGE).
fn bottom_pluge_color(x: usize, width: usize) -> [u8; 4] {
    // Use integer proportions out of 28 units (each of the 4 left blocks = 5 units -> 20/28,
    // PLUGE triplet = 4 units -> 24/28, trailing black = 4 units -> 28/28).
    let pos = (x * 28) / width.max(1);
    match pos {
        0..=4 => [0, 33, 76, 255],      // -I signal
        5..=9 => [255, 255, 255, 255],  // 100% Super-White
        10..=14 => [50, 0, 106, 255],   // +Q signal
        15..=19 => [19, 19, 19, 255],   // Reference Black
        20 => [9, 9, 9, 255],           // PLUGE -4% (sub-black)
        21 | 22 => [19, 19, 19, 255],   // PLUGE 0% (reference black)
        23 => [29, 29, 29, 255],        // PLUGE +4%
        _ => [19, 19, 19, 255],         // Trailing Reference Black
    }
}

/// Draws the animated vertical sweep line and bouncing indicator box onto `data`.
fn draw_animation_overlays(data: &mut [u8], width: u32, height: u32, elapsed_sec: f64) {
    let w = width as usize;
    let h = height as usize;
    if w == 0 || h == 0 {
        return;
    }

    // 1. Vertical sweep line: 1 full horizontal sweep every 4.0 seconds.
    let sweep_t = (elapsed_sec * 0.25).rem_euclid(1.0);
    let sweep_x = ((sweep_t * w as f64) as usize).min(w - 1);
    for y in 0..h {
        set_pixel(data, w, sweep_x, y, [255, 255, 255, 255]);
        if sweep_x + 1 < w {
            set_pixel(data, w, sweep_x + 1, y, [255, 255, 255, 255]);
        }
        if sweep_x > 0 {
            set_pixel(data, w, sweep_x - 1, y, [16, 16, 16, 255]);
        }
    }

    // 2. Bouncing indicator box using continuous triangle waves along X and Y.
    let box_size = (w.min(h) / 14).clamp(2, 64).min(w).min(h);
    let max_x = w.saturating_sub(box_size);
    let max_y = h.saturating_sub(box_size);

    let bx = (triangle_wave(elapsed_sec * 0.37) * max_x as f64).round() as usize;
    let by = (triangle_wave(elapsed_sec * 0.53) * max_y as f64).round() as usize;
    let border = (box_size / 8).max(1);

    for dy in 0..box_size {
        let y = by + dy;
        for dx in 0..box_size {
            let x = bx + dx;
            let on_border = dx < border
                || dy < border
                || dx >= box_size - border
                || dy >= box_size - border;
            let color = if on_border {
                [255, 255, 255, 255]
            } else {
                [255, 140, 0, 255]
            };
            set_pixel(data, w, x, y, color);
        }
    }
}

/// Triangle wave oscillating smoothly between `0.0` and `1.0` with period `2.0`.
fn triangle_wave(t: f64) -> f64 {
    let m = t.rem_euclid(2.0);
    if m <= 1.0 { m } else { 2.0 - m }
}

#[inline]
fn set_pixel(data: &mut [u8], width: usize, x: usize, y: usize, rgba: [u8; 4]) {
    let idx = (y * width + x) * 4;
    data[idx..idx + 4].copy_from_slice(&rgba);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_caps_and_schema() {
        let src = TestPatternSource::new();
        assert_eq!(src.type_id(), "test_pattern");
        assert_eq!(src.display_name(), "Test Pattern");
        assert_eq!(
            src.caps(),
            SourceCaps::VIDEO | SourceCaps::AUDIO | SourceCaps::SRGB
        );
        assert_eq!(TestPatternSource::descriptor().caps, src.caps());
        assert_eq!(src.width(), 1280);
        assert_eq!(src.height(), 720);
        assert!(src.animate());
        assert!(!src.tone_enabled());
        assert!((src.tone_freq_hz() - 440.0).abs() < 1e-9);
        assert!((src.tone_volume() - 0.15).abs() < 1e-9);

        let defaults = src.default_settings();
        assert_eq!(defaults.get_i64("width"), 1280);
        assert_eq!(defaults.get_i64("height"), 720);
        assert!(defaults.get_bool("animate"));
        assert!(!defaults.get_bool("tone_enabled"));
        assert!((defaults.get_f64("tone_freq_hz") - 440.0).abs() < 1e-9);
        assert!((defaults.get_f64("tone_volume") - 0.15).abs() < 1e-9);

        let schema = src.property_schema();
        for key in [
            "width",
            "height",
            "animate",
            "tone_enabled",
            "tone_freq_hz",
            "tone_volume",
        ] {
            assert!(schema.find(key).is_some(), "missing schema property {key}");
        }
    }

    #[test]
    fn smpte_seven_bars_and_sub_bars_colors_are_crisp() {
        let mut settings = Settings::new();
        settings.set_i64("width", 140);
        settings.set_i64("height", 100);
        settings.set_bool("animate", false);

        let mut src = TestPatternSource::with_settings(&settings);
        let frame = src.video_frame().expect("frame");
        assert!(frame.is_valid());
        assert_eq!(frame.generation, 1);

        // Sample the center of each of the 7 main bars at y = 20 (well inside top 67%).
        for (i, expected) in MAIN_BARS.iter().enumerate() {
            let x = (i as u32) * 20 + 10;
            assert_eq!(
                frame.pixel(x, 20),
                Some(*expected),
                "main bar {i} mismatch at x={x}"
            );
        }

        // Sample middle castellation sub-bars at y = 70 (main_end = 66, cast_end = 74).
        for (i, expected) in CASTELLATION_BARS.iter().enumerate() {
            let x = (i as u32) * 20 + 10;
            assert_eq!(
                frame.pixel(x, 70),
                Some(*expected),
                "castellation bar {i} mismatch at x={x}"
            );
        }

        // Sample bottom super-white sub-bar (pos 5..=9 out of 28 -> x around 35) at y = 90.
        assert_eq!(frame.pixel(35, 90), Some([255, 255, 255, 255]));

        // When animate == false, ticking must not bump generation or produce audio.
        src.tick(0.05);
        assert_eq!(src.video_frame().expect("frame").generation, 1);
        assert!(src.drain_audio().is_empty());
    }

    #[test]
    fn animation_updates_frame_and_bumps_generation() {
        let mut settings = Settings::new();
        settings.set_i64("width", 140);
        settings.set_i64("height", 84);
        settings.set_bool("animate", true);

        let mut src = TestPatternSource::with_settings(&settings);
        let frame0 = src.video_frame().expect("frame0").clone();
        src.tick(0.5);
        let frame1 = src.video_frame().expect("frame1").clone();

        assert_eq!(frame1.generation, frame0.generation + 1);
        assert_ne!(frame0.data, frame1.data, "animated overlay should move across ticks");
    }

    #[test]
    fn sine_tone_is_48khz_stereo_and_phase_continuous() {
        let mut settings = Settings::new();
        settings.set_i64("width", 64);
        settings.set_i64("height", 36);
        settings.set_bool("animate", false);
        settings.set_bool("tone_enabled", true);
        settings.set_f64("tone_freq_hz", 1000.0);
        settings.set_f64("tone_volume", 0.5);

        let mut src = TestPatternSource::with_settings(&settings);

        // Two consecutive 10ms ticks -> 480 frames each at 48 kHz.
        src.tick(0.01);
        src.tick(0.01);

        let packets = src.drain_audio();
        assert_eq!(packets.len(), 2);
        assert!(src.drain_audio().is_empty());

        for pkt in &packets {
            assert!(pkt.is_valid());
            assert_eq!(pkt.sample_rate, 48_000);
            assert_eq!(pkt.layout, SpeakerLayout::Stereo);
            assert_eq!(pkt.frames, 480);
            assert_eq!(pkt.planes[0], pkt.planes[1]);
        }

        assert_eq!(packets[0].timestamp_ns, 0);
        assert_eq!(packets[1].timestamp_ns, 10_000_000);

        // Verify phase continuity across the packet boundary against an ideal continuous sine wave.
        let mut combined = Vec::with_capacity(960);
        combined.extend_from_slice(&packets[0].planes[0]);
        combined.extend_from_slice(&packets[1].planes[0]);

        let mut max_err = 0.0_f32;
        for (n, &sample) in combined.iter().enumerate() {
            let expected = (TAU * 1000.0 * (n as f64) / 48_000.0).sin() as f32 * 0.5;
            max_err = max_err.max((sample - expected).abs());
        }
        assert!(
            max_err < 1e-5,
            "expected phase-continuous sine wave, max error was {max_err}"
        );
    }

    #[test]
    fn small_dimensions_and_non_positive_ticks_are_safe() {
        let mut settings = Settings::new();
        settings.set_i64("width", 1);
        settings.set_i64("height", 1);
        settings.set_bool("animate", true);
        settings.set_bool("tone_enabled", true);

        let mut src = TestPatternSource::with_settings(&settings);
        let gen0 = src.video_frame().expect("frame").generation;
        src.tick(0.0);
        src.tick(-1.0);
        src.tick(f32::NAN);
        assert_eq!(src.video_frame().expect("frame").generation, gen0);
        assert!(src.drain_audio().is_empty());

        src.tick(0.01);
        assert_eq!(src.video_frame().expect("frame").generation, gen0 + 1);
        assert_eq!(src.drain_audio().len(), 1);
    }
}
