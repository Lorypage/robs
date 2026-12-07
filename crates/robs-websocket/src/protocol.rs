//! Clean-room OBS WebSocket v5 wire protocol definitions and [`EngineEvent`] mapping.
//!
//! Every frame transmitted over the WebSocket connection follows the OBS WebSocket v5
//! JSON envelope `{ "op": <u8>, "d": { ... } }` represented by [`WsMessage`].

use robs_core::{EngineEvent, MonitoringType};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Advertised OBS WebSocket protocol compatibility version.
pub const OBS_WEBSOCKET_VERSION: &str = "5.5.4";

/// Supported OBS WebSocket v5 RPC protocol version.
pub const RPC_VERSION: u32 = 1;

/// WebSocket close code: server was unable to decode the incoming message.
pub const CLOSE_CODE_UNABLE_TO_DECODE: u16 = 4002;
/// WebSocket close code: incoming message omitted a required data field.
pub const CLOSE_CODE_MISSING_DATA_FIELD: u16 = 4005;
/// WebSocket close code: incoming message contained an invalid data field type.
pub const CLOSE_CODE_INVALID_DATA_FIELD_TYPE: u16 = 4006;
/// WebSocket close code: incoming message used an unknown opcode.
pub const CLOSE_CODE_UNKNOWN_OPCODE: u16 = 4004;
/// WebSocket close code: client sent a non-Identify message before identifying.
pub const CLOSE_CODE_NOT_IDENTIFIED: u16 = 4007;
/// WebSocket close code: client sent `Identify` more than once on the same session.
pub const CLOSE_CODE_ALREADY_IDENTIFIED: u16 = 4008;
/// WebSocket close code: SHA-256 authentication verification failed.
pub const CLOSE_CODE_AUTH_FAILED: u16 = 4009;
/// WebSocket close code: client requested an unsupported RPC version.
pub const CLOSE_CODE_UNSUPPORTED_RPC_VERSION: u16 = 4010;

/// OBS WebSocket v5 message operation codes.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum WsOpCode {
    /// Initial server greeting containing protocol version and optional auth challenge.
    Hello = 0,
    /// Client handshake response with RPC version, auth digest, and event subscriptions.
    Identify = 1,
    /// Server acknowledgement confirming a completed `Identify` or `Reidentify` handshake.
    Identified = 2,
    /// Client request to update active event subscription flags on an identified session.
    Reidentify = 3,
    /// Server-pushed domain event matching the client's subscription bitmask.
    Event = 5,
    /// Client RPC request targeting the studio engine.
    Request = 6,
    /// Server response to a single [`WsOpCode::Request`].
    RequestResponse = 7,
    /// Client batch containing multiple ordered RPC requests.
    RequestBatch = 8,
    /// Server response containing ordered results for a [`WsOpCode::RequestBatch`].
    RequestBatchResponse = 9,
}

impl WsOpCode {
    /// Returns the numeric wire value of this opcode.
    #[must_use]
    pub const fn as_u8(self) -> u8 {
        self as u8
    }
}

impl From<WsOpCode> for u8 {
    fn from(code: WsOpCode) -> Self {
        code as u8
    }
}

impl TryFrom<u8> for WsOpCode {
    type Error = u8;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(Self::Hello),
            1 => Ok(Self::Identify),
            2 => Ok(Self::Identified),
            3 => Ok(Self::Reidentify),
            5 => Ok(Self::Event),
            6 => Ok(Self::Request),
            7 => Ok(Self::RequestResponse),
            8 => Ok(Self::RequestBatch),
            9 => Ok(Self::RequestBatchResponse),
            other => Err(other),
        }
    }
}

/// Top-level OBS WebSocket v5 JSON envelope (`{ "op": <u8>, "d": { ... } }`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WsMessage {
    /// Numeric operation code corresponding to [`WsOpCode`].
    pub op: u8,
    /// Operation-specific JSON payload object.
    pub d: Value,
}

impl WsMessage {
    /// Constructs a [`WsMessage`] by serializing `payload` for the given [`WsOpCode`].
    ///
    /// # Errors
    ///
    /// Returns a [`serde_json::Error`] if `payload` fails to serialize.
    pub fn from_payload<T: Serialize>(op: WsOpCode, payload: &T) -> serde_json::Result<Self> {
        Ok(Self {
            op: op.as_u8(),
            d: serde_json::to_value(payload)?,
        })
    }

    /// Attempts to decode [`Self::op`] into a known [`WsOpCode`].
    #[must_use]
    pub fn op_code(&self) -> Option<WsOpCode> {
        WsOpCode::try_from(self.op).ok()
    }
}

/// Authentication challenge parameters included in [`HelloData`] when auth is enabled.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthChallenge {
    /// Base64-encoded random challenge nonce for this connection.
    pub challenge: String,
    /// Base64-encoded random salt combined with the shared password.
    pub salt: String,
}

/// Payload for [`WsOpCode::Hello`] (`op = 0`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HelloData {
    /// OBS WebSocket protocol version string (e.g. `"5.5.4"`).
    pub obs_web_socket_version: String,
    /// Supported RPC version (currently `1`).
    pub rpc_version: u32,
    /// Present when the server requires SHA-256 challenge-response authentication.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub authentication: Option<AuthChallenge>,
}

/// Payload for [`WsOpCode::Identify`] (`op = 1`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IdentifyData {
    /// Client's requested RPC version.
    pub rpc_version: u32,
    /// Base64-encoded SHA-256 authentication response string when auth is required.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authentication: Option<String>,
    /// Bitmask of [`robs_core::EventSubscription`] categories to receive.
    ///
    /// When omitted, defaults to all standard (non-high-volume) event categories.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_subscriptions: Option<u32>,
}

/// Payload for [`WsOpCode::Identified`] (`op = 2`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IdentifiedData {
    /// Negotiated RPC version agreed upon for this session.
    pub negotiated_rpc_version: u32,
}

/// Payload for [`WsOpCode::Reidentify`] (`op = 3`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReidentifyData {
    /// Updated [`robs_core::EventSubscription`] bitmask.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_subscriptions: Option<u32>,
}

/// Payload for [`WsOpCode::Event`] (`op = 5`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EventData {
    /// Exact OBS WebSocket v5 event name (e.g. `"CurrentProgramSceneChanged"`).
    pub event_type: String,
    /// Subscription category bitmask corresponding to this event.
    pub event_intent: u32,
    /// Structured JSON payload describing the event.
    pub event_data: Value,
}

/// Payload for [`WsOpCode::Request`] (`op = 6`) and items inside [`RequestBatchData`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RequestData {
    /// OBS WebSocket v5 request type name (e.g. `"GetSceneList"`).
    #[serde(default)]
    pub request_type: String,
    /// Client-chosen correlation identifier echoed back in [`RequestResponseData`].
    #[serde(default)]
    pub request_id: String,
    /// Optional JSON object holding request parameters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_data: Option<Value>,
}

/// Standard OBS WebSocket v5 request status codes.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
#[repr(u32)]
pub enum RequestStatusCode {
    /// Request succeeded.
    Success = 100,
    /// Request payload omitted `requestType`.
    MissingRequestType = 203,
    /// Requested `requestType` is not recognized by the server.
    UnknownRequestType = 204,
    /// Uncategorized request processing error.
    GenericError = 205,
    /// A required field was absent from `requestData`.
    MissingRequestField = 300,
    /// A field in `requestData` had an invalid type or out-of-range value.
    InvalidRequestField = 400,
    /// Requested output is already running.
    OutputRunning = 500,
    /// Requested output is not currently running.
    OutputNotRunning = 501,
    /// Operation cannot run while Studio Mode is active.
    StudioModeActive = 505,
    /// Operation requires Studio Mode to be active.
    StudioModeNotActive = 506,
    /// Referenced scene, input, filter, transition, or item was not found.
    ResourceNotFound = 600,
    /// Target scene, input, or resource name already exists.
    ResourceAlreadyExists = 601,
}

impl RequestStatusCode {
    /// Returns the numeric OBS WebSocket v5 status code.
    #[must_use]
    pub const fn as_u32(self) -> u32 {
        self as u32
    }
}

impl From<RequestStatusCode> for u32 {
    fn from(code: RequestStatusCode) -> Self {
        code as u32
    }
}

/// Outcome metadata attached to every [`RequestResponseData`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RequestStatus {
    /// `true` if the request succeeded, `false` otherwise.
    pub result: bool,
    /// Numeric [`RequestStatusCode`] describing the outcome.
    pub code: u32,
    /// Optional human-readable diagnostic comment (typically present on errors).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub comment: Option<String>,
}

impl RequestStatus {
    /// Creates a successful status (`result: true`, `code: 100`).
    #[must_use]
    pub fn ok() -> Self {
        Self {
            result: true,
            code: RequestStatusCode::Success.as_u32(),
            comment: None,
        }
    }

    /// Creates a failure status with the specified [`RequestStatusCode`] and comment.
    #[must_use]
    pub fn error(code: RequestStatusCode, comment: impl Into<String>) -> Self {
        Self {
            result: false,
            code: code.as_u32(),
            comment: Some(comment.into()),
        }
    }
}

/// Payload for [`WsOpCode::RequestResponse`] (`op = 7`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RequestResponseData {
    /// Echoed request type name.
    pub request_type: String,
    /// Echoed client correlation identifier.
    pub request_id: String,
    /// Execution status and diagnostic code.
    pub request_status: RequestStatus,
    /// Optional structured response payload when the request returned data.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub response_data: Option<Value>,
}

/// Payload for [`WsOpCode::RequestBatch`] (`op = 8`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RequestBatchData {
    /// Client-chosen correlation identifier echoed in [`RequestBatchResponseData`].
    pub request_id: String,
    /// When `Some(true)`, stop executing remaining requests after the first failure.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub halt_on_failure: Option<bool>,
    /// OBS WebSocket v5 batch execution mode (`-1` none, `0` serial realtime, `1` serial frame, `2` parallel).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_type: Option<i32>,
    /// Ordered sequence of requests to execute.
    pub requests: Vec<RequestData>,
}

/// Payload for [`WsOpCode::RequestBatchResponse`] (`op = 9`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RequestBatchResponseData {
    /// Echoed batch correlation identifier.
    pub request_id: String,
    /// Ordered list of per-request responses.
    pub results: Vec<RequestResponseData>,
}

/// Converts a [`MonitoringType`] to its exact OBS WebSocket v5 string representation.
#[must_use]
pub const fn monitoring_type_to_str(monitoring: MonitoringType) -> &'static str {
    match monitoring {
        MonitoringType::None => "OBS_MONITORING_TYPE_NONE",
        MonitoringType::MonitorOnly => "OBS_MONITORING_TYPE_MONITOR_ONLY",
        MonitoringType::MonitorAndOutput => "OBS_MONITORING_TYPE_MONITOR_AND_OUTPUT",
    }
}

/// Parses an OBS WebSocket v5 audio monitoring type string into [`MonitoringType`].
#[must_use]
pub fn monitoring_type_from_str(value: &str) -> Option<MonitoringType> {
    match value {
        "OBS_MONITORING_TYPE_NONE" => Some(MonitoringType::None),
        "OBS_MONITORING_TYPE_MONITOR_ONLY" => Some(MonitoringType::MonitorOnly),
        "OBS_MONITORING_TYPE_MONITOR_AND_OUTPUT" => Some(MonitoringType::MonitorAndOutput),
        _ => None,
    }
}

/// Converts a 6-bit audio track bitmask (`bits 0..6`) into the OBS WebSocket v5 JSON map
/// `{ "1": bool, ..., "6": bool }`.
#[must_use]
pub fn audio_tracks_mask_to_json(mask: u8) -> Value {
    json!({
        "1": (mask & (1 << 0)) != 0,
        "2": (mask & (1 << 1)) != 0,
        "3": (mask & (1 << 2)) != 0,
        "4": (mask & (1 << 3)) != 0,
        "5": (mask & (1 << 4)) != 0,
        "6": (mask & (1 << 5)) != 0,
    })
}

/// Converts a decibel value into a JSON-safe finite float (`-inf` maps to `-100.0`).
#[must_use]
pub fn finite_volume_db(db: f32) -> f64 {
    if db.is_finite() {
        f64::from(db)
    } else {
        -100.0
    }
}

/// Converts a [`robs_core::EngineEvent`] into its exact OBS WebSocket v5 [`EventData`] frame.
///
/// Sets `event_type` to the official OBS WebSocket v5 event identifier, `event_intent`
/// to the event's [`robs_core::EventSubscription`] bitmask, and `event_data` to the
/// structured camelCase JSON payload.
#[must_use]
pub fn engine_event_to_ws(ev: &EngineEvent) -> EventData {
    let event_intent = ev.subscription().bits();
    let (event_type, event_data) = match ev {
        EngineEvent::SceneCreated { id, name } => (
            "SceneCreated",
            json!({
                "sceneName": name,
                "sceneUuid": id.to_string(),
                "isGroup": false,
            }),
        ),
        EngineEvent::SceneRemoved { id, name } => (
            "SceneRemoved",
            json!({
                "sceneName": name,
                "sceneUuid": id.to_string(),
                "isGroup": false,
            }),
        ),
        EngineEvent::SceneRenamed {
            id,
            old_name,
            new_name,
        } => (
            "SceneNameChanged",
            json!({
                "sceneUuid": id.to_string(),
                "oldSceneName": old_name,
                "sceneName": new_name,
            }),
        ),
        EngineEvent::CurrentProgramSceneChanged { id, name } => (
            "CurrentProgramSceneChanged",
            json!({
                "sceneName": name,
                "sceneUuid": id.to_string(),
            }),
        ),
        EngineEvent::CurrentPreviewSceneChanged { id, name } => (
            "CurrentPreviewSceneChanged",
            json!({
                "sceneName": name,
                "sceneUuid": id.to_string(),
            }),
        ),
        EngineEvent::SceneItemCreated {
            scene_id,
            item_id,
            source_id,
        } => (
            "SceneItemCreated",
            json!({
                "sceneUuid": scene_id.to_string(),
                "sourceUuid": source_id.to_string(),
                "sceneItemId": item_id.raw(),
            }),
        ),
        EngineEvent::SceneItemRemoved { scene_id, item_id } => (
            "SceneItemRemoved",
            json!({
                "sceneUuid": scene_id.to_string(),
                "sceneItemId": item_id.raw(),
            }),
        ),
        EngineEvent::SceneItemEnableStateChanged {
            scene_id,
            item_id,
            visible,
        } => (
            "SceneItemEnableStateChanged",
            json!({
                "sceneUuid": scene_id.to_string(),
                "sceneItemId": item_id.raw(),
                "sceneItemEnabled": visible,
            }),
        ),
        EngineEvent::SceneItemLockStateChanged {
            scene_id,
            item_id,
            locked,
        } => (
            "SceneItemLockStateChanged",
            json!({
                "sceneUuid": scene_id.to_string(),
                "sceneItemId": item_id.raw(),
                "sceneItemLocked": locked,
            }),
        ),
        EngineEvent::SceneItemTransformChanged { scene_id, item_id } => (
            "SceneItemTransformChanged",
            json!({
                "sceneUuid": scene_id.to_string(),
                "sceneItemId": item_id.raw(),
            }),
        ),
        EngineEvent::SceneItemListReindexed { scene_id } => (
            "SceneItemListReindexed",
            json!({
                "sceneUuid": scene_id.to_string(),
            }),
        ),
        EngineEvent::InputCreated { id, name, kind } => (
            "InputCreated",
            json!({
                "inputName": name,
                "inputUuid": id.to_string(),
                "inputKind": kind,
                "unversionedInputKind": kind,
            }),
        ),
        EngineEvent::InputRemoved { id, name } => (
            "InputRemoved",
            json!({
                "inputName": name,
                "inputUuid": id.to_string(),
            }),
        ),
        EngineEvent::InputMuteStateChanged { id, muted } => (
            "InputMuteStateChanged",
            json!({
                "inputUuid": id.to_string(),
                "inputMuted": muted,
            }),
        ),
        EngineEvent::InputVolumeChanged {
            id,
            volume_mul,
            volume_db,
        } => (
            "InputVolumeChanged",
            json!({
                "inputUuid": id.to_string(),
                "inputVolumeMul": volume_mul,
                "inputVolumeDb": finite_volume_db(*volume_db),
            }),
        ),
        EngineEvent::InputAudioBalanceChanged { id, balance } => (
            "InputAudioBalanceChanged",
            json!({
                "inputUuid": id.to_string(),
                "inputAudioBalance": balance,
            }),
        ),
        EngineEvent::InputAudioSyncOffsetChanged { id, sync_offset_ms } => (
            "InputAudioSyncOffsetChanged",
            json!({
                "inputUuid": id.to_string(),
                "inputAudioSyncOffset": sync_offset_ms,
            }),
        ),
        EngineEvent::InputAudioMonitorTypeChanged { id, monitoring } => (
            "InputAudioMonitorTypeChanged",
            json!({
                "inputUuid": id.to_string(),
                "monitorType": monitoring_type_to_str(*monitoring),
            }),
        ),
        EngineEvent::InputAudioTracksChanged { id, tracks_mask } => (
            "InputAudioTracksChanged",
            json!({
                "inputUuid": id.to_string(),
                "inputAudioTracks": audio_tracks_mask_to_json(*tracks_mask),
            }),
        ),
        EngineEvent::CurrentTransitionChanged { id, name } => (
            "CurrentSceneTransitionChanged",
            json!({
                "transitionName": name,
                "transitionUuid": id.to_string(),
            }),
        ),
        EngineEvent::CurrentTransitionDurationChanged { duration_ms } => (
            "CurrentSceneTransitionDurationChanged",
            json!({
                "transitionDuration": duration_ms,
            }),
        ),
        EngineEvent::TransitionStarted { id } => (
            "SceneTransitionStarted",
            json!({
                "transitionUuid": id.to_string(),
            }),
        ),
        EngineEvent::TransitionEnded { id } => (
            "SceneTransitionEnded",
            json!({
                "transitionUuid": id.to_string(),
            }),
        ),
        EngineEvent::SourceFilterCreated {
            source_id,
            filter_id,
            name,
        } => (
            "SourceFilterCreated",
            json!({
                "sourceUuid": source_id.to_string(),
                "filterUuid": filter_id.to_string(),
                "filterName": name,
            }),
        ),
        EngineEvent::SourceFilterRemoved {
            source_id,
            filter_id,
        } => (
            "SourceFilterRemoved",
            json!({
                "sourceUuid": source_id.to_string(),
                "filterUuid": filter_id.to_string(),
            }),
        ),
        EngineEvent::SourceFilterEnableStateChanged {
            source_id,
            filter_id,
            enabled,
        } => (
            "SourceFilterEnableStateChanged",
            json!({
                "sourceUuid": source_id.to_string(),
                "filterUuid": filter_id.to_string(),
                "filterEnabled": enabled,
            }),
        ),
        EngineEvent::StudioModeStateChanged { enabled } => (
            "StudioModeStateChanged",
            json!({
                "studioModeEnabled": enabled,
            }),
        ),
        EngineEvent::StreamStateChanged { active, state_str } => (
            "StreamStateChanged",
            json!({
                "outputActive": active,
                "outputState": state_str,
            }),
        ),
        EngineEvent::RecordStateChanged {
            active,
            paused,
            output_path,
        } => {
            let state_str = match (*active, *paused) {
                (true, true) => "OBS_WEBSOCKET_OUTPUT_PAUSED",
                (true, false) => "OBS_WEBSOCKET_OUTPUT_STARTED",
                (false, _) => "OBS_WEBSOCKET_OUTPUT_STOPPED",
            };
            (
                "RecordStateChanged",
                json!({
                    "outputActive": active,
                    "outputState": state_str,
                    "outputPath": output_path,
                }),
            )
        }
        EngineEvent::ReplayBufferStateChanged { active } => (
            "ReplayBufferStateChanged",
            json!({
                "outputActive": active,
                "outputState": if *active {
                    "OBS_WEBSOCKET_OUTPUT_STARTED"
                } else {
                    "OBS_WEBSOCKET_OUTPUT_STOPPED"
                },
            }),
        ),
        EngineEvent::ReplayBufferSaved { saved_path } => (
            "ReplayBufferSaved",
            json!({
                "savedReplayPath": saved_path,
            }),
        ),
        EngineEvent::ProfileChanged { name } => (
            "CurrentProfileChanged",
            json!({
                "profileName": name,
            }),
        ),
        EngineEvent::SceneCollectionChanged { name } => (
            "CurrentSceneCollectionChanged",
            json!({
                "sceneCollectionName": name,
            }),
        ),
        EngineEvent::CustomEvent { data } => (
            "CustomEvent",
            json!({
                "eventData": data,
            }),
        ),
    };

    EventData {
        event_type: event_type.to_owned(),
        event_intent,
        event_data,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use robs_core::{EventSubscription, FilterId, SceneId, SceneItemId, SourceId, TransitionId};

    #[test]
    fn opcodes_roundtrip_and_reject_reserved_values() {
        let valid = [
            (0u8, WsOpCode::Hello),
            (1, WsOpCode::Identify),
            (2, WsOpCode::Identified),
            (3, WsOpCode::Reidentify),
            (5, WsOpCode::Event),
            (6, WsOpCode::Request),
            (7, WsOpCode::RequestResponse),
            (8, WsOpCode::RequestBatch),
            (9, WsOpCode::RequestBatchResponse),
        ];
        for (raw, code) in valid {
            assert_eq!(WsOpCode::try_from(raw), Ok(code));
            assert_eq!(code.as_u8(), raw);
            assert_eq!(u8::from(code), raw);
        }
        assert_eq!(WsOpCode::try_from(4), Err(4));
        assert_eq!(WsOpCode::try_from(10), Err(10));
        assert_eq!(WsOpCode::try_from(255), Err(255));
    }

    #[test]
    fn wire_envelope_and_payload_camel_case_serialization() {
        let hello = HelloData {
            obs_web_socket_version: OBS_WEBSOCKET_VERSION.to_owned(),
            rpc_version: RPC_VERSION,
            authentication: Some(AuthChallenge {
                challenge: "chg".to_owned(),
                salt: "slt".to_owned(),
            }),
        };
        let msg = WsMessage::from_payload(WsOpCode::Hello, &hello).expect("serialize hello");
        assert_eq!(msg.op, 0);
        assert_eq!(msg.op_code(), Some(WsOpCode::Hello));
        assert_eq!(msg.d["obsWebSocketVersion"], OBS_WEBSOCKET_VERSION);
        assert_eq!(msg.d["rpcVersion"], 1);
        assert_eq!(msg.d["authentication"]["challenge"], "chg");
        assert_eq!(msg.d["authentication"]["salt"], "slt");

        let status_ok = RequestStatus::ok();
        assert!(status_ok.result);
        assert_eq!(status_ok.code, 100);
        assert!(status_ok.comment.is_none());

        let status_err = RequestStatus::error(RequestStatusCode::ResourceNotFound, "missing");
        assert!(!status_err.result);
        assert_eq!(status_err.code, 600);
        assert_eq!(status_err.comment.as_deref(), Some("missing"));
    }

    #[test]
    fn engine_event_to_ws_maps_all_variants() {
        let scene_id = SceneId::new();
        let item_id = SceneItemId::new(7);
        let source_id = SourceId::new();
        let transition_id = TransitionId::new();
        let filter_id = FilterId::new();

        let cases: Vec<(EngineEvent, &str, EventSubscription)> = vec![
            (
                EngineEvent::SceneCreated {
                    id: scene_id,
                    name: "Intro".into(),
                },
                "SceneCreated",
                EventSubscription::SCENES,
            ),
            (
                EngineEvent::SceneRemoved {
                    id: scene_id,
                    name: "Intro".into(),
                },
                "SceneRemoved",
                EventSubscription::SCENES,
            ),
            (
                EngineEvent::SceneRenamed {
                    id: scene_id,
                    old_name: "A".into(),
                    new_name: "B".into(),
                },
                "SceneNameChanged",
                EventSubscription::SCENES,
            ),
            (
                EngineEvent::CurrentProgramSceneChanged {
                    id: scene_id,
                    name: "Live".into(),
                },
                "CurrentProgramSceneChanged",
                EventSubscription::SCENES,
            ),
            (
                EngineEvent::CurrentPreviewSceneChanged {
                    id: scene_id,
                    name: "Next".into(),
                },
                "CurrentPreviewSceneChanged",
                EventSubscription::SCENES,
            ),
            (
                EngineEvent::SceneItemCreated {
                    scene_id,
                    item_id,
                    source_id,
                },
                "SceneItemCreated",
                EventSubscription::SCENE_ITEMS,
            ),
            (
                EngineEvent::SceneItemRemoved { scene_id, item_id },
                "SceneItemRemoved",
                EventSubscription::SCENE_ITEMS,
            ),
            (
                EngineEvent::SceneItemEnableStateChanged {
                    scene_id,
                    item_id,
                    visible: false,
                },
                "SceneItemEnableStateChanged",
                EventSubscription::SCENE_ITEMS,
            ),
            (
                EngineEvent::SceneItemLockStateChanged {
                    scene_id,
                    item_id,
                    locked: true,
                },
                "SceneItemLockStateChanged",
                EventSubscription::SCENE_ITEMS,
            ),
            (
                EngineEvent::SceneItemTransformChanged { scene_id, item_id },
                "SceneItemTransformChanged",
                EventSubscription::SCENE_ITEM_TRANSFORM_CHANGED,
            ),
            (
                EngineEvent::SceneItemListReindexed { scene_id },
                "SceneItemListReindexed",
                EventSubscription::SCENE_ITEMS,
            ),
            (
                EngineEvent::InputCreated {
                    id: source_id,
                    name: "Mic".into(),
                    kind: "wasapi_input_capture".into(),
                },
                "InputCreated",
                EventSubscription::INPUTS,
            ),
            (
                EngineEvent::InputRemoved {
                    id: source_id,
                    name: "Mic".into(),
                },
                "InputRemoved",
                EventSubscription::INPUTS,
            ),
            (
                EngineEvent::InputMuteStateChanged {
                    id: source_id,
                    muted: true,
                },
                "InputMuteStateChanged",
                EventSubscription::INPUTS,
            ),
            (
                EngineEvent::InputVolumeChanged {
                    id: source_id,
                    volume_mul: 0.0,
                    volume_db: f32::NEG_INFINITY,
                },
                "InputVolumeChanged",
                EventSubscription::INPUTS,
            ),
            (
                EngineEvent::InputAudioBalanceChanged {
                    id: source_id,
                    balance: 0.25,
                },
                "InputAudioBalanceChanged",
                EventSubscription::INPUTS,
            ),
            (
                EngineEvent::InputAudioSyncOffsetChanged {
                    id: source_id,
                    sync_offset_ms: -40,
                },
                "InputAudioSyncOffsetChanged",
                EventSubscription::INPUTS,
            ),
            (
                EngineEvent::InputAudioMonitorTypeChanged {
                    id: source_id,
                    monitoring: MonitoringType::MonitorAndOutput,
                },
                "InputAudioMonitorTypeChanged",
                EventSubscription::INPUTS,
            ),
            (
                EngineEvent::InputAudioTracksChanged {
                    id: source_id,
                    tracks_mask: 0b0000_0101,
                },
                "InputAudioTracksChanged",
                EventSubscription::INPUTS,
            ),
            (
                EngineEvent::CurrentTransitionChanged {
                    id: transition_id,
                    name: "Fade".into(),
                },
                "CurrentSceneTransitionChanged",
                EventSubscription::TRANSITIONS,
            ),
            (
                EngineEvent::CurrentTransitionDurationChanged { duration_ms: 450 },
                "CurrentSceneTransitionDurationChanged",
                EventSubscription::TRANSITIONS,
            ),
            (
                EngineEvent::TransitionStarted { id: transition_id },
                "SceneTransitionStarted",
                EventSubscription::TRANSITIONS,
            ),
            (
                EngineEvent::TransitionEnded { id: transition_id },
                "SceneTransitionEnded",
                EventSubscription::TRANSITIONS,
            ),
            (
                EngineEvent::SourceFilterCreated {
                    source_id,
                    filter_id,
                    name: "Gain".into(),
                },
                "SourceFilterCreated",
                EventSubscription::FILTERS,
            ),
            (
                EngineEvent::SourceFilterRemoved {
                    source_id,
                    filter_id,
                },
                "SourceFilterRemoved",
                EventSubscription::FILTERS,
            ),
            (
                EngineEvent::SourceFilterEnableStateChanged {
                    source_id,
                    filter_id,
                    enabled: false,
                },
                "SourceFilterEnableStateChanged",
                EventSubscription::FILTERS,
            ),
            (
                EngineEvent::StudioModeStateChanged { enabled: true },
                "StudioModeStateChanged",
                EventSubscription::UI,
            ),
            (
                EngineEvent::StreamStateChanged {
                    active: true,
                    state_str: "OBS_WEBSOCKET_OUTPUT_STARTED".into(),
                },
                "StreamStateChanged",
                EventSubscription::OUTPUTS,
            ),
            (
                EngineEvent::RecordStateChanged {
                    active: true,
                    paused: true,
                    output_path: Some("/tmp/out.mp4".into()),
                },
                "RecordStateChanged",
                EventSubscription::OUTPUTS,
            ),
            (
                EngineEvent::ReplayBufferStateChanged { active: true },
                "ReplayBufferStateChanged",
                EventSubscription::OUTPUTS,
            ),
            (
                EngineEvent::ReplayBufferSaved {
                    saved_path: "/tmp/replay.mp4".into(),
                },
                "ReplayBufferSaved",
                EventSubscription::OUTPUTS,
            ),
            (
                EngineEvent::ProfileChanged {
                    name: "Gaming".into(),
                },
                "CurrentProfileChanged",
                EventSubscription::CONFIG,
            ),
            (
                EngineEvent::SceneCollectionChanged {
                    name: "Main".into(),
                },
                "CurrentSceneCollectionChanged",
                EventSubscription::CONFIG,
            ),
            (
                EngineEvent::CustomEvent {
                    data: json!({"hello": "world"}),
                },
                "CustomEvent",
                EventSubscription::GENERAL,
            ),
        ];

        for (ev, expected_type, expected_intent) in cases {
            let ws_ev = engine_event_to_ws(&ev);
            assert_eq!(ws_ev.event_type, expected_type);
            assert_eq!(ws_ev.event_intent, expected_intent.bits());
            assert!(ws_ev.event_data.is_object());
        }

        // Verify -inf dB clamps to -100.0 instead of JSON null.
        let vol_ev = engine_event_to_ws(&EngineEvent::InputVolumeChanged {
            id: source_id,
            volume_mul: 0.0,
            volume_db: f32::NEG_INFINITY,
        });
        assert_eq!(vol_ev.event_data["inputVolumeDb"], json!(-100.0));
    }
}
