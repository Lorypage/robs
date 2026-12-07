//! Configuration models and atomic JSON/TOML persistence for profiles, global settings,
//! and scene collections.
//!
//! All disk writes go through temporary files synced to storage before replacing the
//! destination file, preserving the previous version as a `.bak` backup file.

use std::ffi::OsString;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::error::Result;
use crate::hotkeys::HotkeyRegistry;
use crate::ids::{SceneId, TransitionId};
use crate::scene::Scene;
use crate::source::{SourceRecord, TransitionRecord};
use crate::transform::SnapConfig;
use crate::types::{AudioInfo, VideoInfo};

/// Current schema version for serialized [`SceneCollection`] files.
pub const SCENE_COLLECTION_VERSION: u32 = 1;

/// Serde adapter for [`SnapConfig`] so [`UiConfig`] serializes seamlessly to JSON and TOML.
mod snap_config_serde {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    use crate::transform::SnapConfig;

    #[derive(Serialize, Deserialize)]
    #[serde(default)]
    struct SnapConfigRepr {
        enabled: bool,
        distance_px: f32,
        snap_screen_edges: bool,
        snap_center: bool,
        snap_sources: bool,
    }

    impl Default for SnapConfigRepr {
        fn default() -> Self {
            let def = SnapConfig::default();
            Self {
                enabled: def.enabled,
                distance_px: def.distance_px,
                snap_screen_edges: def.snap_screen_edges,
                snap_center: def.snap_center,
                snap_sources: def.snap_sources,
            }
        }
    }

    pub fn serialize<S: Serializer>(cfg: &SnapConfig, serializer: S) -> Result<S::Ok, S::Error> {
        let repr = SnapConfigRepr {
            enabled: cfg.enabled,
            distance_px: cfg.distance_px,
            snap_screen_edges: cfg.snap_screen_edges,
            snap_center: cfg.snap_center,
            snap_sources: cfg.snap_sources,
        };
        repr.serialize(serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<SnapConfig, D::Error> {
        let repr = SnapConfigRepr::deserialize(deserializer)?;
        Ok(SnapConfig {
            enabled: repr.enabled,
            distance_px: repr.distance_px,
            snap_screen_edges: repr.snap_screen_edges,
            snap_center: repr.snap_center,
            snap_sources: repr.snap_sources,
        })
    }
}

/// Output configuration complexity mode.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum OutputMode {
    /// Simplified single-track streaming and recording configuration.
    #[default]
    Simple,
    /// Full multi-track encoder, muxer, and file-splitting configuration.
    Advanced,
}

/// Streaming service and ingest endpoint settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct StreamConfig {
    /// Streaming service name (e.g. `"Twitch"`, `"YouTube - RTMPS"`, `"Custom"`).
    pub service: String,
    /// Ingest server URL (e.g. `"rtmp://live.twitch.tv/app"`).
    pub server: String,
    /// Secret stream key or ingest token.
    pub stream_key: String,
    /// Transport protocol identifier (e.g. `"RTMP"`, `"RTMPS"`, `"SRT"`, `"WHIP"`).
    pub protocol: String,
    /// Ignore service-enforced bitrate/keyframe/encoder recommendations.
    pub ignore_service_recommendations: bool,
}

impl Default for StreamConfig {
    fn default() -> Self {
        Self {
            service: "Custom".to_owned(),
            server: String::new(),
            stream_key: String::new(),
            protocol: "RTMP".to_owned(),
            ignore_service_recommendations: false,
        }
    }
}

/// Simple-mode streaming, recording, and replay buffer settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SimpleOutputConfig {
    /// Target video bitrate in kilobits per second.
    pub video_bitrate_kbps: u32,
    /// Target audio bitrate in kilobits per second.
    pub audio_bitrate_kbps: u32,
    /// Selected video encoder identifier (e.g. `"x264"`, `"nvenc_h264"`).
    pub video_encoder: String,
    /// Selected audio encoder identifier (e.g. `"aac"`, `"opus"`).
    pub audio_encoder: String,
    /// Encoder speed/quality preset (e.g. `"veryfast"`, `"p5"`).
    pub encoder_preset: String,
    /// Directory where recorded media files are written.
    pub recording_path: String,
    /// Container format for recordings (e.g. `"hybrid_mp4"`, `"mkv"`, `"flv"`).
    pub recording_format: String,
    /// Quality preset label (e.g. `"Same as stream"`, `"High Quality"`).
    pub recording_quality: String,
    /// Whether the GOP-aligned replay buffer is enabled.
    pub replay_buffer_enabled: bool,
    /// Maximum duration retained in the replay buffer in seconds.
    pub replay_buffer_secs: u32,
    /// Maximum memory footprint for the replay buffer in megabytes.
    pub replay_buffer_max_mb: u32,
}

impl Default for SimpleOutputConfig {
    fn default() -> Self {
        Self {
            video_bitrate_kbps: 6_000,
            audio_bitrate_kbps: 160,
            video_encoder: "x264".to_owned(),
            audio_encoder: "aac".to_owned(),
            encoder_preset: "veryfast".to_owned(),
            recording_path: String::new(),
            recording_format: "hybrid_mp4".to_owned(),
            recording_quality: "Same as stream".to_owned(),
            replay_buffer_enabled: false,
            replay_buffer_secs: 20,
            replay_buffer_max_mb: 512,
        }
    }
}

/// Advanced-mode multi-track audio and recording configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AdvancedOutputConfig {
    /// 1-based audio track index sent to the live stream (`1..=6`).
    pub stream_track: u8,
    /// 6-bit bitmask of audio tracks muxed into recordings (bit 0 = track 1).
    pub record_tracks_mask: u8,
    /// Per-track audio encoder bitrates in kilobits per second for tracks 1 through 6.
    pub track_bitrates: [u32; 6],
    /// User-defined labels for audio tracks 1 through 6.
    pub track_names: [String; 6],
    /// Directory where recorded media files are written.
    pub record_path: String,
    /// Recording container format (e.g. `"hybrid_mp4"`, `"mkv"`, `"mp4"`).
    pub record_format: String,
    /// Optional automatic file split interval in seconds.
    pub split_time_secs: Option<u32>,
    /// Optional automatic file split threshold in megabytes.
    pub split_size_mb: Option<u64>,
}

impl Default for AdvancedOutputConfig {
    fn default() -> Self {
        Self {
            stream_track: 1,
            record_tracks_mask: 0b0000_0001,
            track_bitrates: [160; 6],
            track_names: [
                "Track 1".to_owned(),
                "Track 2".to_owned(),
                "Track 3".to_owned(),
                "Track 4".to_owned(),
                "Track 5".to_owned(),
                "Track 6".to_owned(),
            ],
            record_path: String::new(),
            record_format: "hybrid_mp4".to_owned(),
            split_time_secs: None,
            split_size_mb: None,
        }
    }
}

/// Network transport, reconnect, delay, and congestion control configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct NetworkConfig {
    /// Automatically attempt to reconnect after an unexpected stream drop.
    pub auto_reconnect: bool,
    /// Base delay before retrying a dropped connection in seconds.
    pub reconnect_retry_delay_secs: u32,
    /// Maximum number of consecutive reconnection attempts.
    pub reconnect_max_retries: u32,
    /// Enable an artificial broadcast delay buffer before sending packets.
    pub stream_delay_enabled: bool,
    /// Artificial stream delay duration in seconds when enabled.
    pub stream_delay_secs: u32,
    /// Dynamically adjust video bitrate to mitigate network congestion.
    pub dynamic_bitrate: bool,
    /// Enable low-latency socket buffering / pacing optimizations.
    pub low_latency_mode: bool,
}

impl Default for NetworkConfig {
    fn default() -> Self {
        Self {
            auto_reconnect: true,
            reconnect_retry_delay_secs: 2,
            reconnect_max_retries: 25,
            stream_delay_enabled: false,
            stream_delay_secs: 20,
            dynamic_bitrate: false,
            low_latency_mode: false,
        }
    }
}

/// Dock region around the central Preview viewport, mirroring Qt/OBS `QMainWindow` dock areas.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum DockAreaPosition {
    /// Left vertical dock column beside the preview canvas.
    Left,
    /// Right vertical dock column beside the preview canvas.
    Right,
    /// Top horizontal dock strip above the preview canvas.
    Top,
    /// Bottom horizontal dock strip below the preview canvas (OBS default).
    #[default]
    Bottom,
    /// Detached / hidden floating dock.
    Floating,
}

/// Persisted placement for a single OBS/ROBS Studio dock.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DockPlacement {
    /// Canonical dock key (`"scenes"`, `"sources"`, `"mixer"`, `"transitions"`, `"controls"`, `"stats"`).
    pub kind: String,
    /// Dock area where this dock is anchored.
    pub area: DockAreaPosition,
    /// Whether the dock is currently visible.
    pub visible: bool,
    /// Relative order along the dock area's primary axis (lower comes first: left-to-right or top-to-bottom).
    pub order: usize,
    /// Relative pixel size hint along the dock area's primary axis (used as flex weight).
    pub size_px: f32,
}

/// Complete multi-area Studio dock layout persisted in `global.toml` and migrated from OBS `DockState`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DockLayoutConfig {
    /// Width (px) of the left dock area when it holds visible docks.
    pub left_width: f32,
    /// Width (px) of the right dock area when it holds visible docks.
    pub right_width: f32,
    /// Height (px) of the top dock area when it holds visible docks.
    pub top_height: f32,
    /// Height (px) of the bottom dock area when it holds visible docks.
    pub bottom_height: f32,
    /// Ordered dock placements across all areas. Empty means use default OBS bottom row layout.
    pub placements: Vec<DockPlacement>,
}

impl Default for DockLayoutConfig {
    fn default() -> Self {
        Self {
            left_width: 280.0,
            right_width: 280.0,
            top_height: 200.0,
            bottom_height: 260.0,
            placements: Vec::new(),
        }
    }
}

/// Studio frontend layout, preview overlays, and usability preferences.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct UiConfig {
    /// Whether dual-viewport Studio Mode (Preview + Program) is enabled.
    pub studio_mode: bool,
    /// Arrange Studio Mode Preview and Program viewports vertically instead of side-by-side.
    pub studio_portrait_layout: bool,
    /// Draw broadcast title-safe / action-safe margin overlays on the preview canvas.
    pub show_safe_areas: bool,
    /// Draw pixel-distance spacing helpers while dragging items.
    pub show_spacing_helpers: bool,
    /// Edge and center snapping configuration for the preview canvas.
    #[serde(with = "snap_config_serde")]
    pub snap: SnapConfig,
    /// Lock preview canvas interactions to prevent accidental item movement.
    pub preview_locked: bool,
    /// Lock dock tabs and splitters to prevent layout changes.
    pub docks_locked: bool,
    /// Display audio mixer channels in vertical fader layout instead of horizontal.
    pub mixer_vertical: bool,
    /// Display scenes in a multi-column grid instead of a vertical list.
    pub scenes_grid_mode: bool,
    /// Show source type icons next to items in the Sources dock.
    pub show_source_icons: bool,
    /// Show the quick-action context bar below the preview viewport.
    pub show_context_bar: bool,
    /// Show the bottom status bar with live telemetry metrics.
    pub show_status_bar: bool,
    /// UI font scaling multiplier (`1.0` = 100%).
    pub font_scale: f32,
    /// Persisted multi-area Studio dock layout (dock positions, visibility, ordering, and sizes).
    #[serde(default)]
    pub dock_layout: DockLayoutConfig,
}

impl Default for UiConfig {
    fn default() -> Self {
        Self {
            studio_mode: false,
            studio_portrait_layout: false,
            show_safe_areas: false,
            show_spacing_helpers: false,
            snap: SnapConfig::default(),
            preview_locked: false,
            docks_locked: false,
            mixer_vertical: false,
            scenes_grid_mode: false,
            show_source_icons: true,
            show_context_bar: true,
            show_status_bar: true,
            font_scale: 1.0,
            dock_layout: DockLayoutConfig::default(),
        }
    }
}

/// Built-in OBS WebSocket v5 remote-control server settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WebSocketConfig {
    /// Enable the embedded WebSocket v5 server.
    pub enabled: bool,
    /// Local network interface address to bind (e.g. `"127.0.0.1"` or `"0.0.0.0"`).
    pub bind_address: String,
    /// TCP listening port (OBS WebSocket v5 default is `4455`).
    pub port: u16,
    /// Require SHA-256 challenge/salt authentication before accepting requests.
    pub auth_enabled: bool,
    /// Shared secret password used for WebSocket authentication.
    pub password: String,
}

impl Default for WebSocketConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            bind_address: "127.0.0.1".to_owned(),
            port: 4455,
            auth_enabled: true,
            password: String::new(),
        }
    }
}

/// Complete profile configuration (video/audio/output/network/hotkeys/WebSocket).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProfileConfig {
    /// User-visible name of this profile.
    pub name: String,
    /// Base/output video resolution, frame rate, scaling, and color settings.
    pub video: VideoInfo,
    /// Global audio sample rate and speaker channel layout.
    pub audio: AudioInfo,
    /// Whether simple or advanced output settings are active.
    pub output_mode: OutputMode,
    /// Streaming service and ingest credentials.
    pub stream: StreamConfig,
    /// Simple-mode output settings.
    pub simple_output: SimpleOutputConfig,
    /// Advanced-mode multi-track output settings.
    pub advanced_output: AdvancedOutputConfig,
    /// Network reconnect, delay, and dynamic bitrate settings.
    pub network: NetworkConfig,
    /// Registered hotkey bindings for this profile.
    pub hotkeys: HotkeyRegistry,
    /// Embedded WebSocket server settings.
    pub websocket: WebSocketConfig,
}

impl Default for ProfileConfig {
    fn default() -> Self {
        Self {
            name: "Untitled".to_owned(),
            video: VideoInfo::default(),
            audio: AudioInfo::default(),
            output_mode: OutputMode::Simple,
            stream: StreamConfig::default(),
            simple_output: SimpleOutputConfig::default(),
            advanced_output: AdvancedOutputConfig::default(),
            network: NetworkConfig::default(),
            hotkeys: HotkeyRegistry::default(),
            websocket: WebSocketConfig::default(),
        }
    }
}

/// Application-wide configuration shared across profiles and scene collections.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GlobalConfig {
    /// Name of the currently selected [`ProfileConfig`].
    pub active_profile: String,
    /// Name of the currently selected [`SceneCollection`].
    pub active_collection: String,
    /// User interface layout and preview preferences.
    pub ui: UiConfig,
    /// Prompt for confirmation before exiting while outputs are active.
    pub confirm_on_exit: bool,
    /// Prompt for confirmation before starting a live stream.
    pub confirm_stream_start: bool,
    /// Prompt for confirmation before stopping a live stream.
    pub confirm_stream_stop: bool,
    /// Prompt for confirmation before stopping a recording.
    pub confirm_record_stop: bool,
}

impl Default for GlobalConfig {
    fn default() -> Self {
        Self {
            active_profile: "Untitled".to_owned(),
            active_collection: "Untitled".to_owned(),
            ui: UiConfig::default(),
            confirm_on_exit: true,
            confirm_stream_start: false,
            confirm_stream_stop: false,
            confirm_record_stop: false,
        }
    }
}

/// Complete serializable scene collection containing scenes, sources, transitions, and module data.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SceneCollection {
    /// Schema format version (currently [`SCENE_COLLECTION_VERSION`]).
    pub version: u32,
    /// User-visible name of this scene collection.
    pub name: String,
    /// Nominal base canvas resolution `(width, height)` in pixels.
    pub resolution: (u32, u32),
    /// Ordered list of scenes in this collection.
    pub scenes: Vec<Scene>,
    /// Shared pool of sources referenced by scene items.
    pub sources: Vec<SourceRecord>,
    /// Available scene transition presets.
    pub transitions: Vec<TransitionRecord>,
    /// Currently live (Program) scene identifier.
    pub current_scene: Option<SceneId>,
    /// Currently selected Preview scene identifier (used in Studio Mode).
    pub current_preview_scene: Option<SceneId>,
    /// Currently selected default transition preset identifier.
    pub current_transition: Option<TransitionId>,
    /// Default transition duration in milliseconds.
    pub transition_duration_ms: u32,
    /// Extensible per-plugin / per-module JSON metadata storage.
    pub modules: serde_json::Map<String, serde_json::Value>,
}

impl Default for SceneCollection {
    fn default() -> Self {
        Self {
            version: SCENE_COLLECTION_VERSION,
            name: "Untitled".to_owned(),
            resolution: (1920, 1080),
            scenes: Vec::new(),
            sources: Vec::new(),
            transitions: Vec::new(),
            current_scene: None,
            current_preview_scene: None,
            current_transition: None,
            transition_duration_ms: 300,
            modules: serde_json::Map::new(),
        }
    }
}

/// Appends an additional suffix (e.g. `".tmp"` or `".bak"`) to a file path without
/// replacing its existing extension.
fn append_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut os = OsString::from(path.as_os_str());
    os.push(suffix);
    PathBuf::from(os)
}

/// Writes `bytes` atomically to `path` via a `.tmp` staging file and `.bak` backup of any
/// existing file at `path`.
fn write_bytes_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }

    let tmp_path = append_suffix(path, ".tmp");
    let bak_path = append_suffix(path, ".bak");

    {
        let mut tmp_file = File::create(&tmp_path)?;
        tmp_file.write_all(bytes)?;
        tmp_file.sync_all()?;
    }

    let had_existing = path.exists();
    if had_existing {
        if bak_path.exists() {
            fs::remove_file(&bak_path)?;
        }
        fs::rename(path, &bak_path)?;
    }

    if let Err(err) = fs::rename(&tmp_path, path) {
        if had_existing && bak_path.exists() && !path.exists() {
            let _ = fs::rename(&bak_path, path);
        }
        let _ = fs::remove_file(&tmp_path);
        return Err(err.into());
    }

    Ok(())
}

/// Serializes `value` as pretty-printed JSON and writes it atomically to `path`.
///
/// Writes to `<path>.tmp`, flushes with `sync_all`, moves any existing file at `path` to
/// `<path>.bak`, and renames `<path>.tmp` into place.
///
/// # Errors
///
/// Returns [`crate::error::RobsError::Json`] if serialization fails, or
/// [`crate::error::RobsError::Io`] if filesystem operations fail.
pub fn save_json_atomic<T: Serialize>(path: impl AsRef<Path>, value: &T) -> Result<()> {
    let content = serde_json::to_vec_pretty(value)?;
    write_bytes_atomic(path.as_ref(), &content)
}

/// Reads and deserializes a JSON file from `path`.
///
/// # Errors
///
/// Returns [`crate::error::RobsError::Io`] if the file cannot be read, or
/// [`crate::error::RobsError::Json`] if deserialization fails.
pub fn load_json<T: DeserializeOwned>(path: impl AsRef<Path>) -> Result<T> {
    let content = fs::read(path.as_ref())?;
    let parsed = serde_json::from_slice(&content)?;
    Ok(parsed)
}

/// Serializes `value` as pretty-printed TOML and writes it atomically to `path`.
///
/// Converts through [`toml::Value`] so structs whose field declarations mix scalar and table
/// fields always emit valid TOML ordering (scalars before subtables). Uses the same `.tmp` +
/// `.bak` atomic replacement protocol as [`save_json_atomic`].
///
/// # Errors
///
/// Returns [`crate::error::RobsError::TomlSer`] if serialization fails, or
/// [`crate::error::RobsError::Io`] if filesystem operations fail.
pub fn save_toml_atomic<T: Serialize>(path: impl AsRef<Path>, value: &T) -> Result<()> {
    let toml_val = toml::Value::try_from(value)?;
    let content = toml::to_string_pretty(&toml_val)?;
    write_bytes_atomic(path.as_ref(), content.as_bytes())
}

/// Reads and deserializes a TOML file from `path`.
///
/// # Errors
///
/// Returns [`crate::error::RobsError::Io`] if the file cannot be read, or
/// [`crate::error::RobsError::TomlDe`] if deserialization fails.
pub fn load_toml<T: DeserializeOwned>(path: impl AsRef<Path>) -> Result<T> {
    let content = fs::read_to_string(path.as_ref())?;
    let parsed = toml::from_str(&content)?;
    Ok(parsed)
}

#[cfg(test)]
mod tests {
    use uuid::Uuid;

    use super::*;

    fn unique_temp_dir(prefix: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("robs_core_{prefix}_{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).expect("create temp test dir");
        dir
    }

    #[test]
    fn json_atomic_save_load_and_backup() {
        let dir = unique_temp_dir("json_atomic");
        let path = dir.join("collection.json");
        let bak_path = append_suffix(&path, ".bak");
        let tmp_path = append_suffix(&path, ".tmp");

        let mut col1 = SceneCollection::default();
        col1.name = "First Version".to_owned();
        col1.transition_duration_ms = 450;

        save_json_atomic(&path, &col1).expect("initial save");
        assert!(path.exists());
        assert!(!bak_path.exists());
        assert!(!tmp_path.exists());

        let loaded1: SceneCollection = load_json(&path).expect("load v1");
        assert_eq!(loaded1, col1);

        let mut col2 = col1.clone();
        col2.name = "Second Version".to_owned();
        save_json_atomic(&path, &col2).expect("overwrite save");
        assert!(path.exists());
        assert!(bak_path.exists());
        assert!(!tmp_path.exists());

        let loaded2: SceneCollection = load_json(&path).expect("load v2");
        let backup: SceneCollection = load_json(&bak_path).expect("load backup");
        assert_eq!(loaded2, col2);
        assert_eq!(backup, col1);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn toml_atomic_roundtrip_global_and_profile_config() {
        let dir = unique_temp_dir("toml_atomic");

        let global_path = dir.join("global.toml");
        let mut global = GlobalConfig::default();
        global.active_profile = "Streaming".to_owned();
        global.ui.studio_mode = true;
        global.ui.show_safe_areas = true;
        global.confirm_stream_start = true;

        save_toml_atomic(&global_path, &global).expect("save global toml");
        let loaded_global: GlobalConfig = load_toml(&global_path).expect("load global toml");
        assert_eq!(loaded_global, global);

        let profile_path = dir.join("profile.toml");
        let mut profile = ProfileConfig::default();
        profile.name = "Streaming".to_owned();
        profile.output_mode = OutputMode::Advanced;
        profile.video.base_width = 2560;
        profile.video.base_height = 1440;
        profile.simple_output.video_bitrate_kbps = 8_000;
        profile.advanced_output.split_time_secs = Some(3600);
        profile.websocket.enabled = true;
        profile.websocket.port = 4456;

        save_toml_atomic(&profile_path, &profile).expect("save profile toml");
        let loaded_profile: ProfileConfig = load_toml(&profile_path).expect("load profile toml");
        assert_eq!(loaded_profile, profile);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn dock_layout_defaults_and_toml_json_roundtrip() {
        let dir = unique_temp_dir("dock_layout");

        let ui_default = UiConfig::default();
        assert!(!ui_default.mixer_vertical);
        assert_eq!(ui_default.dock_layout.left_width, 280.0);
        assert_eq!(ui_default.dock_layout.right_width, 280.0);
        assert_eq!(ui_default.dock_layout.top_height, 200.0);
        assert_eq!(ui_default.dock_layout.bottom_height, 260.0);
        assert!(ui_default.dock_layout.placements.is_empty());
        assert_eq!(DockAreaPosition::default(), DockAreaPosition::Bottom);

        let mut global = GlobalConfig::default();
        global.ui.mixer_vertical = true;
        global.ui.dock_layout = DockLayoutConfig {
            left_width: 344.0,
            right_width: 300.0,
            top_height: 180.0,
            bottom_height: 283.0,
            placements: vec![
                DockPlacement {
                    kind: "sources".to_owned(),
                    area: DockAreaPosition::Left,
                    visible: true,
                    order: 0,
                    size_px: 661.0,
                },
                DockPlacement {
                    kind: "scenes".to_owned(),
                    area: DockAreaPosition::Bottom,
                    visible: true,
                    order: 0,
                    size_px: 229.0,
                },
                DockPlacement {
                    kind: "mixer".to_owned(),
                    area: DockAreaPosition::Bottom,
                    visible: true,
                    order: 1,
                    size_px: 321.0,
                },
                DockPlacement {
                    kind: "stats".to_owned(),
                    area: DockAreaPosition::Floating,
                    visible: false,
                    order: 0,
                    size_px: 819.0,
                },
            ],
        };

        let toml_path = dir.join("global_docks.toml");
        save_toml_atomic(&toml_path, &global).expect("save global with dock layout");
        let loaded_toml: GlobalConfig =
            load_toml(&toml_path).expect("load global with dock layout");
        assert_eq!(loaded_toml, global);

        let json_path = dir.join("global_docks.json");
        save_json_atomic(&json_path, &global).expect("save global json");
        let loaded_json: GlobalConfig = load_json(&json_path).expect("load global json");
        assert_eq!(loaded_json, global);

        // Backward compatibility: older global.toml files lacking `[ui.dock_layout]` deserialize cleanly.
        let legacy_toml = r#"
active_profile = "Default"
active_collection = "Scenes"

[ui]
studio_mode = true
"#;
        let parsed_legacy: GlobalConfig =
            toml::from_str(legacy_toml).expect("parse legacy global.toml");
        assert!(parsed_legacy.ui.studio_mode);
        assert!(!parsed_legacy.ui.mixer_vertical);
        assert_eq!(parsed_legacy.ui.dock_layout, DockLayoutConfig::default());

        let _ = fs::remove_dir_all(&dir);
    }
}
