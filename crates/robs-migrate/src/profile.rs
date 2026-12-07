//! 1:1 migration of legacy OBS Studio global configuration (`global.ini` / `user.ini`),
//! profiles (`basic.ini`), streaming services (`service.json`), encoder settings
//! (`streamEncoder.json` / `recordEncoder.json`), and hotkeys.

use std::fs;
use std::path::Path;

use robs_core::hotkeys::{
    HotkeyAction, HotkeyBinding, HotkeyRegistry, KeyCombination, KeyModifiers,
};
use robs_core::persistence::{GlobalConfig, OutputMode, ProfileConfig};
use robs_core::types::{ColorFormat, ColorRange, ColorSpace, ScaleType, SpeakerLayout};
use serde::Deserialize;

use crate::error::{MigrateError, MigrateResult};
use crate::ini::{parse_bool_str, ObsIni};

/// Result of importing a single legacy OBS Studio profile directory.
#[derive(Clone, Debug, Default)]
pub struct ProfileImportResult {
    /// Migrated ROBS [`ProfileConfig`].
    pub profile: ProfileConfig,
    /// Non-fatal diagnostic warnings recorded while importing optional or unrecognized values.
    pub warnings: Vec<String>,
}

/// Imports application-wide ROBS settings from legacy OBS `global.ini` and/or `user.ini`.
///
/// When both files are provided (OBS Studio 31+ layout), values present in `user.ini` take
/// precedence over `global.ini`, falling back to `global.ini` and then [`GlobalConfig::default`].
#[must_use]
pub fn import_global_config(
    global_ini: Option<&ObsIni>,
    user_ini: Option<&ObsIni>,
) -> GlobalConfig {
    let mut cfg = GlobalConfig::default();

    // [Basic]
    if let Some(profile) = lookup_ini(user_ini, global_ini, "Basic", "Profile")
        .filter(|s| !s.is_empty())
    {
        cfg.active_profile = profile.to_owned();
    }
    if let Some(collection) = lookup_ini(user_ini, global_ini, "Basic", "SceneCollection")
        .filter(|s| !s.is_empty())
    {
        cfg.active_collection = collection.to_owned();
    }

    // [BasicWindow]
    if let Some(v) = lookup_bool(user_ini, global_ini, "BasicWindow", "StudioMode")
        .or_else(|| lookup_bool(user_ini, global_ini, "BasicWindow", "PreviewProgramMode"))
    {
        cfg.ui.studio_mode = v;
    }
    if let Some(v) = lookup_bool(user_ini, global_ini, "BasicWindow", "StudioPortraitLayout") {
        cfg.ui.studio_portrait_layout = v;
    }
    if let Some(v) = lookup_bool(user_ini, global_ini, "BasicWindow", "SnappingEnabled") {
        cfg.ui.snap.enabled = v;
    }
    if let Some(v) = lookup_f64(user_ini, global_ini, "BasicWindow", "SnapDistance")
        .filter(|d| *d > 0.0)
    {
        cfg.ui.snap.distance_px = v as f32;
    }
    if let Some(v) = lookup_bool(user_ini, global_ini, "BasicWindow", "ScreenSnapping") {
        cfg.ui.snap.snap_screen_edges = v;
    }
    if let Some(v) = lookup_bool(user_ini, global_ini, "BasicWindow", "SourceSnapping") {
        cfg.ui.snap.snap_sources = v;
    }
    if let Some(v) = lookup_bool(user_ini, global_ini, "BasicWindow", "CenterSnapping") {
        cfg.ui.snap.snap_center = v;
    }
    if let Some(v) = lookup_bool(user_ini, global_ini, "BasicWindow", "PreviewLocked") {
        cfg.ui.preview_locked = v;
    }
    if let Some(v) = lookup_bool(user_ini, global_ini, "BasicWindow", "LockUI") {
        cfg.ui.docks_locked = v;
    }
    if let Some(v) = lookup_bool(user_ini, global_ini, "BasicWindow", "ShowSourceIcons") {
        cfg.ui.show_source_icons = v;
    }
    if let Some(v) = lookup_bool(user_ini, global_ini, "BasicWindow", "ShowContextToolbars") {
        cfg.ui.show_context_bar = v;
    }
    if let Some(v) = lookup_bool(user_ini, global_ini, "BasicWindow", "ShowStatusBar") {
        cfg.ui.show_status_bar = v;
    }
    if let Some(v) = lookup_bool(user_ini, global_ini, "BasicWindow", "VerticalVolControl") {
        cfg.ui.mixer_vertical = v;
    }
    if let Some(v) = lookup_bool(user_ini, global_ini, "BasicWindow", "GridMode") {
        cfg.ui.scenes_grid_mode = v;
    }
    if let Some(v) = lookup_bool(user_ini, global_ini, "BasicWindow", "DrawSafeAreas") {
        cfg.ui.show_safe_areas = v;
    }
    if let Some(v) = lookup_bool(user_ini, global_ini, "BasicWindow", "DrawSpacingHelpers") {
        cfg.ui.show_spacing_helpers = v;
    }

    // [General] confirmation prompts (falling back to [BasicWindow] where some OBS versions store them)
    if let Some(v) = lookup_bool(user_ini, global_ini, "General", "ConfirmOnExit")
        .or_else(|| lookup_bool(user_ini, global_ini, "BasicWindow", "ConfirmOnExit"))
    {
        cfg.confirm_on_exit = v;
    }
    if let Some(v) = lookup_bool(user_ini, global_ini, "General", "WarnBeforeStartingStream")
        .or_else(|| lookup_bool(user_ini, global_ini, "BasicWindow", "WarnBeforeStartingStream"))
    {
        cfg.confirm_stream_start = v;
    }
    if let Some(v) = lookup_bool(user_ini, global_ini, "General", "WarnBeforeStoppingStream")
        .or_else(|| lookup_bool(user_ini, global_ini, "BasicWindow", "WarnBeforeStoppingStream"))
    {
        cfg.confirm_stream_stop = v;
    }
    if let Some(v) = lookup_bool(user_ini, global_ini, "General", "WarnBeforeStoppingRecord")
        .or_else(|| lookup_bool(user_ini, global_ini, "BasicWindow", "WarnBeforeStoppingRecord"))
    {
        cfg.confirm_record_stop = v;
    }

    cfg
}

/// Imports a legacy OBS Studio profile directory into a ROBS [`ProfileConfig`].
///
/// Reads required `basic.ini` along with optional `service.json`, `streamEncoder.json`, and
/// `recordEncoder.json` files. Non-fatal anomalies (such as unrecognized enum tokens or malformed
/// optional JSON sidecar files) are appended to [`ProfileImportResult::warnings`].
///
/// # Errors
///
/// Returns [`MigrateError::NotFound`] if `profile_dir` or `profile_dir/basic.ini` does not exist,
/// or [`MigrateError::Io`] if reading `basic.ini` fails.
pub fn import_profile_dir(profile_dir: &Path) -> MigrateResult<ProfileImportResult> {
    let basic_ini_path = profile_dir.join("basic.ini");
    if !basic_ini_path.is_file() {
        return Err(MigrateError::NotFound(format!(
            "profile basic.ini not found at {}",
            basic_ini_path.display()
        )));
    }

    let ini = ObsIni::from_file(&basic_ini_path)?;
    let mut profile = ProfileConfig::default();
    let mut warnings = Vec::new();

    // [General]
    let fallback_name = profile_dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "Untitled".to_owned());
    profile.name = ini
        .get("General", "Name")
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or(fallback_name);

    // [Video]
    import_video_section(&ini, &mut profile, &mut warnings);

    // [Audio]
    import_audio_section(&ini, &mut profile, &mut warnings);

    // [Output]
    import_output_section(&ini, &mut profile, &mut warnings);

    // [SimpleOutput]
    let simple_had_vbitrate = ini.get("SimpleOutput", "VBitrate").is_some();
    let simple_had_preset = ini.get("SimpleOutput", "Preset").is_some()
        || ini.get("SimpleOutput", "NVENCPreset2").is_some()
        || ini.get("SimpleOutput", "NVENCPreset").is_some();
    import_simple_output_section(&ini, &mut profile);

    // [AdvOut]
    import_advanced_output_section(&ini, &mut profile);

    // [Hotkeys]
    if let Some(hotkeys_section) = ini.section("Hotkeys") {
        import_hotkeys_section(hotkeys_section, &mut profile.hotkeys, &mut warnings);
    }

    // Optional service.json
    let service_path = profile_dir.join("service.json");
    if service_path.is_file() {
        import_service_json(&service_path, &mut profile, &mut warnings);
    }

    // Optional streamEncoder.json
    let stream_encoder_path = profile_dir.join("streamEncoder.json");
    if stream_encoder_path.is_file() {
        let is_advanced = profile.output_mode == OutputMode::Advanced;
        import_encoder_json(
            &stream_encoder_path,
            "streamEncoder.json",
            &mut profile,
            !simple_had_vbitrate || is_advanced,
            !simple_had_preset || is_advanced,
            &mut warnings,
        );
    }

    // Optional recordEncoder.json
    let record_encoder_path = profile_dir.join("recordEncoder.json");
    if record_encoder_path.is_file() {
        import_encoder_json(
            &record_encoder_path,
            "recordEncoder.json",
            &mut profile,
            false,
            false,
            &mut warnings,
        );
    }

    Ok(ProfileImportResult { profile, warnings })
}

/// Maps OBS `[Video]` settings into `profile.video`.
fn import_video_section(ini: &ObsIni, profile: &mut ProfileConfig, warnings: &mut Vec<String>) {
    let base_cx = ini.get("Video", "BaseCX").and_then(|v| v.parse::<u32>().ok());
    let base_cy = ini.get("Video", "BaseCY").and_then(|v| v.parse::<u32>().ok());
    let out_cx = ini.get("Video", "OutputCX").and_then(|v| v.parse::<u32>().ok());
    let out_cy = ini.get("Video", "OutputCY").and_then(|v| v.parse::<u32>().ok());

    if let Some(w) = base_cx {
        if w > 0 {
            profile.video.base_width = w;
            if out_cx.is_none() {
                profile.video.output_width = w;
            }
        } else {
            warnings.push("Video.BaseCX was 0; keeping default base width".to_owned());
        }
    }
    if let Some(h) = base_cy {
        if h > 0 {
            profile.video.base_height = h;
            if out_cy.is_none() {
                profile.video.output_height = h;
            }
        } else {
            warnings.push("Video.BaseCY was 0; keeping default base height".to_owned());
        }
    }
    if let Some(w) = out_cx {
        if w > 0 {
            profile.video.output_width = w;
        } else {
            warnings.push("Video.OutputCX was 0; keeping default output width".to_owned());
        }
    }
    if let Some(h) = out_cy {
        if h > 0 {
            profile.video.output_height = h;
        } else {
            warnings.push("Video.OutputCY was 0; keeping default output height".to_owned());
        }
    }

    // Frame rate
    let fps_type = ini.get_u32("Video", "FPSType", 0);
    match fps_type {
        0 => {
            if let Some(common) = ini.get("Video", "FPSCommon") {
                if let Some((num, den)) = parse_common_fps(common) {
                    profile.video.fps_num = num;
                    profile.video.fps_den = den;
                } else {
                    warnings.push(format!(
                        "Unrecognized Video.FPSCommon value '{common}'; keeping default 60/1"
                    ));
                }
            }
        }
        1 => {
            let fps_int = ini.get_u32("Video", "FPSInt", 0);
            if fps_int > 0 {
                profile.video.fps_num = fps_int;
                profile.video.fps_den = 1;
            } else {
                warnings.push(
                    "Video.FPSType=1 (Integer) had missing or zero Video.FPSInt; keeping default"
                        .to_owned(),
                );
            }
        }
        2 => {
            let num = ini.get_u32("Video", "FPSNum", 0);
            let den = ini.get_u32("Video", "FPSDen", 0);
            if num > 0 && den > 0 {
                profile.video.fps_num = num;
                profile.video.fps_den = den;
            } else {
                warnings.push(format!(
                    "Video.FPSType=2 (Fractional) had invalid {num}/{den}; keeping default"
                ));
            }
        }
        other => {
            warnings.push(format!(
                "Unrecognized Video.FPSType '{other}'; keeping default frame rate"
            ));
        }
    }

    if let Some(raw) = ini.get("Video", "ScaleType") {
        if let Some(scale) = parse_scale_type(raw) {
            profile.video.scale_type = scale;
        } else {
            warnings.push(format!("Unrecognized Video.ScaleType '{raw}'; keeping default"));
        }
    }

    if let Some(raw) = ini.get("Video", "ColorFormat") {
        if let Some(fmt) = parse_color_format(raw) {
            profile.video.color_format = fmt;
        } else {
            warnings.push(format!("Unrecognized Video.ColorFormat '{raw}'; keeping default"));
        }
    }

    if let Some(raw) = ini.get("Video", "ColorSpace") {
        if let Some(cs) = parse_color_space(raw) {
            profile.video.color_space = cs;
        } else {
            warnings.push(format!("Unrecognized Video.ColorSpace '{raw}'; keeping default"));
        }
    }

    if let Some(raw) = ini.get("Video", "ColorRange") {
        if let Some(range) = parse_color_range(raw) {
            profile.video.color_range = range;
        } else {
            warnings.push(format!("Unrecognized Video.ColorRange '{raw}'; keeping default"));
        }
    }

    if let Some(raw) = ini.get("Video", "SdrWhiteLevel") {
        match raw.parse::<f64>() {
            Ok(v) if v.is_finite() && v > 0.0 => profile.video.sdr_white_level = v as f32,
            _ => warnings.push(format!("Invalid Video.SdrWhiteLevel '{raw}'; keeping default")),
        }
    }

    if let Some(raw) = ini.get("Video", "HdrNominalPeakLevel") {
        match raw.parse::<f64>() {
            Ok(v) if v.is_finite() && v > 0.0 => profile.video.hdr_nominal_peak_level = v as f32,
            _ => warnings.push(format!(
                "Invalid Video.HdrNominalPeakLevel '{raw}'; keeping default"
            )),
        }
    }
}

/// Maps OBS `[Audio]` settings into `profile.audio`.
fn import_audio_section(ini: &ObsIni, profile: &mut ProfileConfig, warnings: &mut Vec<String>) {
    if let Some(raw_rate) = ini.get("Audio", "SampleRate") {
        match raw_rate.parse::<u32>() {
            Ok(rate) if rate > 0 => profile.audio.sample_rate = rate,
            _ => warnings.push(format!("Invalid Audio.SampleRate '{raw_rate}'; keeping default")),
        }
    }

    if let Some(raw_setup) = ini.get("Audio", "ChannelSetup") {
        if let Some(layout) = parse_speaker_layout(raw_setup) {
            profile.audio.speakers = layout;
        } else {
            warnings.push(format!(
                "Unrecognized Audio.ChannelSetup '{raw_setup}'; keeping default"
            ));
        }
    }
}

/// Maps OBS `[Output]` mode and network settings into `profile.output_mode` and `profile.network`.
fn import_output_section(ini: &ObsIni, profile: &mut ProfileConfig, warnings: &mut Vec<String>) {
    if let Some(mode) = ini.get("Output", "Mode") {
        if mode.eq_ignore_ascii_case("Simple") {
            profile.output_mode = OutputMode::Simple;
        } else if mode.eq_ignore_ascii_case("Advanced") {
            profile.output_mode = OutputMode::Advanced;
        } else {
            warnings.push(format!("Unrecognized Output.Mode '{mode}'; keeping default"));
        }
    }

    if ini.get("Output", "DelayEnable").is_some() {
        profile.network.stream_delay_enabled =
            ini.get_bool("Output", "DelayEnable", profile.network.stream_delay_enabled);
    }
    if ini.get("Output", "DelaySec").is_some() {
        profile.network.stream_delay_secs =
            ini.get_u32("Output", "DelaySec", profile.network.stream_delay_secs);
    }
    if ini.get("Output", "Reconnect").is_some() {
        profile.network.auto_reconnect =
            ini.get_bool("Output", "Reconnect", profile.network.auto_reconnect);
    }
    if ini.get("Output", "RetryDelay").is_some() {
        profile.network.reconnect_retry_delay_secs = ini.get_u32(
            "Output",
            "RetryDelay",
            profile.network.reconnect_retry_delay_secs,
        );
    }
    if ini.get("Output", "MaxRetries").is_some() {
        profile.network.reconnect_max_retries =
            ini.get_u32("Output", "MaxRetries", profile.network.reconnect_max_retries);
    }
    if ini.get("Output", "LowLatencyEnable").is_some() {
        profile.network.low_latency_mode =
            ini.get_bool("Output", "LowLatencyEnable", profile.network.low_latency_mode);
    }
    if ini.get("Output", "DynamicBitrate").is_some() {
        profile.network.dynamic_bitrate =
            ini.get_bool("Output", "DynamicBitrate", profile.network.dynamic_bitrate);
    }
    if ini.get("Output", "IgnoreServiceLimits").is_some() {
        profile.stream.ignore_service_recommendations = ini.get_bool(
            "Output",
            "IgnoreServiceLimits",
            profile.stream.ignore_service_recommendations,
        );
    }
}

/// Maps OBS `[SimpleOutput]` settings into `profile.simple_output`.
fn import_simple_output_section(ini: &ObsIni, profile: &mut ProfileConfig) {
    let simple = &mut profile.simple_output;

    if ini.get("SimpleOutput", "VBitrate").is_some() {
        simple.video_bitrate_kbps =
            ini.get_u32("SimpleOutput", "VBitrate", simple.video_bitrate_kbps);
    }
    if ini.get("SimpleOutput", "ABitrate").is_some() {
        simple.audio_bitrate_kbps =
            ini.get_u32("SimpleOutput", "ABitrate", simple.audio_bitrate_kbps);
    }

    if let Some(enc) = ini
        .get("SimpleOutput", "StreamEncoder")
        .filter(|s| !s.is_empty())
        .or_else(|| {
            ini.get("SimpleOutput", "RecEncoder")
                .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("none"))
        })
    {
        simple.video_encoder = enc.to_owned();
    }

    if let Some(aenc) = ini
        .get("SimpleOutput", "StreamAudioEncoder")
        .filter(|s| !s.is_empty())
    {
        simple.audio_encoder = aenc.to_owned();
    }

    if let Some(preset) = ini
        .get("SimpleOutput", "Preset")
        .filter(|s| !s.is_empty())
        .or_else(|| {
            ini.get("SimpleOutput", "NVENCPreset2")
                .filter(|s| !s.is_empty())
        })
        .or_else(|| {
            ini.get("SimpleOutput", "NVENCPreset")
                .filter(|s| !s.is_empty())
        })
    {
        simple.encoder_preset = preset.to_owned();
    }

    if let Some(path) = ini.get("SimpleOutput", "FilePath").filter(|s| !s.is_empty()) {
        simple.recording_path = path.to_owned();
    }

    if let Some(fmt) = ini
        .get("SimpleOutput", "RecFormat2")
        .filter(|s| !s.is_empty())
        .or_else(|| {
            ini.get("SimpleOutput", "RecFormat")
                .filter(|s| !s.is_empty())
        })
    {
        simple.recording_format = fmt.to_owned();
    }

    if let Some(quality) = ini
        .get("SimpleOutput", "RecQuality")
        .filter(|s| !s.is_empty())
    {
        simple.recording_quality = quality.to_owned();
    }

    if ini.get("SimpleOutput", "RecRB").is_some() {
        simple.replay_buffer_enabled =
            ini.get_bool("SimpleOutput", "RecRB", simple.replay_buffer_enabled);
    }
    if ini.get("SimpleOutput", "RecRBTime").is_some() {
        simple.replay_buffer_secs =
            ini.get_u32("SimpleOutput", "RecRBTime", simple.replay_buffer_secs);
    }
    if ini.get("SimpleOutput", "RecRBSize").is_some() {
        simple.replay_buffer_max_mb =
            ini.get_u32("SimpleOutput", "RecRBSize", simple.replay_buffer_max_mb);
    }

    if let Some(apply_limits) = ini
        .get("SimpleOutput", "EnforceBitrate")
        .and_then(parse_bool_str)
    {
        if !apply_limits {
            profile.stream.ignore_service_recommendations = true;
        }
    }
}

/// Maps OBS `[AdvOut]` settings into `profile.advanced_output`.
///
/// Note: OBS stores `RecSplitFileTime` in minutes; this function converts it to seconds for
/// `AdvancedOutputConfig::split_time_secs`.
fn import_advanced_output_section(ini: &ObsIni, profile: &mut ProfileConfig) {
    let adv = &mut profile.advanced_output;

    if let Some(idx) = ini
        .get("AdvOut", "TrackIndex")
        .and_then(|v| v.parse::<u32>().ok())
    {
        if (1..=6).contains(&idx) {
            adv.stream_track = idx as u8;
        }
    }

    if let Some(mask) = ini
        .get("AdvOut", "RecTracks")
        .and_then(|v| v.parse::<u32>().ok())
    {
        adv.record_tracks_mask = (mask & 0x3F) as u8;
    }

    for track in 0..6usize {
        let num = track + 1;
        let bitrate_key = format!("Track{num}Bitrate");
        if let Some(br) = ini
            .get("AdvOut", &bitrate_key)
            .and_then(|v| v.parse::<u32>().ok())
            .filter(|v| *v > 0)
        {
            adv.track_bitrates[track] = br;
        }

        let name_key = format!("Track{num}Name");
        if let Some(name) = ini.get("AdvOut", &name_key).filter(|s| !s.is_empty()) {
            adv.track_names[track] = name.to_owned();
        }
    }

    if let Some(path) = ini.get("AdvOut", "RecFilePath").filter(|s| !s.is_empty()) {
        adv.record_path = path.to_owned();
    }

    if let Some(fmt) = ini
        .get("AdvOut", "RecFormat2")
        .filter(|s| !s.is_empty())
        .or_else(|| ini.get("AdvOut", "RecFormat").filter(|s| !s.is_empty()))
    {
        adv.record_format = fmt.to_owned();
    }

    let split_enabled = ini
        .get("AdvOut", "RecSplitFile")
        .and_then(parse_bool_str)
        .unwrap_or(true);
    let split_type = ini.get("AdvOut", "RecSplitFileType");

    if split_enabled {
        let allow_time = split_type
            .map(|t| t.eq_ignore_ascii_case("Time"))
            .unwrap_or(true);
        let allow_size = split_type
            .map(|t| t.eq_ignore_ascii_case("Size"))
            .unwrap_or(true);

        if allow_time {
            if let Some(mins) = ini
                .get("AdvOut", "RecSplitFileTime")
                .and_then(|v| v.parse::<u32>().ok())
                .filter(|v| *v > 0)
            {
                adv.split_time_secs = Some(mins.saturating_mul(60));
            }
        }
        if allow_size {
            if let Some(mb) = ini
                .get("AdvOut", "RecSplitFileSize")
                .and_then(|v| v.parse::<u64>().ok())
                .filter(|v| *v > 0)
            {
                adv.split_size_mb = Some(mb);
            }
        }
    }

    if let Some(apply_service) = ini
        .get("AdvOut", "ApplyServiceSettings")
        .and_then(parse_bool_str)
    {
        if !apply_service {
            profile.stream.ignore_service_recommendations = true;
        }
    }
}

/// Raw OBS hotkey binding entry in JSON (`{"key":"OBS_KEY_F9","control":true,...}`).
#[derive(Debug, Deserialize)]
struct ObsHotkeyEntry {
    key: Option<String>,
    #[serde(default)]
    shift: bool,
    #[serde(default)]
    control: bool,
    #[serde(default)]
    ctrl: bool,
    #[serde(default)]
    alt: bool,
    #[serde(default)]
    command: bool,
    #[serde(default)]
    meta: bool,
}

/// Wrapper object used in OBS `basic.ini` `[Hotkeys]` (`{"bindings":[...]}`).
#[derive(Debug, Deserialize)]
struct ObsHotkeyObject {
    #[serde(default)]
    bindings: Vec<ObsHotkeyEntry>,
}

/// Parses OBS `[Hotkeys]` JSON binding definitions into a [`HotkeyRegistry`].
fn import_hotkeys_section(
    section: &std::collections::BTreeMap<String, String>,
    registry: &mut HotkeyRegistry,
    warnings: &mut Vec<String>,
) {
    for (obs_id, raw_json) in section {
        let entries = match serde_json::from_str::<ObsHotkeyObject>(raw_json) {
            Ok(obj) => obj.bindings,
            Err(_) => match serde_json::from_str::<Vec<ObsHotkeyEntry>>(raw_json) {
                Ok(vec) => vec,
                Err(err) => {
                    warnings.push(format!(
                        "Failed to parse hotkey JSON for '{obs_id}': {err}"
                    ));
                    continue;
                }
            },
        };

        let combos: Vec<KeyCombination> = entries
            .into_iter()
            .filter_map(|entry| {
                let raw_key = entry.key?.trim().to_owned();
                if raw_key.is_empty() {
                    return None;
                }
                let key = normalize_obs_key(&raw_key);
                let modifiers = KeyModifiers {
                    shift: entry.shift,
                    ctrl: entry.control || entry.ctrl,
                    alt: entry.alt,
                    meta: entry.command || entry.meta,
                };
                Some(KeyCombination::new(key, modifiers))
            })
            .collect();

        if combos.is_empty() {
            continue;
        }

        let (id, label, action) = map_obs_hotkey_action(obs_id);
        if registry.get(&id).is_none() {
            registry.register(HotkeyBinding::new(&id, label, action));
        }
        for combo in combos {
            registry.bind(&id, combo);
        }
    }
}

/// Maps a known OBS hotkey identifier to a canonical ROBS `(id, label, HotkeyAction)` tuple.
fn map_obs_hotkey_action(obs_id: &str) -> (String, String, HotkeyAction) {
    match obs_id {
        "OBSBasic.StartStreaming" => (
            "studio.start_streaming".to_owned(),
            "Start Streaming".to_owned(),
            HotkeyAction::StartStreaming,
        ),
        "OBSBasic.StopStreaming" => (
            "studio.stop_streaming".to_owned(),
            "Stop Streaming".to_owned(),
            HotkeyAction::StopStreaming,
        ),
        "OBSBasic.StartRecording" => (
            "studio.start_recording".to_owned(),
            "Start Recording".to_owned(),
            HotkeyAction::StartRecording,
        ),
        "OBSBasic.StopRecording" => (
            "studio.stop_recording".to_owned(),
            "Stop Recording".to_owned(),
            HotkeyAction::StopRecording,
        ),
        "OBSBasic.PauseRecording" | "OBSBasic.UnpauseRecording" => (
            "studio.pause_recording".to_owned(),
            "Pause Recording".to_owned(),
            HotkeyAction::PauseRecording,
        ),
        "ReplayBuffer.Save" | "OBSBasic.SaveReplayBuffer" => (
            "studio.save_replay_buffer".to_owned(),
            "Save Replay Buffer".to_owned(),
            HotkeyAction::SaveReplayBuffer,
        ),
        "OBSBasic.EnableStudioMode"
        | "OBSBasic.DisableStudioMode"
        | "OBSBasic.ToggleStudioMode" => (
            "studio.toggle_studio_mode".to_owned(),
            "Toggle Studio Mode".to_owned(),
            HotkeyAction::ToggleStudioMode,
        ),
        "OBSBasic.Transition" => (
            "studio.trigger_transition".to_owned(),
            "Transition".to_owned(),
            HotkeyAction::TriggerTransition,
        ),
        other => (
            other.to_owned(),
            other.to_owned(),
            HotkeyAction::Custom(other.to_owned()),
        ),
    }
}

/// Normalizes an `OBS_KEY_*` identifier to a ROBS key name (e.g. `OBS_KEY_F9` -> `"F9"`).
fn normalize_obs_key(raw: &str) -> String {
    let stripped = raw.strip_prefix("OBS_KEY_").unwrap_or(raw);
    match stripped {
        "RETURN" => "Enter".to_owned(),
        "ESCAPE" => "Escape".to_owned(),
        "SPACE" => "Space".to_owned(),
        "TAB" => "Tab".to_owned(),
        "BACKSPACE" => "Backspace".to_owned(),
        "DELETE" => "Delete".to_owned(),
        "INSERT" => "Insert".to_owned(),
        "HOME" => "Home".to_owned(),
        "END" => "End".to_owned(),
        "PAGEUP" => "PageUp".to_owned(),
        "PAGEDOWN" => "PageDown".to_owned(),
        "UP" => "Up".to_owned(),
        "DOWN" => "Down".to_owned(),
        "LEFT" => "Left".to_owned(),
        "RIGHT" => "Right".to_owned(),
        s if s.starts_with("NUM") && s.len() == 4 && s.as_bytes()[3].is_ascii_digit() => {
            format!("Numpad{}", &s[3..])
        }
        other => other.to_owned(),
    }
}

/// Deserialized structure of legacy OBS `service.json`.
#[derive(Debug, Deserialize)]
struct ObsServiceFile {
    #[serde(rename = "type", default)]
    service_type: String,
    #[serde(default)]
    settings: ObsServiceSettings,
}

/// Settings object nested inside legacy OBS `service.json`.
#[derive(Debug, Default, Deserialize)]
struct ObsServiceSettings {
    #[serde(default)]
    service: Option<String>,
    #[serde(default)]
    server: Option<String>,
    #[serde(default)]
    key: Option<String>,
    #[serde(default)]
    bearer_token: Option<String>,
    #[serde(default)]
    bwtest: Option<bool>,
}

/// Reads and applies a legacy OBS `service.json` file to `profile.stream`.
fn import_service_json(path: &Path, profile: &mut ProfileConfig, warnings: &mut Vec<String>) {
    let raw = match fs::read_to_string(path) {
        Ok(s) => s,
        Err(err) => {
            warnings.push(format!("Could not read service.json: {err}"));
            return;
        }
    };
    let text = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
    let parsed: ObsServiceFile = match serde_json::from_str(text) {
        Ok(p) => p,
        Err(err) => {
            warnings.push(format!("Could not parse service.json: {err}"));
            return;
        }
    };

    let stype = parsed.service_type.as_str();
    match stype {
        "rtmp_common" => {
            if let Some(svc) = parsed.settings.service.filter(|s| !s.is_empty()) {
                profile.stream.service = svc;
            }
        }
        "rtmp_custom" => {
            profile.stream.service = parsed
                .settings
                .service
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "Custom".to_owned());
        }
        "whip_custom" => {
            profile.stream.service = parsed
                .settings
                .service
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "WHIP".to_owned());
        }
        other if !other.is_empty() => {
            profile.stream.service = parsed
                .settings
                .service
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| other.to_owned());
            warnings.push(format!("Unrecognized service.json type '{other}'"));
        }
        _ => {
            if let Some(svc) = parsed.settings.service.filter(|s| !s.is_empty()) {
                profile.stream.service = svc;
            }
        }
    }

    if let Some(server) = parsed.settings.server {
        profile.stream.server = server;
    }

    if let Some(key) = parsed.settings.key.or(parsed.settings.bearer_token) {
        profile.stream.stream_key = key;
    }

    profile.stream.protocol =
        infer_stream_protocol(stype, &profile.stream.service, &profile.stream.server);

    if parsed.settings.bwtest == Some(true) {
        warnings.push(
            "OBS bandwidth test mode (bwtest=true) was enabled in service.json".to_owned(),
        );
    }
}

/// Reads an optional OBS encoder JSON sidecar (`streamEncoder.json` / `recordEncoder.json`).
fn import_encoder_json(
    path: &Path,
    label: &str,
    profile: &mut ProfileConfig,
    apply_bitrate: bool,
    apply_preset: bool,
    warnings: &mut Vec<String>,
) {
    let raw = match fs::read_to_string(path) {
        Ok(s) => s,
        Err(err) => {
            warnings.push(format!("Could not read {label}: {err}"));
            return;
        }
    };
    let text = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
    let value: serde_json::Value = match serde_json::from_str(text) {
        Ok(v) => v,
        Err(err) => {
            warnings.push(format!("Could not parse {label}: {err}"));
            return;
        }
    };

    if apply_bitrate {
        if let Some(br) = value.get("bitrate").and_then(serde_json::Value::as_u64) {
            if br > 0 && br <= u64::from(u32::MAX) {
                profile.simple_output.video_bitrate_kbps = br as u32;
            }
        }
    }

    if apply_preset {
        if let Some(preset) = value
            .get("preset2")
            .or_else(|| value.get("preset"))
            .and_then(serde_json::Value::as_str)
            .filter(|s| !s.is_empty())
        {
            profile.simple_output.encoder_preset = preset.to_owned();
        }
    }
}

/// Infers the ROBS stream transport protocol from OBS `service.json` metadata.
fn infer_stream_protocol(service_type: &str, service_name: &str, server: &str) -> String {
    let server_lower = server.to_ascii_lowercase();
    let name_upper = service_name.to_ascii_uppercase();

    if service_type.eq_ignore_ascii_case("whip_custom") || name_upper.contains("WHIP") {
        "WHIP".to_owned()
    } else if server_lower.starts_with("rtmps://") || name_upper.contains("RTMPS") {
        "RTMPS".to_owned()
    } else if server_lower.starts_with("srt://") {
        "SRT".to_owned()
    } else if server_lower.starts_with("rist://") {
        "RIST".to_owned()
    } else {
        "RTMP".to_owned()
    }
}

/// Parses OBS `[Video] FPSCommon` strings into `(fps_num, fps_den)`.
fn parse_common_fps(raw: &str) -> Option<(u32, u32)> {
    let trimmed = raw.trim();
    match trimmed {
        "10" => Some((10, 1)),
        "20" => Some((20, 1)),
        "24 NTSC" => Some((24_000, 1001)),
        "25 PAL" | "25" => Some((25, 1)),
        "29.97" => Some((30_000, 1001)),
        "30" => Some((30, 1)),
        "48" => Some((48, 1)),
        "50 PAL" | "50" => Some((50, 1)),
        "59.94" => Some((60_000, 1001)),
        "60" => Some((60, 1)),
        "120" => Some((120, 1)),
        other => other
            .parse::<u32>()
            .ok()
            .filter(|&v| v > 0)
            .map(|v| (v, 1)),
    }
}

/// Parses OBS `[Video] ScaleType`.
fn parse_scale_type(raw: &str) -> Option<ScaleType> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "disable" => Some(ScaleType::Disable),
        "point" => Some(ScaleType::Point),
        "bilinear" => Some(ScaleType::Bilinear),
        "bicubic" => Some(ScaleType::Bicubic),
        "lanczos" => Some(ScaleType::Lanczos),
        "area" => Some(ScaleType::Area),
        _ => None,
    }
}

/// Parses OBS `[Video] ColorFormat`.
fn parse_color_format(raw: &str) -> Option<ColorFormat> {
    match raw.trim().to_ascii_uppercase().as_str() {
        "NV12" => Some(ColorFormat::Nv12),
        "I420" => Some(ColorFormat::I420),
        "I444" => Some(ColorFormat::I444),
        "RGBA" => Some(ColorFormat::Rgba),
        "BGRA" => Some(ColorFormat::Bgra),
        "P010" => Some(ColorFormat::P010),
        "I010" => Some(ColorFormat::I010),
        _ => None,
    }
}

/// Parses OBS `[Video] ColorSpace`.
fn parse_color_space(raw: &str) -> Option<ColorSpace> {
    match raw.trim().to_ascii_uppercase().as_str() {
        "601" | "BT601" | "BT.601" => Some(ColorSpace::Bt601),
        "709" | "BT709" | "BT.709" => Some(ColorSpace::Bt709),
        "709EXTENDED" | "BT709EXTENDED" => Some(ColorSpace::Bt709Extended),
        "SRGB" => Some(ColorSpace::Srgb),
        "SCRGB" => Some(ColorSpace::ScRgb),
        "2100PQ" | "BT2100PQ" | "BT.2100PQ" => Some(ColorSpace::Bt2100Pq),
        "2100HLG" | "BT2100HLG" | "BT.2100HLG" => Some(ColorSpace::Bt2100Hlg),
        _ => None,
    }
}

/// Parses OBS `[Video] ColorRange`.
fn parse_color_range(raw: &str) -> Option<ColorRange> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "partial" | "limited" => Some(ColorRange::Partial),
        "full" => Some(ColorRange::Full),
        _ => None,
    }
}

/// Parses OBS `[Audio] ChannelSetup`.
fn parse_speaker_layout(raw: &str) -> Option<SpeakerLayout> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "mono" => Some(SpeakerLayout::Mono),
        "stereo" => Some(SpeakerLayout::Stereo),
        "2.1" => Some(SpeakerLayout::Surround2_1),
        "4.0" => Some(SpeakerLayout::Surround4_0),
        "4.1" => Some(SpeakerLayout::Surround4_1),
        "5.1" => Some(SpeakerLayout::Surround5_1),
        "7.1" => Some(SpeakerLayout::Surround7_1),
        _ => None,
    }
}

/// Looks up a raw string value across `primary` (`user.ini`) then `fallback` (`global.ini`).
fn lookup_ini<'a>(
    primary: Option<&'a ObsIni>,
    fallback: Option<&'a ObsIni>,
    section: &str,
    key: &str,
) -> Option<&'a str> {
    primary
        .and_then(|ini| ini.get(section, key))
        .or_else(|| fallback.and_then(|ini| ini.get(section, key)))
}

/// Looks up a boolean across `primary` then `fallback`.
fn lookup_bool(
    primary: Option<&ObsIni>,
    fallback: Option<&ObsIni>,
    section: &str,
    key: &str,
) -> Option<bool> {
    lookup_ini(primary, fallback, section, key).and_then(parse_bool_str)
}

/// Looks up a finite `f64` across `primary` then `fallback`.
fn lookup_f64(
    primary: Option<&ObsIni>,
    fallback: Option<&ObsIni>,
    section: &str,
    key: &str,
) -> Option<f64> {
    lookup_ini(primary, fallback, section, key)
        .and_then(|v| v.parse::<f64>().ok())
        .filter(|v| v.is_finite())
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use uuid::Uuid;

    use super::*;

    fn unique_temp_dir(label: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("robs_migrate_profile_{label}_{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn import_global_config_merges_global_and_user_ini() {
        let global = ObsIni::parse_str(
            "\u{feff}[Basic]\n\
             Profile=LegacyProfile\n\
             SceneCollection=LegacyScenes\n\
             [BasicWindow]\n\
             StudioMode=true\n\
             StudioPortraitLayout=true\n\
             SnappingEnabled=true\n\
             SnapDistance=15.0\n\
             ScreenSnapping=false\n\
             SourceSnapping=true\n\
             CenterSnapping=false\n\
             PreviewLocked=true\n\
             LockUI=true\n\
             ShowSourceIcons=false\n\
             ShowContextToolbars=false\n\
             ShowStatusBar=false\n\
             [General]\n\
             ConfirmOnExit=false\n\
             WarnBeforeStartingStream=true\n\
             WarnBeforeStoppingStream=true\n\
             WarnBeforeStoppingRecord=true\n",
        );

        let user = ObsIni::parse_str(
            "[Basic]\n\
             Profile=Twitch 1440p\n\
             [BasicWindow]\n\
             SnapDistance=8.5\n\
             ShowStatusBar=true\n",
        );

        // User INI overrides overlapping keys while preserving global.ini values.
        let cfg = import_global_config(Some(&global), Some(&user));
        assert_eq!(cfg.active_profile, "Twitch 1440p");
        assert_eq!(cfg.active_collection, "LegacyScenes");
        assert!(cfg.ui.studio_mode);
        assert!(cfg.ui.studio_portrait_layout);
        assert!(cfg.ui.snap.enabled);
        assert!((cfg.ui.snap.distance_px - 8.5).abs() < 1e-6);
        assert!(!cfg.ui.snap.snap_screen_edges);
        assert!(cfg.ui.snap.snap_sources);
        assert!(!cfg.ui.snap.snap_center);
        assert!(cfg.ui.preview_locked);
        assert!(cfg.ui.docks_locked);
        assert!(!cfg.ui.show_source_icons);
        assert!(!cfg.ui.show_context_bar);
        assert!(cfg.ui.show_status_bar);
        assert!(!cfg.confirm_on_exit);
        assert!(cfg.confirm_stream_start);
        assert!(cfg.confirm_stream_stop);
        assert!(cfg.confirm_record_stop);

        // Passing None/None returns default GlobalConfig.
        assert_eq!(import_global_config(None, None), GlobalConfig::default());
    }

    #[test]
    fn import_profile_simple_mode_service_and_hotkeys() {
        let dir = unique_temp_dir("simple");

        let basic_ini = "\u{feff}[General]\r\n\
            Name=Twitch Main\r\n\
            [Video]\r\n\
            BaseCX=2560\r\n\
            BaseCY=1440\r\n\
            OutputCX=1920\r\n\
            OutputCY=1080\r\n\
            FPSType=0\r\n\
            FPSCommon=59.94\r\n\
            ScaleType=lanczos\r\n\
            ColorFormat=P010\r\n\
            ColorSpace=2100PQ\r\n\
            ColorRange=Full\r\n\
            SdrWhiteLevel=250\r\n\
            HdrNominalPeakLevel=1500\r\n\
            [Audio]\r\n\
            SampleRate=44100\r\n\
            ChannelSetup=5.1\r\n\
            [Output]\r\n\
            Mode=Simple\r\n\
            DelayEnable=true\r\n\
            DelaySec=45\r\n\
            Reconnect=true\r\n\
            RetryDelay=5\r\n\
            MaxRetries=10\r\n\
            LowLatencyEnable=true\r\n\
            [SimpleOutput]\r\n\
            VBitrate=8000\r\n\
            ABitrate=320\r\n\
            StreamEncoder=nvenc_h264\r\n\
            Preset=p5\r\n\
            FilePath=D:/Videos/OBS\r\n\
            RecFormat=mkv\r\n\
            RecFormat2=hybrid_mp4\r\n\
            RecQuality=HQ\r\n\
            RecRB=true\r\n\
            RecRBTime=60\r\n\
            RecRBSize=1024\r\n\
            [Hotkeys]\r\n\
            OBSBasic.StartStreaming={\"bindings\":[{\"key\":\"OBS_KEY_F9\",\"control\":true}]}\r\n\
            OBSBasic.StopStreaming={\"bindings\":[{\"key\":\"OBS_KEY_F9\",\"control\":true,\"shift\":true}]}\r\n\
            ReplayBuffer.Save={\"bindings\":[{\"key\":\"OBS_KEY_NUM0\",\"alt\":true}]}\r\n\
            OBSBasic.Transition={\"bindings\":[{\"key\":\"OBS_KEY_SPACE\"}]}\r\n\
            OBSBasic.Screenshot={\"bindings\":[{\"key\":\"OBS_KEY_F12\",\"command\":true}]}\r\n\
            OBSBasic.Unbound={\"bindings\":[]}\r\n";

        let service_json = r#"{
            "type": "rtmp_common",
            "settings": {
                "service": "Twitch",
                "server": "rtmp://live.twitch.tv/app",
                "key": "live_12345_secret=key",
                "bwtest": false
            }
        }"#;

        fs::write(dir.join("basic.ini"), basic_ini).unwrap();
        fs::write(dir.join("service.json"), service_json).unwrap();

        let imported = import_profile_dir(&dir).expect("import profile");
        assert!(
            imported.warnings.is_empty(),
            "unexpected warnings: {:?}",
            imported.warnings
        );

        let p = &imported.profile;
        assert_eq!(p.name, "Twitch Main");

        assert_eq!(p.video.base_width, 2560);
        assert_eq!(p.video.base_height, 1440);
        assert_eq!(p.video.output_width, 1920);
        assert_eq!(p.video.output_height, 1080);
        assert_eq!(p.video.fps_num, 60_000);
        assert_eq!(p.video.fps_den, 1001);
        assert_eq!(p.video.scale_type, ScaleType::Lanczos);
        assert_eq!(p.video.color_format, ColorFormat::P010);
        assert_eq!(p.video.color_space, ColorSpace::Bt2100Pq);
        assert_eq!(p.video.color_range, ColorRange::Full);
        assert!((p.video.sdr_white_level - 250.0).abs() < 1e-6);
        assert!((p.video.hdr_nominal_peak_level - 1500.0).abs() < 1e-6);
        assert!(p.video.validate().is_ok());

        assert_eq!(p.audio.sample_rate, 44_100);
        assert_eq!(p.audio.speakers, SpeakerLayout::Surround5_1);

        assert_eq!(p.output_mode, OutputMode::Simple);
        assert!(p.network.stream_delay_enabled);
        assert_eq!(p.network.stream_delay_secs, 45);
        assert!(p.network.auto_reconnect);
        assert_eq!(p.network.reconnect_retry_delay_secs, 5);
        assert_eq!(p.network.reconnect_max_retries, 10);
        assert!(p.network.low_latency_mode);

        assert_eq!(p.simple_output.video_bitrate_kbps, 8000);
        assert_eq!(p.simple_output.audio_bitrate_kbps, 320);
        assert_eq!(p.simple_output.video_encoder, "nvenc_h264");
        assert_eq!(p.simple_output.encoder_preset, "p5");
        assert_eq!(p.simple_output.recording_path, "D:/Videos/OBS");
        assert_eq!(p.simple_output.recording_format, "hybrid_mp4");
        assert_eq!(p.simple_output.recording_quality, "HQ");
        assert!(p.simple_output.replay_buffer_enabled);
        assert_eq!(p.simple_output.replay_buffer_secs, 60);
        assert_eq!(p.simple_output.replay_buffer_max_mb, 1024);

        assert_eq!(p.stream.service, "Twitch");
        assert_eq!(p.stream.server, "rtmp://live.twitch.tv/app");
        assert_eq!(p.stream.stream_key, "live_12345_secret=key");
        assert_eq!(p.stream.protocol, "RTMP");

        // Hotkeys
        let start_stream = KeyCombination::new(
            "F9",
            KeyModifiers {
                ctrl: true,
                ..KeyModifiers::NONE
            },
        );
        assert_eq!(
            p.hotkeys.match_combo(&start_stream),
            vec![&HotkeyAction::StartStreaming]
        );

        let save_replay = KeyCombination::new(
            "Numpad0",
            KeyModifiers {
                alt: true,
                ..KeyModifiers::NONE
            },
        );
        assert_eq!(
            p.hotkeys.match_combo(&save_replay),
            vec![&HotkeyAction::SaveReplayBuffer]
        );

        let transition = KeyCombination::key_only("Space");
        assert_eq!(
            p.hotkeys.match_combo(&transition),
            vec![&HotkeyAction::TriggerTransition]
        );

        let screenshot = KeyCombination::new(
            "F12",
            KeyModifiers {
                meta: true,
                ..KeyModifiers::NONE
            },
        );
        assert_eq!(
            p.hotkeys.match_combo(&screenshot),
            vec![&HotkeyAction::Custom("OBSBasic.Screenshot".to_owned())]
        );
        assert!(p.hotkeys.get("OBSBasic.Unbound").is_none());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn import_profile_advanced_mode_tracks_encoders_and_whip_service() {
        let dir = unique_temp_dir("advanced");

        let basic_ini = "[General]\n\
            Name=Studio Advanced\n\
            [Video]\n\
            BaseCX=1920\n\
            BaseCY=1080\n\
            FPSType=2\n\
            FPSNum=120000\n\
            FPSDen=1001\n\
            ScaleType=area\n\
            ColorFormat=I444\n\
            ColorSpace=sRGB\n\
            ColorRange=Partial\n\
            [Audio]\n\
            SampleRate=48000\n\
            ChannelSetup=7.1\n\
            [Output]\n\
            Mode=Advanced\n\
            [AdvOut]\n\
            TrackIndex=2\n\
            RecTracks=15\n\
            Track1Bitrate=320\n\
            Track2Bitrate=256\n\
            Track3Bitrate=192\n\
            Track4Bitrate=160\n\
            Track5Bitrate=128\n\
            Track6Bitrate=96\n\
            Track1Name=Stream Mix\n\
            Track2Name=Microphone\n\
            Track3Name=Game Audio\n\
            Track4Name=Discord\n\
            Track5Name=Music\n\
            Track6Name=Alerts\n\
            RecFilePath=E:/Recordings\n\
            RecFormat2=mkv\n\
            RecSplitFileTime=30\n\
            RecSplitFileSize=4096\n\
            ApplyServiceSettings=false\n";

        let service_json = r#"{
            "type": "whip_custom",
            "settings": {
                "server": "https://ingest.example.com/whip",
                "bearer_token": "whip_tok_987",
                "bwtest": true
            }
        }"#;

        let stream_encoder_json = r#"{
            "bitrate": 9500,
            "preset2": "p6",
            "rate_control": "CBR"
        }"#;

        let record_encoder_json = r#"{
            "cqp": 18,
            "preset": "p7"
        }"#;

        fs::write(dir.join("basic.ini"), basic_ini).unwrap();
        fs::write(dir.join("service.json"), service_json).unwrap();
        fs::write(dir.join("streamEncoder.json"), stream_encoder_json).unwrap();
        fs::write(dir.join("recordEncoder.json"), record_encoder_json).unwrap();

        let imported = import_profile_dir(&dir).expect("import advanced profile");
        assert_eq!(imported.warnings.len(), 1);
        assert!(imported.warnings[0].contains("bwtest"));

        let p = &imported.profile;
        assert_eq!(p.output_mode, OutputMode::Advanced);
        assert_eq!(p.video.output_width, 1920);
        assert_eq!(p.video.output_height, 1080);
        assert_eq!(p.video.fps_num, 120_000);
        assert_eq!(p.video.fps_den, 1001);
        assert_eq!(p.video.scale_type, ScaleType::Area);
        assert_eq!(p.video.color_format, ColorFormat::I444);
        assert_eq!(p.video.color_space, ColorSpace::Srgb);
        assert_eq!(p.audio.speakers, SpeakerLayout::Surround7_1);

        assert_eq!(p.advanced_output.stream_track, 2);
        assert_eq!(p.advanced_output.record_tracks_mask, 0b0000_1111);
        assert_eq!(p.advanced_output.track_bitrates, [320, 256, 192, 160, 128, 96]);
        assert_eq!(p.advanced_output.track_names[0], "Stream Mix");
        assert_eq!(p.advanced_output.track_names[1], "Microphone");
        assert_eq!(p.advanced_output.track_names[5], "Alerts");
        assert_eq!(p.advanced_output.record_path, "E:/Recordings");
        assert_eq!(p.advanced_output.record_format, "mkv");
        assert_eq!(p.advanced_output.split_time_secs, Some(1800));
        assert_eq!(p.advanced_output.split_size_mb, Some(4096));

        // Encoder sidecar applied in Advanced mode
        assert_eq!(p.simple_output.video_bitrate_kbps, 9500);
        assert_eq!(p.simple_output.encoder_preset, "p6");

        // WHIP service + ApplyServiceSettings=false
        assert_eq!(p.stream.service, "WHIP");
        assert_eq!(p.stream.server, "https://ingest.example.com/whip");
        assert_eq!(p.stream.stream_key, "whip_tok_987");
        assert_eq!(p.stream.protocol, "WHIP");
        assert!(p.stream.ignore_service_recommendations);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn fps_common_and_integer_and_enum_parsers_cover_all_variants() {
        assert_eq!(parse_common_fps("29.97"), Some((30_000, 1001)));
        assert_eq!(parse_common_fps("59.94"), Some((60_000, 1001)));
        assert_eq!(parse_common_fps("24 NTSC"), Some((24_000, 1001)));
        assert_eq!(parse_common_fps("30"), Some((30, 1)));
        assert_eq!(parse_common_fps("60"), Some((60, 1)));
        assert_eq!(parse_common_fps("120"), Some((120, 1)));
        assert_eq!(parse_common_fps("invalid"), None);

        assert_eq!(parse_scale_type("bilinear"), Some(ScaleType::Bilinear));
        assert_eq!(parse_scale_type("bicubic"), Some(ScaleType::Bicubic));
        assert_eq!(parse_scale_type("lanczos"), Some(ScaleType::Lanczos));
        assert_eq!(parse_scale_type("area"), Some(ScaleType::Area));

        assert_eq!(parse_color_format("NV12"), Some(ColorFormat::Nv12));
        assert_eq!(parse_color_format("I420"), Some(ColorFormat::I420));
        assert_eq!(parse_color_format("I444"), Some(ColorFormat::I444));
        assert_eq!(parse_color_format("RGBA"), Some(ColorFormat::Rgba));
        assert_eq!(parse_color_format("BGRA"), Some(ColorFormat::Bgra));
        assert_eq!(parse_color_format("P010"), Some(ColorFormat::P010));
        assert_eq!(parse_color_format("I010"), Some(ColorFormat::I010));

        assert_eq!(parse_color_space("601"), Some(ColorSpace::Bt601));
        assert_eq!(parse_color_space("709"), Some(ColorSpace::Bt709));
        assert_eq!(parse_color_space("sRGB"), Some(ColorSpace::Srgb));
        assert_eq!(parse_color_space("2100PQ"), Some(ColorSpace::Bt2100Pq));
        assert_eq!(parse_color_space("2100HLG"), Some(ColorSpace::Bt2100Hlg));

        assert_eq!(parse_color_range("Partial"), Some(ColorRange::Partial));
        assert_eq!(parse_color_range("Full"), Some(ColorRange::Full));

        assert_eq!(parse_speaker_layout("Mono"), Some(SpeakerLayout::Mono));
        assert_eq!(parse_speaker_layout("Stereo"), Some(SpeakerLayout::Stereo));
        assert_eq!(parse_speaker_layout("2.1"), Some(SpeakerLayout::Surround2_1));
        assert_eq!(parse_speaker_layout("4.0"), Some(SpeakerLayout::Surround4_0));
        assert_eq!(parse_speaker_layout("4.1"), Some(SpeakerLayout::Surround4_1));
        assert_eq!(parse_speaker_layout("5.1"), Some(SpeakerLayout::Surround5_1));
        assert_eq!(parse_speaker_layout("7.1"), Some(SpeakerLayout::Surround7_1));
    }

    #[test]
    fn warns_gracefully_on_unknown_values_and_corrupt_sidecars() {
        let dir = unique_temp_dir("warnings");
        let basic_ini = "[Video]\n\
            FPSType=1\n\
            FPSInt=144\n\
            ScaleType=magic_upscale\n\
            ColorFormat=UNKNOWN\n\
            ColorSpace=999\n\
            ColorRange=Wide\n\
            [Audio]\n\
            ChannelSetup=9.2\n\
            [Hotkeys]\n\
            OBSBasic.StartRecording={not valid json\n";

        fs::write(dir.join("basic.ini"), basic_ini).unwrap();
        fs::write(dir.join("service.json"), "{corrupt").unwrap();
        fs::write(dir.join("streamEncoder.json"), "{corrupt").unwrap();

        let imported = import_profile_dir(&dir).expect("non-fatal warnings");
        assert_eq!(imported.profile.video.fps_num, 144);
        assert_eq!(imported.profile.video.fps_den, 1);
        assert!(imported.warnings.len() >= 7);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn errors_when_basic_ini_is_missing() {
        let dir = unique_temp_dir("missing_ini");
        let res = import_profile_dir(&dir);
        assert!(matches!(res, Err(MigrateError::NotFound(_))));
        let _ = fs::remove_dir_all(&dir);
    }
}
