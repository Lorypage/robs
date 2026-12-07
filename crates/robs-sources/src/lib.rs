//! Built-in clean-room video, image, slideshow, text, test-pattern, and media sources for ROBS.
//!
//! All sources implement [`SourceRuntime`] and are discoverable and instantiable through
//! [`SourceRegistry`]. Each source operates strictly on CPU pixel/audio buffers and
//! [`robs_core`] settings/property schemas without coupling to any GPU or GUI toolkit.

#![warn(missing_docs)]

pub mod color;
pub mod image_source;
pub mod media;
pub mod registry;
pub mod slideshow;
pub mod test_pattern;
pub mod text;
pub mod traits;

pub use color::ColorSource;
pub use image_source::ImageSource;
pub use media::MediaSource;
pub use registry::SourceRegistry;
pub use slideshow::SlideshowSource;
pub use test_pattern::TestPatternSource;
pub use text::{
    DEFAULT_BLACK_COLOR, DEFAULT_TEXT_COLOR, TextHAlign, TextSource, TextTransform, TextVAlign,
};
pub use traits::{SourceAudioPacket, SourceDescriptor, SourceRuntime, VideoFrameRgba};
