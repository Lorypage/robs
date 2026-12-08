//! Non-destructive 1:1 legacy OBS Studio configuration, profile, and scene collection
//! auto-migrator for ROBS.
//!
//! This crate discovers legacy OBS Studio installations on Windows, macOS, and Linux,
//! parses `global.ini`, `user.ini`, profile `basic.ini`/`service.json`/encoder JSON files,
//! and v1/v2 `basic/scenes/*.json` scene collections, and writes ROBS-native TOML/JSON
//! configuration files atomically without ever modifying the source OBS Studio directory.

#![recursion_limit = "256"]
#![warn(missing_docs)]

pub mod detect;
pub mod error;
pub mod ini;
pub mod migrator;
pub mod profile;
pub mod scene_collection;

pub use crate::detect::{
    DiscoveredCollection, DiscoveredProfile, ObsInstallation, default_obs_config_paths,
    default_robs_config_dir, detect_obs_installation, inspect_obs_dir,
};
pub use crate::error::{MigrateError, MigrateResult};
pub use crate::ini::ObsIni;
pub use crate::migrator::{MigrationOptions, MigrationReport, ObsMigrator};
pub use crate::profile::{
    ProfileImportResult, apply_obs_global_overrides_to_profile, import_global_config,
    import_profile_dir, load_obs_ui_layout_from_default, parse_obs_dock_state_base64,
    unescape_obs_ini_path,
};
pub use crate::scene_collection::{
    CollectionImportResult, CollectionImportStats, import_scene_collection_file,
    import_scene_collection_json, map_obs_filter_type, map_obs_source_type,
    map_obs_transition_type,
};
