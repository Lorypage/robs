//! Platform-standard legacy OBS Studio installation discovery and directory inspection.

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{MigrateError, MigrateResult};
use crate::ini::ObsIni;

/// A legacy OBS Studio profile directory discovered under `basic/profiles/`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveredProfile {
    /// Directory name under `basic/profiles/` (for example `"Untitled"` or `"Twitch_1080p"`).
    pub dir_name: String,
    /// Human-readable display name read from `[General] Name` in `basic.ini`, or [`Self::dir_name`] if absent.
    pub display_name: String,
    /// Absolute or resolved filesystem path to the profile directory.
    pub path: PathBuf,
    /// Whether this profile contains a `service.json` ingest configuration file.
    pub has_service_json: bool,
}

/// A legacy OBS Studio scene collection JSON file discovered under `basic/scenes/`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveredCollection {
    /// File stem without the `.json` extension.
    pub file_stem: String,
    /// Human-readable collection name read from the top-level `"name"` JSON field, or [`Self::file_stem`] if absent.
    pub display_name: String,
    /// Filesystem path to the scene collection `.json` file.
    pub path: PathBuf,
    /// File size on disk in bytes.
    pub size_bytes: u64,
}

/// Summary of an existing legacy OBS Studio configuration directory.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObsInstallation {
    /// Root OBS Studio configuration directory (for example `%APPDATA%/obs-studio`).
    pub config_root: PathBuf,
    /// Whether `global.ini` exists directly under [`Self::config_root`].
    pub has_global_ini: bool,
    /// Whether `user.ini` exists directly under [`Self::config_root`].
    pub has_user_ini: bool,
    /// Discovered profiles sorted by directory name.
    pub profiles: Vec<DiscoveredProfile>,
    /// Discovered scene collections sorted by file stem.
    pub collections: Vec<DiscoveredCollection>,
}

/// Returns candidate platform-standard legacy OBS Studio configuration directories.
///
/// - Windows: `%APPDATA%/obs-studio` (via [`dirs::config_dir`])
/// - macOS: `~/Library/Application Support/obs-studio` (via [`dirs::config_dir`])
/// - Linux: `~/.config/obs-studio` (via [`dirs::config_dir`]), plus Flatpak sandbox fallback
#[must_use]
pub fn default_obs_config_paths() -> Vec<PathBuf> {
    let mut paths = Vec::new();

    if let Some(config_dir) = dirs::config_dir() {
        paths.push(config_dir.join("obs-studio"));
    }

    #[cfg(target_os = "linux")]
    if let Some(home) = dirs::home_dir() {
        let flatpak = home.join(".var/app/com.obsproject.Studio/config/obs-studio");
        if !paths.contains(&flatpak) {
            paths.push(flatpak);
        }
    }

    paths
}

/// Returns the platform-standard ROBS configuration directory (`<config_dir>/robs`).
#[must_use]
pub fn default_robs_config_dir() -> PathBuf {
    dirs::config_dir()
        .map(|d| d.join("robs"))
        .unwrap_or_else(|| PathBuf::from("robs"))
}

/// Inspects a legacy OBS Studio configuration directory and enumerates its config files,
/// profiles (`basic/profiles/*/basic.ini`), and scene collections (`basic/scenes/*.json`).
///
/// Backup and temporary files (`.bak`, `.tmp`) are ignored.
///
/// # Errors
///
/// Returns [`MigrateError::NotFound`] if `root` does not exist or is not a directory,
/// or [`MigrateError::Io`] if directory traversal fails.
pub fn inspect_obs_dir(root: &Path) -> MigrateResult<ObsInstallation> {
    if !root.exists() || !root.is_dir() {
        return Err(MigrateError::NotFound(format!(
            "OBS Studio configuration directory not found: {}",
            root.display()
        )));
    }

    let has_global_ini = root.join("global.ini").is_file();
    let has_user_ini = root.join("user.ini").is_file();

    let profiles = discover_profiles(&root.join("basic").join("profiles"))?;
    let collections = discover_collections(&root.join("basic").join("scenes"))?;

    Ok(ObsInstallation {
        config_root: root.to_path_buf(),
        has_global_ini,
        has_user_ini,
        profiles,
        collections,
    })
}

/// Searches [`default_obs_config_paths`] and returns the first valid legacy OBS Studio
/// installation found on the system, if any.
#[must_use]
pub fn detect_obs_installation() -> Option<ObsInstallation> {
    for candidate in default_obs_config_paths() {
        if let Ok(install) = inspect_obs_dir(&candidate) {
            if install.has_global_ini
                || install.has_user_ini
                || !install.profiles.is_empty()
                || !install.collections.is_empty()
            {
                return Some(install);
            }
        }
    }
    None
}

/// Scans `basic/profiles/` for subdirectories containing `basic.ini`.
fn discover_profiles(profiles_dir: &Path) -> MigrateResult<Vec<DiscoveredProfile>> {
    if !profiles_dir.is_dir() {
        return Ok(Vec::new());
    }

    let mut discovered = Vec::new();
    for entry in fs::read_dir(profiles_dir)? {
        let entry = entry?;
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }

        let basic_ini_path = path.join("basic.ini");
        if !basic_ini_path.is_file() {
            continue;
        }

        let dir_name = entry.file_name().to_string_lossy().into_owned();
        let display_name = ObsIni::from_file(&basic_ini_path)
            .ok()
            .and_then(|ini| ini.get("General", "Name").map(str::to_owned))
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| dir_name.clone());

        let has_service_json = path.join("service.json").is_file();

        discovered.push(DiscoveredProfile {
            dir_name,
            display_name,
            path,
            has_service_json,
        });
    }

    discovered.sort_by(|a, b| a.dir_name.cmp(&b.dir_name));
    Ok(discovered)
}

/// Scans `basic/scenes/` for scene collection `.json` files, ignoring `.bak` and `.tmp` files.
fn discover_collections(scenes_dir: &Path) -> MigrateResult<Vec<DiscoveredCollection>> {
    if !scenes_dir.is_dir() {
        return Ok(Vec::new());
    }

    let mut discovered = Vec::new();
    for entry in fs::read_dir(scenes_dir)? {
        let entry = entry?;
        let path = entry.path();
        if !path.is_file() {
            continue;
        }

        let file_name = entry.file_name().to_string_lossy().into_owned();
        let lower_name = file_name.to_ascii_lowercase();
        if lower_name.ends_with(".bak") || lower_name.ends_with(".tmp") {
            continue;
        }

        let is_json = path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("json"));
        if !is_json {
            continue;
        }

        let file_stem = path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| file_name.clone());
        let size_bytes = entry.metadata()?.len();
        let display_name = read_collection_display_name(&path).unwrap_or_else(|| file_stem.clone());

        discovered.push(DiscoveredCollection {
            file_stem,
            display_name,
            path,
            size_bytes,
        });
    }

    discovered.sort_by(|a, b| a.file_stem.cmp(&b.file_stem));
    Ok(discovered)
}

/// Extracts the top-level `"name"` field from a legacy OBS scene collection JSON file.
fn read_collection_display_name(path: &Path) -> Option<String> {
    let raw = fs::read_to_string(path).ok()?;
    let trimmed = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
    let value: serde_json::Value = serde_json::from_str(trimmed).ok()?;
    value
        .get("name")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use uuid::Uuid;

    use super::*;

    fn unique_temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("robs_migrate_detect_{label}_{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn default_paths_have_expected_leaf_names() {
        let obs_paths = default_obs_config_paths();
        assert!(!obs_paths.is_empty());
        assert_eq!(
            obs_paths[0].file_name().and_then(|n| n.to_str()),
            Some("obs-studio")
        );

        let robs_dir = default_robs_config_dir();
        assert_eq!(robs_dir.file_name().and_then(|n| n.to_str()), Some("robs"));
    }

    #[test]
    fn inspect_obs_dir_discovers_configs_profiles_and_collections() {
        let root = unique_temp_dir("full");
        fs::write(root.join("global.ini"), "[General]\nConfirmOnExit=true\n").unwrap();
        fs::write(root.join("user.ini"), "[Basic]\nProfile=Twitch 1080p\n").unwrap();

        // Profile 1: with display name and service.json
        let prof1 = root.join("basic/profiles/Twitch_1080p");
        fs::create_dir_all(&prof1).unwrap();
        fs::write(prof1.join("basic.ini"), "\u{feff}[General]\nName=Twitch 1080p\n").unwrap();
        fs::write(prof1.join("service.json"), r#"{"type":"rtmp_common"}"#).unwrap();

        // Profile 2: no Name key, no service.json
        let prof2 = root.join("basic/profiles/LocalRec");
        fs::create_dir_all(&prof2).unwrap();
        fs::write(prof2.join("basic.ini"), "[Video]\nBaseCX=1920\n").unwrap();

        // Ignored profile directory without basic.ini
        let empty_prof = root.join("basic/profiles/NotAProfile");
        fs::create_dir_all(&empty_prof).unwrap();
        fs::write(empty_prof.join("readme.txt"), "ignore me").unwrap();

        // Scene collections + ignored backup/tmp files
        let scenes = root.join("basic/scenes");
        fs::create_dir_all(&scenes).unwrap();
        fs::write(
            scenes.join("Main_Stream.json"),
            "\u{feff}{\"name\":\"Main Stream\",\"sources\":[]}",
        )
        .unwrap();
        fs::write(scenes.join("Fallback.json"), r#"{"sources":[]}"#).unwrap();
        fs::write(scenes.join("Main_Stream.json.bak"), r#"{"name":"Old"}"#).unwrap();
        fs::write(scenes.join("Main_Stream.json.tmp"), r#"{"name":"Tmp"}"#).unwrap();
        fs::write(scenes.join("scratch.bak"), "backup").unwrap();
        fs::write(scenes.join("notes.txt"), "not json").unwrap();

        let install = inspect_obs_dir(&root).expect("inspect valid dir");
        assert_eq!(install.config_root, root);
        assert!(install.has_global_ini);
        assert!(install.has_user_ini);

        assert_eq!(install.profiles.len(), 2);
        assert_eq!(install.profiles[0].dir_name, "LocalRec");
        assert_eq!(install.profiles[0].display_name, "LocalRec");
        assert!(!install.profiles[0].has_service_json);

        assert_eq!(install.profiles[1].dir_name, "Twitch_1080p");
        assert_eq!(install.profiles[1].display_name, "Twitch 1080p");
        assert!(install.profiles[1].has_service_json);

        assert_eq!(install.collections.len(), 2);
        assert_eq!(install.collections[0].file_stem, "Fallback");
        assert_eq!(install.collections[0].display_name, "Fallback");
        assert!(install.collections[0].size_bytes > 0);

        assert_eq!(install.collections[1].file_stem, "Main_Stream");
        assert_eq!(install.collections[1].display_name, "Main Stream");
        assert!(install.collections[1].size_bytes > 0);

        // Serde roundtrip check
        let serialized = serde_json::to_string(&install).expect("serialize");
        let roundtripped: ObsInstallation = serde_json::from_str(&serialized).expect("deserialize");
        assert_eq!(roundtripped, install);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn inspect_obs_dir_errors_on_missing_directory() {
        let missing = std::env::temp_dir().join(format!("robs_migrate_missing_{}", Uuid::new_v4()));
        let res = inspect_obs_dir(&missing);
        assert!(matches!(res, Err(MigrateError::NotFound(_))));
    }
}
