//! Clean-room 1:1 importer for legacy OBS Studio scene collection JSON files
//! (`basic/scenes/*.json`).
//!
//! Supports both OBS Studio v1 (pixel coordinates) and v2 (half-canvas-height-normalized
//! relative coordinates centered on the canvas via `pos_rel`, `scale_rel`, and `bounds_rel`),
//! preserving source/scene UUIDs, nested groups, `group_item_backup` deduplication, global audio
//! channels, audio/video filter chains, scene transitions, item show/hide transitions,
//! and third-party plugin source IDs verbatim.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;

use glam::Vec2;
use robs_core::{
    Alignment, BlendMethod, BlendMode, BoundsType, Crop, DeinterlaceMode, FilterId, FilterRecord,
    ItemTransitionRef, MonitoringType, SCENE_COLLECTION_VERSION, ScaleType, Scene, SceneCollection,
    SceneId, SceneItem, SceneItemId, Settings, SourceAudioSettings, SourceCaps, SourceId,
    SourceKind, SourceRecord, Transform2D, TransitionId, TransitionRecord,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::error::MigrateResult;

/// OBS Studio source flag bit for forcing multi-channel audio downmix to mono
/// (`OBS_SOURCE_FLAG_FORCE_MONO = 1 << 1`).
const OBS_SOURCE_FLAG_FORCE_MONO: u64 = 1 << 1;

/// Top-level global audio channel keys stored in legacy OBS Studio scene collections.
const OBS_GLOBAL_AUDIO_CHANNELS: [&str; 6] = [
    "DesktopAudioDevice1",
    "DesktopAudioDevice2",
    "AuxAudioDevice1",
    "AuxAudioDevice2",
    "AuxAudioDevice3",
    "AuxAudioDevice4",
];

/// Summary statistics and non-fatal diagnostics produced while importing a legacy
/// OBS Studio scene collection.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CollectionImportStats {
    /// Total number of scenes imported into the collection.
    pub scenes_imported: usize,
    /// Total number of non-scene, non-group sources imported (including global audio channels).
    pub sources_imported: usize,
    /// Total number of logical source groups imported.
    pub groups_imported: usize,
    /// Total number of audio and video filters imported across all sources and groups.
    pub filters_imported: usize,
    /// Total number of scene transition presets imported.
    pub transitions_imported: usize,
    /// Original OBS source type IDs for unrecognized third-party plugins preserved verbatim.
    pub unmapped_plugin_sources: Vec<String>,
    /// Non-fatal diagnostic warnings encountered during migration.
    pub warnings: Vec<String>,
}

/// Result returned by [`import_scene_collection_json`] and [`import_scene_collection_file`].
#[derive(Clone, Debug, PartialEq)]
pub struct CollectionImportResult {
    /// Converted ROBS [`SceneCollection`].
    pub collection: SceneCollection,
    /// Counts, unmapped plugin source identifiers, and non-fatal warnings.
    pub stats: CollectionImportStats,
}

/// Maps a legacy OBS Studio source `id` or `versioned_id` to its native ROBS type
/// identifier, default [`SourceCaps`], and a boolean indicating whether the source
/// mapped to a native ROBS type (`true`) or is an unrecognized third-party plugin (`false`).
///
/// When `false` is returned, callers should preserve the original `obs_id` verbatim on
/// [`SourceRecord::type_id`] so third-party plugin configurations survive migration lossless.
#[must_use]
pub fn map_obs_source_type(obs_id: &str) -> (&'static str, SourceCaps, bool) {
    match obs_id {
        "color_source" | "color_source_v2" | "color_source_v3" => {
            ("color_source", SourceCaps::VIDEO | SourceCaps::CUSTOM_DRAW, true)
        }
        "image_source" => ("image_source", SourceCaps::VIDEO | SourceCaps::SRGB, true),
        "slideshow" | "slideshow_v2" => (
            "slideshow",
            SourceCaps::VIDEO | SourceCaps::CUSTOM_DRAW | SourceCaps::CONTROLLABLE_MEDIA,
            true,
        ),
        id if id.starts_with("text_gdiplus")
            || id.starts_with("text_ft2_source")
            || id.starts_with("text_pango_source") =>
        {
            ("text_source", SourceCaps::VIDEO | SourceCaps::CUSTOM_DRAW, true)
        }
        "ffmpeg_source" | "vlc_source" => (
            "media_source",
            SourceCaps::ASYNC_VIDEO
                | SourceCaps::AUDIO
                | SourceCaps::CONTROLLABLE_MEDIA
                | SourceCaps::DO_NOT_DUPLICATE,
            true,
        ),
        "monitor_capture"
        | "xshm_input"
        | "pipewire-screen-capture-source"
        | "screen_capture"
        | "display_capture" => (
            "display_capture",
            SourceCaps::VIDEO | SourceCaps::CUSTOM_DRAW | SourceCaps::DO_NOT_DUPLICATE,
            true,
        ),
        "window_capture" | "xcomposite_input" | "pipewire-window-capture-source" => (
            "window_capture",
            SourceCaps::VIDEO | SourceCaps::CUSTOM_DRAW | SourceCaps::DO_NOT_DUPLICATE,
            true,
        ),
        "game_capture" => (
            "game_capture",
            SourceCaps::VIDEO | SourceCaps::CUSTOM_DRAW | SourceCaps::DO_NOT_DUPLICATE,
            true,
        ),
        id if id == "dshow_input" || id == "v4l2_input" || id.starts_with("av_capture_input") => (
            "camera_capture",
            SourceCaps::ASYNC_VIDEO | SourceCaps::AUDIO | SourceCaps::DO_NOT_DUPLICATE,
            true,
        ),
        "wasapi_input_capture"
        | "pulse_input_capture"
        | "coreaudio_input_capture"
        | "alsa_input_capture" => (
            "audio_input_capture",
            SourceCaps::AUDIO | SourceCaps::DO_NOT_DUPLICATE,
            true,
        ),
        "wasapi_output_capture" | "pulse_output_capture" | "coreaudio_output_capture" => (
            "audio_output_capture",
            SourceCaps::AUDIO | SourceCaps::DO_NOT_DUPLICATE,
            true,
        ),
        "wasapi_process_output_capture" | "sck_audio_capture" => (
            "process_audio_capture",
            SourceCaps::AUDIO | SourceCaps::DO_NOT_DUPLICATE,
            true,
        ),
        "browser_source" => (
            "browser_source",
            SourceCaps::VIDEO
                | SourceCaps::AUDIO
                | SourceCaps::CUSTOM_DRAW
                | SourceCaps::INTERACTION
                | SourceCaps::DO_NOT_DUPLICATE,
            true,
        ),
        "scene" => (
            "scene",
            SourceCaps::VIDEO | SourceCaps::COMPOSITE | SourceCaps::CUSTOM_DRAW,
            true,
        ),
        "group" => (
            "group",
            SourceCaps::VIDEO | SourceCaps::COMPOSITE | SourceCaps::CUSTOM_DRAW,
            true,
        ),
        _ => ("unknown_plugin", SourceCaps::empty(), false),
    }
}

/// Maps a legacy OBS Studio filter `id` or `versioned_id` to `(mapped_type_id, is_audio)`.
///
/// Built-in OBS audio DSP filters return `is_audio = true`, built-in video/effect filters
/// return `is_audio = false`, and unrecognized third-party filters return
/// `("unknown_filter", false)` so callers can preserve the original ID verbatim.
#[must_use]
pub fn map_obs_filter_type(obs_id: &str) -> (&'static str, bool) {
    match obs_id {
        // Built-in OBS audio filters
        "gain_filter" => ("gain_filter", true),
        "noise_gate_filter" => ("noise_gate_filter", true),
        "noise_suppress_filter" | "noise_suppress_filter_v2" => ("noise_suppress_filter", true),
        "compressor_filter" => ("compressor_filter", true),
        "limiter_filter" => ("limiter_filter", true),
        "expander_filter" => ("expander_filter", true),
        "invert_polarity_filter" => ("invert_polarity_filter", true),
        "upward_compressor_filter" => ("upward_compressor_filter", true),
        "basic_eq_filter" | "3band_eq_filter" | "eq_3band_filter" => ("basic_eq_filter", true),
        "vst_filter" => ("vst_filter", true),

        // Built-in OBS video / effect filters
        "chroma_key_filter" | "chroma_key_filter_v2" => ("chroma_key_filter", false),
        "color_key_filter" | "color_key_filter_v2" => ("color_key_filter", false),
        "luma_key_filter" | "luma_key_filter_v2" => ("luma_key_filter", false),
        "color_filter" | "color_filter_v2" => ("color_filter", false),
        "clut_filter" | "color_grade_filter" => ("clut_filter", false),
        "crop_filter" => ("crop_filter", false),
        "sharpness_filter" | "sharpness_filter_v2" => ("sharpness_filter", false),
        "scroll_filter" => ("scroll_filter", false),
        "mask_filter" | "mask_filter_v2" => ("mask_filter", false),
        "hdr_tonemap_filter" => ("hdr_tonemap_filter", false),
        "gpu_delay" => ("gpu_delay", false),
        "scale_filter" => ("scale_filter", false),
        "async_delay_filter" => ("async_delay_filter", false),

        _ => ("unknown_filter", false),
    }
}

/// Maps a legacy OBS Studio transition `id` or `versioned_id` to its canonical ROBS
/// transition type identifier.
///
/// Unrecognized transition identifiers fall back safely to `"fade_transition"`.
#[must_use]
pub fn map_obs_transition_type(obs_id: &str) -> &'static str {
    match obs_id {
        "cut_transition" | "cut" => "cut_transition",
        "fade_transition" | "fade" => "fade_transition",
        "swipe_transition" | "swipe" => "swipe_transition",
        "slide_transition" | "slide" => "slide_transition",
        "fade_to_color_transition" | "fade_to_color" => "fade_to_color_transition",
        "wipe_transition" | "luma_wipe_transition" | "luma_wipe" => "wipe_transition",
        "obs_stinger_transition" | "stinger_transition" | "stinger" => "obs_stinger_transition",
        _ => "fade_transition",
    }
}

/// Returns `true` if `obs_id` is a natively recognized OBS transition identifier.
fn is_known_transition_type(obs_id: &str) -> bool {
    matches!(
        obs_id,
        "cut_transition"
            | "cut"
            | "fade_transition"
            | "fade"
            | "swipe_transition"
            | "swipe"
            | "slide_transition"
            | "slide"
            | "fade_to_color_transition"
            | "fade_to_color"
            | "wipe_transition"
            | "luma_wipe_transition"
            | "luma_wipe"
            | "obs_stinger_transition"
            | "stinger_transition"
            | "stinger"
    )
}

/// Imports a legacy OBS Studio scene collection JSON file from disk.
///
/// If the JSON document omits a top-level `"name"`, the file stem is used as a fallback.
///
/// # Errors
///
/// Returns an error if the file cannot be read, contains invalid JSON, or does not have
/// a JSON object as its root value.
pub fn import_scene_collection_file(path: &Path) -> MigrateResult<CollectionImportResult> {
    let raw = fs::read_to_string(path)?;
    let trimmed = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
    let value: Value = serde_json::from_str(trimmed)?;
    let mut result = import_scene_collection_json(&value)?;

    if result.collection.name.trim().is_empty() || result.collection.name == "Untitled" {
        if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
            if !stem.trim().is_empty() && value.get("name").and_then(Value::as_str).is_none() {
                result.collection.name = stem.to_owned();
            }
        }
    }

    Ok(result)
}

/// Imports a parsed legacy OBS Studio scene collection JSON document into a ROBS
/// [`SceneCollection`] with full import diagnostics.
///
/// Supports both OBS v1 pixel-space items (`pos`, `scale`, `bounds`) and OBS v2
/// resolution-independent relative items (`pos_rel`, `scale_rel`, `bounds_rel`, `scale_ref`).
///
/// # Errors
///
/// Returns a JSON error if the root value is not a JSON object.
pub fn import_scene_collection_json(json: &Value) -> MigrateResult<CollectionImportResult> {
    let root: Map<String, Value> = serde_json::from_value(json.clone())?;
    let mut stats = CollectionImportStats::default();

    let obs_version = root.get("version").and_then(Value::as_u64).unwrap_or(1) as u32;
    let name = root
        .get("name")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("Untitled")
        .to_owned();

    let (canvas_w, canvas_h) = parse_resolution(&root);
    let canvas_size = Vec2::new(canvas_w as f32, canvas_h as f32);

    let mut modules = root
        .get("modules")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    // Preserve additional OBS 32 collection-level metadata inside `modules` when present
    // so nothing in the source scene collection is silently discarded.
    if let Some(vcam) = root.get("virtual-camera").filter(|v| !v.is_null()) {
        modules
            .entry("virtual-camera".to_owned())
            .or_insert_with(|| vcam.clone());
    }
    if let Some(qt) = root
        .get("quick_transitions")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
    {
        modules
            .entry("quick_transitions".to_owned())
            .or_insert_with(|| Value::Array(qt.clone()));
    }
    if let Some(proj) = root
        .get("saved_projectors")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
    {
        modules
            .entry("saved_projectors".to_owned())
            .or_insert_with(|| Value::Array(proj.clone()));
    }
    if let Some(canvases) = root
        .get("canvases")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
    {
        modules
            .entry("canvases".to_owned())
            .or_insert_with(|| Value::Array(canvases.clone()));
    }

    let mut collection = SceneCollection {
        version: SCENE_COLLECTION_VERSION,
        name,
        resolution: (canvas_w, canvas_h),
        scenes: Vec::new(),
        sources: Vec::new(),
        transitions: Vec::new(),
        current_scene: None,
        current_preview_scene: None,
        current_transition: None,
        transition_duration_ms: root
            .get("transition_duration")
            .and_then(Value::as_u64)
            .map(|v| v as u32)
            .unwrap_or(300),
        modules,
    };

    // Lookup tables for resolving scene items and cross-references.
    let mut source_by_uuid: HashMap<Uuid, SourceId> = HashMap::new();
    let mut source_by_name: HashMap<String, SourceId> = HashMap::new();
    let mut seen_source_uuids: HashSet<Uuid> = HashSet::new();
    let mut seen_group_keys: HashSet<String> = HashSet::new();

    // Pass 1: Global audio channels (DesktopAudioDevice1..2, AuxAudioDevice1..4).
    for channel_key in OBS_GLOBAL_AUDIO_CHANNELS {
        if let Some(obj) = root.get(channel_key).and_then(Value::as_object) {
            let mut record = parse_source_record(obj, SourceKind::Input, &mut stats);
            record.settings.set_str("obs_global_channel", channel_key);
            let uuid = record.id.as_uuid();
            if seen_source_uuids.insert(uuid) {
                source_by_uuid.insert(uuid, record.id);
                if !record.name.is_empty() {
                    source_by_name.insert(record.name.clone(), record.id);
                }
                collection.sources.push(record);
                stats.sources_imported += 1;
            }
        }
    }

    // Pass 2: Partition top-level `sources` array into regular inputs, scenes, and groups.
    let mut raw_scenes: Vec<&Map<String, Value>> = Vec::new();
    let mut raw_groups: Vec<&Map<String, Value>> = Vec::new();

    if let Some(sources_arr) = root.get("sources").and_then(Value::as_array) {
        for entry in sources_arr {
            let Some(obj) = entry.as_object() else {
                stats
                    .warnings
                    .push("skipped non-object entry in top-level 'sources' array".to_owned());
                continue;
            };

            let raw_id = extract_obs_type_id(obj);
            match raw_id {
                "scene" => raw_scenes.push(obj),
                "group" => {
                    let key = group_dedup_key(obj);
                    if seen_group_keys.insert(key) {
                        raw_groups.push(obj);
                    }
                }
                _ => {
                    let record = parse_source_record(obj, SourceKind::Input, &mut stats);
                    let uuid = record.id.as_uuid();
                    if seen_source_uuids.insert(uuid) {
                        source_by_uuid.insert(uuid, record.id);
                        if !record.name.is_empty() {
                            source_by_name.insert(record.name.clone(), record.id);
                        }
                        collection.sources.push(record);
                        stats.sources_imported += 1;
                    }
                }
            }
        }
    }

    // Pass 3: Collect top-level `groups` array (deduplicating against any group found in `sources`).
    if let Some(groups_arr) = root.get("groups").and_then(Value::as_array) {
        for entry in groups_arr {
            let Some(obj) = entry.as_object() else {
                stats
                    .warnings
                    .push("skipped non-object entry in top-level 'groups' array".to_owned());
                continue;
            };
            let key = group_dedup_key(obj);
            if seen_group_keys.insert(key) {
                raw_groups.push(obj);
            }
        }
    }

    // Pass 4: Pre-register all group SourceRecords and scene IDs so forward references
    // (including nested scenes and group references) resolve cleanly.
    let mut parsed_groups: Vec<(SourceId, &Map<String, Value>)> =
        Vec::with_capacity(raw_groups.len());
    for group_obj in &raw_groups {
        let record = parse_source_record(group_obj, SourceKind::Group, &mut stats);
        let group_source_id = record.id;
        let uuid = group_source_id.as_uuid();
        seen_source_uuids.insert(uuid);
        source_by_uuid.insert(uuid, group_source_id);
        if !record.name.is_empty() {
            source_by_name.insert(record.name.clone(), group_source_id);
        }
        collection.sources.push(record);
        stats.groups_imported += 1;
        parsed_groups.push((group_source_id, *group_obj));
    }

    let mut scene_entries: Vec<(SceneId, &Map<String, Value>)> =
        Vec::with_capacity(raw_scenes.len());
    let mut scene_id_by_name: HashMap<String, SceneId> = HashMap::new();
    let mut scene_source_ids: HashSet<SourceId> = HashSet::with_capacity(raw_scenes.len());
    for scene_obj in &raw_scenes {
        let scene_name = scene_obj
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("Scene")
            .to_owned();
        let uuid = parse_or_generate_uuid(scene_obj.get("uuid"), &scene_name, &mut stats);
        let scene_id = SceneId::from_uuid(uuid);
        let nested_source_id = SourceId::from_uuid(uuid);

        scene_id_by_name.insert(scene_name.clone(), scene_id);
        scene_source_ids.insert(nested_source_id);
        source_by_uuid.entry(uuid).or_insert(nested_source_id);
        source_by_name.entry(scene_name).or_insert(nested_source_id);
        scene_entries.push((scene_id, *scene_obj));
    }

    // Pass 5: Parse child items for every group.
    let mut group_items_by_source_id: HashMap<SourceId, Vec<SceneItem>> = HashMap::new();
    let empty_group_map: HashMap<SourceId, Vec<SceneItem>> = HashMap::new();
    for (group_source_id, group_obj) in &parsed_groups {
        let mut next_item_id = group_obj
            .get("settings")
            .and_then(|s| s.get("id_counter"))
            .and_then(Value::as_u64)
            .map(|c| c.saturating_add(1))
            .unwrap_or(1);

        let items = parse_items_array(
            group_obj
                .get("settings")
                .and_then(|s| s.get("items"))
                .and_then(Value::as_array),
            obs_version,
            canvas_size,
            true,
            &mut next_item_id,
            &source_by_uuid,
            &source_by_name,
            &scene_source_ids,
            &empty_group_map,
            &mut stats,
        );
        group_items_by_source_id.insert(*group_source_id, items);
    }

    // Pass 6: Parse scene transitions and resolve `current_transition`.
    let mut transition_id_by_name: HashMap<String, TransitionId> = HashMap::new();
    if let Some(transitions_arr) = root.get("transitions").and_then(Value::as_array) {
        for entry in transitions_arr {
            let Some(obj) = entry.as_object() else {
                stats
                    .warnings
                    .push("skipped non-object entry in 'transitions' array".to_owned());
                continue;
            };
            let record = parse_transition_record(obj, &mut stats);
            transition_id_by_name.insert(record.name.clone(), record.id);
            collection.transitions.push(record);
            stats.transitions_imported += 1;
        }
    }

    if let Some(cur_tr_name) = root
        .get("current_transition")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        if let Some(&tr_id) = transition_id_by_name.get(cur_tr_name) {
            collection.current_transition = Some(tr_id);
        } else {
            // OBS often omits built-in default transitions ("Cut", "Fade") from the
            // `transitions` array; synthesize the referenced transition preset so
            // `current_transition` always points to a valid record.
            let synthesized = synthesize_default_transition(cur_tr_name);
            let tr_id = synthesized.id;
            transition_id_by_name.insert(synthesized.name.clone(), tr_id);
            collection.transitions.push(synthesized);
            stats.transitions_imported += 1;
            collection.current_transition = Some(tr_id);
        }
    } else if let Some(first) = collection.transitions.first() {
        collection.current_transition = Some(first.id);
    }

    // Pass 7: Build all Scene instances with items and nested group children.
    for (scene_id, scene_obj) in scene_entries {
        let scene_name = scene_obj
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("Scene")
            .to_owned();

        let settings_obj = scene_obj.get("settings").and_then(Value::as_object);
        let custom_size = settings_obj.and_then(|s| {
            let enabled = s
                .get("custom_size")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if enabled {
                let cx = s.get("cx").and_then(Value::as_u64).unwrap_or(0) as u32;
                let cy = s.get("cy").and_then(Value::as_u64).unwrap_or(0) as u32;
                (cx > 0 && cy > 0).then_some((cx, cy))
            } else {
                None
            }
        });

        let scene_canvas_size = custom_size
            .map(|(w, h)| Vec2::new(w as f32, h as f32))
            .unwrap_or(canvas_size);

        let mut next_item_id = settings_obj
            .and_then(|s| s.get("id_counter"))
            .and_then(Value::as_u64)
            .map(|c| c.saturating_add(1))
            .unwrap_or(1);

        let items = parse_items_array(
            settings_obj.and_then(|s| s.get("items")).and_then(Value::as_array),
            obs_version,
            scene_canvas_size,
            false,
            &mut next_item_id,
            &source_by_uuid,
            &source_by_name,
            &scene_source_ids,
            &group_items_by_source_id,
            &mut stats,
        );

        let max_used_id = max_scene_item_id(&items);
        if next_item_id <= max_used_id {
            next_item_id = max_used_id.saturating_add(1);
        }

        let transition_override = parse_scene_transition_override(
            scene_obj,
            &transition_id_by_name,
            collection.transition_duration_ms,
        );

        collection.scenes.push(Scene {
            id: scene_id,
            name: scene_name,
            is_group: false,
            custom_size,
            next_item_id,
            items,
            transition_override,
        });
        stats.scenes_imported += 1;
    }

    // Pass 8: Apply `scene_order` ordering while preserving any unlisted scenes at the end.
    if let Some(order_arr) = root.get("scene_order").and_then(Value::as_array) {
        let mut order_rank: HashMap<String, usize> = HashMap::new();
        for (idx, entry) in order_arr.iter().enumerate() {
            if let Some(scene_name) = entry.get("name").and_then(Value::as_str) {
                order_rank.entry(scene_name.to_owned()).or_insert(idx);
            }
        }
        if !order_rank.is_empty() {
            let fallback = order_rank.len();
            collection
                .scenes
                .sort_by_key(|s| order_rank.get(&s.name).copied().unwrap_or(fallback));
        }
    }

    // Pass 9: Resolve `current_scene` (Program) and `current_preview_scene` (Studio Mode Preview).
    let program_name = root
        .get("current_program_scene")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty());
    let current_name = root
        .get("current_scene")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty());

    match (program_name, current_name) {
        (Some(prog), Some(prev)) => {
            collection.current_scene = scene_id_by_name
                .get(prog)
                .copied()
                .or_else(|| scene_id_by_name.get(prev).copied());
            collection.current_preview_scene = scene_id_by_name.get(prev).copied();
        }
        (Some(prog), None) => {
            collection.current_scene = scene_id_by_name.get(prog).copied();
        }
        (None, Some(cur)) => {
            collection.current_scene = scene_id_by_name.get(cur).copied();
        }
        (None, None) => {}
    }

    if collection.current_scene.is_none() {
        collection.current_scene = collection.scenes.first().map(|s| s.id);
    }

    Ok(CollectionImportResult { collection, stats })
}

/// Extracts the base canvas resolution `(width, height)` from a scene collection root object,
/// falling back to `migration_resolution` and finally `(1920, 1080)` if omitted or invalid.
fn parse_resolution(root: &Map<String, Value>) -> (u32, u32) {
    let res = root
        .get("resolution")
        .and_then(Value::as_object)
        .or_else(|| root.get("migration_resolution").and_then(Value::as_object));
    let Some(res) = res else {
        return (1920, 1080);
    };
    let w = read_f32_field(res, "x").map(|v| v.round() as u32).unwrap_or(1920);
    let h = read_f32_field(res, "y").map(|v| v.round() as u32).unwrap_or(1080);
    if w > 0 && h > 0 {
        (w, h)
    } else {
        (1920, 1080)
    }
}

/// Builds a deduplication key for group entries that may appear in both `sources` and `groups`.
fn group_dedup_key(obj: &Map<String, Value>) -> String {
    if let Some(uuid) = obj
        .get("uuid")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        format!("uuid:{}", uuid.to_ascii_lowercase())
    } else {
        let name = obj.get("name").and_then(Value::as_str).unwrap_or("");
        format!("name:{name}")
    }
}

/// Extracts the primary OBS source type identifier (`id` preferred for canonical checks,
/// falling back to `versioned_id`).
fn extract_obs_type_id(obj: &Map<String, Value>) -> &str {
    obj.get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            obj.get("versioned_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("")
}

/// Resolves an OBS source object's `id` and `versioned_id` via [`map_obs_source_type`].
///
/// Checks `versioned_id` first and falls back to `id`; if neither matches a built-in ROBS
/// source type, preserves the original identifier verbatim and records it in
/// `stats.unmapped_plugin_sources`.
fn resolve_source_type(
    obj: &Map<String, Value>,
    stats: &mut CollectionImportStats,
) -> (String, SourceCaps) {
    let versioned_id = obj
        .get("versioned_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let base_id = obj
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());

    if let Some(vid) = versioned_id {
        let (mapped, caps, is_native) = map_obs_source_type(vid);
        if is_native {
            return (mapped.to_owned(), caps);
        }
    }
    if let Some(bid) = base_id {
        let (mapped, caps, is_native) = map_obs_source_type(bid);
        if is_native {
            return (mapped.to_owned(), caps);
        }
    }

    let raw = base_id.or(versioned_id).unwrap_or("unknown_plugin");
    if !stats.unmapped_plugin_sources.iter().any(|s| s == raw) {
        stats.unmapped_plugin_sources.push(raw.to_owned());
    }
    (raw.to_owned(), SourceCaps::empty())
}

/// Parses an optional JSON UUID string into a [`Uuid`], generating a fresh v4 UUID on absence
/// or parse error (recording a warning when a malformed UUID string is encountered).
fn parse_or_generate_uuid(
    value: Option<&Value>,
    context_name: &str,
    stats: &mut CollectionImportStats,
) -> Uuid {
    match value.and_then(Value::as_str) {
        Some(raw) if !raw.trim().is_empty() => match Uuid::parse_str(raw.trim()) {
            Ok(uuid) => uuid,
            Err(_) => {
                stats.warnings.push(format!(
                    "invalid UUID '{raw}' on '{context_name}'; generated fresh UUID"
                ));
                Uuid::new_v4()
            }
        },
        _ => Uuid::new_v4(),
    }
}

/// Converts an OBS Studio source (or group or global audio channel) JSON object into a
/// ROBS [`SourceRecord`], including audio settings, deinterlace mode, and attached filters.
fn parse_source_record(
    obj: &Map<String, Value>,
    kind: SourceKind,
    stats: &mut CollectionImportStats,
) -> SourceRecord {
    let name = obj
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let uuid = parse_or_generate_uuid(obj.get("uuid"), &name, stats);
    let (type_id, mut caps) = if kind == SourceKind::Group {
        let (mapped, caps, _) = map_obs_source_type("group");
        (mapped.to_owned(), caps)
    } else {
        resolve_source_type(obj, stats)
    };

    let settings = obj
        .get("settings")
        .cloned()
        .map(Settings::from_json)
        .unwrap_or_default();

    // OBS 32 Game Capture supports optional per-application audio capture when
    // `settings.capture_audio` is enabled; expose `SourceCaps::AUDIO` so the
    // migrated source appears in the Audio Mixer just like in OBS Studio.
    if type_id == "game_capture" && settings.get_bool("capture_audio") {
        caps |= SourceCaps::AUDIO;
    }

    // OBS 32 Browser Source only exposes mixer audio when "Control audio via OBS"
    // (`settings.reroute_audio`) is enabled; remove `SourceCaps::AUDIO` otherwise.
    if type_id == "browser_source" {
        if settings.get_bool("reroute_audio") {
            caps |= SourceCaps::AUDIO;
        } else {
            caps.remove(SourceCaps::AUDIO);
        }
    }

    let width = obj
        .get("width")
        .and_then(Value::as_u64)
        .or_else(|| {
            if kind == SourceKind::Input {
                obj.get("settings")
                    .and_then(|s| s.get("width"))
                    .and_then(Value::as_u64)
            } else {
                None
            }
        })
        .unwrap_or(0) as u32;

    let height = obj
        .get("height")
        .and_then(Value::as_u64)
        .or_else(|| {
            if kind == SourceKind::Input {
                obj.get("settings")
                    .and_then(|s| s.get("height"))
                    .and_then(Value::as_u64)
            } else {
                None
            }
        })
        .unwrap_or(0) as u32;

    let enabled = obj.get("enabled").and_then(Value::as_bool).unwrap_or(true);
    let deinterlace = parse_deinterlace_mode(obj.get("deinterlace_mode"));
    let audio = parse_source_audio_settings(obj);

    let mut filters = Vec::new();
    if let Some(filters_arr) = obj.get("filters").and_then(Value::as_array) {
        for filter_val in filters_arr {
            let Some(filter_obj) = filter_val.as_object() else {
                stats.warnings.push(format!(
                    "skipped non-object filter entry on source '{name}'"
                ));
                continue;
            };
            filters.push(parse_filter_record(filter_obj, stats));
            stats.filters_imported += 1;
        }
    }

    SourceRecord {
        id: SourceId::from_uuid(uuid),
        type_id,
        name,
        kind,
        caps,
        width,
        height,
        enabled,
        deinterlace,
        settings,
        audio,
        filters,
    }
}

/// Parses OBS Studio audio routing, volume, sync offset, flags, monitoring, and push-to-mute/talk
/// fields from a source JSON object into [`SourceAudioSettings`].
fn parse_source_audio_settings(obj: &Map<String, Value>) -> SourceAudioSettings {
    let mut audio = SourceAudioSettings::default();

    if let Some(vol) = read_f32_field(obj, "volume") {
        audio.volume = vol.max(0.0);
    }
    if let Some(muted) = obj.get("muted").and_then(Value::as_bool) {
        audio.muted = muted;
    }
    if let Some(bal) = read_f32_field(obj, "balance") {
        audio.balance = bal.clamp(0.0, 1.0);
    }
    if let Some(flags) = obj.get("flags").and_then(Value::as_u64) {
        audio.force_mono = (flags & OBS_SOURCE_FLAG_FORCE_MONO) != 0;
    }
    if let Some(sync_ns) = obj.get("sync").and_then(Value::as_i64) {
        audio.sync_offset_ms = sync_ns / 1_000_000;
    }
    if let Some(mixers) = obj.get("mixers").and_then(Value::as_u64) {
        audio.mixers_mask = (mixers as u8) & 0b0011_1111;
    }

    if let Some(mon_val) = obj.get("monitoring_type") {
        audio.monitoring = parse_monitoring_type(mon_val);
    } else if obj
        .get("monitoring_enabled")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        audio.monitoring = MonitoringType::MonitorOnly;
    }

    if let Some(ptm) = obj.get("push-to-mute").and_then(Value::as_bool) {
        audio.push_to_mute = ptm;
    }
    if let Some(delay) = obj.get("push-to-mute-delay").and_then(Value::as_u64) {
        audio.push_to_mute_delay_ms = delay as u32;
    }
    if let Some(ptt) = obj.get("push-to-talk").and_then(Value::as_bool) {
        audio.push_to_talk = ptt;
    }
    if let Some(delay) = obj.get("push-to-talk-delay").and_then(Value::as_u64) {
        audio.push_to_talk_delay_ms = delay as u32;
    }
    let priv_settings = obj.get("private_settings").and_then(Value::as_object);
    let read_mixer_bool = |key: &str| -> Option<bool> {
        priv_settings
            .and_then(|p| p.get(key))
            .and_then(Value::as_bool)
            .or_else(|| obj.get(key).and_then(Value::as_bool))
    };

    if let Some(hidden) = read_mixer_bool("mixer_hidden").or_else(|| read_mixer_bool("hidden")) {
        audio.hidden_in_mixer = hidden;
    }
    if let Some(pinned) = read_mixer_bool("mixer_pinned") {
        audio.pinned_in_mixer = pinned;
    }
    if let Some(locked) = read_mixer_bool("volume_locked") {
        audio.volume_locked = locked;
    }

    audio
}

/// Parses an OBS Studio filter object into a [`FilterRecord`].
fn parse_filter_record(
    obj: &Map<String, Value>,
    stats: &mut CollectionImportStats,
) -> FilterRecord {
    let name = obj
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("Filter")
        .to_owned();
    let uuid = parse_or_generate_uuid(obj.get("uuid"), &name, stats);

    let versioned_id = obj
        .get("versioned_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let base_id = obj
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());

    let (type_id, is_audio) = {
        let first = versioned_id.map(map_obs_filter_type);
        let second = base_id.map(map_obs_filter_type);
        match (first, second) {
            (Some((mapped, audio)), _) if mapped != "unknown_filter" => (mapped.to_owned(), audio),
            (_, Some((mapped, audio))) if mapped != "unknown_filter" => (mapped.to_owned(), audio),
            _ => {
                let raw = base_id.or(versioned_id).unwrap_or("unknown_filter");
                (raw.to_owned(), false)
            }
        }
    };

    let enabled = obj.get("enabled").and_then(Value::as_bool).unwrap_or(true);
    let settings = obj
        .get("settings")
        .cloned()
        .map(Settings::from_json)
        .unwrap_or_default();

    FilterRecord {
        id: FilterId::from_uuid(uuid),
        type_id,
        name,
        enabled,
        is_audio,
        settings,
    }
}

/// Parses an OBS Studio transition object into a [`TransitionRecord`].
fn parse_transition_record(
    obj: &Map<String, Value>,
    stats: &mut CollectionImportStats,
) -> TransitionRecord {
    let name = obj
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("Transition")
        .to_owned();
    let uuid = parse_or_generate_uuid(obj.get("uuid"), &name, stats);

    let raw_id = extract_obs_type_id(obj);
    let mapped = map_obs_transition_type(raw_id);
    if !raw_id.is_empty() && !is_known_transition_type(raw_id) {
        stats.warnings.push(format!(
            "unrecognized transition type '{raw_id}' on '{name}'; fell back to '{mapped}'"
        ));
    }

    let fixed_duration_ms = if mapped == "cut_transition" {
        Some(0)
    } else {
        obj.get("fixed_duration_ms")
            .and_then(Value::as_u64)
            .map(|v| v as u32)
    };

    let settings = obj
        .get("settings")
        .cloned()
        .map(Settings::from_json)
        .unwrap_or_default();

    TransitionRecord {
        id: TransitionId::from_uuid(uuid),
        type_id: mapped.to_owned(),
        name,
        fixed_duration_ms,
        settings,
    }
}

/// Synthesizes a built-in [`TransitionRecord`] when `current_transition` references a default
/// OBS transition (such as `"Cut"` or `"Fade"`) omitted from the JSON `transitions` array.
fn synthesize_default_transition(name: &str) -> TransitionRecord {
    let lower = name.trim().to_ascii_lowercase();
    let (type_id, fixed_duration_ms) = if lower == "cut" || lower == "cut_transition" {
        ("cut_transition", Some(0))
    } else if lower.contains("swipe") {
        ("swipe_transition", None)
    } else if lower.contains("slide") {
        ("slide_transition", None)
    } else if lower.contains("color") {
        ("fade_to_color_transition", None)
    } else if lower.contains("wipe") || lower.contains("luma") {
        ("wipe_transition", None)
    } else if lower.contains("stinger") {
        ("obs_stinger_transition", None)
    } else {
        ("fade_transition", None)
    };
    TransitionRecord::new(type_id, name, fixed_duration_ms)
}

/// Parses an optional per-scene transition override from a scene JSON object.
fn parse_scene_transition_override(
    scene_obj: &Map<String, Value>,
    transition_id_by_name: &HashMap<String, TransitionId>,
    default_duration_ms: u32,
) -> Option<(TransitionId, u32)> {
    let priv_settings = scene_obj
        .get("private_settings")
        .and_then(Value::as_object)
        .or_else(|| scene_obj.get("settings").and_then(Value::as_object))?;

    let tr_name = priv_settings
        .get("transition")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())?;
    let tr_id = *transition_id_by_name.get(tr_name)?;
    let duration_ms = priv_settings
        .get("transition_duration")
        .and_then(Value::as_u64)
        .map(|v| v as u32)
        .unwrap_or(default_duration_ms);
    Some((tr_id, duration_ms))
}

/// Parses a scene or group `settings.items` array into ordered ROBS [`SceneItem`]s.
///
/// Automatically skips legacy `group_item_backup == true` shadow entries (matching OBS
/// Studio behavior) and attaches child items to group entries.
#[allow(clippy::too_many_arguments)]
fn parse_items_array(
    items_arr: Option<&Vec<Value>>,
    obs_version: u32,
    canvas_size: Vec2,
    in_group: bool,
    next_item_id: &mut u64,
    source_by_uuid: &HashMap<Uuid, SourceId>,
    source_by_name: &HashMap<String, SourceId>,
    scene_source_ids: &HashSet<SourceId>,
    group_items_by_source_id: &HashMap<SourceId, Vec<SceneItem>>,
    stats: &mut CollectionImportStats,
) -> Vec<SceneItem> {
    let Some(items_arr) = items_arr else {
        return Vec::new();
    };

    let mut out = Vec::with_capacity(items_arr.len());

    for item_val in items_arr {
        let Some(item_obj) = item_val.as_object() else {
            stats
                .warnings
                .push("skipped non-object entry in scene 'items' array".to_owned());
            continue;
        };

        // OBS Studio writes duplicate backup entries for grouped items with
        // `group_item_backup: true` for backwards compatibility with pre-group versions.
        // Skip them exactly like OBS does.
        if item_obj
            .get("group_item_backup")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            continue;
        }

        let name = item_obj
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();

        let item_id = if let Some(raw_id) = item_obj.get("id").and_then(Value::as_u64) {
            if raw_id > 0 {
                if *next_item_id <= raw_id {
                    *next_item_id = raw_id.saturating_add(1);
                }
                SceneItemId::new(raw_id)
            } else {
                let id = SceneItemId::new(*next_item_id);
                *next_item_id = next_item_id.saturating_add(1);
                id
            }
        } else {
            let id = SceneItemId::new(*next_item_id);
            *next_item_id = next_item_id.saturating_add(1);
            id
        };

        let source_id = resolve_item_source_id(
            item_obj,
            &name,
            source_by_uuid,
            source_by_name,
            stats,
        );

        let is_group = group_items_by_source_id.contains_key(&source_id)
            || item_obj
                .get("group_children")
                .and_then(Value::as_array)
                .is_some();
        let is_scene = scene_source_ids.contains(&source_id);

        let transform =
            parse_item_transform(item_obj, obs_version, canvas_size, is_group, is_scene, in_group);
        let scale_filter = parse_scale_filter(item_obj.get("scale_filter"));
        let blend_mode = parse_blend_mode(item_obj.get("blend_type"));
        let blend_method = parse_blend_method(item_obj.get("blend_method"));
        let visible = item_obj
            .get("visible")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let locked = item_obj
            .get("locked")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let show_transition = item_obj
            .get("show_transition")
            .and_then(Value::as_object)
            .map(parse_item_transition_ref);
        let hide_transition = item_obj
            .get("hide_transition")
            .and_then(Value::as_object)
            .map(parse_item_transition_ref);

        let group_children = group_items_by_source_id
            .get(&source_id)
            .cloned()
            .or_else(|| {
                item_obj
                    .get("group_children")
                    .and_then(Value::as_array)
                    .map(|children| {
                        parse_items_array(
                            Some(children),
                            obs_version,
                            canvas_size,
                            true,
                            next_item_id,
                            source_by_uuid,
                            source_by_name,
                            scene_source_ids,
                            group_items_by_source_id,
                            stats,
                        )
                    })
            });

        out.push(SceneItem {
            id: item_id,
            source_id,
            name,
            visible,
            locked,
            selected: false,
            color_tag: None,
            transform,
            scale_filter,
            blend_mode,
            blend_method,
            show_transition,
            hide_transition,
            group_children,
        });
    }

    out
}

/// Resolves a scene item's target [`SourceId`] by checking `source_uuid` first and falling
/// back to matching by `name`.
fn resolve_item_source_id(
    item_obj: &Map<String, Value>,
    name: &str,
    source_by_uuid: &HashMap<Uuid, SourceId>,
    source_by_name: &HashMap<String, SourceId>,
    stats: &mut CollectionImportStats,
) -> SourceId {
    if let Some(uuid_str) = item_obj
        .get("source_uuid")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        if let Ok(uuid) = Uuid::parse_str(uuid_str.trim()) {
            if let Some(&id) = source_by_uuid.get(&uuid) {
                return id;
            }
            if let Some(&id) = source_by_name.get(name) {
                return id;
            }
            stats.warnings.push(format!(
                "scene item '{name}' references unknown source_uuid '{uuid_str}'; preserving UUID"
            ));
            return SourceId::from_uuid(uuid);
        }
    }

    if let Some(&id) = source_by_name.get(name) {
        return id;
    }

    stats.warnings.push(format!(
        "scene item '{name}' could not be resolved to any imported source; generated fallback ID"
    ));
    SourceId::new()
}

/// Rounds absolute pixel coordinates to the nearest half-pixel (`0.5`), matching
/// OBS Studio's `nudge_abs_values` helper for non-group items.
fn obs_nudge_abs_values(v: Vec2) -> Vec2 {
    Vec2::new(
        (v.x * 2.0 + 0.5).floor() / 2.0,
        (v.y * 2.0 + 0.5).floor() / 2.0,
    )
}

/// Converts an OBS Studio v2 relative position (`pos_rel`) to absolute canvas pixel
/// coordinates.
///
/// OBS Studio stores `pos_rel` in half-canvas-height units (`canvas_h * 0.5`) centered
/// at `(canvas_w * 0.5, canvas_h * 0.5)`, so the canvas vertical span is `[-1.0, 1.0]`
/// and the horizontal span is `[-aspect, aspect]`:
/// - `pos.x = (pos_rel.x * canvas_h + canvas_w) * 0.5`
/// - `pos.y = (pos_rel.y * canvas_h + canvas_h) * 0.5`
///
/// When `nudge` is `true` (all regular scene items outside groups), the result is
/// rounded to the nearest `0.5` pixel exactly like OBS Studio.
fn obs_pos_from_rel(pos_rel: Vec2, canvas_size: Vec2, nudge: bool) -> Vec2 {
    let raw = Vec2::new(
        (pos_rel.x * canvas_size.y + canvas_size.x) * 0.5,
        (pos_rel.y * canvas_size.y + canvas_size.y) * 0.5,
    );
    if nudge {
        obs_nudge_abs_values(raw)
    } else {
        raw
    }
}

/// Converts an OBS Studio v2 relative size/bounds (`bounds_rel`) to absolute canvas
/// pixel dimensions.
///
/// OBS Studio stores `bounds_rel` in half-canvas-height units (`canvas_h * 0.5`):
/// - `bounds.x = (bounds_rel.x * canvas_h) * 0.5`
/// - `bounds.y = (bounds_rel.y * canvas_h) * 0.5`
///
/// When `nudge` is `true` (all regular scene items outside groups), the result is
/// rounded to the nearest `0.5` pixel exactly like OBS Studio.
fn obs_size_from_rel(bounds_rel: Vec2, canvas_h: f32, nudge: bool) -> Vec2 {
    let raw = Vec2::new((bounds_rel.x * canvas_h) * 0.5, (bounds_rel.y * canvas_h) * 0.5);
    if nudge {
        obs_nudge_abs_values(raw)
    } else {
        raw
    }
}

/// Converts an OBS Studio v2 relative scale (`scale_rel`) into canvas scale using
/// `scale_ref`.
///
/// Groups and nested scenes resize automatically with the canvas and keep `scale_rel`
/// unscaled; regular items scale by `canvas_h / scale_ref.y`.
fn obs_scale_from_rel(
    scale_rel: Vec2,
    scale_ref: Vec2,
    canvas_h: f32,
    is_group_or_scene: bool,
) -> Vec2 {
    if is_group_or_scene {
        scale_rel
    } else if scale_ref.y > 0.0 && scale_ref.y.is_finite() {
        scale_rel * (canvas_h / scale_ref.y)
    } else {
        scale_rel
    }
}

/// Parses an OBS Studio scene item transform, supporting both v1 pixel coordinates
/// (`pos`, `scale`, `bounds`) and v2 half-canvas-height-normalized relative coordinates
/// (`pos_rel`, `scale_rel`, `bounds_rel`, `scale_ref`).
fn parse_item_transform(
    item_obj: &Map<String, Value>,
    obs_version: u32,
    canvas_size: Vec2,
    is_group: bool,
    is_scene: bool,
    in_group: bool,
) -> Transform2D {
    let canvas_w = if canvas_size.x > 0.0 && canvas_size.x.is_finite() {
        canvas_size.x
    } else {
        1920.0
    };
    let canvas_h = if canvas_size.y > 0.0 && canvas_size.y.is_finite() {
        canvas_size.y
    } else {
        1080.0
    };
    let safe_canvas = Vec2::new(canvas_w, canvas_h);

    let scale_ref_opt = item_obj
        .get("scale_ref")
        .and_then(parse_vec2_value)
        .filter(|v| v.x > 0.0 && v.y > 0.0 && v.is_finite());
    let scale_ref = scale_ref_opt.unwrap_or(safe_canvas);

    let pos_abs = item_obj.get("pos").and_then(parse_vec2_value);
    let pos_rel = item_obj.get("pos_rel").and_then(parse_vec2_value);
    let scale_abs = item_obj.get("scale").and_then(parse_vec2_value);
    let scale_rel = item_obj.get("scale_rel").and_then(parse_vec2_value);
    let bounds_abs = item_obj.get("bounds").and_then(parse_vec2_value);
    let bounds_rel = item_obj.get("bounds_rel").and_then(parse_vec2_value);

    // Match OBS Studio's coordinate mode semantics:
    // - v2 (relative mode) uses `(pos_rel, scale_rel, scale_ref)` when all three are present
    //   (and `bounds_rel` when present), falling back to pixel fields otherwise.
    // - v1 (absolute mode) uses pixel `pos`/`scale`/`bounds`, falling back to `*_rel` only
    //   when the pixel field is absent.
    let prefer_rel = obs_version >= 2;
    let has_full_rel_tuple =
        pos_rel.is_some() && scale_rel.is_some() && scale_ref_opt.is_some();
    let nudge = !is_group && !in_group;
    let is_group_or_scene = is_group || is_scene;

    let pos = if (prefer_rel && has_full_rel_tuple) || (pos_abs.is_none() && pos_rel.is_some()) {
        obs_pos_from_rel(pos_rel.unwrap_or(Vec2::ZERO), safe_canvas, nudge)
    } else {
        pos_abs.unwrap_or(Vec2::ZERO)
    };

    let bounds = if (prefer_rel && bounds_rel.is_some())
        || (bounds_abs.is_none() && bounds_rel.is_some())
    {
        obs_size_from_rel(bounds_rel.unwrap_or(Vec2::ZERO), canvas_h, nudge)
    } else {
        bounds_abs.unwrap_or(Vec2::ZERO)
    };

    let scale = if (prefer_rel && has_full_rel_tuple)
        || (scale_abs.is_none() && scale_rel.is_some())
    {
        obs_scale_from_rel(
            scale_rel.unwrap_or(Vec2::ONE),
            scale_ref,
            canvas_h,
            is_group_or_scene,
        )
    } else {
        scale_abs.unwrap_or(Vec2::ONE)
    };

    let rot_deg = read_f32_field(item_obj, "rot").unwrap_or(0.0);

    let alignment = item_obj
        .get("align")
        .and_then(Value::as_u64)
        .map(|bits| Alignment::from_bits_truncate(bits as u32))
        .unwrap_or(Alignment::TOP_LEFT);

    let bounds_type = parse_bounds_type(item_obj.get("bounds_type"));

    let bounds_align = item_obj
        .get("bounds_align")
        .and_then(Value::as_u64)
        .map(|bits| Alignment::from_bits_truncate(bits as u32))
        .unwrap_or(Alignment::CENTER);

    let crop_to_bounds = item_obj
        .get("bounds_crop")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let crop = Crop {
        left: item_obj
            .get("crop_left")
            .and_then(Value::as_i64)
            .unwrap_or(0) as i32,
        top: item_obj
            .get("crop_top")
            .and_then(Value::as_i64)
            .unwrap_or(0) as i32,
        right: item_obj
            .get("crop_right")
            .and_then(Value::as_i64)
            .unwrap_or(0) as i32,
        bottom: item_obj
            .get("crop_bottom")
            .and_then(Value::as_i64)
            .unwrap_or(0) as i32,
    };

    Transform2D {
        pos,
        rot_deg,
        scale,
        alignment,
        bounds_type,
        bounds,
        bounds_align,
        crop_to_bounds,
        crop,
        scale_ref,
    }
}

/// Parses an OBS Studio `show_transition` or `hide_transition` object into an [`ItemTransitionRef`].
fn parse_item_transition_ref(obj: &Map<String, Value>) -> ItemTransitionRef {
    let raw_id = obj
        .get("id")
        .or_else(|| obj.get("versioned_id"))
        .or_else(|| obj.get("type"))
        .or_else(|| obj.get("transition_type"))
        .and_then(Value::as_str)
        .unwrap_or("fade_transition");

    let transition_type = map_obs_transition_type(raw_id).to_owned();
    let duration_ms = obj
        .get("duration")
        .or_else(|| obj.get("duration_ms"))
        .and_then(Value::as_u64)
        .map(|v| v as u32)
        .unwrap_or(300);

    let settings = obj
        .get("settings")
        .cloned()
        .map(Settings::from_json)
        .unwrap_or_default();

    ItemTransitionRef {
        transition_type,
        duration_ms,
        settings,
    }
}

/// Parses a `{ "x": ..., "y": ... }` JSON object into a [`Vec2`].
fn parse_vec2_value(val: &Value) -> Option<Vec2> {
    let obj = val.as_object()?;
    let x = read_f32_field(obj, "x").unwrap_or(0.0);
    let y = read_f32_field(obj, "y").unwrap_or(0.0);
    Some(Vec2::new(x, y))
}

/// Reads a numeric JSON field as `f32`, clamping non-finite values out.
fn read_f32_field(obj: &Map<String, Value>, key: &str) -> Option<f32> {
    let v = obj.get(key)?.as_f64()? as f32;
    v.is_finite().then_some(v)
}

/// Parses OBS `bounds_type` (integer enum or string constant) into [`BoundsType`].
fn parse_bounds_type(val: Option<&Value>) -> BoundsType {
    match val {
        Some(Value::Number(n)) => match n.as_u64().unwrap_or(0) {
            1 => BoundsType::Stretch,
            2 => BoundsType::ScaleInner,
            3 => BoundsType::ScaleOuter,
            4 => BoundsType::ScaleToWidth,
            5 => BoundsType::ScaleToHeight,
            6 => BoundsType::MaxOnly,
            _ => BoundsType::None,
        },
        Some(Value::String(s)) => match s.trim().to_ascii_uppercase().as_str() {
            "OBS_BOUNDS_STRETCH" | "STRETCH" => BoundsType::Stretch,
            "OBS_BOUNDS_SCALE_INNER" | "SCALE_INNER" => BoundsType::ScaleInner,
            "OBS_BOUNDS_SCALE_OUTER" | "SCALE_OUTER" => BoundsType::ScaleOuter,
            "OBS_BOUNDS_SCALE_TO_WIDTH" | "SCALE_TO_WIDTH" => BoundsType::ScaleToWidth,
            "OBS_BOUNDS_SCALE_TO_HEIGHT" | "SCALE_TO_HEIGHT" => BoundsType::ScaleToHeight,
            "OBS_BOUNDS_MAX_ONLY" | "MAX_ONLY" => BoundsType::MaxOnly,
            _ => BoundsType::None,
        },
        _ => BoundsType::None,
    }
}

/// Parses OBS `scale_filter` (string or integer enum) into [`ScaleType`].
fn parse_scale_filter(val: Option<&Value>) -> ScaleType {
    match val {
        Some(Value::String(s)) => match s.trim().to_ascii_lowercase().as_str() {
            "point" => ScaleType::Point,
            "bicubic" => ScaleType::Bicubic,
            "bilinear" => ScaleType::Bilinear,
            "lanczos" => ScaleType::Lanczos,
            "area" => ScaleType::Area,
            _ => ScaleType::Disable,
        },
        Some(Value::Number(n)) => match n.as_u64().unwrap_or(0) {
            1 => ScaleType::Point,
            2 => ScaleType::Bicubic,
            3 => ScaleType::Bilinear,
            4 => ScaleType::Lanczos,
            5 => ScaleType::Area,
            _ => ScaleType::Disable,
        },
        _ => ScaleType::Disable,
    }
}

/// Parses OBS `blend_type` (string or integer enum) into [`BlendMode`].
fn parse_blend_mode(val: Option<&Value>) -> BlendMode {
    match val {
        Some(Value::String(s)) => match s.trim().to_ascii_lowercase().as_str() {
            "additive" => BlendMode::Additive,
            "subtract" => BlendMode::Subtract,
            "screen" => BlendMode::Screen,
            "multiply" => BlendMode::Multiply,
            "lighten" => BlendMode::Lighten,
            "darken" => BlendMode::Darken,
            _ => BlendMode::Normal,
        },
        Some(Value::Number(n)) => match n.as_u64().unwrap_or(0) {
            1 => BlendMode::Additive,
            2 => BlendMode::Subtract,
            3 => BlendMode::Screen,
            4 => BlendMode::Multiply,
            5 => BlendMode::Lighten,
            6 => BlendMode::Darken,
            _ => BlendMode::Normal,
        },
        _ => BlendMode::Normal,
    }
}

/// Parses OBS `blend_method` (string or integer enum) into [`BlendMethod`].
fn parse_blend_method(val: Option<&Value>) -> BlendMethod {
    match val {
        Some(Value::String(s)) => match s.trim().to_ascii_lowercase().as_str() {
            "srgb_off" => BlendMethod::SrgbOff,
            _ => BlendMethod::Default,
        },
        Some(Value::Number(n)) => match n.as_u64().unwrap_or(0) {
            1 => BlendMethod::SrgbOff,
            _ => BlendMethod::Default,
        },
        _ => BlendMethod::Default,
    }
}

/// Parses OBS `monitoring_type` (integer enum or string) into [`MonitoringType`].
fn parse_monitoring_type(val: &Value) -> MonitoringType {
    match val {
        Value::Number(n) => match n.as_u64().unwrap_or(0) {
            1 => MonitoringType::MonitorOnly,
            2 => MonitoringType::MonitorAndOutput,
            _ => MonitoringType::None,
        },
        Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
            "monitor_only" | "monitoronly" => MonitoringType::MonitorOnly,
            "monitor_and_output" | "monitorandoutput" => MonitoringType::MonitorAndOutput,
            _ => MonitoringType::None,
        },
        _ => MonitoringType::None,
    }
}

/// Parses OBS `deinterlace_mode` (integer enum or string) into [`DeinterlaceMode`].
fn parse_deinterlace_mode(val: Option<&Value>) -> DeinterlaceMode {
    match val {
        Some(Value::Number(n)) => match n.as_u64().unwrap_or(0) {
            1 => DeinterlaceMode::Discard,
            2 => DeinterlaceMode::Retro,
            3 => DeinterlaceMode::Blend,
            4 => DeinterlaceMode::Blend2x,
            5 => DeinterlaceMode::Linear,
            6 => DeinterlaceMode::Linear2x,
            7 => DeinterlaceMode::Yadif,
            8 => DeinterlaceMode::Yadif2x,
            _ => DeinterlaceMode::Disable,
        },
        Some(Value::String(s)) => match s.trim().to_ascii_lowercase().as_str() {
            "discard" => DeinterlaceMode::Discard,
            "retro" => DeinterlaceMode::Retro,
            "blend" => DeinterlaceMode::Blend,
            "blend_2x" | "blend2x" => DeinterlaceMode::Blend2x,
            "linear" => DeinterlaceMode::Linear,
            "linear_2x" | "linear2x" => DeinterlaceMode::Linear2x,
            "yadif" => DeinterlaceMode::Yadif,
            "yadif_2x" | "yadif2x" => DeinterlaceMode::Yadif2x,
            _ => DeinterlaceMode::Disable,
        },
        _ => DeinterlaceMode::Disable,
    }
}

/// Recursively computes the maximum raw [`SceneItemId`] across a list of items and their
/// nested group children.
fn max_scene_item_id(items: &[SceneItem]) -> u64 {
    let mut max_id = 0u64;
    for item in items {
        max_id = max_id.max(item.id.raw());
        if let Some(children) = &item.group_children {
            max_id = max_id.max(max_scene_item_id(children));
        }
    }
    max_id
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn source_type_mapping_covers_all_obs_builtins_and_unknown_plugins() {
        let native_cases = [
            ("color_source", "color_source"),
            ("color_source_v2", "color_source"),
            ("color_source_v3", "color_source"),
            ("image_source", "image_source"),
            ("slideshow", "slideshow"),
            ("slideshow_v2", "slideshow"),
            ("text_gdiplus", "text_source"),
            ("text_gdiplus_v2", "text_source"),
            ("text_gdiplus_v3", "text_source"),
            ("text_ft2_source", "text_source"),
            ("text_ft2_source_v2", "text_source"),
            ("ffmpeg_source", "media_source"),
            ("vlc_source", "media_source"),
            ("monitor_capture", "display_capture"),
            ("xshm_input", "display_capture"),
            ("pipewire-screen-capture-source", "display_capture"),
            ("screen_capture", "display_capture"),
            ("window_capture", "window_capture"),
            ("xcomposite_input", "window_capture"),
            ("game_capture", "game_capture"),
            ("dshow_input", "camera_capture"),
            ("v4l2_input", "camera_capture"),
            ("av_capture_input", "camera_capture"),
            ("av_capture_input_v2", "camera_capture"),
            ("wasapi_input_capture", "audio_input_capture"),
            ("pulse_input_capture", "audio_input_capture"),
            ("coreaudio_input_capture", "audio_input_capture"),
            ("wasapi_output_capture", "audio_output_capture"),
            ("pulse_output_capture", "audio_output_capture"),
            ("coreaudio_output_capture", "audio_output_capture"),
            ("wasapi_process_output_capture", "process_audio_capture"),
            ("browser_source", "browser_source"),
            ("scene", "scene"),
            ("group", "group"),
        ];

        for (obs_id, expected) in native_cases {
            let (mapped, caps, is_native) = map_obs_source_type(obs_id);
            assert_eq!(mapped, expected, "mapping mismatch for '{obs_id}'");
            assert!(is_native, "'{obs_id}' should be mapped natively");
            assert!(!caps.is_empty(), "'{obs_id}' should advertise capabilities");
        }

        let (_, caps, is_native) = map_obs_source_type("ndi_source");
        assert!(!is_native);
        assert!(caps.is_empty());
    }

    #[test]
    fn filter_and_transition_type_mappings() {
        assert_eq!(map_obs_filter_type("gain_filter"), ("gain_filter", true));
        assert_eq!(
            map_obs_filter_type("noise_suppress_filter_v2"),
            ("noise_suppress_filter", true)
        );
        assert_eq!(
            map_obs_filter_type("compressor_filter"),
            ("compressor_filter", true)
        );
        assert_eq!(
            map_obs_filter_type("basic_eq_filter"),
            ("basic_eq_filter", true)
        );
        assert_eq!(
            map_obs_filter_type("chroma_key_filter_v2"),
            ("chroma_key_filter", false)
        );
        assert_eq!(
            map_obs_filter_type("color_filter_v2"),
            ("color_filter", false)
        );
        assert_eq!(
            map_obs_filter_type("sharpness_filter_v2"),
            ("sharpness_filter", false)
        );
        assert_eq!(
            map_obs_filter_type("hdr_tonemap_filter"),
            ("hdr_tonemap_filter", false)
        );
        assert_eq!(
            map_obs_filter_type("third_party_shader_filter"),
            ("unknown_filter", false)
        );

        assert_eq!(map_obs_transition_type("cut_transition"), "cut_transition");
        assert_eq!(
            map_obs_transition_type("fade_transition"),
            "fade_transition"
        );
        assert_eq!(
            map_obs_transition_type("swipe_transition"),
            "swipe_transition"
        );
        assert_eq!(
            map_obs_transition_type("slide_transition"),
            "slide_transition"
        );
        assert_eq!(
            map_obs_transition_type("fade_to_color_transition"),
            "fade_to_color_transition"
        );
        assert_eq!(
            map_obs_transition_type("wipe_transition"),
            "wipe_transition"
        );
        assert_eq!(
            map_obs_transition_type("obs_stinger_transition"),
            "obs_stinger_transition"
        );
        assert_eq!(
            map_obs_transition_type("custom_unknown_transition"),
            "fade_transition"
        );
    }

    #[test]
    fn import_v1_scene_collection_with_groups_backups_filters_audio_and_transitions() {
        let cam_uuid = "11111111-2222-4333-8444-555555555555";
        let bg_uuid = "22222222-3333-4444-8555-666666666666";
        let ndi_uuid = "33333333-4444-4555-8666-777777777777";
        let grp_uuid = "44444444-5555-4666-8777-888888888888";
        let scene_main_uuid = "55555555-6666-4777-8888-999999999999";
        let scene_intro_uuid = "66666666-7777-4888-8999-aaaaaaaaaaaa";
        let desktop_uuid = "77777777-8888-4999-8aaa-bbbbbbbbbbbb";
        let aux_uuid = "88888888-9999-4aaa-8bbb-cccccccccccc";
        let filter_uuid = "99999999-aaaa-4bbb-8ccc-dddddddddddd";

        let fixture = json!({
            "name": "Gaming Setup",
            "version": 1,
            "resolution": { "x": 1920, "y": 1080 },
            "current_scene": "Intro",
            "current_program_scene": "Main",
            "current_transition": "Stinger",
            "transition_duration": 450,
            "scene_order": [
                { "name": "Intro" },
                { "name": "Main" }
            ],
            "DesktopAudioDevice1": {
                "id": "wasapi_output_capture",
                "name": "Desktop Audio",
                "uuid": desktop_uuid,
                "volume": 0.75,
                "balance": 0.5,
                "mixers": 3,
                "sync": 50000000,
                "flags": 2,
                "muted": false,
                "monitoring_type": 2,
                "settings": { "device_id": "default" },
                "filters": [
                    {
                        "id": "limiter_filter",
                        "name": "Limiter",
                        "enabled": true,
                        "settings": { "threshold": -3.0 }
                    }
                ]
            },
            "AuxAudioDevice1": {
                "id": "wasapi_input_capture",
                "name": "Mic/Aux",
                "uuid": aux_uuid,
                "volume": 1.0,
                "muted": true,
                "push-to-mute": true,
                "push-to-mute-delay": 120,
                "push-to-talk": false,
                "push-to-talk-delay": 40,
                "monitoring_enabled": true,
                "settings": { "device_id": "mic-1" },
                "filters": [
                    {
                        "id": "noise_suppress_filter_v2",
                        "name": "RNNoise",
                        "uuid": filter_uuid,
                        "enabled": true,
                        "settings": { "method": "rnnoise" }
                    }
                ]
            },
            "transitions": [
                {
                    "id": "obs_stinger_transition",
                    "name": "Stinger",
                    "settings": { "path": "stinger.webm", "transition_point": 500 }
                },
                {
                    "id": "cut_transition",
                    "name": "Cut",
                    "settings": {}
                }
            ],
            "groups": [
                {
                    "id": "group",
                    "name": "Camera Group",
                    "uuid": grp_uuid,
                    "enabled": true,
                    "settings": {
                        "id_counter": 5,
                        "items": [
                            {
                                "id": 1,
                                "name": "Webcam",
                                "source_uuid": cam_uuid,
                                "visible": true,
                                "locked": false,
                                "pos": { "x": 10.0, "y": 20.0 },
                                "scale": { "x": 0.5, "y": 0.5 },
                                "rot": 0.0,
                                "align": 5,
                                "crop_left": 8,
                                "crop_top": 4,
                                "crop_right": 8,
                                "crop_bottom": 4,
                                "scale_filter": "lanczos",
                                "blend_type": "normal",
                                "blend_method": "default"
                            }
                        ]
                    },
                    "filters": [
                        {
                            "id": "crop_filter",
                            "name": "Group Crop",
                            "enabled": true,
                            "settings": { "left": 2 }
                        }
                    ]
                }
            ],
            "sources": [
                {
                    "id": "dshow_input",
                    "name": "Webcam",
                    "uuid": cam_uuid,
                    "enabled": true,
                    "deinterlace_mode": 7,
                    "settings": { "video_device_id": "cam0" },
                    "filters": [
                        {
                            "id": "chroma_key_filter_v2",
                            "name": "Green Screen",
                            "enabled": true,
                            "settings": { "similarity": 400 }
                        }
                    ]
                },
                {
                    "id": "color_source",
                    "versioned_id": "color_source_v3",
                    "name": "Background",
                    "uuid": bg_uuid,
                    "settings": { "color": 4278190080u64, "width": 1920, "height": 1080 }
                },
                {
                    "id": "ndi_source",
                    "name": "NDI Feed",
                    "uuid": ndi_uuid,
                    "settings": { "ndi_source_name": "CAM-2" }
                },
                {
                    "id": "scene",
                    "name": "Main",
                    "uuid": scene_main_uuid,
                    "settings": {
                        "id_counter": 10,
                        "items": [
                            {
                                "id": 1,
                                "name": "Background",
                                "source_uuid": bg_uuid,
                                "visible": true,
                                "locked": true,
                                "pos": { "x": 0.0, "y": 0.0 },
                                "scale": { "x": 1.0, "y": 1.0 },
                                "bounds_type": 2,
                                "bounds_align": 0,
                                "bounds_crop": true,
                                "bounds": { "x": 1920.0, "y": 1080.0 },
                                "scale_filter": "bicubic",
                                "blend_type": "screen",
                                "blend_method": "srgb_off",
                                "show_transition": {
                                    "id": "fade_transition",
                                    "duration": 250,
                                    "settings": {}
                                },
                                "hide_transition": {
                                    "id": "slide_transition",
                                    "duration": 400,
                                    "settings": { "direction": "left" }
                                }
                            },
                            {
                                "id": 2,
                                "name": "Webcam",
                                "source_uuid": cam_uuid,
                                "group_item_backup": true,
                                "pos": { "x": 10.0, "y": 20.0 }
                            },
                            {
                                "id": 3,
                                "name": "Camera Group",
                                "source_uuid": grp_uuid,
                                "visible": true,
                                "pos": { "x": 1200.0, "y": 600.0 },
                                "rot": 15.0
                            },
                            {
                                "id": 4,
                                "name": "NDI Feed",
                                "source_uuid": ndi_uuid,
                                "visible": false,
                                "pos": { "x": 100.0, "y": 50.0 }
                            }
                        ]
                    }
                },
                {
                    "id": "scene",
                    "name": "Intro",
                    "uuid": scene_intro_uuid,
                    "settings": { "items": [] }
                }
            ],
            "modules": {
                "scripts-tool": [],
                "auto-scene-switcher": { "active": false }
            }
        });

        let result = import_scene_collection_json(&fixture).expect("import v1 collection");
        let col = &result.collection;
        let stats = &result.stats;

        assert_eq!(col.name, "Gaming Setup");
        assert_eq!(col.resolution, (1920, 1080));
        assert_eq!(col.transition_duration_ms, 450);
        assert_eq!(stats.scenes_imported, 2);
        // DesktopAudioDevice1 + AuxAudioDevice1 + Webcam + Background + NDI Feed = 5
        assert_eq!(stats.sources_imported, 5);
        assert_eq!(stats.groups_imported, 1);
        // Limiter + RNNoise + Group Crop + Green Screen = 4
        assert_eq!(stats.filters_imported, 4);
        assert_eq!(stats.transitions_imported, 2);
        assert_eq!(stats.unmapped_plugin_sources, vec!["ndi_source".to_owned()]);
        assert!(stats.warnings.is_empty(), "unexpected warnings: {:?}", stats.warnings);

        // `scene_order` puts "Intro" before "Main".
        assert_eq!(col.scenes.len(), 2);
        assert_eq!(col.scenes[0].name, "Intro");
        assert_eq!(col.scenes[1].name, "Main");
        assert_eq!(
            col.scenes[0].id,
            SceneId::from_uuid(Uuid::parse_str(scene_intro_uuid).unwrap())
        );
        assert_eq!(
            col.scenes[1].id,
            SceneId::from_uuid(Uuid::parse_str(scene_main_uuid).unwrap())
        );

        // Studio Mode Program vs Preview scene resolution.
        assert_eq!(col.current_scene, Some(col.scenes[1].id));
        assert_eq!(col.current_preview_scene, Some(col.scenes[0].id));

        // Transition resolution + Cut fixed duration.
        assert_eq!(col.transitions.len(), 2);
        assert_eq!(col.transitions[0].type_id, "obs_stinger_transition");
        assert_eq!(col.transitions[1].type_id, "cut_transition");
        assert_eq!(col.transitions[1].fixed_duration_ms, Some(0));
        assert_eq!(col.current_transition, Some(col.transitions[0].id));

        // Global audio devices preserved with ns->ms sync, force_mono flag, monitoring, push-to-mute.
        let desktop = col
            .sources
            .iter()
            .find(|s| s.name == "Desktop Audio")
            .expect("Desktop Audio");
        assert_eq!(desktop.type_id, "audio_output_capture");
        assert_eq!(
            desktop.settings.get_str("obs_global_channel"),
            "DesktopAudioDevice1"
        );
        assert!((desktop.audio.volume - 0.75).abs() < 1e-6);
        assert_eq!(desktop.audio.mixers_mask, 0b0000_0011);
        assert_eq!(desktop.audio.sync_offset_ms, 50);
        assert!(desktop.audio.force_mono);
        assert_eq!(desktop.audio.monitoring, MonitoringType::MonitorAndOutput);
        assert_eq!(desktop.filters.len(), 1);
        assert!(desktop.filters[0].is_audio);

        let mic = col
            .sources
            .iter()
            .find(|s| s.name == "Mic/Aux")
            .expect("Mic/Aux");
        assert_eq!(mic.settings.get_str("obs_global_channel"), "AuxAudioDevice1");
        assert!(mic.audio.muted);
        assert!(mic.audio.push_to_mute);
        assert_eq!(mic.audio.push_to_mute_delay_ms, 120);
        assert_eq!(mic.audio.push_to_talk_delay_ms, 40);
        assert_eq!(mic.audio.monitoring, MonitoringType::MonitorOnly);
        assert_eq!(
            mic.filters[0].id,
            FilterId::from_uuid(Uuid::parse_str(filter_uuid).unwrap())
        );
        assert_eq!(mic.filters[0].type_id, "noise_suppress_filter");

        // Regular & unknown plugin sources.
        let webcam = col.sources.iter().find(|s| s.name == "Webcam").unwrap();
        assert_eq!(webcam.type_id, "camera_capture");
        assert_eq!(webcam.deinterlace, DeinterlaceMode::Yadif);
        assert_eq!(webcam.filters[0].type_id, "chroma_key_filter");
        assert!(!webcam.filters[0].is_audio);

        let ndi = col.sources.iter().find(|s| s.name == "NDI Feed").unwrap();
        assert_eq!(ndi.type_id, "ndi_source");
        assert_eq!(ndi.settings.get_str("ndi_source_name"), "CAM-2");

        // Main scene items: backup item (id 2) must be skipped -> 3 top-level items!
        let main_scene = &col.scenes[1];
        assert_eq!(main_scene.items.len(), 3);
        let bg_item = &main_scene.items[0];
        assert_eq!(bg_item.name, "Background");
        assert!(bg_item.locked);
        assert_eq!(bg_item.transform.bounds_type, BoundsType::ScaleInner);
        assert!(bg_item.transform.crop_to_bounds);
        assert_eq!(bg_item.scale_filter, ScaleType::Bicubic);
        assert_eq!(bg_item.blend_mode, BlendMode::Screen);
        assert_eq!(bg_item.blend_method, BlendMethod::SrgbOff);
        assert_eq!(
            bg_item.show_transition.as_ref().unwrap().transition_type,
            "fade_transition"
        );
        assert_eq!(bg_item.show_transition.as_ref().unwrap().duration_ms, 250);
        assert_eq!(
            bg_item.hide_transition.as_ref().unwrap().transition_type,
            "slide_transition"
        );

        // Group item has attached children with crop & lanczos filter.
        let grp_item = &main_scene.items[1];
        assert_eq!(grp_item.name, "Camera Group");
        assert!(grp_item.is_group());
        assert_eq!(grp_item.transform.pos, Vec2::new(1200.0, 600.0));
        assert!((grp_item.transform.rot_deg - 15.0).abs() < 1e-6);
        let children = grp_item.group_children.as_ref().unwrap();
        assert_eq!(children.len(), 1);
        assert_eq!(children[0].name, "Webcam");
        assert_eq!(children[0].transform.crop, Crop { left: 8, top: 4, right: 8, bottom: 4 });
        assert_eq!(children[0].scale_filter, ScaleType::Lanczos);

        // Modules preserved verbatim.
        assert!(col.modules.contains_key("scripts-tool"));
        assert!(col.modules.contains_key("auto-scene-switcher"));
    }

    #[test]
    fn import_v2_scene_collection_converts_relative_coords_accurately() {
        let src_uuid = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
        let fixture = json!({
            "name": "v2 Relative Collection",
            "version": 2,
            "resolution": { "x": 2560, "y": 1440 },
            "current_scene": "Canvas",
            "current_transition": "Fade",
            "sources": [
                {
                    "id": "image_source",
                    "name": "Overlay",
                    "uuid": src_uuid,
                    "settings": { "file": "overlay.png" }
                },
                {
                    "id": "scene",
                    "name": "Canvas",
                    "settings": {
                        "items": [
                            {
                                "id": 1,
                                "name": "Overlay",
                                "source_uuid": src_uuid,
                                "pos_rel": { "x": 0.5, "y": 0.25 },
                                "bounds_rel": { "x": 1.0, "y": 0.5 },
                                "scale_rel": { "x": 0.5, "y": 0.5 },
                                "scale_ref": { "x": 1280.0, "y": 720.0 },
                                "bounds_type": "OBS_BOUNDS_STRETCH",
                                "align": 0,
                                "rot": -45.0
                            }
                        ]
                    }
                }
            ]
        });

        let result = import_scene_collection_json(&fixture).expect("import v2 collection");
        assert_eq!(result.collection.resolution, (2560, 1440));
        // Synthesized default "Fade" transition when omitted from `transitions` array.
        assert_eq!(result.collection.transitions.len(), 1);
        assert_eq!(result.collection.transitions[0].type_id, "fade_transition");
        assert_eq!(
            result.collection.current_transition,
            Some(result.collection.transitions[0].id)
        );

        let item = &result.collection.scenes[0].items[0];
        // OBS v2 half-height centered coordinates on 2560x1440:
        // pos.x = (0.5 * 1440 + 2560) * 0.5 = 1640.0
        // pos.y = (0.25 * 1440 + 1440) * 0.5 = 900.0
        assert_eq!(item.transform.pos, Vec2::new(1640.0, 900.0));
        // bounds = bounds_rel * (1440 * 0.5) = (720.0, 360.0)
        assert_eq!(item.transform.bounds, Vec2::new(720.0, 360.0));
        // scale_rel * (canvas_h / scale_ref.y) = (0.5, 0.5) * (1440 / 720) = (1.0, 1.0)
        assert!((item.transform.scale.x - 1.0).abs() < 1e-4);
        assert!((item.transform.scale.y - 1.0).abs() < 1e-4);
        assert_eq!(item.transform.bounds_type, BoundsType::Stretch);
        assert_eq!(item.transform.alignment, Alignment::CENTER);
        assert!((item.transform.rot_deg - (-45.0)).abs() < 1e-4);

        // Verify roundtrip equivalence with Transform2D::to_relative / from_relative.
        let roundtrip = item.transform.to_relative(1440.0).from_relative(1440.0);
        assert!((roundtrip.pos - item.transform.pos).length() < 1e-3);
        assert!((roundtrip.bounds - item.transform.bounds).length() < 1e-3);
        assert!((roundtrip.scale - item.transform.scale).length() < 1e-3);
    }

    #[test]
    fn import_obs_32_v2_real_world_pos_rel_and_bounds_rel_vector() {
        // Exact transform vector exported by OBS Studio 32.0.2 (`Senza titolo.json`) for a
        // full-screen 1920x1080 source at top-left (0, 0).
        let src_uuid = "11111111-aaaa-4bbb-8ccc-000000000001";
        let rel_only_uuid = "11111111-aaaa-4bbb-8ccc-000000000002";

        let fixture = json!({
            "name": "Senza titolo",
            "version": 2,
            "resolution": { "x": 1920, "y": 1080 },
            "current_scene": "Scena",
            "sources": [
                {
                    "id": "monitor_capture",
                    "name": "Cattura lo schermo",
                    "uuid": src_uuid,
                    "settings": {}
                },
                {
                    "id": "color_source_v3",
                    "name": "Rel Only",
                    "uuid": rel_only_uuid,
                    "settings": { "width": 1920, "height": 1080 }
                },
                {
                    "id": "scene",
                    "name": "Scena",
                    "settings": {
                        "items": [
                            {
                                "id": 1,
                                "name": "Cattura lo schermo",
                                "source_uuid": src_uuid,
                                "pos": { "x": 0.0, "y": 0.0 },
                                "pos_rel": { "x": -1.7777778, "y": -1.0 },
                                "bounds": { "x": 1920.0, "y": 1080.0 },
                                "bounds_rel": { "x": 3.5555556, "y": 2.0 },
                                "scale": { "x": 1.0, "y": 1.0 },
                                "scale_rel": { "x": 1.0, "y": 1.0 },
                                "scale_ref": { "x": 1920.0, "y": 1080.0 },
                                "bounds_type": 2,
                                "align": 5
                            },
                            {
                                "id": 2,
                                "name": "Rel Only",
                                "source_uuid": rel_only_uuid,
                                "pos_rel": { "x": -1.7777778, "y": -1.0 },
                                "bounds_rel": { "x": 3.5555556, "y": 2.0 },
                                "scale_rel": { "x": 1.0, "y": 1.0 },
                                "scale_ref": { "x": 1920.0, "y": 1080.0 },
                                "bounds_type": 2,
                                "align": 5
                            }
                        ]
                    }
                }
            ]
        });

        let result = import_scene_collection_json(&fixture).expect("import OBS 32.0.2 collection");
        assert_eq!(result.collection.resolution, (1920, 1080));
        let items = &result.collection.scenes[0].items;
        assert_eq!(items.len(), 2);

        for item in items {
            assert_eq!(
                item.transform.pos,
                Vec2::new(0.0, 0.0),
                "item '{}' pos should map (-1.7777778, -1.0) -> (0.0, 0.0)",
                item.name
            );
            assert_eq!(
                item.transform.bounds,
                Vec2::new(1920.0, 1080.0),
                "item '{}' bounds should map (3.5555556, 2.0) -> (1920.0, 1080.0)",
                item.name
            );
            assert_eq!(item.transform.scale, Vec2::new(1.0, 1.0));
        }
    }

    #[test]
    fn import_v2_relative_coords_handle_rescaling_aspect_ratio_groups_and_fallbacks() {
        let src_uuid = "22222222-aaaa-4bbb-8ccc-000000000001";
        let grp_uuid = "22222222-aaaa-4bbb-8ccc-000000000002";
        let nested_scene_uuid = "22222222-aaaa-4bbb-8ccc-000000000003";

        // Ultrawide 2560x1080 canvas importing 16:9 relative items + a group + a nested scene
        // + an item missing `scale_rel`/`scale_ref` (which OBS falls back to pixel `pos`/`scale`).
        let fixture = json!({
            "name": "Ultrawide v2",
            "version": 2,
            "resolution": { "x": 2560, "y": 1080 },
            "current_scene": "Main",
            "groups": [
                {
                    "id": "group",
                    "name": "My Group",
                    "uuid": grp_uuid,
                    "settings": {
                        "items": [
                            {
                                "id": 1,
                                "name": "Child",
                                "source_uuid": src_uuid,
                                // Group children are NOT nudged to 0.5px increments in OBS.
                                // (0.0005 * 1080 + 2560) * 0.5 = 1280.27
                                "pos_rel": { "x": 0.0005, "y": 0.0 },
                                "scale_rel": { "x": 0.5, "y": 0.5 },
                                "scale_ref": { "x": 1920.0, "y": 540.0 },
                                "bounds_rel": { "x": 0.0005, "y": 0.0 }
                            }
                        ]
                    }
                }
            ],
            "sources": [
                {
                    "id": "color_source_v3",
                    "name": "Child",
                    "uuid": src_uuid,
                    "settings": {}
                },
                {
                    "id": "scene",
                    "name": "Nested",
                    "uuid": nested_scene_uuid,
                    "settings": { "items": [] }
                },
                {
                    "id": "scene",
                    "name": "Main",
                    "settings": {
                        "items": [
                            {
                                "id": 1,
                                "name": "Centered 16:9",
                                "source_uuid": src_uuid,
                                // 16:9 full-frame inside 2560x1080 -> pillarboxed at x = 320, y = 0
                                "pos_rel": { "x": -1.7777778, "y": -1.0 },
                                "bounds_rel": { "x": 3.5555556, "y": 2.0 },
                                "scale_rel": { "x": 1.0, "y": 1.0 },
                                "scale_ref": { "x": 1920.0, "y": 1080.0 }
                            },
                            {
                                "id": 2,
                                "name": "My Group",
                                "source_uuid": grp_uuid,
                                // Groups keep `scale_rel` unscaled even when scale_ref.y != canvas_h.
                                "pos_rel": { "x": 0.0, "y": 0.0 },
                                "scale_rel": { "x": 0.75, "y": 0.75 },
                                "scale_ref": { "x": 1280.0, "y": 720.0 }
                            },
                            {
                                "id": 3,
                                "name": "Nested",
                                "source_uuid": nested_scene_uuid,
                                // Nested scenes keep `scale_rel` unscaled even when scale_ref.y != canvas_h.
                                "pos_rel": { "x": 0.0, "y": 0.0 },
                                "scale_rel": { "x": 0.5, "y": 0.5 },
                                "scale_ref": { "x": 1280.0, "y": 720.0 }
                            },
                            {
                                "id": 4,
                                "name": "Partial Rel Fallback",
                                "source_uuid": src_uuid,
                                // Missing `scale_rel` and `scale_ref`: matches obs-scene.c else branch
                                // and uses pixel `pos` and `scale`.
                                "pos": { "x": 42.0, "y": 84.0 },
                                "pos_rel": { "x": -1.0, "y": -1.0 },
                                "scale": { "x": 1.25, "y": 1.5 }
                            }
                        ]
                    }
                }
            ]
        });

        let result = import_scene_collection_json(&fixture).expect("import ultrawide v2");
        let main = result
            .collection
            .scenes
            .iter()
            .find(|s| s.name == "Main")
            .expect("Main scene");

        // Item 1: 16:9 frame pillarboxed in 2560x1080 -> x = (2560 - 1920) / 2 = 320.0
        assert_eq!(main.items[0].transform.pos, Vec2::new(320.0, 0.0));
        assert_eq!(main.items[0].transform.bounds, Vec2::new(1920.0, 1080.0));

        // Item 2: Group centered at (1280, 540), scale NOT multiplied by 1080/720
        assert_eq!(main.items[1].transform.pos, Vec2::new(1280.0, 540.0));
        assert_eq!(main.items[1].transform.scale, Vec2::new(0.75, 0.75));

        // Group child: NOT nudged to 0.5px increments (1280.27 stays 1280.27), scale scaled by 1080/540 = 2.0
        let child = &main.items[1].group_children.as_ref().unwrap()[0];
        assert!((child.transform.pos.x - 1280.27).abs() < 1e-4);
        assert!((child.transform.bounds.x - 0.27).abs() < 1e-4);
        assert_eq!(child.transform.scale, Vec2::new(1.0, 1.0));

        // Item 3: Nested scene centered at (1280, 540), scale NOT multiplied by 1080/720
        assert_eq!(main.items[2].transform.pos, Vec2::new(1280.0, 540.0));
        assert_eq!(main.items[2].transform.scale, Vec2::new(0.5, 0.5));

        // Item 4: Partial rel tuple falls back to pixel `pos` and `scale`
        assert_eq!(main.items[3].transform.pos, Vec2::new(42.0, 84.0));
        assert_eq!(main.items[3].transform.scale, Vec2::new(1.25, 1.5));
    }

    #[test]
    fn import_rejects_non_object_root_and_handles_missing_sources_gracefully() {
        assert!(import_scene_collection_json(&json!([1, 2, 3])).is_err());

        let fixture = json!({
            "name": "Partial",
            "sources": [
                {
                    "id": "scene",
                    "name": "OnlyScene",
                    "settings": {
                        "items": [
                            { "name": "GhostSource", "pos": { "x": 10.0, "y": 20.0 } }
                        ]
                    }
                }
            ]
        });

        let result = import_scene_collection_json(&fixture).expect("partial import");
        assert_eq!(result.collection.scenes.len(), 1);
        assert_eq!(result.collection.scenes[0].items.len(), 1);
        assert!(!result.stats.warnings.is_empty());
    }

    #[test]
    fn import_game_capture_capture_audio_sets_audio_cap() {
        let fixture = json!({
            "name": "OBS 32 Game Audio",
            "version": 2,
            "resolution": { "x": 1920, "y": 1080 },
            "current_scene": "Main",
            "sources": [
                {
                    "id": "game_capture",
                    "name": "Game With Audio",
                    "settings": {
                        "capture_mode": "any_fullscreen",
                        "capture_audio": true
                    }
                },
                {
                    "id": "game_capture",
                    "name": "Game Without Audio",
                    "settings": {
                        "capture_mode": "any_fullscreen",
                        "capture_audio": false
                    }
                },
                {
                    "id": "game_capture",
                    "name": "Game Default Audio",
                    "settings": {
                        "capture_mode": "window"
                    }
                },
                {
                    "id": "scene",
                    "name": "Main",
                    "settings": { "items": [] }
                }
            ]
        });

        let result = import_scene_collection_json(&fixture).expect("import game capture audio");
        let with_audio = result
            .collection
            .sources
            .iter()
            .find(|s| s.name == "Game With Audio")
            .expect("Game With Audio");
        assert_eq!(with_audio.type_id, "game_capture");
        assert!(with_audio.caps.contains(SourceCaps::VIDEO));
        assert!(with_audio.caps.contains(SourceCaps::AUDIO));

        let without_audio = result
            .collection
            .sources
            .iter()
            .find(|s| s.name == "Game Without Audio")
            .expect("Game Without Audio");
        assert!(without_audio.caps.contains(SourceCaps::VIDEO));
        assert!(!without_audio.caps.contains(SourceCaps::AUDIO));

        let default_audio = result
            .collection
            .sources
            .iter()
            .find(|s| s.name == "Game Default Audio")
            .expect("Game Default Audio");
        assert!(default_audio.caps.contains(SourceCaps::VIDEO));
        assert!(!default_audio.caps.contains(SourceCaps::AUDIO));
    }

    #[test]
    fn import_obs_32_audio_channels_browser_reroute_and_private_settings() {
        let fixture = json!({
            "name": "OBS 32 Audio Parity",
            "version": 2,
            "resolution": { "x": 1920, "y": 1080 },
            "current_scene": "Main",
            "DesktopAudioDevice1": {
                "id": "wasapi_output_capture",
                "name": "Desktop Audio",
                "settings": { "device_id": "default" },
                "private_settings": {
                    "mixer_hidden": true,
                    "volume_locked": true,
                    "mixer_pinned": true
                }
            },
            "DesktopAudioDevice2": {
                "id": "wasapi_output_capture",
                "name": "Desktop Audio 2",
                "settings": { "device_id": "dev-out-2" },
                "private_settings": {
                    "hidden": true
                }
            },
            "AuxAudioDevice1": {
                "id": "wasapi_input_capture",
                "name": "Mic/Aux",
                "settings": { "device_id": "dev-mic-1" },
                "mixer_hidden": true,
                "volume_locked": true
            },
            "AuxAudioDevice2": {
                "id": "wasapi_input_capture",
                "name": "Mic/Aux 2",
                "settings": { "device_id": "dev-mic-2" }
            },
            "AuxAudioDevice3": {
                "id": "wasapi_input_capture",
                "name": "Mic/Aux 3",
                "settings": { "device_id": "dev-mic-3" }
            },
            "AuxAudioDevice4": {
                "id": "wasapi_input_capture",
                "name": "Mic/Aux 4",
                "settings": { "device_id": "dev-mic-4" }
            },
            "sources": [
                {
                    "id": "browser_source",
                    "name": "Browser Rerouted",
                    "settings": {
                        "url": "https://example.com/alerts",
                        "reroute_audio": true
                    }
                },
                {
                    "id": "browser_source",
                    "name": "Browser No Reroute",
                    "settings": {
                        "url": "https://example.com/chat",
                        "reroute_audio": false
                    }
                },
                {
                    "id": "browser_source",
                    "name": "Browser Default",
                    "settings": {
                        "url": "https://example.com/overlay"
                    }
                },
                {
                    "id": "scene",
                    "name": "Main",
                    "settings": { "items": [] }
                }
            ]
        });

        let result = import_scene_collection_json(&fixture).expect("import OBS 32 audio parity");
        let sources = &result.collection.sources;

        // Verify all 6 global audio slots carry exact `obs_global_channel` tags.
        let expected_slots = [
            ("Desktop Audio", "DesktopAudioDevice1"),
            ("Desktop Audio 2", "DesktopAudioDevice2"),
            ("Mic/Aux", "AuxAudioDevice1"),
            ("Mic/Aux 2", "AuxAudioDevice2"),
            ("Mic/Aux 3", "AuxAudioDevice3"),
            ("Mic/Aux 4", "AuxAudioDevice4"),
        ];
        for (name, slot_key) in expected_slots {
            let src = sources
                .iter()
                .find(|s| s.name == name)
                .unwrap_or_else(|| panic!("missing global audio source '{name}'"));
            assert_eq!(src.settings.get_str("obs_global_channel"), slot_key);
        }

        // Verify `private_settings` and top-level mixer_hidden / hidden / mixer_pinned / volume_locked.
        let d1 = sources.iter().find(|s| s.name == "Desktop Audio").unwrap();
        assert!(d1.audio.hidden_in_mixer);
        assert!(d1.audio.volume_locked);
        assert!(d1.audio.pinned_in_mixer);

        let d2 = sources.iter().find(|s| s.name == "Desktop Audio 2").unwrap();
        assert!(d2.audio.hidden_in_mixer);
        assert!(!d2.audio.volume_locked);

        let m1 = sources.iter().find(|s| s.name == "Mic/Aux").unwrap();
        assert!(m1.audio.hidden_in_mixer);
        assert!(m1.audio.volume_locked);

        // Verify `browser_source` only gets `SourceCaps::AUDIO` when `reroute_audio == true`.
        let br_on = sources.iter().find(|s| s.name == "Browser Rerouted").unwrap();
        assert!(br_on.caps.contains(SourceCaps::VIDEO));
        assert!(br_on.caps.contains(SourceCaps::AUDIO));

        let br_off = sources.iter().find(|s| s.name == "Browser No Reroute").unwrap();
        assert!(br_off.caps.contains(SourceCaps::VIDEO));
        assert!(!br_off.caps.contains(SourceCaps::AUDIO));

        let br_def = sources.iter().find(|s| s.name == "Browser Default").unwrap();
        assert!(br_def.caps.contains(SourceCaps::VIDEO));
        assert!(!br_def.caps.contains(SourceCaps::AUDIO));
    }
}
