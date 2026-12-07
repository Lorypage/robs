//! Solid-color video source (`color_source`).
//!
//! [`ColorSource`] generates a solid premultiplied RGBA8 [`VideoFrameRgba`]
//! from a packed `0xAABBGGRR` color setting and configurable `(width, height)`
//! dimensions. Buffers are only re-filled and frame generations incremented
//! when the effective color or dimensions change.

use robs_core::properties::PropertySchema;
use robs_core::settings::Settings;
use robs_core::types::SourceCaps;

use crate::traits::{SourceDescriptor, SourceRuntime, VideoFrameRgba};

/// Stable source type identifier for [`ColorSource`].
pub const COLOR_SOURCE_TYPE_ID: &str = "color_source";

/// Default human-readable display name for [`ColorSource`].
pub const COLOR_SOURCE_DISPLAY_NAME: &str = "Color Source";

/// Default packed color (`0xAABBGGRR`): opaque light gray (`#D1D1D1FF`).
pub const DEFAULT_COLOR: u32 = 0xFFD1_D1D1;

/// Default frame width in pixels.
pub const DEFAULT_WIDTH: u32 = 1920;

/// Default frame height in pixels.
pub const DEFAULT_HEIGHT: u32 = 1080;

/// Minimum allowed width or height in pixels.
pub const MIN_DIMENSION: u32 = 1;

/// Maximum allowed width or height in pixels.
pub const MAX_DIMENSION: u32 = 4096;

/// Solid-color premultiplied RGBA8 video source.
#[derive(Clone, Debug)]
pub struct ColorSource {
    color: u32,
    width: u32,
    height: u32,
    frame: VideoFrameRgba,
}

impl ColorSource {
    /// Creates a new [`ColorSource`] initialized with default settings
    /// (`color = 0xFFD1D1D1`, `1920x1080`) and an initial rendered frame at generation `1`.
    #[must_use]
    pub fn new() -> Self {
        let mut frame = VideoFrameRgba::new_zeroed(DEFAULT_WIDTH, DEFAULT_HEIGHT, 1);
        fill_solid(&mut frame.data, Self::premultiplied_rgba(DEFAULT_COLOR));
        Self {
            color: DEFAULT_COLOR,
            width: DEFAULT_WIDTH,
            height: DEFAULT_HEIGHT,
            frame,
        }
    }

    /// Creates a new [`ColorSource`] and immediately applies `settings`.
    #[must_use]
    pub fn with_settings(settings: &Settings) -> Self {
        let (color, width, height) = resolve_settings(settings);
        let mut frame = VideoFrameRgba::new_zeroed(width, height, 1);
        fill_solid(&mut frame.data, Self::premultiplied_rgba(color));
        Self {
            color,
            width,
            height,
            frame,
        }
    }

    /// Returns the static [`SourceDescriptor`] advertising this source type.
    #[must_use]
    pub const fn descriptor() -> SourceDescriptor {
        SourceDescriptor {
            type_id: COLOR_SOURCE_TYPE_ID,
            display_name: COLOR_SOURCE_DISPLAY_NAME,
            caps: SourceCaps::VIDEO
                .union(SourceCaps::CUSTOM_DRAW)
                .union(SourceCaps::SRGB),
            description: "Generates a solid RGBA color rectangle with configurable dimensions.",
        }
    }

    /// Returns the current packed `0xAABBGGRR` color value.
    #[must_use]
    pub const fn color(&self) -> u32 {
        self.color
    }

    /// Returns the current frame width in pixels.
    #[must_use]
    pub const fn width(&self) -> u32 {
        self.width
    }

    /// Returns the current frame height in pixels.
    #[must_use]
    pub const fn height(&self) -> u32 {
        self.height
    }

    /// Unpacks a `0xAABBGGRR` color value into premultiplied `[R, G, B, A]` bytes.
    ///
    /// RGB channels are scaled by `A / 255` with nearest-integer rounding so
    /// `A = 255` preserves straight RGB channels exactly and `A = 0` produces
    /// `[0, 0, 0, 0]`.
    #[must_use]
    pub const fn premultiplied_rgba(packed_abgr: u32) -> [u8; 4] {
        let r = (packed_abgr & 0xFF) as u16;
        let g = ((packed_abgr >> 8) & 0xFF) as u16;
        let b = ((packed_abgr >> 16) & 0xFF) as u16;
        let a = ((packed_abgr >> 24) & 0xFF) as u16;

        let pr = ((r * a + 127) / 255) as u8;
        let pg = ((g * a + 127) / 255) as u8;
        let pb = ((b * a + 127) / 255) as u8;
        [pr, pg, pb, a as u8]
    }
}

impl Default for ColorSource {
    fn default() -> Self {
        Self::new()
    }
}

impl SourceRuntime for ColorSource {
    fn type_id(&self) -> &'static str {
        COLOR_SOURCE_TYPE_ID
    }

    fn display_name(&self) -> &'static str {
        COLOR_SOURCE_DISPLAY_NAME
    }

    fn caps(&self) -> SourceCaps {
        SourceCaps::VIDEO | SourceCaps::CUSTOM_DRAW | SourceCaps::SRGB
    }

    fn property_schema(&self) -> PropertySchema {
        PropertySchema::builder()
            .color_alpha("color", "Color")
            .tooltip("Solid fill color with alpha transparency (packed 0xAABBGGRR).")
            .int("width", "Width", i64::from(MIN_DIMENSION), i64::from(MAX_DIMENSION), 1)
            .suffix("px")
            .tooltip("Width of the generated color frame in pixels.")
            .int("height", "Height", i64::from(MIN_DIMENSION), i64::from(MAX_DIMENSION), 1)
            .suffix("px")
            .tooltip("Height of the generated color frame in pixels.")
            .build()
    }

    fn default_settings(&self) -> Settings {
        let mut settings = Settings::new();
        settings.set_default_color("color", DEFAULT_COLOR);
        settings.set_default_i64("width", i64::from(DEFAULT_WIDTH));
        settings.set_default_i64("height", i64::from(DEFAULT_HEIGHT));
        settings
    }

    fn apply_settings(&mut self, settings: &Settings) {
        let (color, width, height) = resolve_settings(settings);
        if color == self.color && width == self.width && height == self.height {
            return;
        }

        let new_len = (width as usize) * (height as usize) * 4;
        if self.frame.data.len() != new_len {
            self.frame.data.resize(new_len, 0);
        }
        fill_solid(&mut self.frame.data, Self::premultiplied_rgba(color));

        self.color = color;
        self.width = width;
        self.height = height;
        self.frame.width = width;
        self.frame.height = height;
        self.frame.generation = self.frame.generation.saturating_add(1);
    }

    fn tick(&mut self, _dt_sec: f32) {}

    fn video_frame(&self) -> Option<&VideoFrameRgba> {
        Some(&self.frame)
    }
}

fn resolve_settings(settings: &Settings) -> (u32, u32, u32) {
    let color = if settings.contains_key("color") {
        settings.get_color("color")
    } else {
        DEFAULT_COLOR
    };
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
    (color, width, height)
}

fn fill_solid(data: &mut [u8], rgba: [u8; 4]) {
    for pixel in data.chunks_exact_mut(4) {
        pixel.copy_from_slice(&rgba);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use robs_core::properties::{NumberStyle, PropertyKind};

    #[test]
    fn defaults_metadata_and_property_schema() {
        let src = ColorSource::new();
        assert_eq!(src.type_id(), "color_source");
        assert_eq!(src.display_name(), "Color Source");
        assert_eq!(
            src.caps(),
            SourceCaps::VIDEO | SourceCaps::CUSTOM_DRAW | SourceCaps::SRGB
        );
        assert_eq!(ColorSource::descriptor().caps, src.caps());
        assert_eq!(src.color(), DEFAULT_COLOR);
        assert_eq!(src.width(), 1920);
        assert_eq!(src.height(), 1080);

        let defaults = src.default_settings();
        assert_eq!(defaults.get_color("color"), 0xFFD1_D1D1);
        assert_eq!(defaults.get_i64("width"), 1920);
        assert_eq!(defaults.get_i64("height"), 1080);

        let schema = src.property_schema();
        assert_eq!(schema.properties.len(), 3);
        assert_eq!(
            schema.find("color").expect("color prop").kind,
            PropertyKind::ColorAlpha
        );
        assert_eq!(
            schema.find("width").expect("width prop").kind,
            PropertyKind::Int {
                min: 1,
                max: 4096,
                step: 1,
                style: NumberStyle::Scroller,
                suffix: Some("px".into()),
            }
        );
        assert_eq!(
            schema.find("height").expect("height prop").kind,
            PropertyKind::Int {
                min: 1,
                max: 4096,
                step: 1,
                style: NumberStyle::Scroller,
                suffix: Some("px".into()),
            }
        );
    }

    #[test]
    fn premultiplied_rgba_unpacking_invariants() {
        // Opaque pure red in 0xAABBGGRR -> [255, 0, 0, 255].
        assert_eq!(ColorSource::premultiplied_rgba(0xFF00_00FF), [255, 0, 0, 255]);
        // Opaque pure green -> [0, 255, 0, 255].
        assert_eq!(ColorSource::premultiplied_rgba(0xFF00_FF00), [0, 255, 0, 255]);
        // Opaque pure blue -> [0, 0, 255, 255].
        assert_eq!(ColorSource::premultiplied_rgba(0xFFFF_0000), [0, 0, 255, 255]);
        // Fully transparent white premultiplies RGB to zero.
        assert_eq!(ColorSource::premultiplied_rgba(0x00FF_FFFF), [0, 0, 0, 0]);
        // 50% alpha (~128/255) on white -> [128, 128, 128, 128].
        assert_eq!(
            ColorSource::premultiplied_rgba(0x80FF_FFFF),
            [128, 128, 128, 128]
        );
        // Premultiplied RGB channels never exceed alpha.
        for a in [0u32, 1, 64, 127, 128, 200, 255] {
            let packed = (a << 24) | 0x00C8_64FF;
            let [r, g, b, alpha] = ColorSource::premultiplied_rgba(packed);
            assert_eq!(alpha, a as u8);
            assert!(r <= alpha && g <= alpha && b <= alpha);
        }
    }

    #[test]
    fn generation_only_bumps_when_color_or_dimensions_change() {
        let mut settings = Settings::new();
        settings.set_color("color", 0x8000_80FF); // R=255, G=128, B=0, A=128
        settings.set_i64("width", 16);
        settings.set_i64("height", 8);

        let mut src = ColorSource::with_settings(&settings);
        let initial_gen = src.video_frame().expect("frame").generation;
        assert_eq!(initial_gen, 1);

        // Re-applying identical settings must not bump generation.
        src.apply_settings(&settings);
        assert_eq!(src.video_frame().expect("frame").generation, initial_gen);

        // Ticking does not alter a static color source.
        src.tick(0.016);
        assert_eq!(src.video_frame().expect("frame").generation, initial_gen);

        let frame = src.video_frame().expect("frame");
        assert!(frame.is_valid());
        assert_eq!(frame.width, 16);
        assert_eq!(frame.height, 8);
        assert_eq!(frame.pixel(0, 0), Some([128, 64, 0, 128]));
        assert_eq!(frame.pixel(15, 7), Some([128, 64, 0, 128]));

        // Changing color bumps generation and updates every pixel.
        settings.set_color("color", 0xFF10_2030); // R=0x30, G=0x20, B=0x10, A=0xFF
        src.apply_settings(&settings);
        let frame = src.video_frame().expect("frame");
        assert_eq!(frame.generation, 2);
        assert_eq!(frame.pixel(7, 4), Some([0x30, 0x20, 0x10, 0xFF]));

        // Changing size bumps generation and resizes buffer.
        settings.set_i64("width", 32);
        src.apply_settings(&settings);
        let frame = src.video_frame().expect("frame");
        assert_eq!(frame.generation, 3);
        assert_eq!(frame.width, 32);
        assert_eq!(frame.height, 8);
        assert_eq!(frame.data.len(), 32 * 8 * 4);
    }

    #[test]
    fn dimensions_clamp_to_valid_bounds() {
        let mut settings = Settings::new();
        settings.set_i64("width", -50);
        settings.set_i64("height", 999_999);
        let src = ColorSource::with_settings(&settings);
        assert_eq!(src.width(), MIN_DIMENSION);
        assert_eq!(src.height(), MAX_DIMENSION);
        assert!(src.video_frame().expect("frame").is_valid());
    }
}
