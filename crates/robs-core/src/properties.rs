//! Declarative, UI-agnostic property schemas matching OBS's `obs_properties` model.
//!
//! Sources, filters, transitions, encoders, and outputs describe their configurable
//! parameters using [`PropertySchema`]. Frontends (`robs-app`) and remote protocols
//! (`robs-websocket`) inspect the same schema to render controls and validate inputs.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Presentation style for numeric (`Int` / `Float`) properties.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum NumberStyle {
    /// Numeric spinbox / drag value control.
    #[default]
    Scroller,
    /// Horizontal slider paired with numeric readout.
    Slider,
}

/// Presentation style for text properties.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TextStyle {
    /// Standard single-line text input.
    #[default]
    Default,
    /// Masked single-line password input.
    Password,
    /// Multi-line text area.
    Multiline,
    /// Read-only informational banner.
    InfoNormal,
    /// Read-only warning banner.
    InfoWarning,
    /// Read-only error banner.
    InfoError,
}

/// Presentation style for filesystem path properties.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PathStyle {
    /// Open an existing file.
    #[default]
    FileOpen,
    /// Choose a destination file to save.
    FileSave,
    /// Choose a directory.
    Directory,
}

/// Presentation style for single-selection list properties.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ListStyle {
    /// Non-editable dropdown combo box.
    #[default]
    Dropdown,
    /// Combo box allowing arbitrary user-typed values.
    Editable,
    /// Mutually exclusive radio button group.
    Radio,
}

/// A single selectable item inside a [`PropertyKind::List`] property.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ListOption {
    /// Human-readable display label.
    pub label: String,
    /// Underlying JSON value written to [`crate::settings::Settings`] when selected.
    pub value: Value,
    /// Whether this option is currently disabled and non-selectable.
    pub disabled: bool,
}

impl ListOption {
    /// Creates an enabled [`ListOption`] with the given label and JSON value.
    #[must_use]
    pub fn new(label: impl Into<String>, value: impl Into<Value>) -> Self {
        Self {
            label: label.into(),
            value: value.into(),
            disabled: false,
        }
    }

    /// Marks this option as disabled or enabled.
    #[must_use]
    pub fn with_disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }
}

/// Presentation style for user-editable ordered list properties.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum EditableListStyle {
    /// Plain string entries.
    #[default]
    Strings,
    /// Local filesystem paths.
    Files,
    /// Local filesystem paths and remote URLs.
    FilesAndUrls,
}

/// Presentation style for collapsible / checkable property groups.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum GroupStyle {
    /// Standard titled frame grouping child properties.
    #[default]
    Normal,
    /// Group with a master checkbox controlling its boolean setting.
    Checkable,
}

/// Concrete widget and data-type specification for a [`Property`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum PropertyKind {
    /// Boolean checkbox.
    Bool,
    /// Bounded 64-bit signed integer control.
    Int {
        /// Minimum allowed value.
        min: i64,
        /// Maximum allowed value.
        max: i64,
        /// Increment step size.
        step: i64,
        /// Visual presentation style.
        style: NumberStyle,
        /// Optional unit suffix (for example `"px"`, `"ms"`, `"%"`).
        suffix: Option<String>,
    },
    /// Bounded 64-bit floating-point control.
    Float {
        /// Minimum allowed value.
        min: f64,
        /// Maximum allowed value.
        max: f64,
        /// Increment step size.
        step: f64,
        /// Visual presentation style.
        style: NumberStyle,
        /// Optional unit suffix (for example `"dB"`, `"°"`).
        suffix: Option<String>,
    },
    /// Text input or informational text block.
    Text {
        /// Visual presentation style.
        style: TextStyle,
        /// Whether to render with a monospace typeface.
        monospace: bool,
    },
    /// File or directory selector.
    Path {
        /// Selector mode (open file, save file, or directory).
        style: PathStyle,
        /// File extension filter string (for example `"Images (*.png *.jpg)"`).
        filter: String,
        /// Initial directory path when opening the picker.
        default_path: String,
    },
    /// Single-selection list of options.
    List {
        /// Visual presentation style.
        style: ListStyle,
        /// Available options in display order.
        options: Vec<ListOption>,
    },
    /// Opaque RGB color picker.
    Color,
    /// RGBA color picker with alpha channel.
    ColorAlpha,
    /// Font picker backed by [`crate::settings::FontDesc`].
    Font,
    /// Action button, optionally opening a URL.
    Button {
        /// Optional external URL launched when clicked.
        url: Option<String>,
    },
    /// Reorderable list of strings, files, or URLs.
    EditableList {
        /// Entry kind accepted by the list.
        style: EditableListStyle,
        /// Optional file filter when adding local files.
        filter: String,
    },
    /// Rational frame-rate selector with `(label, numerator, denominator)` options.
    FrameRate {
        /// Named rational frame rate presets `(label, num, den)`.
        options: Vec<(String, u32, u32)>,
    },
    /// Nested container grouping related child properties.
    Group {
        /// Normal or checkable group presentation.
        style: GroupStyle,
        /// Child properties belonging to this group.
        children: Vec<Property>,
    },
}

/// A single declarative property entry inside a [`PropertySchema`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Property {
    /// Setting key name in [`crate::settings::Settings`].
    pub name: String,
    /// Localized or human-readable UI label.
    pub label: String,
    /// Optional tooltip / long description shown on hover.
    pub tooltip: Option<String>,
    /// Widget kind and constraints.
    pub kind: PropertyKind,
    /// Whether the property is currently visible in the UI.
    pub visible: bool,
    /// Whether the property is currently interactive/editable.
    pub enabled: bool,
}

impl Property {
    /// Creates a visible, enabled [`Property`] with no tooltip.
    #[must_use]
    pub fn new(name: impl Into<String>, label: impl Into<String>, kind: PropertyKind) -> Self {
        Self {
            name: name.into(),
            label: label.into(),
            tooltip: None,
            kind,
            visible: true,
            enabled: true,
        }
    }

    /// Attaches a tooltip description to this property.
    #[must_use]
    pub fn with_tooltip(mut self, tooltip: impl Into<String>) -> Self {
        self.tooltip = Some(tooltip.into());
        self
    }

    /// Sets whether this property is visible.
    #[must_use]
    pub fn with_visible(mut self, visible: bool) -> Self {
        self.visible = visible;
        self
    }

    /// Sets whether this property is enabled.
    #[must_use]
    pub fn with_enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }
}

/// Complete declarative property schema for a configurable Studio object.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PropertySchema {
    /// When `true`, UI dialogs defer applying changes until the user confirms ("OK").
    pub defer_update: bool,
    /// Ordered list of top-level properties.
    pub properties: Vec<Property>,
}

impl PropertySchema {
    /// Creates a new [`PropertySchemaBuilder`].
    #[must_use]
    pub fn builder() -> PropertySchemaBuilder {
        PropertySchemaBuilder::new()
    }

    /// Recursively searches for a property by setting `name` (descending into groups).
    #[must_use]
    pub fn find(&self, name: &str) -> Option<&Property> {
        find_in_slice(&self.properties, name)
    }

    /// Recursively searches for a mutable property by setting `name` (descending into groups).
    #[must_use]
    pub fn find_mut(&mut self, name: &str) -> Option<&mut Property> {
        find_in_slice_mut(&mut self.properties, name)
    }

    /// Updates visibility of the property named `name`. Returns `true` if found.
    pub fn set_visible(&mut self, name: &str, visible: bool) -> bool {
        if let Some(prop) = self.find_mut(name) {
            prop.visible = visible;
            true
        } else {
            false
        }
    }

    /// Updates enabled state of the property named `name`. Returns `true` if found.
    pub fn set_enabled(&mut self, name: &str, enabled: bool) -> bool {
        if let Some(prop) = self.find_mut(name) {
            prop.enabled = enabled;
            true
        } else {
            false
        }
    }
}

fn find_in_slice<'a>(props: &'a [Property], name: &str) -> Option<&'a Property> {
    for prop in props {
        if prop.name == name {
            return Some(prop);
        }
        if let PropertyKind::Group { children, .. } = &prop.kind
            && let Some(found) = find_in_slice(children, name)
        {
            return Some(found);
        }
    }
    None
}

fn find_in_slice_mut<'a>(props: &'a mut [Property], name: &str) -> Option<&'a mut Property> {
    for prop in props {
        if prop.name == name {
            return Some(prop);
        }
        if let PropertyKind::Group { children, .. } = &mut prop.kind
            && let Some(found) = find_in_slice_mut(children, name)
        {
            return Some(found);
        }
    }
    None
}

/// Fluent builder for constructing a [`PropertySchema`].
#[derive(Clone, Debug, Default)]
pub struct PropertySchemaBuilder {
    defer_update: bool,
    properties: Vec<Property>,
}

impl PropertySchemaBuilder {
    /// Creates an empty [`PropertySchemaBuilder`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Configures whether the resulting schema defers applying edits until confirmation.
    #[must_use]
    pub fn defer_update(mut self, defer: bool) -> Self {
        self.defer_update = defer;
        self
    }

    /// Appends a pre-constructed [`Property`].
    #[must_use]
    pub fn property(mut self, prop: Property) -> Self {
        self.properties.push(prop);
        self
    }

    /// Appends a boolean checkbox property.
    #[must_use]
    pub fn bool(mut self, name: impl Into<String>, label: impl Into<String>) -> Self {
        self.properties
            .push(Property::new(name, label, PropertyKind::Bool));
        self
    }

    /// Appends an integer scroller property.
    #[must_use]
    pub fn int(
        mut self,
        name: impl Into<String>,
        label: impl Into<String>,
        min: i64,
        max: i64,
        step: i64,
    ) -> Self {
        self.properties.push(Property::new(
            name,
            label,
            PropertyKind::Int {
                min,
                max,
                step,
                style: NumberStyle::Scroller,
                suffix: None,
            },
        ));
        self
    }

    /// Appends an integer slider property.
    #[must_use]
    pub fn int_slider(
        mut self,
        name: impl Into<String>,
        label: impl Into<String>,
        min: i64,
        max: i64,
        step: i64,
    ) -> Self {
        self.properties.push(Property::new(
            name,
            label,
            PropertyKind::Int {
                min,
                max,
                step,
                style: NumberStyle::Slider,
                suffix: None,
            },
        ));
        self
    }

    /// Appends a floating-point scroller property.
    #[must_use]
    pub fn float(
        mut self,
        name: impl Into<String>,
        label: impl Into<String>,
        min: f64,
        max: f64,
        step: f64,
    ) -> Self {
        self.properties.push(Property::new(
            name,
            label,
            PropertyKind::Float {
                min,
                max,
                step,
                style: NumberStyle::Scroller,
                suffix: None,
            },
        ));
        self
    }

    /// Appends a floating-point slider property.
    #[must_use]
    pub fn float_slider(
        mut self,
        name: impl Into<String>,
        label: impl Into<String>,
        min: f64,
        max: f64,
        step: f64,
    ) -> Self {
        self.properties.push(Property::new(
            name,
            label,
            PropertyKind::Float {
                min,
                max,
                step,
                style: NumberStyle::Slider,
                suffix: None,
            },
        ));
        self
    }

    /// Appends a text property with the specified [`TextStyle`].
    #[must_use]
    pub fn text(
        mut self,
        name: impl Into<String>,
        label: impl Into<String>,
        style: TextStyle,
    ) -> Self {
        self.properties.push(Property::new(
            name,
            label,
            PropertyKind::Text {
                style,
                monospace: false,
            },
        ));
        self
    }

    /// Appends a filesystem path picker property.
    #[must_use]
    pub fn path(
        mut self,
        name: impl Into<String>,
        label: impl Into<String>,
        style: PathStyle,
        filter: impl Into<String>,
        default_path: impl Into<String>,
    ) -> Self {
        self.properties.push(Property::new(
            name,
            label,
            PropertyKind::Path {
                style,
                filter: filter.into(),
                default_path: default_path.into(),
            },
        ));
        self
    }

    /// Appends a single-selection list property.
    #[must_use]
    pub fn list(
        mut self,
        name: impl Into<String>,
        label: impl Into<String>,
        style: ListStyle,
        options: Vec<ListOption>,
    ) -> Self {
        self.properties.push(Property::new(
            name,
            label,
            PropertyKind::List { style, options },
        ));
        self
    }

    /// Appends an opaque RGB color property.
    #[must_use]
    pub fn color(mut self, name: impl Into<String>, label: impl Into<String>) -> Self {
        self.properties
            .push(Property::new(name, label, PropertyKind::Color));
        self
    }

    /// Appends an RGBA color property with alpha support.
    #[must_use]
    pub fn color_alpha(mut self, name: impl Into<String>, label: impl Into<String>) -> Self {
        self.properties
            .push(Property::new(name, label, PropertyKind::ColorAlpha));
        self
    }

    /// Appends a font picker property.
    #[must_use]
    pub fn font(mut self, name: impl Into<String>, label: impl Into<String>) -> Self {
        self.properties
            .push(Property::new(name, label, PropertyKind::Font));
        self
    }

    /// Appends a button property, optionally linking to `url`.
    #[must_use]
    pub fn button(
        mut self,
        name: impl Into<String>,
        label: impl Into<String>,
        url: Option<String>,
    ) -> Self {
        self.properties
            .push(Property::new(name, label, PropertyKind::Button { url }));
        self
    }

    /// Appends an editable list property.
    #[must_use]
    pub fn editable_list(
        mut self,
        name: impl Into<String>,
        label: impl Into<String>,
        style: EditableListStyle,
        filter: impl Into<String>,
    ) -> Self {
        self.properties.push(Property::new(
            name,
            label,
            PropertyKind::EditableList {
                style,
                filter: filter.into(),
            },
        ));
        self
    }

    /// Appends a rational frame-rate selector property.
    #[must_use]
    pub fn frame_rate(
        mut self,
        name: impl Into<String>,
        label: impl Into<String>,
        options: Vec<(String, u32, u32)>,
    ) -> Self {
        self.properties.push(Property::new(
            name,
            label,
            PropertyKind::FrameRate { options },
        ));
        self
    }

    /// Appends a nested group property containing the child properties from `children`.
    #[must_use]
    pub fn group(
        mut self,
        name: impl Into<String>,
        label: impl Into<String>,
        style: GroupStyle,
        children: PropertySchema,
    ) -> Self {
        self.properties.push(Property::new(
            name,
            label,
            PropertyKind::Group {
                style,
                children: children.properties,
            },
        ));
        self
    }

    /// Sets a tooltip on the most recently added property (no-op if empty).
    #[must_use]
    pub fn tooltip(mut self, tooltip: impl Into<String>) -> Self {
        if let Some(last) = self.properties.last_mut() {
            last.tooltip = Some(tooltip.into());
        }
        self
    }

    /// Sets the unit suffix on the most recently added `Int` or `Float` property.
    #[must_use]
    pub fn suffix(mut self, suffix: impl Into<String>) -> Self {
        if let Some(last) = self.properties.last_mut() {
            match &mut last.kind {
                PropertyKind::Int { suffix: s, .. } | PropertyKind::Float { suffix: s, .. } => {
                    *s = Some(suffix.into());
                }
                _ => {}
            }
        }
        self
    }

    /// Sets monospace rendering on the most recently added `Text` property.
    #[must_use]
    pub fn monospace(mut self, monospace: bool) -> Self {
        if let Some(last) = self.properties.last_mut()
            && let PropertyKind::Text { monospace: m, .. } = &mut last.kind
        {
            *m = monospace;
        }
        self
    }

    /// Sets visibility on the most recently added property.
    #[must_use]
    pub fn visible(mut self, visible: bool) -> Self {
        if let Some(last) = self.properties.last_mut() {
            last.visible = visible;
        }
        self
    }

    /// Sets enabled state on the most recently added property.
    #[must_use]
    pub fn enabled(mut self, enabled: bool) -> Self {
        if let Some(last) = self.properties.last_mut() {
            last.enabled = enabled;
        }
        self
    }

    /// Finalizes and returns the built [`PropertySchema`].
    #[must_use]
    pub fn build(self) -> PropertySchema {
        PropertySchema {
            defer_update: self.defer_update,
            properties: self.properties,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn builder_constructs_all_property_kinds() {
        let outline_group = PropertySchema::builder()
            .int_slider("outline_size", "Outline Size", 1, 20, 1)
            .suffix("px")
            .color_alpha("outline_color", "Outline Color")
            .build();

        let schema = PropertySchema::builder()
            .defer_update(true)
            .bool("enabled", "Enabled")
            .tooltip("Toggle this effect")
            .int("width", "Width", 1, 7680, 1)
            .suffix("px")
            .int_slider("quality", "Quality", 0, 100, 5)
            .float("gamma", "Gamma", -3.0, 3.0, 0.05)
            .float_slider("gain", "Gain", -60.0, 30.0, 0.1)
            .suffix("dB")
            .text("content", "Text", TextStyle::Multiline)
            .monospace(true)
            .path(
                "file",
                "Image File",
                PathStyle::FileOpen,
                "Images (*.png *.jpg)",
                "/tmp",
            )
            .list(
                "mode",
                "Mode",
                ListStyle::Dropdown,
                vec![
                    ListOption::new("Fast", json!("fast")),
                    ListOption::new("Best", json!("best")).with_disabled(true),
                ],
            )
            .color("bg_color", "Background")
            .color_alpha("fg_color", "Foreground")
            .font("font", "Font")
            .button("help", "Documentation", Some("https://example.com".into()))
            .editable_list(
                "playlist",
                "Playlist",
                EditableListStyle::FilesAndUrls,
                "Media (*.*)",
            )
            .frame_rate(
                "fps",
                "Frame Rate",
                vec![("60 FPS".into(), 60, 1), ("29.97 FPS".into(), 30000, 1001)],
            )
            .group("outline", "Outline", GroupStyle::Checkable, outline_group)
            .build();

        assert!(schema.defer_update);
        assert_eq!(schema.properties.len(), 15);

        let enabled = schema.find("enabled").expect("enabled property");
        assert_eq!(enabled.tooltip.as_deref(), Some("Toggle this effect"));
        assert!(enabled.visible && enabled.enabled);

        let width = schema.find("width").expect("width property");
        assert_eq!(
            width.kind,
            PropertyKind::Int {
                min: 1,
                max: 7680,
                step: 1,
                style: NumberStyle::Scroller,
                suffix: Some("px".into()),
            }
        );

        let gain = schema.find("gain").expect("gain property");
        assert_eq!(
            gain.kind,
            PropertyKind::Float {
                min: -60.0,
                max: 30.0,
                step: 0.1,
                style: NumberStyle::Slider,
                suffix: Some("dB".into()),
            }
        );

        let content = schema.find("content").expect("content property");
        assert_eq!(
            content.kind,
            PropertyKind::Text {
                style: TextStyle::Multiline,
                monospace: true,
            }
        );

        // Recursive lookup finds properties nested inside Group.
        let nested = schema.find("outline_size").expect("nested group child");
        assert_eq!(
            nested.kind,
            PropertyKind::Int {
                min: 1,
                max: 20,
                step: 1,
                style: NumberStyle::Slider,
                suffix: Some("px".into()),
            }
        );
    }

    #[test]
    fn visibility_and_enabled_mutation_works_recursively() {
        let mut schema = PropertySchema::builder()
            .group(
                "grp",
                "Group",
                GroupStyle::Normal,
                PropertySchema::builder()
                    .bool("inner_flag", "Inner Flag")
                    .build(),
            )
            .build();

        assert!(schema.set_visible("inner_flag", false));
        assert!(schema.set_enabled("inner_flag", false));
        assert!(!schema.set_visible("does_not_exist", true));

        let inner = schema.find("inner_flag").expect("inner_flag");
        assert!(!inner.visible);
        assert!(!inner.enabled);
    }

    #[test]
    fn schema_json_roundtrip() {
        let schema = PropertySchema::builder()
            .bool("active", "Active")
            .visible(false)
            .enabled(false)
            .color("tint", "Tint")
            .build();

        let json = serde_json::to_string(&schema).expect("serialize schema");
        let parsed: PropertySchema = serde_json::from_str(&json).expect("deserialize schema");
        assert_eq!(schema, parsed);
    }
}
