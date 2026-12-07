//! Central registry and factory for all built-in ROBS source types.
//!
//! [`SourceRegistry`] exposes metadata descriptors, default [`Settings`], declarative
//! [`PropertySchema`] definitions, and runtime instantiation for all 6 built-in sources:
//!
//! - `"color_source"` — [`ColorSource`]
//! - `"image_source"` — [`ImageSource`]
//! - `"slideshow"` — [`SlideshowSource`]
//! - `"text_source"` — [`TextSource`]
//! - `"test_pattern"` — [`TestPatternSource`]
//! - `"media_source"` — [`MediaSource`]

use robs_core::properties::PropertySchema;
use robs_core::settings::Settings;

use crate::color::ColorSource;
use crate::image_source::ImageSource;
use crate::media::MediaSource;
use crate::slideshow::SlideshowSource;
use crate::test_pattern::TestPatternSource;
use crate::text::TextSource;
use crate::traits::{SourceDescriptor, SourceRuntime};

/// Registry and factory for instantiating built-in [`SourceRuntime`] implementations.
#[derive(Copy, Clone, Debug, Default)]
pub struct SourceRegistry;

impl SourceRegistry {
    /// Returns [`SourceDescriptor`] metadata for all 6 built-in source types.
    #[must_use]
    pub fn descriptors() -> Vec<SourceDescriptor> {
        vec![
            descriptor_for(
                &ColorSource::new(),
                "Solid RGBA color rectangle with configurable width and height.",
            ),
            descriptor_for(
                &ImageSource::new(),
                "Static or animated GIF image source with optional file hot-reloading.",
            ),
            descriptor_for(
                &SlideshowSource::new(),
                "Multi-image slideshow with configurable playback modes and transitions.",
            ),
            descriptor_for(
                &TextSource::new(),
                "Pure-Rust text renderer with outlines, drop shadow, gradients, wrapping, and file watch.",
            ),
            descriptor_for(
                &TestPatternSource::new(),
                "Deterministic SMPTE color bars, checkerboard, and moving test pattern generator.",
            ),
            descriptor_for(
                &MediaSource::new(),
                "Controllable local or remote media playback source with transport state.",
            ),
        ]
    }

    /// Instantiates a new built-in source by `type_id`, or returns `None` if unknown.
    #[must_use]
    pub fn create(type_id: &str) -> Option<Box<dyn SourceRuntime>> {
        match type_id {
            "color_source" => Some(Box::new(ColorSource::new())),
            "image_source" => Some(Box::new(ImageSource::new())),
            "slideshow" => Some(Box::new(SlideshowSource::new())),
            "text_source" => Some(Box::new(TextSource::new())),
            "test_pattern" => Some(Box::new(TestPatternSource::new())),
            "media_source" => Some(Box::new(MediaSource::new())),
            _ => None,
        }
    }

    /// Instantiates a built-in source by `type_id` and immediately applies `settings`.
    ///
    /// Returns `None` if `type_id` does not match any registered built-in source.
    #[must_use]
    pub fn create_with_settings(
        type_id: &str,
        settings: &Settings,
    ) -> Option<Box<dyn SourceRuntime>> {
        let mut source = Self::create(type_id)?;
        source.apply_settings(settings);
        Some(source)
    }

    /// Returns the declarative [`PropertySchema`] for `type_id`, or `None` if unknown.
    #[must_use]
    pub fn schema_for(type_id: &str) -> Option<PropertySchema> {
        Self::create(type_id).map(|source| source.property_schema())
    }

    /// Returns the default [`Settings`] for `type_id`, or `None` if unknown.
    #[must_use]
    pub fn default_settings_for(type_id: &str) -> Option<Settings> {
        Self::create(type_id).map(|source| source.default_settings())
    }
}

fn descriptor_for(source: &dyn SourceRuntime, description: &'static str) -> SourceDescriptor {
    SourceDescriptor {
        type_id: source.type_id(),
        display_name: source.display_name(),
        caps: source.caps(),
        description,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL_TYPE_IDS: [&str; 6] = [
        "color_source",
        "image_source",
        "slideshow",
        "text_source",
        "test_pattern",
        "media_source",
    ];

    #[test]
    fn descriptors_cover_all_six_builtin_sources() {
        let descriptors = SourceRegistry::descriptors();
        assert_eq!(descriptors.len(), ALL_TYPE_IDS.len());

        for expected_id in ALL_TYPE_IDS {
            let desc = descriptors
                .iter()
                .find(|d| d.type_id == expected_id)
                .unwrap_or_else(|| panic!("missing descriptor for `{expected_id}`"));
            assert!(!desc.display_name.is_empty());
            assert!(!desc.description.is_empty());

            let runtime = SourceRegistry::create(expected_id)
                .unwrap_or_else(|| panic!("registry failed to create `{expected_id}`"));
            assert_eq!(desc.type_id, runtime.type_id());
            assert_eq!(desc.display_name, runtime.display_name());
            assert_eq!(desc.caps, runtime.caps());
        }
    }

    #[test]
    fn create_schema_and_defaults_for_all_sources_and_unknown() {
        for type_id in ALL_TYPE_IDS {
            let source = SourceRegistry::create(type_id).expect("known source should instantiate");
            assert_eq!(source.type_id(), type_id);

            let schema = SourceRegistry::schema_for(type_id).expect("schema should exist");
            assert!(
                !schema.properties.is_empty(),
                "schema for `{type_id}` must expose at least one property"
            );

            let defaults =
                SourceRegistry::default_settings_for(type_id).expect("defaults should exist");
            let mut configured =
                SourceRegistry::create_with_settings(type_id, &defaults).expect("configured");
            assert_eq!(configured.type_id(), type_id);
            configured.tick(1.0 / 60.0);
        }

        assert!(SourceRegistry::create("nonexistent_source").is_none());
        assert!(SourceRegistry::create_with_settings("nonexistent_source", &Settings::new()).is_none());
        assert!(SourceRegistry::schema_for("nonexistent_source").is_none());
        assert!(SourceRegistry::default_settings_for("nonexistent_source").is_none());
    }

    #[test]
    fn create_with_settings_applies_text_source_overrides() {
        let mut settings = Settings::new();
        settings.set_str("text", "Registry Hello");
        let source = SourceRegistry::create_with_settings("text_source", &settings)
            .expect("text_source should instantiate");
        let frame = source
            .video_frame()
            .expect("configured text_source should render a video frame");
        assert!(frame.width > 0 && frame.height > 0);
    }
}
