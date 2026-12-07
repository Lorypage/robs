//! Core runtime trait and frame/audio packet types shared by all built-in ROBS sources.
//!
//! Every source implementation in `robs-sources` implements [`SourceRuntime`],
//! producing premultiplied RGBA8 [`VideoFrameRgba`] buffers and/or planar
//! floating-point [`SourceAudioPacket`] buffers driven by deterministic ticks.

use robs_core::properties::PropertySchema;
use robs_core::settings::Settings;
use robs_core::types::{SourceCaps, SpeakerLayout};

/// A single premultiplied 8-bit RGBA video frame produced by a source.
///
/// Pixel data is stored in tightly packed row-major order (top-to-bottom,
/// left-to-right) with four bytes per pixel (`[R, G, B, A]`), where `R`, `G`,
/// and `B` are premultiplied by `A / 255`. The byte length of [`Self::data`]
/// is `width as usize * height as usize * 4`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VideoFrameRgba {
    /// Frame width in pixels.
    pub width: u32,
    /// Frame height in pixels.
    pub height: u32,
    /// Tightly packed premultiplied RGBA8 pixel buffer (`width * height * 4` bytes).
    pub data: Vec<u8>,
    /// Monotonically increasing content revision used to detect texture uploads.
    pub generation: u64,
}

impl VideoFrameRgba {
    /// Allocates a zero-filled premultiplied RGBA8 frame of the given dimensions.
    #[must_use]
    pub fn new_zeroed(width: u32, height: u32, generation: u64) -> Self {
        let len = (width as usize)
            .saturating_mul(height as usize)
            .saturating_mul(4);
        Self {
            width,
            height,
            data: vec![0u8; len],
            generation,
        }
    }

    /// Returns the expected byte length (`width * height * 4`) for this frame's dimensions.
    #[must_use]
    pub fn expected_len(&self) -> usize {
        (self.width as usize)
            .saturating_mul(self.height as usize)
            .saturating_mul(4)
    }

    /// Returns `true` if `width > 0`, `height > 0`, and `data.len() == width * height * 4`.
    #[must_use]
    pub fn is_valid(&self) -> bool {
        self.width > 0 && self.height > 0 && self.data.len() == self.expected_len()
    }

    /// Reads the premultiplied `[R, G, B, A]` pixel at `(x, y)`, or `None` if out of bounds.
    #[must_use]
    pub fn pixel(&self, x: u32, y: u32) -> Option<[u8; 4]> {
        if x >= self.width || y >= self.height {
            return None;
        }
        let idx = ((y as usize) * (self.width as usize) + (x as usize)) * 4;
        let slice = self.data.get(idx..idx + 4)?;
        Some([slice[0], slice[1], slice[2], slice[3]])
    }
}

/// A planar floating-point audio packet emitted by an audio-capable source.
///
/// Each element of [`Self::planes`] corresponds to one speaker channel in
/// [`Self::layout`] and holds [`Self::frames`] normalized `f32` samples
/// nominally in `[-1.0, 1.0]`.
#[derive(Clone, Debug, PartialEq)]
pub struct SourceAudioPacket {
    /// Planar channel sample buffers (`planes.len() == layout.channels()`).
    pub planes: Vec<Vec<f32>>,
    /// Number of sample frames stored in each channel plane.
    pub frames: usize,
    /// Audio sample rate in Hertz (for example `48_000`).
    pub sample_rate: u32,
    /// Speaker channel layout describing the ordering of [`Self::planes`].
    pub layout: SpeakerLayout,
    /// Presentation timestamp of the first sample frame in nanoseconds.
    pub timestamp_ns: u64,
}

impl SourceAudioPacket {
    /// Returns the number of discrete audio planes present in this packet.
    #[must_use]
    pub fn channel_count(&self) -> usize {
        self.planes.len()
    }

    /// Returns `true` if the plane count matches [`SpeakerLayout::channels`] and every plane
    /// has length equal to [`Self::frames`].
    #[must_use]
    pub fn is_valid(&self) -> bool {
        self.sample_rate > 0
            && self.planes.len() == self.layout.channels()
            && self.planes.iter().all(|plane| plane.len() == self.frames)
    }
}

/// Static metadata describing a registered source type for discovery and UI pickers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceDescriptor {
    /// Unique stable machine identifier for this source type (e.g. `"color_source"`).
    pub type_id: &'static str,
    /// Human-readable name displayed in menus and source lists.
    pub display_name: &'static str,
    /// Capability bitflags advertised by instances of this source type.
    pub caps: SourceCaps,
    /// Short human-readable summary of what the source provides.
    pub description: &'static str,
}

/// Runtime interface implemented by every clean-room ROBS source.
///
/// Sources are driven synchronously on the engine/render loop via [`Self::tick`],
/// expose declarative configuration via [`Self::property_schema`] and
/// [`Self::default_settings`], and hand off video frames and audio packets to
/// the compositor and audio mixer.
pub trait SourceRuntime: Send {
    /// Returns the unique stable type identifier for this source.
    fn type_id(&self) -> &'static str;

    /// Returns the human-readable display name for this source type.
    fn display_name(&self) -> &'static str;

    /// Returns the capability bitflags supported by this source.
    fn caps(&self) -> SourceCaps;

    /// Builds the declarative property schema describing this source's settings.
    fn property_schema(&self) -> PropertySchema;

    /// Returns a [`Settings`] container populated with this source's default values.
    fn default_settings(&self) -> Settings;

    /// Applies updated configuration settings to this source instance.
    fn apply_settings(&mut self, settings: &Settings);

    /// Advances time-dependent source state (animations, media cursors, tone synthesis)
    /// by `dt_sec` seconds.
    fn tick(&mut self, dt_sec: f32);

    /// Returns the latest premultiplied RGBA8 video frame, if one is currently available.
    fn video_frame(&self) -> Option<&VideoFrameRgba>;

    /// Drains any buffered audio packets generated since the last call.
    fn drain_audio(&mut self) -> Vec<SourceAudioPacket> {
        Vec::new()
    }

    /// Notifies the source whether it is currently visible in an active scene or preview.
    fn set_showing(&mut self, _showing: bool) {}

    /// Starts or resumes playback for media and slideshow sources.
    fn media_play(&mut self) {}

    /// Pauses playback for media and slideshow sources.
    fn media_pause(&mut self) {}

    /// Rewinds and restarts playback from the beginning.
    fn media_restart(&mut self) {}

    /// Stops playback and resets the playback cursor.
    fn media_stop(&mut self) {}

    /// Seeks media playback to `position_ms` milliseconds.
    fn media_seek_ms(&mut self, _position_ms: u64) {}

    /// Returns total media duration in milliseconds, if applicable.
    fn media_duration_ms(&self) -> Option<u64> {
        None
    }

    /// Returns the current media playback cursor position in milliseconds, if applicable.
    fn media_cursor_ms(&self) -> Option<u64> {
        None
    }

    /// Returns `true` if the media or slideshow source is currently playing.
    fn media_is_playing(&self) -> bool {
        false
    }

    /// Advances to the next slide or playlist item.
    fn media_next(&mut self) {}

    /// Steps backward to the previous slide or playlist item.
    fn media_previous(&mut self) {}

    /// Returns `(current_slide_index, total_slides)` for slideshow sources, if applicable.
    fn media_slide_status(&self) -> Option<(usize, usize)> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct DummySource {
        showing: bool,
    }

    impl SourceRuntime for DummySource {
        fn type_id(&self) -> &'static str {
            "dummy"
        }

        fn display_name(&self) -> &'static str {
            "Dummy"
        }

        fn caps(&self) -> SourceCaps {
            SourceCaps::VIDEO
        }

        fn property_schema(&self) -> PropertySchema {
            PropertySchema::builder().build()
        }

        fn default_settings(&self) -> Settings {
            Settings::new()
        }

        fn apply_settings(&mut self, _settings: &Settings) {}

        fn tick(&mut self, _dt_sec: f32) {}

        fn video_frame(&self) -> Option<&VideoFrameRgba> {
            None
        }

        fn set_showing(&mut self, showing: bool) {
            self.showing = showing;
        }
    }

    #[test]
    fn video_frame_rgba_validation_and_pixel_lookup() {
        let mut frame = VideoFrameRgba::new_zeroed(4, 2, 7);
        assert!(frame.is_valid());
        assert_eq!(frame.expected_len(), 32);
        assert_eq!(frame.generation, 7);
        assert_eq!(frame.pixel(0, 0), Some([0, 0, 0, 0]));
        assert_eq!(frame.pixel(4, 0), None);
        assert_eq!(frame.pixel(0, 2), None);

        // Write pixel at (2, 1) -> index (1 * 4 + 2) * 4 = 24.
        frame.data[24..28].copy_from_slice(&[10, 20, 30, 255]);
        assert_eq!(frame.pixel(2, 1), Some([10, 20, 30, 255]));

        // Truncated buffer or zero dimensions are invalid.
        let bad_len = VideoFrameRgba {
            width: 4,
            height: 2,
            data: vec![0; 10],
            generation: 1,
        };
        assert!(!bad_len.is_valid());

        let zero_dim = VideoFrameRgba::new_zeroed(0, 2, 1);
        assert!(!zero_dim.is_valid());
    }

    #[test]
    fn source_audio_packet_validation() {
        let valid = SourceAudioPacket {
            planes: vec![vec![0.0; 128], vec![0.0; 128]],
            frames: 128,
            sample_rate: 48_000,
            layout: SpeakerLayout::Stereo,
            timestamp_ns: 1_000_000,
        };
        assert!(valid.is_valid());
        assert_eq!(valid.channel_count(), 2);

        let mismatched_channels = SourceAudioPacket {
            planes: vec![vec![0.0; 128]],
            frames: 128,
            sample_rate: 48_000,
            layout: SpeakerLayout::Stereo,
            timestamp_ns: 0,
        };
        assert!(!mismatched_channels.is_valid());

        let mismatched_frames = SourceAudioPacket {
            planes: vec![vec![0.0; 128], vec![0.0; 64]],
            frames: 128,
            sample_rate: 48_000,
            layout: SpeakerLayout::Stereo,
            timestamp_ns: 0,
        };
        assert!(!mismatched_frames.is_valid());

        let zero_rate = SourceAudioPacket {
            planes: vec![vec![0.0; 16]],
            frames: 16,
            sample_rate: 0,
            layout: SpeakerLayout::Mono,
            timestamp_ns: 0,
        };
        assert!(!zero_rate.is_valid());
    }

    #[test]
    fn default_trait_methods_and_descriptor() {
        let desc = SourceDescriptor {
            type_id: "dummy",
            display_name: "Dummy",
            caps: SourceCaps::VIDEO,
            description: "Test descriptor",
        };
        assert_eq!(desc.type_id, "dummy");

        let mut src = DummySource { showing: false };
        assert!(src.drain_audio().is_empty());
        assert!(src.video_frame().is_none());
        src.set_showing(true);
        assert!(src.showing);

        // Verify default media/slideshow transport methods are safe no-ops.
        src.media_play();
        src.media_pause();
        src.media_restart();
        src.media_stop();
        src.media_seek_ms(1_000);
        src.media_next();
        src.media_previous();
        assert_eq!(src.media_duration_ms(), None);
        assert_eq!(src.media_cursor_ms(), None);
        assert!(!src.media_is_playing());
        assert_eq!(src.media_slide_status(), None);

        // Verify trait object is Send.
        fn assert_send<T: Send>() {}
        assert_send::<Box<dyn SourceRuntime>>();
    }
}
