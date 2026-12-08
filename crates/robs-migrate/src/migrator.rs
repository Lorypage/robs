//! Non-destructive end-to-end legacy OBS Studio migration orchestrator.
//!
//! [`ObsMigrator`] inspects a legacy OBS Studio configuration directory, converts its
//! global configuration (`global.ini` / `user.ini`), profiles (`basic/profiles/*`), and
//! scene collections (`basic/scenes/*.json`) into ROBS's native TOML/JSON format, and
//! writes every destination file atomically without ever modifying or deleting a single
//! byte inside the source OBS Studio directory.

use std::fs;
use std::path::{Path, PathBuf};

use robs_core::{save_json_atomic, save_toml_atomic};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::detect::{detect_obs_installation, inspect_obs_dir};
use crate::error::{MigrateError, MigrateResult};
use crate::ini::ObsIni;
use crate::profile::{
    apply_obs_global_overrides_to_profile, import_global_config, import_profile_dir,
};
use crate::scene_collection::{CollectionImportStats, import_scene_collection_file};

/// Configuration options controlling a legacy OBS Studio migration run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MigrationOptions {
    /// Root directory of the legacy OBS Studio installation (read-only; never modified).
    pub obs_config_root: PathBuf,
    /// Target ROBS configuration directory where migrated files are written.
    pub robs_config_root: PathBuf,
    /// Whether to import `global.ini` / `user.ini` into `global.toml`.
    pub import_global: bool,
    /// Whether to import discovered profiles into `profiles/<dir_name>.toml`.
    pub import_profiles: bool,
    /// Whether to import discovered scene collections into `scenes/<file_stem>.json`.
    pub import_collections: bool,
    /// Whether to overwrite existing destination files in [`Self::robs_config_root`].
    pub overwrite_existing: bool,
    /// Whether to also copy sensitive credentials (`stream_key`, `auth_password`,
    /// `websocket.password`) and WebSocket autostart state from OBS Studio.
    ///
    /// Defaults to `false` during automatic first-run migration so stream keys and
    /// remote-control passwords are never imported silently without explicit user opt-in.
    #[serde(default)]
    pub import_secrets: bool,
}

/// Detailed report returned by [`ObsMigrator::migrate`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MigrationReport {
    /// Source legacy OBS Studio configuration directory that was inspected.
    pub obs_root: PathBuf,
    /// Destination ROBS configuration directory that received migrated files.
    pub robs_root: PathBuf,
    /// `true` if `global.toml` was generated and written during this migration run.
    pub global_migrated: bool,
    /// Display names of all profiles migrated during this run.
    pub profiles_migrated: Vec<String>,
    /// Migrated scene collections paired with their [`CollectionImportStats`].
    pub collections_migrated: Vec<(String, CollectionImportStats)>,
    /// Non-fatal warnings accumulated across all migration stages.
    pub warnings: Vec<String>,
}

/// Non-destructive legacy OBS Studio configuration migrator.
///
/// All filesystem writes target [`MigrationOptions::robs_config_root`] exclusively using
/// atomic staging writes ([`save_toml_atomic`] and [`save_json_atomic`]). The source OBS
/// Studio directory is strictly read-only.
#[derive(Clone, Copy, Debug, Default)]
pub struct ObsMigrator;

impl ObsMigrator {
    /// Executes a non-destructive migration according to `options`.
    ///
    /// Inspects `options.obs_config_root`, then atomically writes:
    /// - `<robs_config_root>/global.toml` (when `import_global` is enabled),
    /// - `<robs_config_root>/profiles/<dir_name>.toml` for each profile (when `import_profiles` is enabled),
    /// - `<robs_config_root>/scenes/<file_stem>.json` for each scene collection (when `import_collections` is enabled).
    ///
    /// Individual malformed profiles or scene collections emit warnings into
    /// [`MigrationReport::warnings`] rather than aborting the remaining items.
    ///
    /// # Errors
    ///
    /// Returns [`MigrateError::NotFound`] if `options.obs_config_root` does not exist,
    /// [`MigrateError::Parse`] if source and destination directories refer to the same path,
    /// or [`MigrateError::Io`] / [`MigrateError::Core`] if creating directories or writing
    /// migrated ROBS configuration files fails.
    pub fn migrate(options: &MigrationOptions) -> MigrateResult<MigrationReport> {
        let install = inspect_obs_dir(&options.obs_config_root)?;

        // Guard against accidentally targeting the source OBS directory itself.
        if paths_refer_to_same_dir(&options.obs_config_root, &options.robs_config_root) {
            return Err(MigrateError::Parse(
                "source OBS directory and target ROBS directory must be distinct".to_owned(),
            ));
        }

        fs::create_dir_all(&options.robs_config_root)?;

        let mut report = MigrationReport {
            obs_root: options.obs_config_root.clone(),
            robs_root: options.robs_config_root.clone(),
            global_migrated: false,
            profiles_migrated: Vec::new(),
            collections_migrated: Vec::new(),
            warnings: Vec::new(),
        };

        // Read `global.ini` and `user.ini` once so both `global.toml` and migrated profiles
        // (for `[Video] Renderer`, `[Audio] DisableAudioDucking`, `[Audio] LowLatencyAudioBuffering`,
        // and `[OBSWebSocket]`) share the exact same parsed values.
        let global_ini = if (options.import_global || options.import_profiles) && install.has_global_ini {
            match ObsIni::from_file(&options.obs_config_root.join("global.ini")) {
                Ok(ini) => Some(ini),
                Err(err) => {
                    report
                        .warnings
                        .push(format!("failed to read OBS global.ini: {err}"));
                    None
                }
            }
        } else {
            None
        };

        let user_ini = if (options.import_global || options.import_profiles) && install.has_user_ini {
            match ObsIni::from_file(&options.obs_config_root.join("user.ini")) {
                Ok(ini) => Some(ini),
                Err(err) => {
                    report
                        .warnings
                        .push(format!("failed to read OBS user.ini: {err}"));
                    None
                }
            }
        } else {
            None
        };

        let mut global_cfg = import_global_config(global_ini.as_ref(), user_ini.as_ref());

        // If active profile/collection were unset in INI files, select the first
        // discovered entry when available.
        if global_cfg.active_profile == "Untitled" {
            if let Some(first_profile) = install.profiles.first() {
                global_cfg.active_profile = first_profile.display_name.clone();
            }
        }
        if global_cfg.active_collection == "Untitled" {
            if let Some(first_col) = install.collections.first() {
                global_cfg.active_collection = first_col.display_name.clone();
            }
        }

        // 1. Global configuration (`global.ini` / `user.ini` -> `global.toml`).
        if options.import_global {
            let global_target = options.robs_config_root.join("global.toml");
            if global_target.exists() && !options.overwrite_existing {
                report.warnings.push(format!(
                    "skipped existing global config at {}",
                    global_target.display()
                ));
            } else {
                save_toml_atomic(&global_target, &global_cfg)?;
                report.global_migrated = true;
            }
        }

        // Extract global audio channel device IDs (`DesktopAudioDevice1..2`, `AuxAudioDevice1..4`)
        // from the active OBS scene collection so migrated profiles inherit exact global audio routing.
        let active_collection_path = install
            .collections
            .iter()
            .find(|c| {
                c.display_name == global_cfg.active_collection
                    || c.file_stem == global_cfg.active_collection
            })
            .or_else(|| install.collections.first())
            .map(|c| c.path.as_path());

        // 2. Profiles (`basic/profiles/<dir>` -> `profiles/<dir>.toml`).
        if options.import_profiles && !install.profiles.is_empty() {
            let profiles_out_dir = options.robs_config_root.join("profiles");
            fs::create_dir_all(&profiles_out_dir)?;

            for discovered in &install.profiles {
                let target_path = profiles_out_dir.join(format!("{}.toml", discovered.dir_name));
                if target_path.exists() && !options.overwrite_existing {
                    report.warnings.push(format!(
                        "skipped existing profile '{}' at {}",
                        discovered.dir_name,
                        target_path.display()
                    ));
                    continue;
                }

                match import_profile_dir(&discovered.path) {
                    Ok(mut result) => {
                        apply_obs_global_overrides_to_profile(
                            &mut result.profile,
                            global_ini.as_ref(),
                            user_ini.as_ref(),
                            Some(&options.obs_config_root),
                            active_collection_path,
                            &mut result.warnings,
                        );
                        if !options.import_secrets {
                            let had_secrets = !result.profile.stream.stream_key.is_empty()
                                || !result.profile.stream.auth_password.is_empty()
                                || !result.profile.websocket.password.is_empty()
                                || result.profile.websocket.enabled;
                            result.profile.stream.stream_key.clear();
                            result.profile.stream.auth_password.clear();
                            result.profile.websocket.password.clear();
                            result.profile.websocket.enabled = false;
                            if had_secrets {
                                result.warnings.push(
                                    "Stream credentials and WebSocket autostart were skipped for security (re-enter in Settings or enable secret import explicitly)".to_owned(),
                                );
                            }
                        } else if result.profile.websocket.enabled
                            && (!result.profile.websocket.auth_enabled
                                || result.profile.websocket.password.trim().is_empty())
                        {
                            result.profile.websocket.enabled = false;
                            result.warnings.push(
                                "Disabled migrated WebSocket autostart because authentication or password was not configured".to_owned(),
                            );
                        }
                        for w in result.warnings {
                            report
                                .warnings
                                .push(format!("profile '{}': {w}", discovered.dir_name));
                        }
                        save_toml_atomic(&target_path, &result.profile)?;
                        report.profiles_migrated.push(result.profile.name);
                    }
                    Err(err) => {
                        warn!(
                            profile = %discovered.dir_name,
                            error = %err,
                            "failed to import legacy OBS profile"
                        );
                        report.warnings.push(format!(
                            "failed to import profile '{}': {err}",
                            discovered.dir_name
                        ));
                    }
                }
            }
        }

        // 3. Scene collections (`basic/scenes/<stem>.json` -> `scenes/<stem>.json`).
        if options.import_collections && !install.collections.is_empty() {
            let scenes_out_dir = options.robs_config_root.join("scenes");
            fs::create_dir_all(&scenes_out_dir)?;

            for discovered in &install.collections {
                let target_path = scenes_out_dir.join(format!("{}.json", discovered.file_stem));
                if target_path.exists() && !options.overwrite_existing {
                    report.warnings.push(format!(
                        "skipped existing scene collection '{}' at {}",
                        discovered.file_stem,
                        target_path.display()
                    ));
                    continue;
                }

                match import_scene_collection_file(&discovered.path) {
                    Ok(result) => {
                        for w in &result.stats.warnings {
                            report.warnings.push(format!(
                                "collection '{}': {w}",
                                discovered.file_stem
                            ));
                        }
                        save_json_atomic(&target_path, &result.collection)?;
                        report
                            .collections_migrated
                            .push((result.collection.name, result.stats));
                    }
                    Err(err) => {
                        warn!(
                            collection = %discovered.file_stem,
                            error = %err,
                            "failed to import legacy OBS scene collection"
                        );
                        report.warnings.push(format!(
                            "failed to import scene collection '{}': {err}",
                            discovered.file_stem
                        ));
                    }
                }
            }
        }

        info!(
            obs_root = %report.obs_root.display(),
            robs_root = %report.robs_root.display(),
            global_migrated = report.global_migrated,
            profiles = report.profiles_migrated.len(),
            collections = report.collections_migrated.len(),
            warnings = report.warnings.len(),
            "completed legacy OBS Studio migration"
        );

        Ok(report)
    }

    /// Automatically migrates a detected legacy OBS Studio installation on first launch
    /// when `<robs_root>/global.toml` does not yet exist.
    ///
    /// Returns `Ok(None)` without touching the filesystem if `robs_root/global.toml` already
    /// exists or if no legacy OBS Studio installation is detected on the system.
    ///
    /// # Errors
    ///
    /// Propagates any error returned by [`Self::migrate`] when an automatic migration is
    /// triggered.
    pub fn auto_migrate_if_needed(robs_root: &Path) -> MigrateResult<Option<MigrationReport>> {
        if robs_root.join("global.toml").is_file() {
            return Ok(None);
        }

        let Some(install) = detect_obs_installation() else {
            return Ok(None);
        };

        let options = MigrationOptions {
            obs_config_root: install.config_root,
            robs_config_root: robs_root.to_path_buf(),
            import_global: true,
            import_profiles: true,
            import_collections: true,
            overwrite_existing: false,
            import_secrets: false,
        };

        Self::migrate(&options).map(Some)
    }
}

/// Returns `true` if `a` and `b` refer to the same filesystem directory.
fn paths_refer_to_same_dir(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use robs_core::{GlobalConfig, ProfileConfig, SceneCollection, load_json, load_toml};
    use uuid::Uuid;

    use super::*;

    fn unique_temp_dir(label: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("robs_migrate_orch_{label}_{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    /// Recursively snapshots every relative file path and its exact bytes inside `root`.
    fn snapshot_tree(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
        fn walk(base: &Path, dir: &Path, out: &mut BTreeMap<PathBuf, Vec<u8>>) {
            for entry in fs::read_dir(dir).expect("read_dir") {
                let entry = entry.expect("entry");
                let path = entry.path();
                if path.is_dir() {
                    walk(base, &path, out);
                } else {
                    let rel = path.strip_prefix(base).unwrap().to_path_buf();
                    let bytes = fs::read(&path).expect("read file");
                    out.insert(rel, bytes);
                }
            }
        }
        let mut out = BTreeMap::new();
        walk(root, root, &mut out);
        out
    }

    /// Builds a realistic legacy OBS Studio directory tree with global/user INIs,
    /// a profile with service.json, and a scene collection with groups/filters/transitions.
    fn create_sample_obs_dir(obs_root: &Path) {
        fs::write(
            obs_root.join("global.ini"),
            "[Basic]\nProfile=Stream1080\nSceneCollection=Main Rig\n\
             [BasicWindow]\nStudioMode=true\nSnappingEnabled=true\nSnapDistance=12\n\
             [General]\nConfirmOnExit=true\nWarnBeforeStartingStream=true\n",
        )
        .unwrap();

        fs::write(
            obs_root.join("user.ini"),
            "[BasicWindow]\n\
             DrawSafeAreas=true\n\
             VerticalVolControl=true\n\
             DockState=AAAA/wAAAAD9AAAAAwAAAAAAAAFYAAAClfwCAAAAA/sAAAAWAHMAbwB1AHIAYwBlAHMARABvAGMAawEAAAAbAAAClQAAAIwA////+wAAAAwAeQB0AEMAaABhAHQAAAAAHQAAATsAAAAAAAAAAPsAAABIAHMAdAByAGUAYQBtAGUAbABlAG0AZQBuAHQAcwBfAG8AYgBzAGwAaQB2AGUAXwBhAGMAdABpAHYAaQB0AHkAXwBmAGUAZQBkAAAAAB0AAAIPAAAAAAAAAAAAAAABAAABkAAAAg/8AgAAAAP7AAAARABzAHQAcgBlAGEAbQBlAGwAZQBtAGUAbgB0AHMAXwBvAGIAcwBsAGkAdgBlAF8AYwBoAGEAdABfAHQAdwBpAHQAYwBoAAAAAB0AAAIPAAAAAAAAAAD7AAAALgB5AG8AdQB0AHUAYgBlAEwAaQB2AGUAQwBvAG4AdAByAG8AbABQAGEAbgBlAGwAAAAAGAAAAdoAAAEsAP////sAAABIAHMAdAByAGUAYQBtAGUAbABlAG0AZQBuAHQAcwBfAG8AYgBzAGwAaQB2AGUAXwBtAGUAZABpAGEAXwByAGUAcQB1AGUAcwB0AAAAAjYAAAA6AAAAAAAAAAAAAAADAAAHgAAAARv8AQAAAAb7AAAAEgBzAHQAYQB0AHMARABvAGMAawIAAAHjAAADMQAAAzMAAADt+wAAABQAcwBjAGUAbgBlAHMARABvAGMAawEAAAAAAAAA5QAAAJgA////+wAAAFoAcwB0AHIAZQBhAG0AZQBsAGUAbQBlAG4AdABzAF8AbwBiAHMAbABpAHYAZQBfAHcAaQBkAGcAZQB0AHMAXwBjAG8AbgB0AHIAbwBsAF8AYwBlAG4AdABlAHIAAAABMQAAAV4AAAAAAAAAAPsAAAASAG0AaQB4AGUAcgBEAG8AYwBrAQAAAOkAAAFBAAAAtgD////7AAAAHgB0AHIAYQBuAHMAaQB0AGkAbwBuAHMARABvAGMAawEAAAIuAAADZAAAAIIA////+wAAABgAYwBvAG4AdAByAG8AbABzAEQAbwBjAGsBAAAFlgAAAeoAAAE4AP///wAABiQAAAKVAAAABAAAAAQAAAAIAAAACPwAAAAA\n",
        )
        .unwrap();

        let prof_dir = obs_root.join("basic/profiles/Stream1080");
        fs::create_dir_all(&prof_dir).unwrap();
        fs::write(
            prof_dir.join("basic.ini"),
            "[General]\nName=Stream 1080p60\n\
             [Video]\nBaseCX=1920\nBaseCY=1080\nOutputCX=1920\nOutputCY=1080\n\
             FPSType=0\nFPSCommon=60\nScaleType=lanczos\n\
             [Audio]\nSampleRate=48000\nChannelSetup=Stereo\n\
             [Output]\nMode=Simple\nReconnect=true\nRetryDelay=5\n\
             [SimpleOutput]\nVBitrate=6500\nABitrate=160\nRecFormat2=mkv\n",
        )
        .unwrap();
        fs::write(
            prof_dir.join("service.json"),
            r#"{"type":"rtmp_common","settings":{"service":"Twitch","server":"rtmp://live.twitch.tv/app","key":"live_secret_key"}}"#,
        )
        .unwrap();

        let scenes_dir = obs_root.join("basic/scenes");
        fs::create_dir_all(&scenes_dir).unwrap();
        fs::write(
            scenes_dir.join("Main_Rig.json"),
            r#"{
                "name": "Main Rig",
                "version": 1,
                "resolution": { "x": 1920, "y": 1080 },
                "current_scene": "Live",
                "current_transition": "Fade",
                "transition_duration": 350,
                "scene_order": [{ "name": "Live" }],
                "sources": [
                    {
                        "id": "color_source_v3",
                        "name": "Backdrop",
                        "uuid": "11111111-1111-4111-8111-111111111111",
                        "settings": { "color": 4278190080, "width": 1920, "height": 1080 }
                    },
                    {
                        "id": "scene",
                        "name": "Live",
                        "uuid": "22222222-2222-4222-8222-222222222222",
                        "settings": {
                            "items": [
                                {
                                    "id": 1,
                                    "name": "Backdrop",
                                    "source_uuid": "11111111-1111-4111-8111-111111111111",
                                    "visible": true,
                                    "pos": { "x": 0.0, "y": 0.0 },
                                    "scale": { "x": 1.0, "y": 1.0 }
                                }
                            ]
                        }
                    }
                ]
            }"#,
        )
        .unwrap();
    }

    #[test]
    fn end_to_end_migration_is_complete_and_zero_mutation_to_source_obs_dir() {
        let sandbox = unique_temp_dir("e2e");
        let obs_root = sandbox.join("obs-studio");
        let robs_root = sandbox.join("robs");
        fs::create_dir_all(&obs_root).unwrap();

        create_sample_obs_dir(&obs_root);
        let before_snapshot = snapshot_tree(&obs_root);

        let options = MigrationOptions {
            obs_config_root: obs_root.clone(),
            robs_config_root: robs_root.clone(),
            import_global: true,
            import_profiles: true,
            import_collections: true,
            overwrite_existing: false,
            import_secrets: true,
        };

        let report = ObsMigrator::migrate(&options).expect("migration succeeds");

        // Verify source OBS directory has ZERO mutations (exact same files and bytes).
        let after_snapshot = snapshot_tree(&obs_root);
        assert_eq!(
            before_snapshot, after_snapshot,
            "source OBS directory must never be modified"
        );

        assert_eq!(report.obs_root, obs_root);
        assert_eq!(report.robs_root, robs_root);
        assert!(report.global_migrated);
        assert_eq!(report.profiles_migrated, vec!["Stream 1080p60".to_owned()]);
        assert_eq!(report.collections_migrated.len(), 1);
        assert_eq!(report.collections_migrated[0].0, "Main Rig");
        assert_eq!(report.collections_migrated[0].1.scenes_imported, 1);
        assert_eq!(report.collections_migrated[0].1.sources_imported, 1);

        // Verify written ROBS files load back cleanly with robs_core loaders.
        let global: GlobalConfig =
            load_toml(robs_root.join("global.toml")).expect("load global.toml");
        assert_eq!(global.active_profile, "Stream1080");
        assert_eq!(global.active_collection, "Main Rig");
        assert!(global.ui.studio_mode);
        assert!(global.ui.show_safe_areas);
        assert!(global.ui.mixer_vertical);
        assert!((global.ui.dock_layout.left_width - 344.0).abs() < 1e-3);
        assert_eq!(global.ui.dock_layout.placements.len(), 6);
        assert!(global.confirm_stream_start);

        let profile: ProfileConfig =
            load_toml(robs_root.join("profiles/Stream1080.toml")).expect("load profile");
        assert_eq!(profile.name, "Stream 1080p60");
        assert_eq!(profile.simple_output.video_bitrate_kbps, 6500);
        assert_eq!(profile.stream.service, "Twitch");
        assert_eq!(profile.stream.stream_key, "live_secret_key");

        let collection: SceneCollection =
            load_json(robs_root.join("scenes/Main_Rig.json")).expect("load scene collection");
        assert_eq!(collection.name, "Main Rig");
        assert_eq!(collection.scenes.len(), 1);
        assert_eq!(collection.sources.len(), 1);
        assert_eq!(collection.transition_duration_ms, 350);

        // Re-running with overwrite_existing = false preserves existing files and skips them.
        let second = ObsMigrator::migrate(&options).expect("second migration");
        assert!(!second.global_migrated);
        assert!(second.profiles_migrated.is_empty());
        assert!(second.collections_migrated.is_empty());
        assert_eq!(second.warnings.len(), 3);

        // Re-running with overwrite_existing = true overwrites all files cleanly.
        let overwrite_opts = MigrationOptions {
            overwrite_existing: true,
            ..options
        };
        let third = ObsMigrator::migrate(&overwrite_opts).expect("overwrite migration");
        assert!(third.global_migrated);
        assert_eq!(third.profiles_migrated.len(), 1);
        assert_eq!(third.collections_migrated.len(), 1);

        let _ = fs::remove_dir_all(&sandbox);
    }

    #[test]
    fn migrate_rejects_same_source_and_target_dir() {
        let dir = unique_temp_dir("same_dir");
        let opts = MigrationOptions {
            obs_config_root: dir.clone(),
            robs_config_root: dir.clone(),
            import_global: true,
            import_profiles: true,
            import_collections: true,
            overwrite_existing: false,
            import_secrets: false,
        };
        let res = ObsMigrator::migrate(&opts);
        assert!(matches!(res, Err(MigrateError::Parse(_))));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn auto_migrate_if_needed_skips_when_global_toml_exists() {
        let robs_root = unique_temp_dir("auto_skip");
        save_toml_atomic(robs_root.join("global.toml"), &GlobalConfig::default())
            .expect("seed global.toml");

        let result = ObsMigrator::auto_migrate_if_needed(&robs_root)
            .expect("auto_migrate_if_needed succeeds");
        assert!(result.is_none());

        let _ = fs::remove_dir_all(&robs_root);
    }

    #[test]
    fn migrate_applies_global_renderer_audio_ducking_websocket_and_global_audio_devices() {
        let sandbox = unique_temp_dir("obs32_overrides");
        let obs_root = sandbox.join("obs-studio");
        let robs_root = sandbox.join("robs");
        fs::create_dir_all(obs_root.join("basic/profiles/Senza titolo")).unwrap();
        fs::create_dir_all(obs_root.join("basic/scenes")).unwrap();
        fs::create_dir_all(obs_root.join("plugin_config/obs-websocket")).unwrap();

        fs::write(
            obs_root.join("global.ini"),
            "[General]\nProcessPriority=Normal\n[Video]\nRenderer=OpenGL\n[Audio]\nDisableAudioDucking=false\n",
        )
        .unwrap();
        fs::write(
            obs_root.join("user.ini"),
            "[General]\nProcessPriority=High\n[Video]\nRenderer=Direct3D 11\n\
             [Audio]\nDisableAudioDucking=true\nLowLatencyAudioBuffering=true\n\
             [Basic]\nProfile=Senza titolo\nSceneCollection=Senza titolo\n",
        )
        .unwrap();
        fs::write(
            obs_root.join("plugin_config/obs-websocket/config.json"),
            r#"{"server_enabled":true,"server_port":4466,"auth_required":true,"server_password":"secret_ws_pw"}"#,
        )
        .unwrap();
        fs::write(
            obs_root.join("basic/profiles/Senza titolo/basic.ini"),
            "[General]\nName=Senza titolo\n[SimpleOutput]\nFilePath=C:\\\\Users\\\\ucioc\\\\Videos\n",
        )
        .unwrap();
        fs::write(
            obs_root.join("basic/scenes/Senza titolo.json"),
            r#"{
                "name": "Senza titolo",
                "DesktopAudioDevice1": {
                    "id": "wasapi_output_capture",
                    "name": "Desktop Audio",
                    "settings": { "device_id": "default" }
                },
                "AuxAudioDevice1": {
                    "id": "wasapi_input_capture",
                    "name": "Mic/Aux",
                    "settings": { "device_id": "{0.0.1.00000000}.{mic-uuid}" }
                },
                "virtual-camera": { "type2": 2, "source": "Webcam" },
                "sources": []
            }"#,
        )
        .unwrap();

        let opts = MigrationOptions {
            obs_config_root: obs_root.clone(),
            robs_config_root: robs_root.clone(),
            import_global: true,
            import_profiles: true,
            import_collections: true,
            overwrite_existing: true,
            import_secrets: true,
        };
        ObsMigrator::migrate(&opts).expect("migration succeeds");

        let profile: ProfileConfig =
            load_toml(robs_root.join("profiles/Senza titolo.toml")).expect("load profile");
        assert_eq!(profile.video.renderer, "Direct3D 11");
        assert!(profile.audio_devices.disable_audio_ducking);
        assert!(profile.audio_devices.low_latency_buffering);
        assert_eq!(profile.audio_devices.desktop_audio_1, "default");
        assert_eq!(profile.audio_devices.desktop_audio_2, "disabled");
        assert_eq!(
            profile.audio_devices.mic_aux_1,
            "{0.0.1.00000000}.{mic-uuid}"
        );
        assert_eq!(profile.audio_devices.mic_aux_2, "disabled");
        assert_eq!(profile.simple_output.recording_path, r"C:\Users\ucioc\Videos");
        assert!(profile.websocket.enabled);
        assert_eq!(profile.websocket.port, 4466);
        assert!(profile.websocket.auth_enabled);
        assert_eq!(profile.websocket.password, "secret_ws_pw");

        let col: SceneCollection =
            load_json(robs_root.join("scenes/Senza titolo.json")).expect("load collection");
        assert!(col.modules.contains_key("virtual-camera"));

        let _ = fs::remove_dir_all(&sandbox);
    }

    #[test]
    fn migrate_strips_stream_key_and_passwords_when_import_secrets_is_false() {
        let sandbox = unique_temp_dir("strip_secrets");
        let obs_root = sandbox.join("obs-studio");
        let robs_root = sandbox.join("robs");
        fs::create_dir_all(obs_root.join("plugin_config/obs-websocket")).unwrap();

        create_sample_obs_dir(&obs_root);
        fs::write(
            obs_root.join("plugin_config/obs-websocket/config.json"),
            r#"{"server_enabled":true,"server_port":4455,"auth_required":true,"server_password":"secret_ws_pw"}"#,
        )
        .unwrap();

        let opts = MigrationOptions {
            obs_config_root: obs_root.clone(),
            robs_config_root: robs_root.clone(),
            import_global: true,
            import_profiles: true,
            import_collections: true,
            overwrite_existing: true,
            import_secrets: false,
        };
        let report = ObsMigrator::migrate(&opts).expect("migration succeeds");

        let profile: ProfileConfig =
            load_toml(robs_root.join("profiles/Stream1080.toml")).expect("load profile");
        assert_eq!(profile.stream.service, "Twitch");
        assert!(profile.stream.stream_key.is_empty());
        assert!(profile.stream.auth_password.is_empty());
        assert!(profile.websocket.password.is_empty());
        assert!(!profile.websocket.enabled);
        assert!(
            report
                .warnings
                .iter()
                .any(|w| w.contains("Stream credentials and WebSocket autostart were skipped"))
        );

        let _ = fs::remove_dir_all(&sandbox);
    }

    #[test]
    fn migrate_disables_unauthenticated_websocket_autostart_even_when_import_secrets_true() {
        let sandbox = unique_temp_dir("ws_no_unauth_autostart");
        let obs_root = sandbox.join("obs-studio");
        let robs_root = sandbox.join("robs");
        fs::create_dir_all(obs_root.join("plugin_config/obs-websocket")).unwrap();

        create_sample_obs_dir(&obs_root);
        fs::write(
            obs_root.join("plugin_config/obs-websocket/config.json"),
            r#"{"server_enabled":true,"server_port":4455,"auth_required":false,"server_password":""}"#,
        )
        .unwrap();

        let opts = MigrationOptions {
            obs_config_root: obs_root.clone(),
            robs_config_root: robs_root.clone(),
            import_global: true,
            import_profiles: true,
            import_collections: true,
            overwrite_existing: true,
            import_secrets: true,
        };
        ObsMigrator::migrate(&opts).expect("migration succeeds");

        let profile: ProfileConfig =
            load_toml(robs_root.join("profiles/Stream1080.toml")).expect("load profile");
        assert!(
            !profile.websocket.enabled,
            "unauthenticated OBS WebSocket server must never be migrated with autostart enabled"
        );

        let _ = fs::remove_dir_all(&sandbox);
    }
}
