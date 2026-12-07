//! UTF-8 BOM-tolerant INI parser for legacy OBS Studio configuration files
//! (`global.ini`, `user.ini`, and profile `basic.ini`).

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use crate::error::MigrateResult;

/// Parsed representation of an OBS Studio `.ini` file.
///
/// Sections and keys are stored in deterministic [`BTreeMap`] order. Parsing strips
/// any leading UTF-8 BOM (`\u{feff}`), skips blank lines and `;` / `#` comment lines,
/// and splits `Key=Value` entries on the first `=` so values containing `=` (such as
/// base64 strings, stream keys, or embedded JSON) remain intact.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ObsIni {
    sections: BTreeMap<String, BTreeMap<String, String>>,
}

impl ObsIni {
    /// Parses an OBS Studio INI document from an in-memory string slice.
    #[must_use]
    pub fn parse_str(input: &str) -> Self {
        let stripped = input.strip_prefix('\u{feff}').unwrap_or(input);
        let mut sections: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
        let mut current_section = String::new();

        for raw_line in stripped.lines() {
            let trimmed = raw_line.trim();
            if trimmed.is_empty() || trimmed.starts_with(';') || trimmed.starts_with('#') {
                continue;
            }

            if trimmed.starts_with('[') && trimmed.ends_with(']') && trimmed.len() >= 2 {
                current_section = trimmed[1..trimmed.len() - 1].trim().to_owned();
                sections.entry(current_section.clone()).or_default();
                continue;
            }

            if let Some((raw_key, raw_val)) = trimmed.split_once('=') {
                let key = raw_key.trim();
                if !key.is_empty() {
                    let value = raw_val.trim();
                    sections
                        .entry(current_section.clone())
                        .or_default()
                        .insert(key.to_owned(), value.to_owned());
                }
            }
        }

        Self { sections }
    }

    /// Reads and parses an OBS Studio INI file from disk.
    ///
    /// Non-UTF-8 byte sequences (occasionally found in legacy Windows paths) are decoded
    /// lossily rather than failing the entire migration.
    ///
    /// # Errors
    ///
    /// Returns [`crate::error::MigrateError::Io`] if the file cannot be read.
    pub fn from_file(path: &Path) -> MigrateResult<Self> {
        let bytes = fs::read(path)?;
        let text = match String::from_utf8(bytes) {
            Ok(s) => s,
            Err(err) => String::from_utf8_lossy(err.as_bytes()).into_owned(),
        };
        Ok(Self::parse_str(&text))
    }

    /// Looks up the raw string value for `key` inside `section`.
    #[must_use]
    pub fn get(&self, section: &str, key: &str) -> Option<&str> {
        self.sections
            .get(section)
            .and_then(|sec| sec.get(key))
            .map(String::as_str)
    }

    /// Looks up a string value for `key` inside `section`, returning `default` if absent.
    #[must_use]
    pub fn get_string(&self, section: &str, key: &str, default: &str) -> String {
        self.get(section, key)
            .map(str::to_owned)
            .unwrap_or_else(|| default.to_owned())
    }

    /// Looks up and parses an unsigned 32-bit integer value, returning `default` if absent or invalid.
    #[must_use]
    pub fn get_u32(&self, section: &str, key: &str, default: u32) -> u32 {
        self.get(section, key)
            .and_then(|v| v.parse::<u32>().ok())
            .unwrap_or(default)
    }

    /// Looks up and parses a signed 64-bit integer value, returning `default` if absent or invalid.
    #[must_use]
    pub fn get_i64(&self, section: &str, key: &str, default: i64) -> i64 {
        self.get(section, key)
            .and_then(|v| v.parse::<i64>().ok())
            .unwrap_or(default)
    }

    /// Looks up and parses a finite 64-bit floating-point value, returning `default` if absent or invalid.
    #[must_use]
    pub fn get_f64(&self, section: &str, key: &str, default: f64) -> f64 {
        self.get(section, key)
            .and_then(|v| v.parse::<f64>().ok())
            .filter(|v| v.is_finite())
            .unwrap_or(default)
    }

    /// Looks up and parses a boolean value, returning `default` if absent or unrecognized.
    ///
    /// Recognizes `true`/`false`, `1`/`0`, and `yes`/`no` (ASCII case-insensitive).
    #[must_use]
    pub fn get_bool(&self, section: &str, key: &str, default: bool) -> bool {
        let Some(raw) = self.get(section, key) else {
            return default;
        };
        parse_bool_str(raw).unwrap_or(default)
    }

    /// Returns all key/value entries in `section`, if the section exists.
    #[must_use]
    pub fn section(&self, section: &str) -> Option<&BTreeMap<String, String>> {
        self.sections.get(section)
    }
}

/// Parses a boolean token (`true`/`false`/`1`/`0`/`yes`/`no`, ASCII case-insensitive).
pub(crate) fn parse_bool_str(raw: &str) -> Option<bool> {
    let token = raw.trim();
    if token.eq_ignore_ascii_case("true")
        || token == "1"
        || token.eq_ignore_ascii_case("yes")
    {
        Some(true)
    } else if token.eq_ignore_ascii_case("false")
        || token == "0"
        || token.eq_ignore_ascii_case("no")
    {
        Some(false)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use uuid::Uuid;

    use super::*;
    use crate::error::MigrateError;

    #[test]
    fn strips_utf8_bom_and_handles_crlf_and_comments() {
        let content = "\u{feff}; OBS global configuration\r\n\
                       # Another comment\r\n\
                       \r\n\
                       [General]\r\n\
                       Name=Main Profile\r\n\
                       Base64Token=YWJjMTIz==\r\n\
                       StreamKey=live_999_abc=def=ghi\r\n\
                       [EmptySection]\r\n\
                       [Hotkeys]\r\n\
                       OBSBasic.StartStreaming={\"bindings\":[{\"key\":\"OBS_KEY_F9\",\"control\":true}]}\r\n";

        let ini = ObsIni::parse_str(content);
        assert_eq!(ini.get("General", "Name"), Some("Main Profile"));
        assert_eq!(ini.get("General", "Base64Token"), Some("YWJjMTIz=="));
        assert_eq!(ini.get("General", "StreamKey"), Some("live_999_abc=def=ghi"));
        assert!(ini.section("EmptySection").is_some());
        assert!(ini.section("EmptySection").unwrap().is_empty());
        assert_eq!(
            ini.get("Hotkeys", "OBSBasic.StartStreaming"),
            Some("{\"bindings\":[{\"key\":\"OBS_KEY_F9\",\"control\":true}]}")
        );
    }

    #[test]
    fn typed_getters_and_defaults() {
        let content = "\
            [Numbers]\n\
            Width=2560\n\
            Negative=-42\n\
            Float=12.5\n\
            NanVal=NaN\n\
            InfVal=inf\n\
            BadInt=notanumber\n\
            [Flags]\n\
            T1=true\n\
            T2=TRUE\n\
            T3=1\n\
            T4=Yes\n\
            F1=false\n\
            F2=FALSE\n\
            F3=0\n\
            F4=nO\n\
            Bad=maybe\n";

        let ini = ObsIni::parse_str(content);

        assert_eq!(ini.get_string("Numbers", "Width", "1920"), "2560");
        assert_eq!(ini.get_string("Numbers", "Missing", "fallback"), "fallback");

        assert_eq!(ini.get_u32("Numbers", "Width", 1920), 2560);
        assert_eq!(ini.get_u32("Numbers", "Negative", 10), 10);
        assert_eq!(ini.get_u32("Numbers", "BadInt", 99), 99);

        assert_eq!(ini.get_i64("Numbers", "Negative", 0), -42);
        assert_eq!(ini.get_i64("Numbers", "Missing", -7), -7);

        assert!((ini.get_f64("Numbers", "Float", 0.0) - 12.5).abs() < 1e-12);
        assert!((ini.get_f64("Numbers", "NanVal", 10.0) - 10.0).abs() < 1e-12);
        assert!((ini.get_f64("Numbers", "InfVal", 10.0) - 10.0).abs() < 1e-12);

        assert!(ini.get_bool("Flags", "T1", false));
        assert!(ini.get_bool("Flags", "T2", false));
        assert!(ini.get_bool("Flags", "T3", false));
        assert!(ini.get_bool("Flags", "T4", false));
        assert!(!ini.get_bool("Flags", "F1", true));
        assert!(!ini.get_bool("Flags", "F2", true));
        assert!(!ini.get_bool("Flags", "F3", true));
        assert!(!ini.get_bool("Flags", "F4", true));
        assert!(ini.get_bool("Flags", "Bad", true));
        assert!(!ini.get_bool("Flags", "Missing", false));
    }

    #[test]
    fn from_file_reads_bom_ini_and_errors_when_missing() {
        let dir = std::env::temp_dir().join(format!("robs_migrate_ini_{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).expect("create temp dir");
        let path = dir.join("global.ini");

        let mut raw = vec![0xEF, 0xBB, 0xBF];
        raw.extend_from_slice(b"[Basic]\r\nProfile=Streaming\r\n");
        fs::write(&path, raw).expect("write ini");

        let ini = ObsIni::from_file(&path).expect("parse file");
        assert_eq!(ini.get("Basic", "Profile"), Some("Streaming"));

        let missing = ObsIni::from_file(&dir.join("does_not_exist.ini"));
        assert!(matches!(missing, Err(MigrateError::Io(_))));

        let _ = fs::remove_dir_all(&dir);
    }
}
