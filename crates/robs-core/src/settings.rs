//! Layered configuration settings and font descriptors.
//!
//! [`Settings`] models OBS's layered key-value store: explicit user overrides
//! sit on top of schema-supplied defaults. Serializing with [`Settings::to_json`]
//! (or via `serde`) emits only user overrides so default upgrades take effect
//! automatically when loading saved configurations.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// Platform-independent font description used by text sources and font properties.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FontDesc {
    /// Font family name (for example `"Arial"`).
    pub face: String,
    /// Optional named font style (for example `"Regular"`, `"SemiBold"`).
    pub style: String,
    /// Font size in points.
    pub size: u32,
    /// Whether bold weight is enabled.
    pub bold: bool,
    /// Whether italic slant is enabled.
    pub italic: bool,
    /// Whether underline decoration is enabled.
    pub underline: bool,
    /// Whether strikeout decoration is enabled.
    pub strikeout: bool,
}

impl Default for FontDesc {
    fn default() -> Self {
        Self {
            face: "Arial".to_string(),
            style: String::new(),
            size: 48,
            bold: false,
            italic: false,
            underline: false,
            strikeout: false,
        }
    }
}

/// Layered key-value settings container with user overrides over default values.
///
/// Lookups check `user` first and fall back to `defaults`. Serialization via
/// `serde` or [`Settings::to_json`] writes only `user` entries, while
/// [`Settings::to_json_with_defaults`] materializes the merged view.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Settings {
    /// Explicit user-configured values that override defaults.
    #[serde(flatten)]
    user: Map<String, Value>,
    /// Schema/plugin-provided fallback values (not persisted).
    #[serde(skip)]
    defaults: Map<String, Value>,
}

impl Settings {
    /// Creates an empty [`Settings`] container with no user values or defaults.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a [`Settings`] container whose user overrides are populated from a JSON object.
    ///
    /// If `value` is not a JSON object, an empty [`Settings`] container is returned.
    #[must_use]
    pub fn from_json(value: Value) -> Self {
        match value {
            Value::Object(map) => Self {
                user: map,
                defaults: Map::new(),
            },
            _ => Self::new(),
        }
    }

    /// Serializes only user-set overrides to a JSON object.
    #[must_use]
    pub fn to_json(&self) -> Value {
        Value::Object(self.user.clone())
    }

    /// Serializes the effective settings (defaults overlaid by user overrides) to a JSON object.
    #[must_use]
    pub fn to_json_with_defaults(&self) -> Value {
        let mut merged = self.defaults.clone();
        for (key, value) in &self.user {
            merged.insert(key.clone(), value.clone());
        }
        Value::Object(merged)
    }

    /// Sets a default boolean value for `key`.
    pub fn set_default_bool(&mut self, key: impl Into<String>, value: bool) {
        self.defaults.insert(key.into(), Value::Bool(value));
    }

    /// Sets a user boolean override for `key`.
    pub fn set_bool(&mut self, key: impl Into<String>, value: bool) {
        self.user.insert(key.into(), Value::Bool(value));
    }

    /// Returns the resolved boolean value for `key`, or `false` if unset or non-boolean.
    #[must_use]
    pub fn get_bool(&self, key: &str) -> bool {
        self.get_value(key).and_then(Value::as_bool).unwrap_or(false)
    }

    /// Sets a default 64-bit signed integer value for `key`.
    pub fn set_default_i64(&mut self, key: impl Into<String>, value: i64) {
        self.defaults.insert(key.into(), Value::from(value));
    }

    /// Sets a user 64-bit signed integer override for `key`.
    pub fn set_i64(&mut self, key: impl Into<String>, value: i64) {
        self.user.insert(key.into(), Value::from(value));
    }

    /// Returns the resolved 64-bit signed integer value for `key`, or `0` if unset or non-numeric.
    #[must_use]
    pub fn get_i64(&self, key: &str) -> i64 {
        self.get_value(key)
            .and_then(|v| {
                v.as_i64()
                    .or_else(|| v.as_u64().and_then(|u| i64::try_from(u).ok()))
                    .or_else(|| v.as_f64().map(|f| f as i64))
            })
            .unwrap_or(0)
    }

    /// Sets a default 64-bit floating-point value for `key`.
    ///
    /// Non-finite values (`NaN`, `±inf`) are clamped to `0.0` so JSON remains valid.
    pub fn set_default_f64(&mut self, key: impl Into<String>, value: f64) {
        let safe = if value.is_finite() { value } else { 0.0 };
        self.defaults.insert(key.into(), Value::from(safe));
    }

    /// Sets a user 64-bit floating-point override for `key`.
    ///
    /// Non-finite values (`NaN`, `±inf`) are clamped to `0.0` so JSON remains valid.
    pub fn set_f64(&mut self, key: impl Into<String>, value: f64) {
        let safe = if value.is_finite() { value } else { 0.0 };
        self.user.insert(key.into(), Value::from(safe));
    }

    /// Returns the resolved 64-bit floating-point value for `key`, or `0.0` if unset or non-numeric.
    #[must_use]
    pub fn get_f64(&self, key: &str) -> f64 {
        self.get_value(key).and_then(Value::as_f64).unwrap_or(0.0)
    }

    /// Sets a default string value for `key`.
    pub fn set_default_str(&mut self, key: impl Into<String>, value: impl Into<String>) {
        self.defaults.insert(key.into(), Value::String(value.into()));
    }

    /// Sets a user string override for `key`.
    pub fn set_str(&mut self, key: impl Into<String>, value: impl Into<String>) {
        self.user.insert(key.into(), Value::String(value.into()));
    }

    /// Returns the resolved string slice for `key`, or `""` if unset or non-string.
    #[must_use]
    pub fn get_str(&self, key: &str) -> &str {
        self.get_value(key).and_then(Value::as_str).unwrap_or("")
    }

    /// Returns the resolved owned [`String`] for `key`, or an empty string if unset or non-string.
    #[must_use]
    pub fn get_string(&self, key: &str) -> String {
        self.get_str(key).to_owned()
    }

    /// Sets a default packed 32-bit color value (`u32`) for `key`.
    pub fn set_default_color(&mut self, key: impl Into<String>, color: u32) {
        self.defaults.insert(key.into(), Value::from(color));
    }

    /// Sets a user packed 32-bit color override (`u32`) for `key`.
    pub fn set_color(&mut self, key: impl Into<String>, color: u32) {
        self.user.insert(key.into(), Value::from(color));
    }

    /// Returns the resolved packed 32-bit color value for `key`, or `0` if unset or non-numeric.
    #[must_use]
    pub fn get_color(&self, key: &str) -> u32 {
        self.get_value(key)
            .and_then(|v| {
                v.as_u64()
                    .map(|u| u as u32)
                    .or_else(|| v.as_i64().map(|i| i as u32))
            })
            .unwrap_or(0)
    }

    /// Sets a default [`FontDesc`] value for `key`.
    pub fn set_default_font(&mut self, key: impl Into<String>, font: &FontDesc) {
        if let Ok(val) = serde_json::to_value(font) {
            self.defaults.insert(key.into(), val);
        }
    }

    /// Sets a user [`FontDesc`] override for `key`.
    pub fn set_font(&mut self, key: impl Into<String>, font: &FontDesc) {
        if let Ok(val) = serde_json::to_value(font) {
            self.user.insert(key.into(), val);
        }
    }

    /// Returns the resolved [`FontDesc`] for `key`, falling back to [`FontDesc::default()`].
    #[must_use]
    pub fn get_font(&self, key: &str) -> FontDesc {
        self.get_value(key)
            .and_then(|v| serde_json::from_value::<FontDesc>(v.clone()).ok())
            .unwrap_or_default()
    }

    /// Sets a default arbitrary JSON [`Value`] for `key`.
    pub fn set_default_value(&mut self, key: impl Into<String>, value: Value) {
        self.defaults.insert(key.into(), value);
    }

    /// Sets a user arbitrary JSON [`Value`] override for `key`.
    pub fn set_value(&mut self, key: impl Into<String>, value: Value) {
        self.user.insert(key.into(), value);
    }

    /// Returns a reference to the resolved JSON [`Value`] for `key` (user override first, then default).
    #[must_use]
    pub fn get_value(&self, key: &str) -> Option<&Value> {
        self.user.get(key).or_else(|| self.defaults.get(key))
    }

    /// Removes the user override for `key`, revealing any underlying default value.
    pub fn remove(&mut self, key: &str) -> Option<Value> {
        self.user.remove(key)
    }

    /// Clears all user overrides while preserving registered defaults.
    pub fn clear_user(&mut self) {
        self.user.clear();
    }

    /// Merges all user overrides from `other` into `self`, overwriting existing user keys.
    ///
    /// Any defaults present in `other` that are not yet defined in `self` are also copied.
    pub fn merge_from(&mut self, other: &Settings) {
        for (key, value) in &other.user {
            self.user.insert(key.clone(), value.clone());
        }
        for (key, value) in &other.defaults {
            self.defaults
                .entry(key.clone())
                .or_insert_with(|| value.clone());
        }
    }

    /// Returns `true` if `key` has an explicit user override.
    #[must_use]
    pub fn has_user_value(&self, key: &str) -> bool {
        self.user.contains_key(key)
    }

    /// Returns `true` if `key` has a registered default value.
    #[must_use]
    pub fn has_default_value(&self, key: &str) -> bool {
        self.defaults.contains_key(key)
    }

    /// Returns `true` if `key` exists in either user overrides or defaults.
    #[must_use]
    pub fn contains_key(&self, key: &str) -> bool {
        self.user.contains_key(key) || self.defaults.contains_key(key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn font_desc_defaults() {
        let font = FontDesc::default();
        assert_eq!(font.face, "Arial");
        assert_eq!(font.style, "");
        assert_eq!(font.size, 48);
        assert!(!font.bold);
        assert!(!font.italic);
        assert!(!font.underline);
        assert!(!font.strikeout);
    }

    #[test]
    fn defaults_and_user_overrides_layering() {
        let mut settings = Settings::new();
        settings.set_default_bool("enabled", true);
        settings.set_default_i64("width", 1920);
        settings.set_default_f64("opacity", 0.75);
        settings.set_default_str("title", "Default Title");
        settings.set_default_color("bg", 0xFF11_2233);
        let default_font = FontDesc {
            face: "Inter".into(),
            size: 36,
            bold: true,
            ..FontDesc::default()
        };
        settings.set_default_font("font", &default_font);
        settings.set_default_value("tags", json!(["a", "b"]));

        // Read defaults when no user overrides exist.
        assert!(settings.get_bool("enabled"));
        assert_eq!(settings.get_i64("width"), 1920);
        assert!((settings.get_f64("opacity") - 0.75).abs() < 1e-9);
        assert_eq!(settings.get_str("title"), "Default Title");
        assert_eq!(settings.get_string("title"), "Default Title");
        assert_eq!(settings.get_color("bg"), 0xFF11_2233);
        assert_eq!(settings.get_font("font"), default_font);
        assert_eq!(settings.get_value("tags"), Some(&json!(["a", "b"])));

        // to_json emits only user overrides (currently empty).
        assert_eq!(settings.to_json(), json!({}));

        // Override selected keys.
        settings.set_bool("enabled", false);
        settings.set_i64("width", 1280);
        settings.set_f64("opacity", 1.0);
        settings.set_str("title", "Custom");
        settings.set_color("bg", 0x80FF_00FF);
        let custom_font = FontDesc {
            face: "JetBrains Mono".into(),
            style: "Medium".into(),
            size: 24,
            italic: true,
            ..FontDesc::default()
        };
        settings.set_font("font", &custom_font);
        settings.set_value("tags", json!(["x"]));

        assert!(!settings.get_bool("enabled"));
        assert_eq!(settings.get_i64("width"), 1280);
        assert!((settings.get_f64("opacity") - 1.0).abs() < 1e-9);
        assert_eq!(settings.get_str("title"), "Custom");
        assert_eq!(settings.get_color("bg"), 0x80FF_00FF);
        assert_eq!(settings.get_font("font"), custom_font);
        assert_eq!(settings.get_value("tags"), Some(&json!(["x"])));

        // Removing a user override reveals the default again.
        let removed = settings.remove("width");
        assert_eq!(removed, Some(json!(1280)));
        assert_eq!(settings.get_i64("width"), 1920);
        assert!(!settings.has_user_value("width"));
        assert!(settings.has_default_value("width"));

        // Clearing user values resets everything to defaults.
        settings.clear_user();
        assert_eq!(settings.to_json(), json!({}));
        assert!(settings.get_bool("enabled"));
        assert_eq!(settings.get_str("title"), "Default Title");
    }

    #[test]
    fn json_serialization_and_roundtrip() {
        let mut settings = Settings::new();
        settings.set_default_i64("fps", 60);
        settings.set_default_str("encoder", "x264");
        settings.set_i64("fps", 30);

        // User-only JSON contains only overridden key.
        assert_eq!(settings.to_json(), json!({ "fps": 30 }));
        // Merged JSON includes untouched defaults.
        assert_eq!(
            settings.to_json_with_defaults(),
            json!({ "fps": 30, "encoder": "x264" })
        );

        // Serde round-trip skips defaults and preserves user overrides as a flat object.
        let serialized = serde_json::to_value(&settings).expect("serialize settings");
        assert_eq!(serialized, json!({ "fps": 30 }));

        let deserialized: Settings =
            serde_json::from_value(serialized).expect("deserialize settings");
        assert_eq!(deserialized.get_i64("fps"), 30);
        assert_eq!(deserialized.get_str("encoder"), "");
        assert!(!deserialized.has_default_value("encoder"));
    }

    #[test]
    fn from_json_handles_non_object_gracefully() {
        let from_array = Settings::from_json(json!([1, 2, 3]));
        assert_eq!(from_array.to_json(), json!({}));

        let from_obj = Settings::from_json(json!({ "volume": 0.5, "muted": true }));
        assert!((from_obj.get_f64("volume") - 0.5).abs() < 1e-9);
        assert!(from_obj.get_bool("muted"));
    }

    #[test]
    fn merge_from_overlays_user_and_missing_defaults() {
        let mut base = Settings::new();
        base.set_default_i64("a", 1);
        base.set_default_i64("b", 2);
        base.set_i64("a", 10);

        let mut patch = Settings::new();
        patch.set_default_i64("b", 200); // should not overwrite existing default in base
        patch.set_default_i64("c", 300); // should be added to base defaults
        patch.set_i64("b", 20); // should override base user value

        base.merge_from(&patch);
        assert_eq!(base.get_i64("a"), 10);
        assert_eq!(base.get_i64("b"), 20);
        assert_eq!(base.get_i64("c"), 300);
        base.remove("b");
        assert_eq!(base.get_i64("b"), 2);
    }

    #[test]
    fn missing_keys_and_non_finite_floats() {
        let mut s = Settings::new();
        assert!(!s.get_bool("missing"));
        assert_eq!(s.get_i64("missing"), 0);
        assert_eq!(s.get_f64("missing"), 0.0);
        assert_eq!(s.get_str("missing"), "");
        assert_eq!(s.get_color("missing"), 0);
        assert_eq!(s.get_font("missing"), FontDesc::default());
        assert_eq!(s.get_value("missing"), None);

        s.set_f64("nan", f64::NAN);
        s.set_default_f64("inf", f64::INFINITY);
        assert_eq!(s.get_f64("nan"), 0.0);
        assert_eq!(s.get_f64("inf"), 0.0);
    }
}
