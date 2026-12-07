//! OBS WebSocket v5 request and batch dispatcher operating directly on [`StudioEngine`].
//!
//! Implements 50+ standard OBS WebSocket v5 requests spanning General, Scenes,
//! Scene Items, Inputs (audio & settings), Transitions, Filters, UI (Studio Mode),
//! and Streaming / Recording / Replay Buffer outputs.

use std::sync::Arc;

use parking_lot::RwLock;
use robs_core::{
    Alignment, BoundsType, EngineEvent, OutputMode, RobsError, Scene, SceneId, SceneItem,
    SceneItemId, Settings, SourceId, SourceRecord, StudioEngine, Transform2D, TransitionId,
    TransitionRecord,
};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::protocol::{
    OBS_WEBSOCKET_VERSION, RPC_VERSION, RequestBatchData, RequestBatchResponseData, RequestData,
    RequestResponseData, RequestStatus, RequestStatusCode, audio_tracks_mask_to_json,
    finite_volume_db, monitoring_type_from_str, monitoring_type_to_str,
};

/// Complete list of OBS WebSocket v5 request types supported by [`dispatch_request`].
pub const AVAILABLE_REQUESTS: &[&str] = &[
    // General
    "GetVersion",
    "GetStats",
    "BroadcastCustomEvent",
    "GetHotkeyList",
    // Scenes
    "GetSceneList",
    "GetCurrentProgramScene",
    "SetCurrentProgramScene",
    "GetCurrentPreviewScene",
    "SetCurrentPreviewScene",
    "CreateScene",
    "RemoveScene",
    "SetSceneName",
    // SceneItems
    "GetSceneItemList",
    "SetSceneItemEnabled",
    "SetSceneItemLocked",
    "SetSceneItemTransform",
    "RemoveSceneItem",
    // Inputs
    "GetInputList",
    "GetInputMute",
    "SetInputMute",
    "ToggleInputMute",
    "GetInputVolume",
    "SetInputVolume",
    "GetInputSettings",
    "SetInputSettings",
    "GetInputAudioBalance",
    "SetInputAudioBalance",
    "GetInputAudioSyncOffset",
    "SetInputAudioSyncOffset",
    "GetInputAudioMonitorType",
    "SetInputAudioMonitorType",
    "GetInputAudioTracks",
    "SetInputAudioTracks",
    // Transitions
    "GetSceneTransitionList",
    "GetCurrentSceneTransition",
    "SetCurrentSceneTransition",
    "SetCurrentSceneTransitionDuration",
    "TriggerStudioModeTransition",
    // Filters
    "GetSourceFilterList",
    "SetSourceFilterEnabled",
    // UI
    "GetStudioModeEnabled",
    "SetStudioModeEnabled",
    // Stream / Record / ReplayBuffer
    "GetStreamStatus",
    "StartStream",
    "StopStream",
    "ToggleStream",
    "GetRecordStatus",
    "StartRecord",
    "StopRecord",
    "ToggleRecord",
    "ToggleRecordPause",
    "GetReplayBufferStatus",
    "StartReplayBuffer",
    "StopReplayBuffer",
];

type HandlerResult = Result<Option<Value>, (RequestStatusCode, String)>;

/// Dispatches a single OBS WebSocket v5 [`RequestData`] against `engine`.
///
/// Always returns a well-formed [`RequestResponseData`] echoing `request_type` and
/// `request_id`, with either `RequestStatus::ok()` and optional `response_data` or
/// a structured OBS WebSocket v5 error code and diagnostic comment.
#[must_use]
pub fn dispatch_request(
    engine: &Arc<RwLock<StudioEngine>>,
    req: &RequestData,
) -> RequestResponseData {
    if req.request_type.trim().is_empty() {
        return make_error(
            req,
            RequestStatusCode::MissingRequestType,
            "requestType field is required",
        );
    }

    let data = req.request_data.as_ref();
    let outcome: HandlerResult = match req.request_type.as_str() {
        // General
        "GetVersion" => handle_get_version(),
        "GetStats" => handle_get_stats(engine),
        "BroadcastCustomEvent" => handle_broadcast_custom_event(engine, data),
        "GetHotkeyList" => handle_get_hotkey_list(engine),

        // Scenes
        "GetSceneList" => handle_get_scene_list(engine),
        "GetCurrentProgramScene" => handle_get_current_program_scene(engine),
        "SetCurrentProgramScene" => handle_set_current_program_scene(engine, data),
        "GetCurrentPreviewScene" => handle_get_current_preview_scene(engine),
        "SetCurrentPreviewScene" => handle_set_current_preview_scene(engine, data),
        "CreateScene" => handle_create_scene(engine, data),
        "RemoveScene" => handle_remove_scene(engine, data),
        "SetSceneName" => handle_set_scene_name(engine, data),

        // SceneItems
        "GetSceneItemList" => handle_get_scene_item_list(engine, data),
        "SetSceneItemEnabled" => handle_set_scene_item_enabled(engine, data),
        "SetSceneItemLocked" => handle_set_scene_item_locked(engine, data),
        "SetSceneItemTransform" => handle_set_scene_item_transform(engine, data),
        "RemoveSceneItem" => handle_remove_scene_item(engine, data),

        // Inputs
        "GetInputList" => handle_get_input_list(engine, data),
        "GetInputMute" => handle_get_input_mute(engine, data),
        "SetInputMute" => handle_set_input_mute(engine, data),
        "ToggleInputMute" => handle_toggle_input_mute(engine, data),
        "GetInputVolume" => handle_get_input_volume(engine, data),
        "SetInputVolume" => handle_set_input_volume(engine, data),
        "GetInputSettings" => handle_get_input_settings(engine, data),
        "SetInputSettings" => handle_set_input_settings(engine, data),
        "GetInputAudioBalance" => handle_get_input_audio_balance(engine, data),
        "SetInputAudioBalance" => handle_set_input_audio_balance(engine, data),
        "GetInputAudioSyncOffset" => handle_get_input_audio_sync_offset(engine, data),
        "SetInputAudioSyncOffset" => handle_set_input_audio_sync_offset(engine, data),
        "GetInputAudioMonitorType" => handle_get_input_audio_monitor_type(engine, data),
        "SetInputAudioMonitorType" => handle_set_input_audio_monitor_type(engine, data),
        "GetInputAudioTracks" => handle_get_input_audio_tracks(engine, data),
        "SetInputAudioTracks" => handle_set_input_audio_tracks(engine, data),

        // Transitions
        "GetSceneTransitionList" => handle_get_scene_transition_list(engine),
        "GetCurrentSceneTransition" => handle_get_current_scene_transition(engine),
        "SetCurrentSceneTransition" => handle_set_current_scene_transition(engine, data),
        "SetCurrentSceneTransitionDuration" => {
            handle_set_current_scene_transition_duration(engine, data)
        }
        "TriggerStudioModeTransition" => handle_trigger_studio_mode_transition(engine),

        // Filters
        "GetSourceFilterList" => handle_get_source_filter_list(engine, data),
        "SetSourceFilterEnabled" => handle_set_source_filter_enabled(engine, data),

        // UI
        "GetStudioModeEnabled" => handle_get_studio_mode_enabled(engine),
        "SetStudioModeEnabled" => handle_set_studio_mode_enabled(engine, data),

        // Stream / Record / ReplayBuffer
        "GetStreamStatus" => handle_get_stream_status(engine),
        "StartStream" => handle_start_stream(engine),
        "StopStream" => handle_stop_stream(engine),
        "ToggleStream" => handle_toggle_stream(engine),
        "GetRecordStatus" => handle_get_record_status(engine),
        "StartRecord" => handle_start_record(engine),
        "StopRecord" => handle_stop_record(engine),
        "ToggleRecord" => handle_toggle_record(engine),
        "ToggleRecordPause" => handle_toggle_record_pause(engine),
        "GetReplayBufferStatus" => handle_get_replay_buffer_status(engine),
        "StartReplayBuffer" => handle_start_replay_buffer(engine),
        "StopReplayBuffer" => handle_stop_replay_buffer(engine),

        other => Err((
            RequestStatusCode::UnknownRequestType,
            format!("unknown request type '{other}'"),
        )),
    };

    match outcome {
        Ok(response_data) => RequestResponseData {
            request_type: req.request_type.clone(),
            request_id: req.request_id.clone(),
            request_status: RequestStatus::ok(),
            response_data,
        },
        Err((code, comment)) => make_error(req, code, comment),
    }
}

/// Executes an ordered [`RequestBatchData`] against `engine`.
///
/// When `batch.halt_on_failure` is `Some(true)`, execution stops immediately after the
/// first failing request and returns all responses collected up to and including that failure.
#[must_use]
pub fn dispatch_batch(
    engine: &Arc<RwLock<StudioEngine>>,
    batch: &RequestBatchData,
) -> RequestBatchResponseData {
    let halt_on_failure = batch.halt_on_failure.unwrap_or(false);
    let mut results = Vec::with_capacity(batch.requests.len());

    for req in &batch.requests {
        let resp = dispatch_request(engine, req);
        let failed = !resp.request_status.result;
        results.push(resp);
        if halt_on_failure && failed {
            break;
        }
    }

    RequestBatchResponseData {
        request_id: batch.request_id.clone(),
        results,
    }
}

fn make_error(
    req: &RequestData,
    code: RequestStatusCode,
    comment: impl Into<String>,
) -> RequestResponseData {
    RequestResponseData {
        request_type: req.request_type.clone(),
        request_id: req.request_id.clone(),
        request_status: RequestStatus::error(code, comment),
        response_data: None,
    }
}

fn map_engine_error(err: RobsError) -> (RequestStatusCode, String) {
    match err {
        RobsError::NotFound(msg) => (RequestStatusCode::ResourceNotFound, msg),
        RobsError::AlreadyExists(msg) => (RequestStatusCode::ResourceAlreadyExists, msg),
        RobsError::InvalidArgument(msg) => (RequestStatusCode::InvalidRequestField, msg),
        RobsError::InvalidState(msg) => (RequestStatusCode::GenericError, msg),
        other => (RequestStatusCode::GenericError, other.to_string()),
    }
}

// -----------------------------------------------------------------------------
// Field Extraction & Entity Lookup Helpers
// -----------------------------------------------------------------------------

fn req_obj(data: Option<&Value>) -> Result<&Map<String, Value>, (RequestStatusCode, String)> {
    match data {
        Some(Value::Object(map)) => Ok(map),
        Some(_) => Err((
            RequestStatusCode::InvalidRequestField,
            "requestData must be a JSON object".to_owned(),
        )),
        None => Err((
            RequestStatusCode::MissingRequestField,
            "requestData is required".to_owned(),
        )),
    }
}

fn req_str<'a>(
    map: &'a Map<String, Value>,
    field: &str,
) -> Result<&'a str, (RequestStatusCode, String)> {
    match map.get(field) {
        Some(Value::String(s)) => Ok(s.as_str()),
        Some(_) => Err((
            RequestStatusCode::InvalidRequestField,
            format!("field '{field}' must be a string"),
        )),
        None => Err((
            RequestStatusCode::MissingRequestField,
            format!("missing required field '{field}'"),
        )),
    }
}

fn req_bool(map: &Map<String, Value>, field: &str) -> Result<bool, (RequestStatusCode, String)> {
    match map.get(field) {
        Some(Value::Bool(b)) => Ok(*b),
        Some(_) => Err((
            RequestStatusCode::InvalidRequestField,
            format!("field '{field}' must be a boolean"),
        )),
        None => Err((
            RequestStatusCode::MissingRequestField,
            format!("missing required field '{field}'"),
        )),
    }
}

fn req_u64(map: &Map<String, Value>, field: &str) -> Result<u64, (RequestStatusCode, String)> {
    match map.get(field) {
        Some(v) => v.as_u64().ok_or_else(|| {
            (
                RequestStatusCode::InvalidRequestField,
                format!("field '{field}' must be a non-negative integer"),
            )
        }),
        None => Err((
            RequestStatusCode::MissingRequestField,
            format!("missing required field '{field}'"),
        )),
    }
}

fn req_i64(map: &Map<String, Value>, field: &str) -> Result<i64, (RequestStatusCode, String)> {
    match map.get(field) {
        Some(v) => v.as_i64().ok_or_else(|| {
            (
                RequestStatusCode::InvalidRequestField,
                format!("field '{field}' must be an integer"),
            )
        }),
        None => Err((
            RequestStatusCode::MissingRequestField,
            format!("missing required field '{field}'"),
        )),
    }
}

fn req_f64(map: &Map<String, Value>, field: &str) -> Result<f64, (RequestStatusCode, String)> {
    match map.get(field) {
        Some(v) => v.as_f64().filter(|n| n.is_finite()).ok_or_else(|| {
            (
                RequestStatusCode::InvalidRequestField,
                format!("field '{field}' must be a finite number"),
            )
        }),
        None => Err((
            RequestStatusCode::MissingRequestField,
            format!("missing required field '{field}'"),
        )),
    }
}

fn resolve_scene_id(
    engine: &StudioEngine,
    map: &Map<String, Value>,
) -> Result<SceneId, (RequestStatusCode, String)> {
    if let Some(uuid_val) = map.get("sceneUuid") {
        let uuid_str = uuid_val.as_str().ok_or_else(|| {
            (
                RequestStatusCode::InvalidRequestField,
                "field 'sceneUuid' must be a string".to_owned(),
            )
        })?;
        let parsed = Uuid::parse_str(uuid_str).map_err(|_| {
            (
                RequestStatusCode::InvalidRequestField,
                format!("invalid sceneUuid '{uuid_str}'"),
            )
        })?;
        let id = SceneId::from_uuid(parsed);
        return engine
            .collection
            .scenes
            .iter()
            .find(|s| s.id == id)
            .map(|s| s.id)
            .ok_or_else(|| {
                (
                    RequestStatusCode::ResourceNotFound,
                    format!("scene '{uuid_str}' not found"),
                )
            });
    }

    if let Some(name_val) = map.get("sceneName") {
        let name = name_val.as_str().ok_or_else(|| {
            (
                RequestStatusCode::InvalidRequestField,
                "field 'sceneName' must be a string".to_owned(),
            )
        })?;
        return engine
            .collection
            .scenes
            .iter()
            .find(|s| s.name == name)
            .map(|s| s.id)
            .ok_or_else(|| {
                (
                    RequestStatusCode::ResourceNotFound,
                    format!("scene '{name}' not found"),
                )
            });
    }

    Err((
        RequestStatusCode::MissingRequestField,
        "missing required field 'sceneName' or 'sceneUuid'".to_owned(),
    ))
}

fn resolve_input_id(
    engine: &StudioEngine,
    map: &Map<String, Value>,
    name_field: &str,
    uuid_field: &str,
) -> Result<SourceId, (RequestStatusCode, String)> {
    if let Some(uuid_val) = map.get(uuid_field) {
        let uuid_str = uuid_val.as_str().ok_or_else(|| {
            (
                RequestStatusCode::InvalidRequestField,
                format!("field '{uuid_field}' must be a string"),
            )
        })?;
        let parsed = Uuid::parse_str(uuid_str).map_err(|_| {
            (
                RequestStatusCode::InvalidRequestField,
                format!("invalid {uuid_field} '{uuid_str}'"),
            )
        })?;
        let id = SourceId::from_uuid(parsed);
        return engine
            .collection
            .sources
            .iter()
            .find(|s| s.id == id)
            .map(|s| s.id)
            .ok_or_else(|| {
                (
                    RequestStatusCode::ResourceNotFound,
                    format!("source '{uuid_str}' not found"),
                )
            });
    }

    if let Some(name_val) = map.get(name_field) {
        let name = name_val.as_str().ok_or_else(|| {
            (
                RequestStatusCode::InvalidRequestField,
                format!("field '{name_field}' must be a string"),
            )
        })?;
        return engine
            .collection
            .sources
            .iter()
            .find(|s| s.name == name)
            .map(|s| s.id)
            .ok_or_else(|| {
                (
                    RequestStatusCode::ResourceNotFound,
                    format!("source '{name}' not found"),
                )
            });
    }

    Err((
        RequestStatusCode::MissingRequestField,
        format!("missing required field '{name_field}' or '{uuid_field}'"),
    ))
}

fn resolve_transition_id(
    engine: &StudioEngine,
    map: &Map<String, Value>,
) -> Result<TransitionId, (RequestStatusCode, String)> {
    if let Some(uuid_val) = map.get("transitionUuid") {
        let uuid_str = uuid_val.as_str().ok_or_else(|| {
            (
                RequestStatusCode::InvalidRequestField,
                "field 'transitionUuid' must be a string".to_owned(),
            )
        })?;
        let parsed = Uuid::parse_str(uuid_str).map_err(|_| {
            (
                RequestStatusCode::InvalidRequestField,
                format!("invalid transitionUuid '{uuid_str}'"),
            )
        })?;
        let id = TransitionId::from_uuid(parsed);
        return engine
            .collection
            .transitions
            .iter()
            .find(|t| t.id == id)
            .map(|t| t.id)
            .ok_or_else(|| {
                (
                    RequestStatusCode::ResourceNotFound,
                    format!("transition '{uuid_str}' not found"),
                )
            });
    }

    let name = req_str(map, "transitionName")?;
    engine
        .collection
        .transitions
        .iter()
        .find(|t| t.name == name)
        .map(|t| t.id)
        .ok_or_else(|| {
            (
                RequestStatusCode::ResourceNotFound,
                format!("transition '{name}' not found"),
            )
        })
}

fn bounds_type_to_str(bounds: BoundsType) -> &'static str {
    match bounds {
        BoundsType::None => "OBS_BOUNDS_NONE",
        BoundsType::Stretch => "OBS_BOUNDS_STRETCH",
        BoundsType::ScaleInner => "OBS_BOUNDS_SCALE_INNER",
        BoundsType::ScaleOuter => "OBS_BOUNDS_SCALE_OUTER",
        BoundsType::ScaleToWidth => "OBS_BOUNDS_SCALE_TO_WIDTH",
        BoundsType::ScaleToHeight => "OBS_BOUNDS_SCALE_TO_HEIGHT",
        BoundsType::MaxOnly => "OBS_BOUNDS_MAX_ONLY",
    }
}

fn bounds_type_from_str(value: &str) -> Option<BoundsType> {
    match value {
        "OBS_BOUNDS_NONE" => Some(BoundsType::None),
        "OBS_BOUNDS_STRETCH" => Some(BoundsType::Stretch),
        "OBS_BOUNDS_SCALE_INNER" => Some(BoundsType::ScaleInner),
        "OBS_BOUNDS_SCALE_OUTER" => Some(BoundsType::ScaleOuter),
        "OBS_BOUNDS_SCALE_TO_WIDTH" => Some(BoundsType::ScaleToWidth),
        "OBS_BOUNDS_SCALE_TO_HEIGHT" => Some(BoundsType::ScaleToHeight),
        "OBS_BOUNDS_MAX_ONLY" => Some(BoundsType::MaxOnly),
        _ => None,
    }
}

fn format_timecode(secs: u64) -> String {
    let hours = secs / 3600;
    let minutes = (secs % 3600) / 60;
    let seconds = secs % 60;
    format!("{hours:02}:{minutes:02}:{seconds:02}.000")
}

fn active_record_path(engine: &StudioEngine) -> String {
    match engine.profile.output_mode {
        OutputMode::Simple => engine.profile.simple_output.recording_path.clone(),
        OutputMode::Advanced => engine.profile.advanced_output.record_path.clone(),
    }
}

fn serialize_transform(tf: &Transform2D, source: Option<&SourceRecord>) -> Value {
    let src_w = source.map_or(0.0, |s| s.width as f64);
    let src_h = source.map_or(0.0, |s| s.height as f64);
    let mut source_size = tf.scale_ref;
    source_size.x = src_w as f32;
    source_size.y = src_h as f32;
    let computed = tf.compute(source_size);
    json!({
        "alignment": tf.alignment.bits(),
        "boundsAlignment": tf.bounds_align.bits(),
        "boundsHeight": f64::from(tf.bounds.y),
        "boundsType": bounds_type_to_str(tf.bounds_type),
        "boundsWidth": f64::from(tf.bounds.x),
        "cropBottom": tf.crop.bottom,
        "cropLeft": tf.crop.left,
        "cropRight": tf.crop.right,
        "cropToBounds": tf.crop_to_bounds,
        "cropTop": tf.crop.top,
        "height": f64::from(computed.effective_size.y),
        "positionX": f64::from(tf.pos.x),
        "positionY": f64::from(tf.pos.y),
        "rotation": f64::from(tf.rot_deg),
        "scaleX": f64::from(tf.scale.x),
        "scaleY": f64::from(tf.scale.y),
        "sourceHeight": src_h,
        "sourceWidth": src_w,
        "width": f64::from(computed.effective_size.x),
    })
}

fn patch_transform(
    tf: &mut Transform2D,
    patch: &Map<String, Value>,
) -> Result<(), (RequestStatusCode, String)> {
    if let Some(v) = patch.get("positionX") {
        let n = v.as_f64().filter(|x| x.is_finite()).ok_or_else(|| {
            (
                RequestStatusCode::InvalidRequestField,
                "positionX must be a finite number".to_owned(),
            )
        })?;
        tf.pos.x = n as f32;
    }
    if let Some(v) = patch.get("positionY") {
        let n = v.as_f64().filter(|x| x.is_finite()).ok_or_else(|| {
            (
                RequestStatusCode::InvalidRequestField,
                "positionY must be a finite number".to_owned(),
            )
        })?;
        tf.pos.y = n as f32;
    }
    if let Some(v) = patch.get("rotation") {
        let n = v.as_f64().filter(|x| x.is_finite()).ok_or_else(|| {
            (
                RequestStatusCode::InvalidRequestField,
                "rotation must be a finite number".to_owned(),
            )
        })?;
        tf.rot_deg = n as f32;
    }
    if let Some(v) = patch.get("scaleX") {
        let n = v.as_f64().filter(|x| x.is_finite()).ok_or_else(|| {
            (
                RequestStatusCode::InvalidRequestField,
                "scaleX must be a finite number".to_owned(),
            )
        })?;
        tf.scale.x = n as f32;
    }
    if let Some(v) = patch.get("scaleY") {
        let n = v.as_f64().filter(|x| x.is_finite()).ok_or_else(|| {
            (
                RequestStatusCode::InvalidRequestField,
                "scaleY must be a finite number".to_owned(),
            )
        })?;
        tf.scale.y = n as f32;
    }
    if let Some(v) = patch.get("alignment") {
        let bits = v.as_u64().and_then(|u| u32::try_from(u).ok()).ok_or_else(|| {
            (
                RequestStatusCode::InvalidRequestField,
                "alignment must be a non-negative integer".to_owned(),
            )
        })?;
        tf.alignment = Alignment::from_bits_truncate(bits);
    }
    if let Some(v) = patch.get("boundsType") {
        let s = v.as_str().ok_or_else(|| {
            (
                RequestStatusCode::InvalidRequestField,
                "boundsType must be a string".to_owned(),
            )
        })?;
        tf.bounds_type = bounds_type_from_str(s).ok_or_else(|| {
            (
                RequestStatusCode::InvalidRequestField,
                format!("unknown boundsType '{s}'"),
            )
        })?;
    }
    if let Some(v) = patch.get("boundsAlignment") {
        let bits = v.as_u64().and_then(|u| u32::try_from(u).ok()).ok_or_else(|| {
            (
                RequestStatusCode::InvalidRequestField,
                "boundsAlignment must be a non-negative integer".to_owned(),
            )
        })?;
        tf.bounds_align = Alignment::from_bits_truncate(bits);
    }
    if let Some(v) = patch.get("boundsWidth") {
        let n = v.as_f64().filter(|x| x.is_finite() && *x >= 0.0).ok_or_else(|| {
            (
                RequestStatusCode::InvalidRequestField,
                "boundsWidth must be a non-negative finite number".to_owned(),
            )
        })?;
        tf.bounds.x = n as f32;
    }
    if let Some(v) = patch.get("boundsHeight") {
        let n = v.as_f64().filter(|x| x.is_finite() && *x >= 0.0).ok_or_else(|| {
            (
                RequestStatusCode::InvalidRequestField,
                "boundsHeight must be a non-negative finite number".to_owned(),
            )
        })?;
        tf.bounds.y = n as f32;
    }
    if let Some(v) = patch.get("cropLeft") {
        let n = v.as_i64().and_then(|i| i32::try_from(i).ok()).ok_or_else(|| {
            (
                RequestStatusCode::InvalidRequestField,
                "cropLeft must be an integer".to_owned(),
            )
        })?;
        tf.crop.left = n;
    }
    if let Some(v) = patch.get("cropTop") {
        let n = v.as_i64().and_then(|i| i32::try_from(i).ok()).ok_or_else(|| {
            (
                RequestStatusCode::InvalidRequestField,
                "cropTop must be an integer".to_owned(),
            )
        })?;
        tf.crop.top = n;
    }
    if let Some(v) = patch.get("cropRight") {
        let n = v.as_i64().and_then(|i| i32::try_from(i).ok()).ok_or_else(|| {
            (
                RequestStatusCode::InvalidRequestField,
                "cropRight must be an integer".to_owned(),
            )
        })?;
        tf.crop.right = n;
    }
    if let Some(v) = patch.get("cropBottom") {
        let n = v.as_i64().and_then(|i| i32::try_from(i).ok()).ok_or_else(|| {
            (
                RequestStatusCode::InvalidRequestField,
                "cropBottom must be an integer".to_owned(),
            )
        })?;
        tf.crop.bottom = n;
    }
    if let Some(v) = patch.get("cropToBounds") {
        let b = v.as_bool().ok_or_else(|| {
            (
                RequestStatusCode::InvalidRequestField,
                "cropToBounds must be a boolean".to_owned(),
            )
        })?;
        tf.crop_to_bounds = b;
    }
    Ok(())
}

fn serialize_scene_item(engine: &StudioEngine, idx: usize, item: &SceneItem) -> Value {
    let source = engine.get_source(item.source_id);
    let input_kind = source.map(|s| s.type_id.as_str());
    let source_type = if item.is_group() {
        "OBS_SOURCE_TYPE_SCENE"
    } else {
        "OBS_SOURCE_TYPE_INPUT"
    };
    json!({
        "inputKind": input_kind,
        "isGroup": item.is_group(),
        "sceneItemBlendMode": format!("{:?}", item.blend_mode),
        "sceneItemEnabled": item.visible,
        "sceneItemId": item.id.raw(),
        "sceneItemIndex": idx,
        "sceneItemLocked": item.locked,
        "sceneItemTransform": serialize_transform(&item.transform, source),
        "sourceName": item.name,
        "sourceType": source_type,
        "sourceUuid": item.source_id.to_string(),
    })
}

fn serialize_transition(tr: &TransitionRecord) -> Value {
    json!({
        "transitionConfigurable": true,
        "transitionFixed": tr.fixed_duration_ms.is_some(),
        "transitionKind": tr.type_id,
        "transitionName": tr.name,
        "transitionUuid": tr.id.to_string(),
    })
}

fn find_scene<'a>(engine: &'a StudioEngine, scene_id: SceneId) -> Option<&'a Scene> {
    engine.collection.scenes.iter().find(|s| s.id == scene_id)
}

// -----------------------------------------------------------------------------
// General Handlers
// -----------------------------------------------------------------------------

fn handle_get_version() -> HandlerResult {
    Ok(Some(json!({
        "obsVersion": env!("CARGO_PKG_VERSION"),
        "obsWebSocketVersion": OBS_WEBSOCKET_VERSION,
        "rpcVersion": RPC_VERSION,
        "availableRequests": AVAILABLE_REQUESTS,
        "supportedImageFormats": ["png", "jpg", "jpeg", "bmp", "webp"],
        "platform": std::env::consts::OS,
        "platformDescription": format!("{} ({})", std::env::consts::OS, std::env::consts::ARCH),
    })))
}

fn handle_get_stats(engine: &Arc<RwLock<StudioEngine>>) -> HandlerResult {
    let guard = engine.read();
    let t = &guard.telemetry;
    Ok(Some(json!({
        "cpuUsage": f64::from(t.cpu_usage_percent),
        "memoryUsage": t.memory_usage_mb,
        "availableDiskSpace": t.available_disk_mb,
        "activeFps": t.active_fps,
        "averageFrameRenderTime": t.average_frame_time_ms,
        "renderSkippedFrames": t.render_missed_frames,
        "renderTotalFrames": t.render_total_frames,
        "outputSkippedFrames": t.encode_skipped_frames,
        "outputTotalFrames": t.encode_total_frames,
        "webSocketSessionIncomingMessages": 0u64,
        "webSocketSessionOutgoingMessages": 0u64,
    })))
}

fn handle_broadcast_custom_event(
    engine: &Arc<RwLock<StudioEngine>>,
    data: Option<&Value>,
) -> HandlerResult {
    let map = req_obj(data)?;
    let event_data = match map.get("eventData") {
        Some(v @ Value::Object(_)) => v.clone(),
        Some(_) => {
            return Err((
                RequestStatusCode::InvalidRequestField,
                "field 'eventData' must be a JSON object".to_owned(),
            ));
        }
        None => {
            return Err((
                RequestStatusCode::MissingRequestField,
                "missing required field 'eventData'".to_owned(),
            ));
        }
    };
    engine
        .read()
        .events
        .publish(EngineEvent::CustomEvent { data: event_data });
    Ok(None)
}

fn handle_get_hotkey_list(engine: &Arc<RwLock<StudioEngine>>) -> HandlerResult {
    let guard = engine.read();
    let hotkeys: Vec<&str> = guard
        .profile
        .hotkeys
        .bindings()
        .map(|b| b.id.as_str())
        .collect();
    Ok(Some(json!({ "hotkeys": hotkeys })))
}

// -----------------------------------------------------------------------------
// Scene Handlers
// -----------------------------------------------------------------------------

fn handle_get_scene_list(engine: &Arc<RwLock<StudioEngine>>) -> HandlerResult {
    let guard = engine.read();
    let program = guard.program_scene();
    let preview = if guard.global.ui.studio_mode {
        guard.preview_scene()
    } else {
        None
    };

    let scenes: Vec<Value> = guard
        .collection
        .scenes
        .iter()
        .enumerate()
        .map(|(idx, s)| {
            json!({
                "sceneIndex": idx,
                "sceneName": s.name,
                "sceneUuid": s.id.to_string(),
            })
        })
        .collect();

    Ok(Some(json!({
        "currentProgramSceneName": program.map(|s| s.name.as_str()),
        "currentProgramSceneUuid": program.map(|s| s.id.to_string()),
        "currentPreviewSceneName": preview.map(|s| s.name.as_str()),
        "currentPreviewSceneUuid": preview.map(|s| s.id.to_string()),
        "scenes": scenes,
    })))
}

fn handle_get_current_program_scene(engine: &Arc<RwLock<StudioEngine>>) -> HandlerResult {
    let guard = engine.read();
    let scene = guard.program_scene().ok_or_else(|| {
        (
            RequestStatusCode::ResourceNotFound,
            "no active program scene".to_owned(),
        )
    })?;
    let uuid = scene.id.to_string();
    Ok(Some(json!({
        "sceneName": scene.name,
        "sceneUuid": uuid,
        "currentProgramSceneName": scene.name,
        "currentProgramSceneUuid": uuid,
    })))
}

fn handle_set_current_program_scene(
    engine: &Arc<RwLock<StudioEngine>>,
    data: Option<&Value>,
) -> HandlerResult {
    let map = req_obj(data)?;
    let mut guard = engine.write();
    let scene_id = resolve_scene_id(&guard, map)?;
    guard
        .set_program_scene(scene_id)
        .map_err(map_engine_error)?;
    Ok(None)
}

fn handle_get_current_preview_scene(engine: &Arc<RwLock<StudioEngine>>) -> HandlerResult {
    let guard = engine.read();
    if !guard.global.ui.studio_mode {
        return Err((
            RequestStatusCode::StudioModeNotActive,
            "studio mode is not enabled".to_owned(),
        ));
    }
    let scene = guard.preview_scene().ok_or_else(|| {
        (
            RequestStatusCode::ResourceNotFound,
            "no active preview scene".to_owned(),
        )
    })?;
    let uuid = scene.id.to_string();
    Ok(Some(json!({
        "sceneName": scene.name,
        "sceneUuid": uuid,
        "currentPreviewSceneName": scene.name,
        "currentPreviewSceneUuid": uuid,
    })))
}

fn handle_set_current_preview_scene(
    engine: &Arc<RwLock<StudioEngine>>,
    data: Option<&Value>,
) -> HandlerResult {
    let map = req_obj(data)?;
    let mut guard = engine.write();
    if !guard.global.ui.studio_mode {
        return Err((
            RequestStatusCode::StudioModeNotActive,
            "studio mode is not enabled".to_owned(),
        ));
    }
    let scene_id = resolve_scene_id(&guard, map)?;
    guard
        .set_preview_scene(scene_id)
        .map_err(map_engine_error)?;
    Ok(None)
}

fn handle_create_scene(
    engine: &Arc<RwLock<StudioEngine>>,
    data: Option<&Value>,
) -> HandlerResult {
    let map = req_obj(data)?;
    let name = req_str(map, "sceneName")?;
    let mut guard = engine.write();
    let id = guard.create_scene(name).map_err(map_engine_error)?;
    Ok(Some(json!({ "sceneUuid": id.to_string() })))
}

fn handle_remove_scene(
    engine: &Arc<RwLock<StudioEngine>>,
    data: Option<&Value>,
) -> HandlerResult {
    let map = req_obj(data)?;
    let mut guard = engine.write();
    let scene_id = resolve_scene_id(&guard, map)?;
    guard.remove_scene(scene_id).map_err(map_engine_error)?;
    Ok(None)
}

fn handle_set_scene_name(
    engine: &Arc<RwLock<StudioEngine>>,
    data: Option<&Value>,
) -> HandlerResult {
    let map = req_obj(data)?;
    let new_name = req_str(map, "newSceneName")?;
    let mut guard = engine.write();
    let scene_id = resolve_scene_id(&guard, map)?;
    guard
        .rename_scene(scene_id, new_name)
        .map_err(map_engine_error)?;
    Ok(None)
}

// -----------------------------------------------------------------------------
// Scene Item Handlers
// -----------------------------------------------------------------------------

fn handle_get_scene_item_list(
    engine: &Arc<RwLock<StudioEngine>>,
    data: Option<&Value>,
) -> HandlerResult {
    let map = req_obj(data)?;
    let guard = engine.read();
    let scene_id = resolve_scene_id(&guard, map)?;
    let scene = find_scene(&guard, scene_id).ok_or_else(|| {
        (
            RequestStatusCode::ResourceNotFound,
            format!("scene '{scene_id}' not found"),
        )
    })?;
    let items: Vec<Value> = scene
        .items
        .iter()
        .enumerate()
        .map(|(idx, item)| serialize_scene_item(&guard, idx, item))
        .collect();
    Ok(Some(json!({ "sceneItems": items })))
}

fn handle_set_scene_item_enabled(
    engine: &Arc<RwLock<StudioEngine>>,
    data: Option<&Value>,
) -> HandlerResult {
    let map = req_obj(data)?;
    let item_id = SceneItemId::new(req_u64(map, "sceneItemId")?);
    let enabled = req_bool(map, "sceneItemEnabled")?;
    let mut guard = engine.write();
    let scene_id = resolve_scene_id(&guard, map)?;
    guard
        .set_item_visible(scene_id, item_id, enabled)
        .map_err(map_engine_error)?;
    Ok(None)
}

fn handle_set_scene_item_locked(
    engine: &Arc<RwLock<StudioEngine>>,
    data: Option<&Value>,
) -> HandlerResult {
    let map = req_obj(data)?;
    let item_id = SceneItemId::new(req_u64(map, "sceneItemId")?);
    let locked = req_bool(map, "sceneItemLocked")?;
    let mut guard = engine.write();
    let scene_id = resolve_scene_id(&guard, map)?;
    guard
        .set_item_locked(scene_id, item_id, locked)
        .map_err(map_engine_error)?;
    Ok(None)
}

fn handle_set_scene_item_transform(
    engine: &Arc<RwLock<StudioEngine>>,
    data: Option<&Value>,
) -> HandlerResult {
    let map = req_obj(data)?;
    let item_id = SceneItemId::new(req_u64(map, "sceneItemId")?);
    let patch = match map.get("sceneItemTransform") {
        Some(Value::Object(obj)) => obj,
        Some(_) => {
            return Err((
                RequestStatusCode::InvalidRequestField,
                "field 'sceneItemTransform' must be an object".to_owned(),
            ));
        }
        None => {
            return Err((
                RequestStatusCode::MissingRequestField,
                "missing required field 'sceneItemTransform'".to_owned(),
            ));
        }
    };

    let mut guard = engine.write();
    let scene_id = resolve_scene_id(&guard, map)?;
    let mut tf = guard
        .get_scene(scene_id)
        .and_then(|s| s.get_item(item_id))
        .map(|item| item.transform.clone())
        .ok_or_else(|| {
            (
                RequestStatusCode::ResourceNotFound,
                format!("scene item '{item_id}' not found"),
            )
        })?;
    patch_transform(&mut tf, patch)?;
    guard
        .set_item_transform(scene_id, item_id, tf)
        .map_err(map_engine_error)?;
    Ok(None)
}

fn handle_remove_scene_item(
    engine: &Arc<RwLock<StudioEngine>>,
    data: Option<&Value>,
) -> HandlerResult {
    let map = req_obj(data)?;
    let item_id = SceneItemId::new(req_u64(map, "sceneItemId")?);
    let mut guard = engine.write();
    let scene_id = resolve_scene_id(&guard, map)?;
    guard
        .remove_scene_item(scene_id, item_id)
        .map_err(map_engine_error)?;
    Ok(None)
}

// -----------------------------------------------------------------------------
// Input Handlers
// -----------------------------------------------------------------------------

fn handle_get_input_list(
    engine: &Arc<RwLock<StudioEngine>>,
    data: Option<&Value>,
) -> HandlerResult {
    let kind_filter = match data {
        Some(Value::Object(map)) => match map.get("inputKind") {
            Some(Value::String(k)) => Some(k.as_str()),
            Some(Value::Null) | None => None,
            Some(_) => {
                return Err((
                    RequestStatusCode::InvalidRequestField,
                    "field 'inputKind' must be a string".to_owned(),
                ));
            }
        },
        Some(_) => {
            return Err((
                RequestStatusCode::InvalidRequestField,
                "requestData must be a JSON object".to_owned(),
            ));
        }
        None => None,
    };

    let guard = engine.read();
    let inputs: Vec<Value> = guard
        .collection
        .sources
        .iter()
        .filter(|s| kind_filter.is_none_or(|k| s.type_id == k))
        .map(|s| {
            json!({
                "inputKind": s.type_id,
                "inputName": s.name,
                "inputUuid": s.id.to_string(),
                "unversionedInputKind": s.type_id,
            })
        })
        .collect();

    Ok(Some(json!({ "inputs": inputs })))
}

fn handle_get_input_mute(
    engine: &Arc<RwLock<StudioEngine>>,
    data: Option<&Value>,
) -> HandlerResult {
    let map = req_obj(data)?;
    let guard = engine.read();
    let id = resolve_input_id(&guard, map, "inputName", "inputUuid")?;
    let src = guard.get_source(id).ok_or_else(|| {
        (
            RequestStatusCode::ResourceNotFound,
            format!("input '{id}' not found"),
        )
    })?;
    Ok(Some(json!({ "inputMuted": src.audio.muted })))
}

fn handle_set_input_mute(
    engine: &Arc<RwLock<StudioEngine>>,
    data: Option<&Value>,
) -> HandlerResult {
    let map = req_obj(data)?;
    let muted = req_bool(map, "inputMuted")?;
    let mut guard = engine.write();
    let id = resolve_input_id(&guard, map, "inputName", "inputUuid")?;
    guard
        .set_source_muted(id, muted)
        .map_err(map_engine_error)?;
    Ok(None)
}

fn handle_toggle_input_mute(
    engine: &Arc<RwLock<StudioEngine>>,
    data: Option<&Value>,
) -> HandlerResult {
    let map = req_obj(data)?;
    let mut guard = engine.write();
    let id = resolve_input_id(&guard, map, "inputName", "inputUuid")?;
    let current = guard
        .get_source(id)
        .ok_or_else(|| {
            (
                RequestStatusCode::ResourceNotFound,
                format!("input '{id}' not found"),
            )
        })?
        .audio
        .muted;
    let next = !current;
    guard
        .set_source_muted(id, next)
        .map_err(map_engine_error)?;
    Ok(Some(json!({ "inputMuted": next })))
}

fn handle_get_input_volume(
    engine: &Arc<RwLock<StudioEngine>>,
    data: Option<&Value>,
) -> HandlerResult {
    let map = req_obj(data)?;
    let guard = engine.read();
    let id = resolve_input_id(&guard, map, "inputName", "inputUuid")?;
    let src = guard.get_source(id).ok_or_else(|| {
        (
            RequestStatusCode::ResourceNotFound,
            format!("input '{id}' not found"),
        )
    })?;
    Ok(Some(json!({
        "inputVolumeMul": f64::from(src.audio.volume),
        "inputVolumeDb": finite_volume_db(src.volume_db()),
    })))
}

fn handle_set_input_volume(
    engine: &Arc<RwLock<StudioEngine>>,
    data: Option<&Value>,
) -> HandlerResult {
    let map = req_obj(data)?;
    let mul = if map.contains_key("inputVolumeMul") {
        let v = req_f64(map, "inputVolumeMul")?;
        if v < 0.0 {
            return Err((
                RequestStatusCode::InvalidRequestField,
                "inputVolumeMul must be non-negative".to_owned(),
            ));
        }
        v as f32
    } else if map.contains_key("inputVolumeDb") {
        let db = req_f64(map, "inputVolumeDb")?;
        if db <= -100.0 {
            0.0
        } else {
            10.0_f64.powf(db / 20.0) as f32
        }
    } else {
        return Err((
            RequestStatusCode::MissingRequestField,
            "missing required field 'inputVolumeMul' or 'inputVolumeDb'".to_owned(),
        ));
    };

    let mut guard = engine.write();
    let id = resolve_input_id(&guard, map, "inputName", "inputUuid")?;
    guard
        .set_source_volume(id, mul)
        .map_err(map_engine_error)?;
    Ok(None)
}

fn handle_get_input_settings(
    engine: &Arc<RwLock<StudioEngine>>,
    data: Option<&Value>,
) -> HandlerResult {
    let map = req_obj(data)?;
    let guard = engine.read();
    let id = resolve_input_id(&guard, map, "inputName", "inputUuid")?;
    let src = guard.get_source(id).ok_or_else(|| {
        (
            RequestStatusCode::ResourceNotFound,
            format!("input '{id}' not found"),
        )
    })?;
    Ok(Some(json!({
        "inputSettings": src.settings.to_json_with_defaults(),
        "inputKind": src.type_id,
    })))
}

fn handle_set_input_settings(
    engine: &Arc<RwLock<StudioEngine>>,
    data: Option<&Value>,
) -> HandlerResult {
    let map = req_obj(data)?;
    let settings_val = match map.get("inputSettings") {
        Some(v @ Value::Object(_)) => v.clone(),
        Some(_) => {
            return Err((
                RequestStatusCode::InvalidRequestField,
                "field 'inputSettings' must be a JSON object".to_owned(),
            ));
        }
        None => {
            return Err((
                RequestStatusCode::MissingRequestField,
                "missing required field 'inputSettings'".to_owned(),
            ));
        }
    };
    let overlay = match map.get("overlay") {
        Some(Value::Bool(b)) => *b,
        Some(_) => {
            return Err((
                RequestStatusCode::InvalidRequestField,
                "field 'overlay' must be a boolean".to_owned(),
            ));
        }
        None => true,
    };

    let mut guard = engine.write();
    let id = resolve_input_id(&guard, map, "inputName", "inputUuid")?;
    let src = guard.get_source_mut(id).ok_or_else(|| {
        (
            RequestStatusCode::ResourceNotFound,
            format!("input '{id}' not found"),
        )
    })?;
    if !overlay {
        src.settings.clear_user();
    }
    let patch = Settings::from_json(settings_val);
    src.settings.merge_from(&patch);
    Ok(None)
}

fn handle_get_input_audio_balance(
    engine: &Arc<RwLock<StudioEngine>>,
    data: Option<&Value>,
) -> HandlerResult {
    let map = req_obj(data)?;
    let guard = engine.read();
    let id = resolve_input_id(&guard, map, "inputName", "inputUuid")?;
    let src = guard.get_source(id).ok_or_else(|| {
        (
            RequestStatusCode::ResourceNotFound,
            format!("input '{id}' not found"),
        )
    })?;
    Ok(Some(json!({
        "inputAudioBalance": f64::from(src.audio.balance),
    })))
}

fn handle_set_input_audio_balance(
    engine: &Arc<RwLock<StudioEngine>>,
    data: Option<&Value>,
) -> HandlerResult {
    let map = req_obj(data)?;
    let balance = req_f64(map, "inputAudioBalance")?;
    if !(0.0..=1.0).contains(&balance) {
        return Err((
            RequestStatusCode::InvalidRequestField,
            "inputAudioBalance must be between 0.0 and 1.0".to_owned(),
        ));
    }
    let mut guard = engine.write();
    let id = resolve_input_id(&guard, map, "inputName", "inputUuid")?;
    guard
        .set_source_balance(id, balance as f32)
        .map_err(map_engine_error)?;
    Ok(None)
}

fn handle_get_input_audio_sync_offset(
    engine: &Arc<RwLock<StudioEngine>>,
    data: Option<&Value>,
) -> HandlerResult {
    let map = req_obj(data)?;
    let guard = engine.read();
    let id = resolve_input_id(&guard, map, "inputName", "inputUuid")?;
    let src = guard.get_source(id).ok_or_else(|| {
        (
            RequestStatusCode::ResourceNotFound,
            format!("input '{id}' not found"),
        )
    })?;
    Ok(Some(json!({
        "inputAudioSyncOffset": src.audio.sync_offset_ms,
    })))
}

fn handle_set_input_audio_sync_offset(
    engine: &Arc<RwLock<StudioEngine>>,
    data: Option<&Value>,
) -> HandlerResult {
    let map = req_obj(data)?;
    let offset = req_i64(map, "inputAudioSyncOffset")?;
    let mut guard = engine.write();
    let id = resolve_input_id(&guard, map, "inputName", "inputUuid")?;
    guard
        .set_source_sync_offset(id, offset)
        .map_err(map_engine_error)?;
    Ok(None)
}

fn handle_get_input_audio_monitor_type(
    engine: &Arc<RwLock<StudioEngine>>,
    data: Option<&Value>,
) -> HandlerResult {
    let map = req_obj(data)?;
    let guard = engine.read();
    let id = resolve_input_id(&guard, map, "inputName", "inputUuid")?;
    let src = guard.get_source(id).ok_or_else(|| {
        (
            RequestStatusCode::ResourceNotFound,
            format!("input '{id}' not found"),
        )
    })?;
    Ok(Some(json!({
        "monitorType": monitoring_type_to_str(src.audio.monitoring),
    })))
}

fn handle_set_input_audio_monitor_type(
    engine: &Arc<RwLock<StudioEngine>>,
    data: Option<&Value>,
) -> HandlerResult {
    let map = req_obj(data)?;
    let mon_str = req_str(map, "monitorType")?;
    let monitoring = monitoring_type_from_str(mon_str).ok_or_else(|| {
        (
            RequestStatusCode::InvalidRequestField,
            format!("unknown monitorType '{mon_str}'"),
        )
    })?;
    let mut guard = engine.write();
    let id = resolve_input_id(&guard, map, "inputName", "inputUuid")?;
    guard
        .set_source_monitoring(id, monitoring)
        .map_err(map_engine_error)?;
    Ok(None)
}

fn handle_get_input_audio_tracks(
    engine: &Arc<RwLock<StudioEngine>>,
    data: Option<&Value>,
) -> HandlerResult {
    let map = req_obj(data)?;
    let guard = engine.read();
    let id = resolve_input_id(&guard, map, "inputName", "inputUuid")?;
    let src = guard.get_source(id).ok_or_else(|| {
        (
            RequestStatusCode::ResourceNotFound,
            format!("input '{id}' not found"),
        )
    })?;
    Ok(Some(json!({
        "inputAudioTracks": audio_tracks_mask_to_json(src.audio.mixers_mask),
    })))
}

fn handle_set_input_audio_tracks(
    engine: &Arc<RwLock<StudioEngine>>,
    data: Option<&Value>,
) -> HandlerResult {
    let map = req_obj(data)?;
    let tracks_obj = match map.get("inputAudioTracks") {
        Some(Value::Object(obj)) => obj,
        Some(_) => {
            return Err((
                RequestStatusCode::InvalidRequestField,
                "field 'inputAudioTracks' must be an object".to_owned(),
            ));
        }
        None => {
            return Err((
                RequestStatusCode::MissingRequestField,
                "missing required field 'inputAudioTracks'".to_owned(),
            ));
        }
    };

    let mut guard = engine.write();
    let id = resolve_input_id(&guard, map, "inputName", "inputUuid")?;
    let mut mask = guard
        .get_source(id)
        .ok_or_else(|| {
            (
                RequestStatusCode::ResourceNotFound,
                format!("input '{id}' not found"),
            )
        })?
        .audio
        .mixers_mask;

    for (key, val) in tracks_obj {
        let track_num: u8 = key.parse().map_err(|_| {
            (
                RequestStatusCode::InvalidRequestField,
                format!("invalid audio track key '{key}'"),
            )
        })?;
        if !(1..=6).contains(&track_num) {
            return Err((
                RequestStatusCode::InvalidRequestField,
                format!("audio track index must be 1..=6, got {track_num}"),
            ));
        }
        let enabled = val.as_bool().ok_or_else(|| {
            (
                RequestStatusCode::InvalidRequestField,
                format!("audio track '{key}' value must be a boolean"),
            )
        })?;
        let bit = 1u8 << (track_num - 1);
        if enabled {
            mask |= bit;
        } else {
            mask &= !bit;
        }
    }

    guard
        .set_source_mixers(id, mask)
        .map_err(map_engine_error)?;
    Ok(None)
}

// -----------------------------------------------------------------------------
// Transition Handlers
// -----------------------------------------------------------------------------

fn handle_get_scene_transition_list(engine: &Arc<RwLock<StudioEngine>>) -> HandlerResult {
    let guard = engine.read();
    let current = guard.collection.current_transition.and_then(|id| {
        guard
            .collection
            .transitions
            .iter()
            .find(|t| t.id == id)
    });
    let transitions: Vec<Value> = guard
        .collection
        .transitions
        .iter()
        .map(serialize_transition)
        .collect();

    Ok(Some(json!({
        "currentSceneTransitionName": current.map(|t| t.name.as_str()),
        "currentSceneTransitionUuid": current.map(|t| t.id.to_string()),
        "currentSceneTransitionKind": current.map(|t| t.type_id.as_str()),
        "transitions": transitions,
    })))
}

fn handle_get_current_scene_transition(engine: &Arc<RwLock<StudioEngine>>) -> HandlerResult {
    let guard = engine.read();
    let current = guard
        .collection
        .current_transition
        .and_then(|id| guard.collection.transitions.iter().find(|t| t.id == id))
        .ok_or_else(|| {
            (
                RequestStatusCode::ResourceNotFound,
                "no active scene transition".to_owned(),
            )
        })?;

    Ok(Some(json!({
        "transitionConfigurable": true,
        "transitionDuration": current.fixed_duration_ms.unwrap_or(guard.collection.transition_duration_ms),
        "transitionFixed": current.fixed_duration_ms.is_some(),
        "transitionKind": current.type_id,
        "transitionName": current.name,
        "transitionSettings": current.settings.to_json_with_defaults(),
        "transitionUuid": current.id.to_string(),
    })))
}

fn handle_set_current_scene_transition(
    engine: &Arc<RwLock<StudioEngine>>,
    data: Option<&Value>,
) -> HandlerResult {
    let map = req_obj(data)?;
    let mut guard = engine.write();
    let tr_id = resolve_transition_id(&guard, map)?;
    guard
        .set_current_transition(tr_id)
        .map_err(map_engine_error)?;
    Ok(None)
}

fn handle_set_current_scene_transition_duration(
    engine: &Arc<RwLock<StudioEngine>>,
    data: Option<&Value>,
) -> HandlerResult {
    let map = req_obj(data)?;
    let duration_u64 = req_u64(map, "transitionDuration")?;
    let duration_ms = u32::try_from(duration_u64).map_err(|_| {
        (
            RequestStatusCode::InvalidRequestField,
            "transitionDuration exceeds maximum u32 value".to_owned(),
        )
    })?;
    engine.write().set_transition_duration(duration_ms);
    Ok(None)
}

fn handle_trigger_studio_mode_transition(engine: &Arc<RwLock<StudioEngine>>) -> HandlerResult {
    let mut guard = engine.write();
    if !guard.global.ui.studio_mode {
        return Err((
            RequestStatusCode::StudioModeNotActive,
            "studio mode is not enabled".to_owned(),
        ));
    }
    guard
        .trigger_studio_transition()
        .map_err(map_engine_error)?;
    Ok(None)
}

// -----------------------------------------------------------------------------
// Filter Handlers
// -----------------------------------------------------------------------------

fn handle_get_source_filter_list(
    engine: &Arc<RwLock<StudioEngine>>,
    data: Option<&Value>,
) -> HandlerResult {
    let map = req_obj(data)?;
    let guard = engine.read();
    let src_id = resolve_input_id(&guard, map, "sourceName", "sourceUuid")?;
    let src = guard.get_source(src_id).ok_or_else(|| {
        (
            RequestStatusCode::ResourceNotFound,
            format!("source '{src_id}' not found"),
        )
    })?;
    let filters: Vec<Value> = src
        .filters
        .iter()
        .enumerate()
        .map(|(idx, f)| {
            json!({
                "filterEnabled": f.enabled,
                "filterIndex": idx,
                "filterKind": f.type_id,
                "filterName": f.name,
                "filterSettings": f.settings.to_json_with_defaults(),
            })
        })
        .collect();
    Ok(Some(json!({ "filters": filters })))
}

fn handle_set_source_filter_enabled(
    engine: &Arc<RwLock<StudioEngine>>,
    data: Option<&Value>,
) -> HandlerResult {
    let map = req_obj(data)?;
    let filter_name = req_str(map, "filterName")?;
    let enabled = req_bool(map, "filterEnabled")?;
    let mut guard = engine.write();
    let src_id = resolve_input_id(&guard, map, "sourceName", "sourceUuid")?;
    let filter_id = guard
        .get_source(src_id)
        .and_then(|s| s.filters.iter().find(|f| f.name == filter_name))
        .map(|f| f.id)
        .ok_or_else(|| {
            (
                RequestStatusCode::ResourceNotFound,
                format!("filter '{filter_name}' not found"),
            )
        })?;
    guard
        .set_filter_enabled(src_id, filter_id, enabled)
        .map_err(map_engine_error)?;
    Ok(None)
}

// -----------------------------------------------------------------------------
// UI Handlers
// -----------------------------------------------------------------------------

fn handle_get_studio_mode_enabled(engine: &Arc<RwLock<StudioEngine>>) -> HandlerResult {
    let enabled = engine.read().global.ui.studio_mode;
    Ok(Some(json!({ "studioModeEnabled": enabled })))
}

fn handle_set_studio_mode_enabled(
    engine: &Arc<RwLock<StudioEngine>>,
    data: Option<&Value>,
) -> HandlerResult {
    let map = req_obj(data)?;
    let enabled = req_bool(map, "studioModeEnabled")?;
    engine.write().set_studio_mode(enabled);
    Ok(None)
}

// -----------------------------------------------------------------------------
// Stream / Record / ReplayBuffer Handlers
// -----------------------------------------------------------------------------

fn handle_get_stream_status(engine: &Arc<RwLock<StudioEngine>>) -> HandlerResult {
    let guard = engine.read();
    let st = &guard.telemetry.stream;
    Ok(Some(json!({
        "outputActive": guard.streaming,
        "outputReconnecting": st.reconnecting,
        "outputTimecode": format_timecode(st.active_duration_secs),
        "outputDuration": st.active_duration_secs.saturating_mul(1000),
        "outputCongestion": f64::from(st.congestion),
        "outputBytes": st.total_bytes,
        "outputSkippedFrames": st.dropped_frames,
        "outputTotalFrames": st.total_frames,
    })))
}

fn handle_start_stream(engine: &Arc<RwLock<StudioEngine>>) -> HandlerResult {
    let mut guard = engine.write();
    if guard.streaming {
        return Err((
            RequestStatusCode::OutputRunning,
            "stream output is already active".to_owned(),
        ));
    }
    guard.streaming = true;
    guard.telemetry.stream.active = true;
    guard.events.publish(EngineEvent::StreamStateChanged {
        active: true,
        state_str: "OBS_WEBSOCKET_OUTPUT_STARTED".to_owned(),
    });
    Ok(None)
}

fn handle_stop_stream(engine: &Arc<RwLock<StudioEngine>>) -> HandlerResult {
    let mut guard = engine.write();
    if !guard.streaming {
        return Err((
            RequestStatusCode::OutputNotRunning,
            "stream output is not active".to_owned(),
        ));
    }
    guard.streaming = false;
    guard.telemetry.stream.active = false;
    guard.events.publish(EngineEvent::StreamStateChanged {
        active: false,
        state_str: "OBS_WEBSOCKET_OUTPUT_STOPPED".to_owned(),
    });
    Ok(None)
}

fn handle_toggle_stream(engine: &Arc<RwLock<StudioEngine>>) -> HandlerResult {
    let mut guard = engine.write();
    let next = !guard.streaming;
    guard.streaming = next;
    guard.telemetry.stream.active = next;
    guard.events.publish(EngineEvent::StreamStateChanged {
        active: next,
        state_str: if next {
            "OBS_WEBSOCKET_OUTPUT_STARTED".to_owned()
        } else {
            "OBS_WEBSOCKET_OUTPUT_STOPPED".to_owned()
        },
    });
    Ok(Some(json!({ "outputActive": next })))
}

fn handle_get_record_status(engine: &Arc<RwLock<StudioEngine>>) -> HandlerResult {
    let guard = engine.read();
    let rec = &guard.telemetry.record;
    Ok(Some(json!({
        "outputActive": guard.recording,
        "outputPaused": guard.recording_paused,
        "outputTimecode": format_timecode(rec.active_duration_secs),
        "outputDuration": rec.active_duration_secs.saturating_mul(1000),
        "outputBytes": rec.total_bytes,
    })))
}

fn handle_start_record(engine: &Arc<RwLock<StudioEngine>>) -> HandlerResult {
    let mut guard = engine.write();
    if guard.recording {
        return Err((
            RequestStatusCode::OutputRunning,
            "record output is already active".to_owned(),
        ));
    }
    guard.recording = true;
    guard.recording_paused = false;
    guard.telemetry.record.active = true;
    guard.telemetry.record.paused = false;
    let path = active_record_path(&guard);
    guard.events.publish(EngineEvent::RecordStateChanged {
        active: true,
        paused: false,
        output_path: if path.is_empty() { None } else { Some(path) },
    });
    Ok(None)
}

fn handle_stop_record(engine: &Arc<RwLock<StudioEngine>>) -> HandlerResult {
    let mut guard = engine.write();
    if !guard.recording {
        return Err((
            RequestStatusCode::OutputNotRunning,
            "record output is not active".to_owned(),
        ));
    }
    guard.recording = false;
    guard.recording_paused = false;
    guard.telemetry.record.active = false;
    guard.telemetry.record.paused = false;
    let path = active_record_path(&guard);
    guard.events.publish(EngineEvent::RecordStateChanged {
        active: false,
        paused: false,
        output_path: Some(path.clone()),
    });
    Ok(Some(json!({ "outputPath": path })))
}

fn handle_toggle_record(engine: &Arc<RwLock<StudioEngine>>) -> HandlerResult {
    let mut guard = engine.write();
    let next = !guard.recording;
    guard.recording = next;
    guard.recording_paused = false;
    guard.telemetry.record.active = next;
    guard.telemetry.record.paused = false;
    let path = active_record_path(&guard);
    guard.events.publish(EngineEvent::RecordStateChanged {
        active: next,
        paused: false,
        output_path: if path.is_empty() { None } else { Some(path) },
    });
    Ok(Some(json!({ "outputActive": next })))
}

fn handle_toggle_record_pause(engine: &Arc<RwLock<StudioEngine>>) -> HandlerResult {
    let mut guard = engine.write();
    if !guard.recording {
        return Err((
            RequestStatusCode::OutputNotRunning,
            "record output is not active".to_owned(),
        ));
    }
    let next_paused = !guard.recording_paused;
    guard.recording_paused = next_paused;
    guard.telemetry.record.paused = next_paused;
    let path = active_record_path(&guard);
    guard.events.publish(EngineEvent::RecordStateChanged {
        active: true,
        paused: next_paused,
        output_path: if path.is_empty() { None } else { Some(path) },
    });
    Ok(Some(json!({ "outputPaused": next_paused })))
}

fn handle_get_replay_buffer_status(engine: &Arc<RwLock<StudioEngine>>) -> HandlerResult {
    let active = engine.read().replay_buffer_active;
    Ok(Some(json!({ "outputActive": active })))
}

fn handle_start_replay_buffer(engine: &Arc<RwLock<StudioEngine>>) -> HandlerResult {
    let mut guard = engine.write();
    if guard.replay_buffer_active {
        return Err((
            RequestStatusCode::OutputRunning,
            "replay buffer is already active".to_owned(),
        ));
    }
    guard.replay_buffer_active = true;
    guard
        .events
        .publish(EngineEvent::ReplayBufferStateChanged { active: true });
    Ok(None)
}

fn handle_stop_replay_buffer(engine: &Arc<RwLock<StudioEngine>>) -> HandlerResult {
    let mut guard = engine.write();
    if !guard.replay_buffer_active {
        return Err((
            RequestStatusCode::OutputNotRunning,
            "replay buffer is not active".to_owned(),
        ));
    }
    guard.replay_buffer_active = false;
    guard
        .events
        .publish(EngineEvent::ReplayBufferStateChanged { active: false });
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use robs_core::{
        EventSubscription, FilterRecord, HotkeyAction, HotkeyBinding, SourceCaps, SourceKind,
    };

    fn new_engine() -> Arc<RwLock<StudioEngine>> {
        Arc::new(RwLock::new(StudioEngine::new_default()))
    }

    fn call(
        engine: &Arc<RwLock<StudioEngine>>,
        request_type: &str,
        request_data: Option<Value>,
    ) -> RequestResponseData {
        dispatch_request(
            engine,
            &RequestData {
                request_type: request_type.to_owned(),
                request_id: "req-1".to_owned(),
                request_data,
            },
        )
    }

    #[test]
    fn general_requests_work_and_errors_are_structured() {
        let engine = new_engine();
        {
            let mut g = engine.write();
            g.telemetry.active_fps = 59.94;
            g.telemetry.render_total_frames = 1000;
            g.telemetry.render_missed_frames = 2;
            g.profile.hotkeys.register(HotkeyBinding::new(
                "studio.start_stream",
                "Start Stream",
                HotkeyAction::StartStreaming,
            ));
        }
        let (_sub, rx) = engine.read().events.subscribe(EventSubscription::GENERAL);

        let ver = call(&engine, "GetVersion", None);
        assert!(ver.request_status.result);
        let d = ver.response_data.unwrap();
        assert_eq!(d["rpcVersion"], RPC_VERSION);
        assert!(d["availableRequests"].as_array().unwrap().len() >= 50);

        let stats = call(&engine, "GetStats", None);
        assert!(stats.request_status.result);
        assert_eq!(stats.response_data.unwrap()["renderSkippedFrames"], 2);

        let hotkeys = call(&engine, "GetHotkeyList", None);
        assert!(hotkeys.request_status.result);
        assert_eq!(
            hotkeys.response_data.unwrap()["hotkeys"],
            json!(["studio.start_stream"])
        );

        let custom = call(
            &engine,
            "BroadcastCustomEvent",
            Some(json!({ "eventData": { "hello": 42 } })),
        );
        assert!(custom.request_status.result);
        assert!(matches!(
            rx.try_recv(),
            Ok(EngineEvent::CustomEvent { data }) if data == json!({"hello": 42})
        ));

        // Missing & unknown request types.
        let missing = call(&engine, "", None);
        assert!(!missing.request_status.result);
        assert_eq!(
            missing.request_status.code,
            RequestStatusCode::MissingRequestType.as_u32()
        );

        let unknown = call(&engine, "NoSuchRequest", None);
        assert!(!unknown.request_status.result);
        assert_eq!(
            unknown.request_status.code,
            RequestStatusCode::UnknownRequestType.as_u32()
        );
    }

    #[test]
    fn scenes_studio_mode_and_transitions_end_to_end() {
        let engine = new_engine();

        // Create second scene.
        let created = call(&engine, "CreateScene", Some(json!({ "sceneName": "Gaming" })));
        assert!(created.request_status.result);
        assert!(created.response_data.unwrap()["sceneUuid"].is_string());

        // Duplicate rejected with 601.
        let dup = call(&engine, "CreateScene", Some(json!({ "sceneName": "Gaming" })));
        assert!(!dup.request_status.result);
        assert_eq!(
            dup.request_status.code,
            RequestStatusCode::ResourceAlreadyExists.as_u32()
        );

        // Preview requests fail while Studio Mode is off.
        let preview_err = call(&engine, "GetCurrentPreviewScene", None);
        assert_eq!(
            preview_err.request_status.code,
            RequestStatusCode::StudioModeNotActive.as_u32()
        );
        let trigger_err = call(&engine, "TriggerStudioModeTransition", None);
        assert_eq!(
            trigger_err.request_status.code,
            RequestStatusCode::StudioModeNotActive.as_u32()
        );

        // Enable Studio Mode, set preview to Gaming, trigger transition.
        assert!(
            call(
                &engine,
                "SetStudioModeEnabled",
                Some(json!({ "studioModeEnabled": true }))
            )
            .request_status
            .result
        );
        assert_eq!(
            call(&engine, "GetStudioModeEnabled", None).response_data.unwrap()["studioModeEnabled"],
            true
        );
        assert!(
            call(
                &engine,
                "SetCurrentPreviewScene",
                Some(json!({ "sceneName": "Gaming" }))
            )
            .request_status
            .result
        );
        assert_eq!(
            call(&engine, "GetCurrentPreviewScene", None).response_data.unwrap()["sceneName"],
            "Gaming"
        );

        // Select Cut transition & duration, trigger Studio Mode transition.
        let tr_list = call(&engine, "GetSceneTransitionList", None);
        assert!(tr_list.response_data.unwrap()["transitions"].as_array().unwrap().len() >= 7);
        assert!(
            call(
                &engine,
                "SetCurrentSceneTransition",
                Some(json!({ "transitionName": "Fade" }))
            )
            .request_status
            .result
        );
        assert!(
            call(
                &engine,
                "SetCurrentSceneTransitionDuration",
                Some(json!({ "transitionDuration": 450 }))
            )
            .request_status
            .result
        );
        assert_eq!(
            call(&engine, "GetCurrentSceneTransition", None)
                .response_data
                .unwrap()["transitionDuration"],
            450
        );

        assert!(call(&engine, "TriggerStudioModeTransition", None).request_status.result);
        assert_eq!(
            call(&engine, "GetCurrentProgramScene", None)
                .response_data
                .unwrap()["sceneName"],
            "Gaming"
        );

        // Rename and remove scene.
        assert!(
            call(
                &engine,
                "SetSceneName",
                Some(json!({ "sceneName": "Gaming", "newSceneName": "LiveGame" }))
            )
            .request_status
            .result
        );
        assert!(
            call(
                &engine,
                "SetCurrentProgramScene",
                Some(json!({ "sceneName": "Scene" }))
            )
            .request_status
            .result
        );
        assert!(
            call(
                &engine,
                "RemoveScene",
                Some(json!({ "sceneName": "LiveGame" }))
            )
            .request_status
            .result
        );
        let list = call(&engine, "GetSceneList", None).response_data.unwrap();
        assert_eq!(list["scenes"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn scene_items_inputs_audio_and_filters() {
        let engine = new_engine();
        let item_id = {
            let mut g = engine.write();
            let scene_id = g.collection.scenes[0].id;
            let src_id = g
                .create_source(
                    "wasapi_input_capture",
                    "Mic",
                    SourceKind::Input,
                    SourceCaps::AUDIO | SourceCaps::VIDEO,
                )
                .expect("create source");
            g.add_filter(src_id, FilterRecord::new("gain_filter", "Boost", true))
                .expect("add filter");
            g.add_source_to_scene(scene_id, src_id)
                .expect("add item")
                .raw()
        };

        // Scene items CRUD + transform.
        let items = call(&engine, "GetSceneItemList", Some(json!({ "sceneName": "Scene" })));
        assert_eq!(items.response_data.unwrap()["sceneItems"].as_array().unwrap().len(), 1);
        assert!(
            call(
                &engine,
                "SetSceneItemEnabled",
                Some(json!({ "sceneName": "Scene", "sceneItemId": item_id, "sceneItemEnabled": false }))
            )
            .request_status
            .result
        );
        assert!(
            call(
                &engine,
                "SetSceneItemLocked",
                Some(json!({ "sceneName": "Scene", "sceneItemId": item_id, "sceneItemLocked": true }))
            )
            .request_status
            .result
        );
        assert!(
            call(
                &engine,
                "SetSceneItemTransform",
                Some(json!({
                    "sceneName": "Scene",
                    "sceneItemId": item_id,
                    "sceneItemTransform": {
                        "positionX": 120.0,
                        "positionY": 240.0,
                        "rotation": 15.0,
                        "boundsType": "OBS_BOUNDS_SCALE_INNER",
                        "boundsWidth": 640.0,
                        "boundsHeight": 360.0,
                        "cropLeft": 10
                    }
                }))
            )
            .request_status
            .result
        );

        // Input list, mute, volume, settings, balance, sync offset, monitor, tracks.
        let inputs = call(
            &engine,
            "GetInputList",
            Some(json!({ "inputKind": "wasapi_input_capture" })),
        );
        assert_eq!(inputs.response_data.unwrap()["inputs"].as_array().unwrap().len(), 1);

        assert!(
            call(&engine, "SetInputMute", Some(json!({ "inputName": "Mic", "inputMuted": true })))
                .request_status
                .result
        );
        assert_eq!(
            call(&engine, "GetInputMute", Some(json!({ "inputName": "Mic" })))
                .response_data
                .unwrap()["inputMuted"],
            true
        );
        assert_eq!(
            call(&engine, "ToggleInputMute", Some(json!({ "inputName": "Mic" })))
                .response_data
                .unwrap()["inputMuted"],
            false
        );

        assert!(
            call(
                &engine,
                "SetInputVolume",
                Some(json!({ "inputName": "Mic", "inputVolumeDb": -6.0 }))
            )
            .request_status
            .result
        );
        let vol = call(&engine, "GetInputVolume", Some(json!({ "inputName": "Mic" })))
            .response_data
            .unwrap();
        assert!((vol["inputVolumeDb"].as_f64().unwrap() - (-6.0)).abs() < 0.05);

        assert!(
            call(
                &engine,
                "SetInputSettings",
                Some(json!({ "inputName": "Mic", "inputSettings": { "device_id": "default" } }))
            )
            .request_status
            .result
        );
        assert_eq!(
            call(&engine, "GetInputSettings", Some(json!({ "inputName": "Mic" })))
                .response_data
                .unwrap()["inputSettings"]["device_id"],
            "default"
        );

        assert!(
            call(
                &engine,
                "SetInputAudioBalance",
                Some(json!({ "inputName": "Mic", "inputAudioBalance": 0.25 }))
            )
            .request_status
            .result
        );
        assert!(
            (call(&engine, "GetInputAudioBalance", Some(json!({ "inputName": "Mic" })))
                .response_data
                .unwrap()["inputAudioBalance"]
                .as_f64()
                .unwrap()
                - 0.25)
                .abs()
                < 1e-6
        );

        assert!(
            call(
                &engine,
                "SetInputAudioSyncOffset",
                Some(json!({ "inputName": "Mic", "inputAudioSyncOffset": -75 }))
            )
            .request_status
            .result
        );
        assert_eq!(
            call(
                &engine,
                "GetInputAudioSyncOffset",
                Some(json!({ "inputName": "Mic" }))
            )
            .response_data
            .unwrap()["inputAudioSyncOffset"],
            -75
        );

        assert!(
            call(
                &engine,
                "SetInputAudioMonitorType",
                Some(json!({ "inputName": "Mic", "monitorType": "OBS_MONITORING_TYPE_MONITOR_ONLY" }))
            )
            .request_status
            .result
        );
        assert_eq!(
            call(
                &engine,
                "GetInputAudioMonitorType",
                Some(json!({ "inputName": "Mic" }))
            )
            .response_data
            .unwrap()["monitorType"],
            "OBS_MONITORING_TYPE_MONITOR_ONLY"
        );

        assert!(
            call(
                &engine,
                "SetInputAudioTracks",
                Some(json!({ "inputName": "Mic", "inputAudioTracks": { "2": false, "6": false } }))
            )
            .request_status
            .result
        );
        let tracks = call(
            &engine,
            "GetInputAudioTracks",
            Some(json!({ "inputName": "Mic" })),
        )
        .response_data
        .unwrap()["inputAudioTracks"]
            .clone();
        assert_eq!(tracks["1"], true);
        assert_eq!(tracks["2"], false);
        assert_eq!(tracks["6"], false);

        // Filters.
        assert!(
            call(
                &engine,
                "SetSourceFilterEnabled",
                Some(json!({ "sourceName": "Mic", "filterName": "Boost", "filterEnabled": false }))
            )
            .request_status
            .result
        );
        let filters = call(&engine, "GetSourceFilterList", Some(json!({ "sourceName": "Mic" })))
            .response_data
            .unwrap();
        assert_eq!(filters["filters"][0]["filterEnabled"], false);

        // Remove scene item.
        assert!(
            call(
                &engine,
                "RemoveSceneItem",
                Some(json!({ "sceneName": "Scene", "sceneItemId": item_id }))
            )
            .request_status
            .result
        );
    }

    #[test]
    fn output_controls_and_batch_halt_on_failure() {
        let engine = new_engine();

        // Stream lifecycle.
        assert!(call(&engine, "StartStream", None).request_status.result);
        assert_eq!(
            call(&engine, "StartStream", None).request_status.code,
            RequestStatusCode::OutputRunning.as_u32()
        );
        assert_eq!(
            call(&engine, "GetStreamStatus", None).response_data.unwrap()["outputActive"],
            true
        );
        assert!(call(&engine, "StopStream", None).request_status.result);
        assert_eq!(
            call(&engine, "StopStream", None).request_status.code,
            RequestStatusCode::OutputNotRunning.as_u32()
        );
        assert_eq!(
            call(&engine, "ToggleStream", None).response_data.unwrap()["outputActive"],
            true
        );

        // Record lifecycle.
        assert!(call(&engine, "StartRecord", None).request_status.result);
        assert_eq!(
            call(&engine, "ToggleRecordPause", None).response_data.unwrap()["outputPaused"],
            true
        );
        assert_eq!(
            call(&engine, "GetRecordStatus", None).response_data.unwrap()["outputPaused"],
            true
        );
        assert!(call(&engine, "StopRecord", None).request_status.result);
        assert_eq!(
            call(&engine, "ToggleRecordPause", None).request_status.code,
            RequestStatusCode::OutputNotRunning.as_u32()
        );
        assert_eq!(
            call(&engine, "ToggleRecord", None).response_data.unwrap()["outputActive"],
            true
        );

        // Replay buffer lifecycle.
        assert!(call(&engine, "StartReplayBuffer", None).request_status.result);
        assert_eq!(
            call(&engine, "GetReplayBufferStatus", None)
                .response_data
                .unwrap()["outputActive"],
            true
        );
        assert!(call(&engine, "StopReplayBuffer", None).request_status.result);

        // Batch with halt_on_failure = true stops at failure.
        let batch = RequestBatchData {
            request_id: "batch-1".into(),
            halt_on_failure: Some(true),
            execution_type: Some(0),
            requests: vec![
                RequestData {
                    request_type: "CreateScene".into(),
                    request_id: "b1".into(),
                    request_data: Some(json!({ "sceneName": "BatchA" })),
                },
                RequestData {
                    request_type: "CreateScene".into(),
                    request_id: "b2".into(),
                    request_data: Some(json!({ "sceneName": "BatchA" })), // duplicate -> fails
                },
                RequestData {
                    request_type: "CreateScene".into(),
                    request_id: "b3".into(),
                    request_data: Some(json!({ "sceneName": "BatchShouldNotRun" })),
                },
            ],
        };
        let resp = dispatch_batch(&engine, &batch);
        assert_eq!(resp.request_id, "batch-1");
        assert_eq!(resp.results.len(), 2);
        assert!(resp.results[0].request_status.result);
        assert!(!resp.results[1].request_status.result);
        assert!(
            !engine
                .read()
                .collection
                .scenes
                .iter()
                .any(|s| s.name == "BatchShouldNotRun")
        );
    }
}
