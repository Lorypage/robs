//! Clean-room Model Context Protocol (MCP) JSON-RPC 2.0 server and stdio bridge for ROBS Studio.
//!
//! Exposes ROBS Studio's live [`StudioEngine`] state, resources, and 26 inspection/editing/control
//! tools to AI assistants over two transports:
//!
//! - **Streamable HTTP** (`POST /mcp`, `GET /health`, `GET /mcp`) bound on `127.0.0.1:4456` by
//!   default via [`start_mcp_server`], strictly opt-in, requiring a constant-time verified
//!   `Authorization: Bearer <token>` header, rejecting cross-origin browser requests (`Origin`)
//!   and non-loopback `Host` headers, and redacting streaming/WebSocket credentials from all
//!   resources and tools.
//! - **Stdio bridge** (`stdin`/`stdout` newline-delimited JSON-RPC 2.0) via
//!   [`run_mcp_stdio_bridge`], optionally forwarding to a running ROBS Studio HTTP server when
//!   `ROBS_MCP_TOKEN` is provided and seamlessly falling back to an offline [`StudioEngine`] with
//!   persistence callback when Studio is not running.
//!
//! Side-effecting runtime actions (recording, streaming, replay buffer, screenshots, config saves,
//! source runtime reloads, audio/filter synchronization) emit typed [`McpRuntimeCommand`]s that
//! `StudioRuntime` drains on every frame tick via [`McpServerHandle::drain_commands`].

use std::io::{self, BufRead, Read, Write};
use std::net::{SocketAddr, TcpStream as StdTcpStream};
use std::sync::Arc;
use std::time::Duration;

use parking_lot::{Mutex, RwLock};
use robs_core::{
    BoundsType, FilterRecord, OutputMode, SceneId, SceneItem, SceneItemId, Settings, SourceCaps,
    SourceId, SourceKind, SourceRecord, StudioEngine, Transform2D,
};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot};
use tracing::{debug, warn};
use uuid::Uuid;

use crate::auth::constant_time_eq;
use crate::protocol::finite_volume_db;

/// Environment variable read by [`run_mcp_stdio_bridge`] for Bearer authentication when
/// forwarding JSON-RPC requests to a live ROBS Studio HTTP MCP server.
pub const MCP_AUTH_TOKEN_ENV: &str = "ROBS_MCP_TOKEN";

/// Generates a fresh 256-bit cryptographically random lowercase hexadecimal Bearer token
/// suitable for authenticating requests to the embedded MCP Streamable HTTP server.
#[must_use]
pub fn generate_mcp_auth_token() -> String {
    let mut bytes = [0u8; 32];
    bytes[..16].copy_from_slice(Uuid::new_v4().as_bytes());
    bytes[16..].copy_from_slice(Uuid::new_v4().as_bytes());
    let mut hex = String::with_capacity(64);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

/// Default TCP port for the ROBS Studio Streamable HTTP MCP server (`4456`).
pub const DEFAULT_MCP_PORT: u16 = 4456;

/// Model Context Protocol specification version advertised during `initialize`.
pub const MCP_PROTOCOL_VERSION: &str = "2024-11-05";

/// Maximum accepted HTTP request size (headers + body) on the MCP HTTP endpoint (16 MiB).
const MAX_HTTP_REQUEST_BYTES: usize = 16 * 1024 * 1024;

/// Maximum time allowed to read a single HTTP request on an accepted TCP connection.
const HTTP_READ_TIMEOUT: Duration = Duration::from_secs(10);

/// Connect timeout used by [`run_mcp_stdio_bridge`] when probing a live ROBS Studio instance.
const STDIO_LIVE_CONNECT_TIMEOUT: Duration = Duration::from_millis(250);

/// Read/write timeout used by [`run_mcp_stdio_bridge`] while forwarding a live HTTP request.
const STDIO_LIVE_IO_TIMEOUT: Duration = Duration::from_secs(5);

/// Live runtime commands emitted by MCP tool invocations for execution by `StudioRuntime`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpRuntimeCommand {
    /// Start local recording output.
    StartRecording,
    /// Stop local recording output.
    StopRecording,
    /// Pause active local recording output.
    PauseRecording,
    /// Resume paused local recording output.
    ResumeRecording,
    /// Start live streaming output.
    StartStreaming,
    /// Stop live streaming output.
    StopStreaming,
    /// Start the replay buffer output.
    StartReplayBuffer,
    /// Stop the replay buffer output.
    StopReplayBuffer,
    /// Save the current replay buffer clip to disk.
    SaveReplayBuffer,
    /// Capture a screenshot of the current program frame.
    TakeScreenshot,
    /// Persist global config, active profile, and scene collection to disk.
    SaveConfig,
    /// Rebuild all live source runtimes, audio mixer routes, and compositor resources.
    RebuildRuntimes,
    /// Synchronize live audio settings (volume, mute, balance, sync offset, mixers) for a source.
    SyncSourceAudio(SourceId),
    /// Synchronize the live audio/video filter chain for a source.
    SyncSourceFilters(SourceId),
    /// Reload a source runtime instance after its settings have been updated.
    ReloadSource(SourceId),
}

/// Network binding and authentication configuration for the embedded MCP Streamable HTTP server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpServerConfig {
    /// Local network interface address to bind (default `"127.0.0.1"`).
    pub bind_addr: String,
    /// TCP listening port (`0` requests an OS-assigned ephemeral port; default `4456`).
    pub port: u16,
    /// Optional Bearer authentication token required in `Authorization: Bearer <token>`.
    ///
    /// When `None` or blank, [`start_mcp_server`] automatically generates a fresh 256-bit
    /// random token via [`generate_mcp_auth_token`] so the HTTP server is never exposed
    /// without authentication.
    pub auth_token: Option<String>,
}

impl Default for McpServerConfig {
    fn default() -> Self {
        Self {
            bind_addr: "127.0.0.1".to_owned(),
            port: DEFAULT_MCP_PORT,
            auth_token: None,
        }
    }
}

/// Handle to a running ROBS Studio MCP Streamable HTTP server.
#[derive(Debug)]
pub struct McpServerHandle {
    local_addr: SocketAddr,
    auth_token: String,
    cmd_rx: Mutex<mpsc::UnboundedReceiver<McpRuntimeCommand>>,
    shutdown_tx: Option<oneshot::Sender<()>>,
    join_handle: Option<tokio::task::JoinHandle<()>>,
}

impl McpServerHandle {
    /// Returns the actual local socket address bound by the MCP HTTP listener.
    #[must_use]
    pub const fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Returns the Bearer authentication token required on all HTTP requests to this server.
    #[must_use]
    pub fn auth_token(&self) -> &str {
        &self.auth_token
    }

    /// Drains all pending [`McpRuntimeCommand`]s queued by MCP tool calls without blocking.
    ///
    /// Intended to be invoked by `StudioRuntime` on each tick so MCP edits and output controls
    /// immediately apply to the live UI, GPU compositor, audio mixer, and recorder.
    #[must_use]
    pub fn drain_commands(&self) -> Vec<McpRuntimeCommand> {
        let mut rx = self.cmd_rx.lock();
        let mut drained = Vec::new();
        while let Ok(cmd) = rx.try_recv() {
            drained.push(cmd);
        }
        drained
    }

    /// Gracefully stops the MCP HTTP server and waits for its accept loop task to exit.
    pub async fn shutdown(mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        if let Some(handle) = self.join_handle.take() {
            let _ = handle.await;
        }
    }
}

impl Drop for McpServerHandle {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
    }
}

/// Starts the asynchronous Streamable HTTP MCP server bound to `cfg.bind_addr:cfg.port`.
///
/// Serves (all endpoints require `Authorization: Bearer <token>`, loopback `Host`, and no
/// browser `Origin` header):
/// - `POST /mcp` and `POST /`: single or batched JSON-RPC 2.0 MCP requests (`200 OK` JSON or
///   `202 Accepted` for notifications).
/// - `GET /health` and `GET /mcp`: JSON server health and metadata payload (`200 OK`).
///
/// # Errors
///
/// Returns an error description if binding the TCP listener fails.
pub async fn start_mcp_server(
    engine: Arc<RwLock<StudioEngine>>,
    cfg: McpServerConfig,
) -> Result<McpServerHandle, String> {
    let listener = TcpListener::bind((cfg.bind_addr.as_str(), cfg.port))
        .await
        .map_err(|err| format!("failed to bind MCP HTTP server on {}:{}: {err}", cfg.bind_addr, cfg.port))?;
    let local_addr = listener
        .local_addr()
        .map_err(|err| format!("failed to query MCP HTTP local address: {err}"))?;

    let effective_token = cfg
        .auth_token
        .map(|t| t.trim().to_owned())
        .filter(|t| !t.is_empty())
        .unwrap_or_else(generate_mcp_auth_token);
    let shared_token: Arc<str> = Arc::from(effective_token.as_str());

    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel::<McpRuntimeCommand>();
    let (shutdown_tx, mut shutdown_rx) = oneshot::channel::<()>();

    let join_handle = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = &mut shutdown_rx => {
                    break;
                }
                accept_res = listener.accept() => {
                    match accept_res {
                        Ok((stream, peer_addr)) => {
                            let conn_engine = Arc::clone(&engine);
                            let conn_cmd_tx = cmd_tx.clone();
                            let conn_token = Arc::clone(&shared_token);
                            tokio::spawn(async move {
                                handle_http_connection(
                                    stream,
                                    peer_addr,
                                    conn_engine,
                                    conn_cmd_tx,
                                    conn_token,
                                )
                                .await;
                            });
                        }
                        Err(err) => {
                            warn!(error = %err, "MCP HTTP accept error");
                        }
                    }
                }
            }
        }
    });

    Ok(McpServerHandle {
        local_addr,
        auth_token: effective_token,
        cmd_rx: Mutex::new(cmd_rx),
        shutdown_tx: Some(shutdown_tx),
        join_handle: Some(join_handle),
    })
}

/// Runs a synchronous newline-delimited JSON-RPC 2.0 MCP bridge over `stdin` and `stdout`.
///
/// For each incoming JSON-RPC request line:
/// 1. Attempts to forward the payload via `POST /mcp HTTP/1.1` to a live running ROBS Studio
///    instance listening on `127.0.0.1:{http_port}` (using a 250 ms connect timeout).
/// 2. If no live instance is reachable, executes the request locally against `offline_engine`
///    and invokes `on_offline_save` after any mutating tool call so edits are persisted to disk.
///
/// Every JSON-RPC response is serialized as a single compact JSON line to `stdout` and flushed
/// immediately.
pub fn run_mcp_stdio_bridge(
    http_port: u16,
    offline_engine: Arc<RwLock<StudioEngine>>,
    on_offline_save: impl Fn(&StudioEngine),
) {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut reader = stdin.lock();
    let mut writer = stdout.lock();
    let mut line = String::new();

    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {}
            Err(err) => {
                warn!(error = %err, "MCP stdio read error");
                break;
            }
        }

        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let response_line: Option<String> = match forward_jsonrpc_over_http(http_port, trimmed) {
            Ok(live_resp) => live_resp,
            Err(_) => {
                // Live ROBS Studio is not reachable; handle locally against offline_engine.
                match serde_json::from_str::<Value>(trimmed) {
                    Ok(req_val) => {
                        let resp_opt = handle_mcp_payload(&offline_engine, None, &req_val);
                        if is_mutating_mcp_payload(&req_val) {
                            let guard = offline_engine.read();
                            on_offline_save(&guard);
                        }
                        resp_opt.and_then(|v| serde_json::to_string(&v).ok())
                    }
                    Err(err) => {
                        let parse_err =
                            jsonrpc_error(Value::Null, -32700, format!("Parse error: {err}"));
                        serde_json::to_string(&parse_err).ok()
                    }
                }
            }
        };

        if let Some(out) = response_line {
            if writeln!(writer, "{out}").is_err() || writer.flush().is_err() {
                break;
            }
        }
    }
}

/// Handles a single MCP JSON-RPC 2.0 request against `engine`.
///
/// Supports:
/// - `initialize`
/// - `notifications/initialized` (and any JSON-RPC notification without an `"id"` -> returns `None`)
/// - `ping`
/// - `resources/list` and `resources/read`
/// - `tools/list` and `tools/call` across all 26 ROBS Studio tools
///
/// Side-effecting tools emit [`McpRuntimeCommand`]s on `cmd_tx` when provided.
#[must_use]
pub fn handle_mcp_jsonrpc(
    engine: &Arc<RwLock<StudioEngine>>,
    cmd_tx: Option<&mpsc::UnboundedSender<McpRuntimeCommand>>,
    request: &Value,
) -> Option<Value> {
    let Some(obj) = request.as_object() else {
        return Some(jsonrpc_error(
            Value::Null,
            -32600,
            "Invalid Request: JSON-RPC message must be an object",
        ));
    };

    let Some(method) = obj.get("method").and_then(Value::as_str) else {
        let id = obj.get("id").cloned().unwrap_or(Value::Null);
        return Some(jsonrpc_error(
            id,
            -32600,
            "Invalid Request: missing string 'method' field",
        ));
    };

    // JSON-RPC 2.0 notifications omit `id` and MUST NOT receive a response.
    let Some(id) = obj.get("id").cloned() else {
        return None;
    };
    if method.starts_with("notifications/") {
        return None;
    }

    let params = obj.get("params");

    let response = match method {
        "initialize" => jsonrpc_result(
            id,
            json!({
                "protocolVersion": MCP_PROTOCOL_VERSION,
                "capabilities": {
                    "tools": {},
                    "resources": {}
                },
                "serverInfo": {
                    "name": "robs-studio-mcp",
                    "version": env!("CARGO_PKG_VERSION")
                }
            }),
        ),
        "ping" => jsonrpc_result(id, json!({})),
        "resources/list" => jsonrpc_result(id, json!({ "resources": mcp_resources_list() })),
        "resources/read" => handle_resources_read(engine, id, params),
        "tools/list" => jsonrpc_result(id, json!({ "tools": mcp_tools_list() })),
        "tools/call" => handle_tools_call(engine, cmd_tx, id, params),
        other => jsonrpc_error(id, -32601, format!("Method not found: '{other}'")),
    };

    Some(response)
}

/// Dispatches either a single JSON-RPC request or a JSON-RPC 2.0 batch array.
fn handle_mcp_payload(
    engine: &Arc<RwLock<StudioEngine>>,
    cmd_tx: Option<&mpsc::UnboundedSender<McpRuntimeCommand>>,
    payload: &Value,
) -> Option<Value> {
    match payload {
        Value::Array(items) => {
            if items.is_empty() {
                return Some(jsonrpc_error(
                    Value::Null,
                    -32600,
                    "Invalid Request: empty JSON-RPC batch",
                ));
            }
            let mut responses = Vec::with_capacity(items.len());
            for item in items {
                if let Some(resp) = handle_mcp_jsonrpc(engine, cmd_tx, item) {
                    responses.push(resp);
                }
            }
            if responses.is_empty() {
                None
            } else {
                Some(Value::Array(responses))
            }
        }
        other => handle_mcp_jsonrpc(engine, cmd_tx, other),
    }
}

/// Returns `true` if the JSON-RPC payload contains at least one mutating MCP tool call.
fn is_mutating_mcp_payload(payload: &Value) -> bool {
    match payload {
        Value::Array(items) => items.iter().any(is_mutating_mcp_request),
        other => is_mutating_mcp_request(other),
    }
}

fn is_mutating_mcp_request(request: &Value) -> bool {
    let Some(obj) = request.as_object() else {
        return false;
    };
    if obj.get("method").and_then(Value::as_str) != Some("tools/call") {
        return false;
    }
    let Some(tool_name) = obj
        .get("params")
        .and_then(|p| p.get("name"))
        .and_then(Value::as_str)
    else {
        return false;
    };
    !matches!(
        tool_name,
        "get_studio_status"
            | "list_scenes"
            | "list_sources"
            | "get_source_settings"
            | "list_scene_items"
            | "list_audio_sources"
            | "get_profile_settings"
    )
}

// -----------------------------------------------------------------------------
// JSON-RPC Helpers
// -----------------------------------------------------------------------------

fn jsonrpc_result(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result
    })
}

fn jsonrpc_error(id: Value, code: i64, message: impl Into<String>) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message.into()
        }
    })
}

fn send_cmd(cmd_tx: Option<&mpsc::UnboundedSender<McpRuntimeCommand>>, cmd: McpRuntimeCommand) {
    if let Some(tx) = cmd_tx {
        let _ = tx.send(cmd);
    }
}

// -----------------------------------------------------------------------------
// MCP Resources
// -----------------------------------------------------------------------------

fn mcp_resources_list() -> Value {
    json!([
        {
            "uri": "robs://status",
            "name": "ROBS Studio Status",
            "description": "Live Studio status including active/preview scenes, Studio Mode, recording/streaming states, and performance telemetry.",
            "mimeType": "application/json"
        },
        {
            "uri": "robs://collection",
            "name": "Active Scene Collection",
            "description": "Full active scene collection with all scenes, scene items, transforms, sources, filters, and transitions.",
            "mimeType": "application/json"
        },
        {
            "uri": "robs://profile",
            "name": "Active Profile Configuration",
            "description": "Active profile configuration covering video canvas, audio mixer, stream ingest, simple/advanced output, network, and WebSocket settings.",
            "mimeType": "application/json"
        },
        {
            "uri": "robs://global",
            "name": "Global Studio Configuration",
            "description": "Application-wide ROBS Studio preferences, dock layout, theme, Studio Mode, and accessibility settings.",
            "mimeType": "application/json"
        }
    ])
}

fn handle_resources_read(
    engine: &Arc<RwLock<StudioEngine>>,
    id: Value,
    params: Option<&Value>,
) -> Value {
    let Some(uri) = params
        .and_then(|p| p.get("uri"))
        .and_then(Value::as_str)
    else {
        return jsonrpc_error(id, -32602, "Invalid params: missing string 'uri'");
    };

    let guard = engine.read();
    let content_res: Result<String, (i64, String)> = match uri {
        "robs://status" => serde_json::to_string_pretty(&build_studio_status(&guard))
            .map_err(|e| (-32603, format!("Failed to serialize status: {e}"))),
        "robs://collection" => serde_json::to_string_pretty(&guard.collection)
            .map_err(|e| (-32603, format!("Failed to serialize collection: {e}"))),
        "robs://profile" => sanitize_profile_for_mcp(&guard.profile)
            .and_then(|val| {
                serde_json::to_string_pretty(&val)
                    .map_err(|e| format!("Failed to serialize profile: {e}"))
            })
            .map_err(|e| (-32603, e)),
        "robs://global" => serde_json::to_string_pretty(&guard.global)
            .map_err(|e| (-32603, format!("Failed to serialize global config: {e}"))),
        other => Err((-32002, format!("Resource not found: '{other}'"))),
    };

    match content_res {
        Ok(text) => jsonrpc_result(
            id,
            json!({
                "contents": [
                    {
                        "uri": uri,
                        "mimeType": "application/json",
                        "text": text
                    }
                ]
            }),
        ),
        Err((code, msg)) => jsonrpc_error(id, code, msg),
    }
}

// -----------------------------------------------------------------------------
// MCP Tool Schemas (All 26 Tools)
// -----------------------------------------------------------------------------

fn mcp_tools_list() -> Value {
    json!([
        {
            "name": "get_studio_status",
            "description": "Get live ROBS Studio status including active profile/collection, active/preview scenes, Studio Mode, recording/streaming/replay/virtual-cam states, FPS, CPU, memory, and missed frames.",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        },
        {
            "name": "list_scenes",
            "description": "List all scenes in the active scene collection with their IDs, item counts, and active/preview markers.",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        },
        {
            "name": "create_scene",
            "description": "Create a new empty scene in the active scene collection.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": {
                        "type": "string",
                        "description": "Unique display name for the new scene."
                    }
                },
                "required": ["name"],
                "additionalProperties": false
            }
        },
        {
            "name": "remove_scene",
            "description": "Remove a scene by name or UUID (cannot remove the last remaining scene).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "scene_name": {
                        "type": "string",
                        "description": "Name of the scene to remove."
                    },
                    "scene_id": {
                        "type": "string",
                        "description": "UUID of the scene to remove."
                    }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "set_current_scene",
            "description": "Switch the active live (Program) scene or the Studio Mode Preview scene.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "scene_name": {
                        "type": "string",
                        "description": "Name of the target scene."
                    },
                    "scene_id": {
                        "type": "string",
                        "description": "UUID of the target scene."
                    },
                    "preview_only": {
                        "type": "boolean",
                        "description": "When true, updates only the Studio Mode Preview scene instead of Program."
                    }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "set_studio_mode",
            "description": "Enable or disable dual-viewport Studio Mode (Preview + Program workflow).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "enabled": {
                        "type": "boolean",
                        "description": "Whether Studio Mode should be enabled."
                    }
                },
                "required": ["enabled"],
                "additionalProperties": false
            }
        },
        {
            "name": "trigger_transition",
            "description": "Trigger a Studio Mode transition from Program to Preview, optionally selecting transition preset and duration.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "transition_name": {
                        "type": "string",
                        "description": "Optional transition preset name (e.g. 'Cut', 'Fade', 'Swipe', 'Slide')."
                    },
                    "duration_ms": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Optional transition duration in milliseconds."
                    }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "list_sources",
            "description": "List all sources in the active scene collection with their types, capabilities, dimensions, and attached filters.",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        },
        {
            "name": "create_source",
            "description": "Create a new source with inferred video/audio capabilities, apply optional settings, add it to the target or active scene, and rebuild live runtimes.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "type_id": {
                        "type": "string",
                        "description": "Source type identifier (e.g. 'color_source', 'text_source', 'image_source', 'media_source', 'test_pattern', 'wasapi_input_capture', 'display_capture')."
                    },
                    "name": {
                        "type": "string",
                        "description": "Unique display name for the new source."
                    },
                    "scene_name": {
                        "type": "string",
                        "description": "Optional target scene name; defaults to the active edit/program scene."
                    },
                    "settings": {
                        "type": "object",
                        "description": "Optional initial key-value settings object for the source."
                    }
                },
                "required": ["type_id", "name"],
                "additionalProperties": false
            }
        },
        {
            "name": "remove_source",
            "description": "Remove a source and all scene items referencing it from the active scene collection.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "source_name": {
                        "type": "string",
                        "description": "Name of the source to remove."
                    },
                    "source_id": {
                        "type": "string",
                        "description": "UUID of the source to remove."
                    }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "get_source_settings",
            "description": "Read the effective and user-override configuration settings for a source.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "source_name": {
                        "type": "string",
                        "description": "Name of the source."
                    },
                    "source_id": {
                        "type": "string",
                        "description": "UUID of the source."
                    }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "update_source_settings",
            "description": "Merge or replace a source's settings and schedule a live source runtime reload.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "source_name": {
                        "type": "string",
                        "description": "Name of the source."
                    },
                    "source_id": {
                        "type": "string",
                        "description": "UUID of the source."
                    },
                    "settings": {
                        "type": "object",
                        "description": "JSON object containing settings keys and values to apply."
                    },
                    "replace": {
                        "type": "boolean",
                        "description": "When true, replaces all existing user overrides; when false (default), merges into existing settings."
                    }
                },
                "required": ["settings"],
                "additionalProperties": false
            }
        },
        {
            "name": "list_scene_items",
            "description": "List all scene items (back-to-front z-order) in the specified or active scene including transforms, visibility, and lock state.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "scene_name": {
                        "type": "string",
                        "description": "Optional scene name; defaults to the active scene."
                    },
                    "scene_id": {
                        "type": "string",
                        "description": "Optional scene UUID; defaults to the active scene."
                    }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "add_source_to_scene",
            "description": "Add an existing source as a new scene item in the specified or active scene.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "source_name": {
                        "type": "string",
                        "description": "Name of the source to place in the scene."
                    },
                    "source_id": {
                        "type": "string",
                        "description": "UUID of the source to place in the scene."
                    },
                    "scene_name": {
                        "type": "string",
                        "description": "Optional target scene name; defaults to the active scene."
                    },
                    "scene_id": {
                        "type": "string",
                        "description": "Optional target scene UUID; defaults to the active scene."
                    }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "remove_scene_item",
            "description": "Remove a specific scene item by item_id from a scene.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "scene_name": {
                        "type": "string",
                        "description": "Name of the scene containing the item."
                    },
                    "scene_id": {
                        "type": "string",
                        "description": "UUID of the scene containing the item."
                    },
                    "item_id": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Numeric scene item identifier."
                    }
                },
                "required": ["item_id"],
                "additionalProperties": false
            }
        },
        {
            "name": "set_scene_item_transform",
            "description": "Update position, scale, rotation, bounding box, and/or crop insets for a scene item.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "scene_name": {
                        "type": "string",
                        "description": "Name of the scene containing the item."
                    },
                    "scene_id": {
                        "type": "string",
                        "description": "UUID of the scene containing the item."
                    },
                    "item_id": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Numeric scene item identifier."
                    },
                    "pos_x": { "type": "number", "description": "Horizontal canvas position in pixels." },
                    "pos_y": { "type": "number", "description": "Vertical canvas position in pixels." },
                    "scale_x": { "type": "number", "description": "Horizontal scale factor (negative flips horizontally)." },
                    "scale_y": { "type": "number", "description": "Vertical scale factor (negative flips vertically)." },
                    "rot_deg": { "type": "number", "description": "Clockwise rotation in degrees." },
                    "bounds_x": { "type": "number", "minimum": 0, "description": "Bounding-box width in pixels." },
                    "bounds_y": { "type": "number", "minimum": 0, "description": "Bounding-box height in pixels." },
                    "bounds_type": {
                        "type": "string",
                        "description": "Bounding-box fitting mode ('none', 'stretch', 'scale_inner', 'scale_outer', 'scale_to_width', 'scale_to_height', 'max_only', or OBS_BOUNDS_*)."
                    },
                    "crop_left": { "type": "integer", "description": "Left edge crop inset in source pixels." },
                    "crop_top": { "type": "integer", "description": "Top edge crop inset in source pixels." },
                    "crop_right": { "type": "integer", "description": "Right edge crop inset in source pixels." },
                    "crop_bottom": { "type": "integer", "description": "Bottom edge crop inset in source pixels." }
                },
                "required": ["item_id"],
                "additionalProperties": false
            }
        },
        {
            "name": "set_scene_item_visible",
            "description": "Show or hide a scene item in the compositor.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "scene_name": { "type": "string", "description": "Name of the scene containing the item." },
                    "scene_id": { "type": "string", "description": "UUID of the scene containing the item." },
                    "item_id": { "type": "integer", "minimum": 0, "description": "Numeric scene item identifier." },
                    "visible": { "type": "boolean", "description": "Whether the scene item should be visible." }
                },
                "required": ["item_id", "visible"],
                "additionalProperties": false
            }
        },
        {
            "name": "set_scene_item_locked",
            "description": "Lock or unlock canvas editing for a scene item.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "scene_name": { "type": "string", "description": "Name of the scene containing the item." },
                    "scene_id": { "type": "string", "description": "UUID of the scene containing the item." },
                    "item_id": { "type": "integer", "minimum": 0, "description": "Numeric scene item identifier." },
                    "locked": { "type": "boolean", "description": "Whether the scene item should be locked." }
                },
                "required": ["item_id", "locked"],
                "additionalProperties": false
            }
        },
        {
            "name": "list_audio_sources",
            "description": "List all audio-capable sources along with their volume, mute, balance, sync offset, mixer track mask, and visibility in the Audio Mixer.",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        },
        {
            "name": "set_source_audio",
            "description": "Update audio mixer parameters on a source and synchronize them with the live audio engine.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "source_name": { "type": "string", "description": "Name of the audio source." },
                    "source_id": { "type": "string", "description": "UUID of the audio source." },
                    "volume_mul": { "type": "number", "minimum": 0, "description": "Linear amplitude multiplier (1.0 = 0 dB)." },
                    "volume_db": { "type": "number", "description": "Volume in decibels (0.0 dB = unity, <= -100 dB = silence)." },
                    "muted": { "type": "boolean", "description": "Whether the source audio is muted." },
                    "balance": { "type": "number", "minimum": 0, "maximum": 1, "description": "Stereo pan/balance in [0.0, 1.0] (0.5 = center)." },
                    "sync_offset_ms": { "type": "integer", "description": "Audio sync offset in milliseconds." },
                    "hidden_in_mixer": { "type": "boolean", "description": "Hide or show this source in the Audio Mixer dock." },
                    "mixers_mask": { "type": "integer", "minimum": 0, "maximum": 63, "description": "6-bit track routing mask (bits 0..6 correspond to tracks 1..6)." }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "add_filter",
            "description": "Attach an audio or video filter to a source and synchronize the source's live filter chain.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "source_name": { "type": "string", "description": "Name of the target source." },
                    "source_id": { "type": "string", "description": "UUID of the target source." },
                    "filter_type": { "type": "string", "description": "Filter type identifier (e.g. 'gain_filter', 'compressor_filter', 'noise_gate_filter', 'chroma_key_filter', 'color_correction')." },
                    "filter_name": { "type": "string", "description": "Display name for the filter instance." },
                    "settings": { "type": "object", "description": "Optional key-value settings for the filter." }
                },
                "required": ["filter_type", "filter_name"],
                "additionalProperties": false
            }
        },
        {
            "name": "remove_filter",
            "description": "Remove a named filter from a source and synchronize the source's live filter chain.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "source_name": { "type": "string", "description": "Name of the target source." },
                    "source_id": { "type": "string", "description": "UUID of the target source." },
                    "filter_name": { "type": "string", "description": "Display name (or UUID) of the filter to remove." }
                },
                "required": ["filter_name"],
                "additionalProperties": false
            }
        },
        {
            "name": "get_profile_settings",
            "description": "Return the full active profile configuration (video, audio, stream, simple/advanced output, network, and WebSocket settings).",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        },
        {
            "name": "update_video_settings",
            "description": "Update base/output canvas dimensions and/or rational frame rate in the active profile.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "base_width": { "type": "integer", "minimum": 1, "description": "Base compositing canvas width in pixels." },
                    "base_height": { "type": "integer", "minimum": 1, "description": "Base compositing canvas height in pixels." },
                    "output_width": { "type": "integer", "minimum": 1, "description": "Scaled output width in pixels." },
                    "output_height": { "type": "integer", "minimum": 1, "description": "Scaled output height in pixels." },
                    "fps_num": { "type": "integer", "minimum": 1, "description": "Frame rate numerator." },
                    "fps_den": { "type": "integer", "minimum": 1, "description": "Frame rate denominator." }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "update_output_settings",
            "description": "Update recording path, container format, video/audio bitrates, and/or output mode (Simple/Advanced) in the active profile.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "recording_path": { "type": "string", "description": "Directory path for local recordings." },
                    "record_format": { "type": "string", "description": "Recording container format (e.g. 'hybrid_mp4', 'mkv', 'mp4', 'flv')." },
                    "video_bitrate_kbps": { "type": "integer", "minimum": 1, "description": "Target video bitrate in kbps." },
                    "audio_bitrate_kbps": { "type": "integer", "minimum": 1, "description": "Target audio bitrate in kbps." },
                    "output_mode": {
                        "type": "string",
                        "enum": ["Simple", "Advanced"],
                        "description": "Output configuration mode ('Simple' or 'Advanced')."
                    }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "update_appearance_settings",
            "description": "Update live ROBS Studio UI theme, theme variant/style, UI density, and/or font scale.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "theme": { "type": "string", "description": "Theme family (e.g. 'Yami', 'Acri', 'Dark', 'Light', 'System')." },
                    "theme_variant": { "type": "string", "description": "Theme variant/style (e.g. 'Default', 'Grey', 'Light', 'Classic', 'Rachni')." },
                    "density": {
                        "type": "string",
                        "enum": ["Compact", "Classic", "Normal", "Comfortable"],
                        "description": "UI spacing density."
                    },
                    "font_scale": { "type": "number", "minimum": 0.5, "maximum": 2.5, "description": "UI font scale multiplier (1.0 = default)." }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "control_output",
            "description": "Control live recording, streaming, replay buffer, screenshots, or trigger an immediate configuration save.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": [
                            "start_recording",
                            "stop_recording",
                            "pause_recording",
                            "resume_recording",
                            "start_streaming",
                            "stop_streaming",
                            "start_replay_buffer",
                            "stop_replay_buffer",
                            "save_replay_buffer",
                            "take_screenshot",
                            "save_config"
                        ],
                        "description": "Output or runtime control action to execute."
                    }
                },
                "required": ["action"],
                "additionalProperties": false
            }
        }
    ])
}

// -----------------------------------------------------------------------------
// MCP Tool Dispatch
// -----------------------------------------------------------------------------

fn handle_tools_call(
    engine: &Arc<RwLock<StudioEngine>>,
    cmd_tx: Option<&mpsc::UnboundedSender<McpRuntimeCommand>>,
    id: Value,
    params: Option<&Value>,
) -> Value {
    let Some(params_obj) = params.and_then(Value::as_object) else {
        return jsonrpc_error(id, -32602, "Invalid params: expected JSON object");
    };
    let Some(tool_name) = params_obj.get("name").and_then(Value::as_str) else {
        return jsonrpc_error(id, -32602, "Invalid params: missing string 'name'");
    };

    let empty_map = Map::new();
    let args = match params_obj.get("arguments") {
        Some(Value::Object(map)) => map,
        Some(Value::Null) | None => &empty_map,
        Some(_) => {
            return jsonrpc_error(id, -32602, "Invalid params: 'arguments' must be an object");
        }
    };

    let outcome: Result<Value, String> = match tool_name {
        "get_studio_status" => tool_get_studio_status(engine),
        "list_scenes" => tool_list_scenes(engine),
        "create_scene" => tool_create_scene(engine, args),
        "remove_scene" => tool_remove_scene(engine, args),
        "set_current_scene" => tool_set_current_scene(engine, args),
        "set_studio_mode" => tool_set_studio_mode(engine, args),
        "trigger_transition" => tool_trigger_transition(engine, args),
        "list_sources" => tool_list_sources(engine),
        "create_source" => tool_create_source(engine, cmd_tx, args),
        "remove_source" => tool_remove_source(engine, cmd_tx, args),
        "get_source_settings" => tool_get_source_settings(engine, args),
        "update_source_settings" => tool_update_source_settings(engine, cmd_tx, args),
        "list_scene_items" => tool_list_scene_items(engine, args),
        "add_source_to_scene" => tool_add_source_to_scene(engine, args),
        "remove_scene_item" => tool_remove_scene_item(engine, args),
        "set_scene_item_transform" => tool_set_scene_item_transform(engine, args),
        "set_scene_item_visible" => tool_set_scene_item_visible(engine, args),
        "set_scene_item_locked" => tool_set_scene_item_locked(engine, args),
        "list_audio_sources" => tool_list_audio_sources(engine),
        "set_source_audio" => tool_set_source_audio(engine, cmd_tx, args),
        "add_filter" => tool_add_filter(engine, cmd_tx, args),
        "remove_filter" => tool_remove_filter(engine, cmd_tx, args),
        "get_profile_settings" => tool_get_profile_settings(engine),
        "update_video_settings" => tool_update_video_settings(engine, args),
        "update_output_settings" => tool_update_output_settings(engine, args),
        "update_appearance_settings" => tool_update_appearance_settings(engine, args),
        "control_output" => tool_control_output(cmd_tx, args),
        other => Err(format!("Unknown tool: '{other}'")),
    };

    match outcome {
        Ok(value) => {
            let text = serde_json::to_string_pretty(&value)
                .unwrap_or_else(|_| value.to_string());
            jsonrpc_result(
                id,
                json!({
                    "content": [{ "type": "text", "text": text }],
                    "isError": false
                }),
            )
        }
        Err(message) => jsonrpc_result(
            id,
            json!({
                "content": [{ "type": "text", "text": message }],
                "isError": true
            }),
        ),
    }
}

// -----------------------------------------------------------------------------
// Argument Extraction & Entity Resolution Helpers
// -----------------------------------------------------------------------------

fn arg_str<'a>(args: &'a Map<String, Value>, key: &str) -> Result<&'a str, String> {
    match args.get(key) {
        Some(Value::String(s)) => Ok(s.as_str()),
        Some(_) => Err(format!("parameter '{key}' must be a string")),
        None => Err(format!("missing required parameter '{key}'")),
    }
}

fn arg_opt_str<'a>(args: &'a Map<String, Value>, key: &str) -> Result<Option<&'a str>, String> {
    match args.get(key) {
        Some(Value::String(s)) => Ok(Some(s.as_str())),
        Some(Value::Null) | None => Ok(None),
        Some(_) => Err(format!("parameter '{key}' must be a string")),
    }
}

fn arg_bool(args: &Map<String, Value>, key: &str) -> Result<bool, String> {
    match args.get(key) {
        Some(Value::Bool(b)) => Ok(*b),
        Some(_) => Err(format!("parameter '{key}' must be a boolean")),
        None => Err(format!("missing required parameter '{key}'")),
    }
}

fn arg_opt_bool(args: &Map<String, Value>, key: &str) -> Result<Option<bool>, String> {
    match args.get(key) {
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(Value::Null) | None => Ok(None),
        Some(_) => Err(format!("parameter '{key}' must be a boolean")),
    }
}

fn arg_u64(args: &Map<String, Value>, key: &str) -> Result<u64, String> {
    match args.get(key) {
        Some(v) => v
            .as_u64()
            .ok_or_else(|| format!("parameter '{key}' must be a non-negative integer")),
        None => Err(format!("missing required parameter '{key}'")),
    }
}

fn arg_opt_u32(args: &Map<String, Value>, key: &str) -> Result<Option<u32>, String> {
    match args.get(key) {
        Some(Value::Null) | None => Ok(None),
        Some(v) => v
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .map(Some)
            .ok_or_else(|| format!("parameter '{key}' must be a valid unsigned 32-bit integer")),
    }
}

fn arg_opt_i32(args: &Map<String, Value>, key: &str) -> Result<Option<i32>, String> {
    match args.get(key) {
        Some(Value::Null) | None => Ok(None),
        Some(v) => v
            .as_i64()
            .and_then(|n| i32::try_from(n).ok())
            .map(Some)
            .ok_or_else(|| format!("parameter '{key}' must be a 32-bit integer")),
    }
}

fn arg_opt_i64(args: &Map<String, Value>, key: &str) -> Result<Option<i64>, String> {
    match args.get(key) {
        Some(Value::Null) | None => Ok(None),
        Some(v) => v
            .as_i64()
            .map(Some)
            .ok_or_else(|| format!("parameter '{key}' must be an integer")),
    }
}

fn arg_opt_f32(args: &Map<String, Value>, key: &str) -> Result<Option<f32>, String> {
    match args.get(key) {
        Some(Value::Null) | None => Ok(None),
        Some(v) => v
            .as_f64()
            .filter(|n| n.is_finite())
            .map(|n| Some(n as f32))
            .ok_or_else(|| format!("parameter '{key}' must be a finite number")),
    }
}

fn resolve_scene_id(engine: &StudioEngine, args: &Map<String, Value>) -> Result<SceneId, String> {
    if let Some(id_str) = arg_opt_str(args, "scene_id")? {
        let parsed = Uuid::parse_str(id_str)
            .map_err(|_| format!("invalid scene_id UUID '{id_str}'"))?;
        let id = SceneId::from_uuid(parsed);
        return engine
            .collection
            .scenes
            .iter()
            .find(|s| s.id == id)
            .map(|s| s.id)
            .ok_or_else(|| format!("scene '{id_str}' not found"));
    }

    if let Some(name) = arg_opt_str(args, "scene_name")? {
        return engine
            .collection
            .scenes
            .iter()
            .find(|s| s.name == name)
            .map(|s| s.id)
            .ok_or_else(|| format!("scene '{name}' not found"));
    }

    Err("missing required parameter 'scene_name' or 'scene_id'".to_owned())
}

fn resolve_optional_scene_id(
    engine: &StudioEngine,
    args: &Map<String, Value>,
) -> Result<SceneId, String> {
    if args.get("scene_id").is_some_and(|v| !v.is_null())
        || args.get("scene_name").is_some_and(|v| !v.is_null())
    {
        return resolve_scene_id(engine, args);
    }

    engine
        .active_edit_scene_id()
        .or(engine.collection.current_scene)
        .or_else(|| engine.collection.scenes.first().map(|s| s.id))
        .ok_or_else(|| "no active scene exists in the collection".to_owned())
}

fn resolve_source_id(
    engine: &StudioEngine,
    args: &Map<String, Value>,
) -> Result<SourceId, String> {
    if let Some(id_str) = arg_opt_str(args, "source_id")? {
        let parsed = Uuid::parse_str(id_str)
            .map_err(|_| format!("invalid source_id UUID '{id_str}'"))?;
        let id = SourceId::from_uuid(parsed);
        return engine
            .collection
            .sources
            .iter()
            .find(|s| s.id == id)
            .map(|s| s.id)
            .ok_or_else(|| format!("source '{id_str}' not found"));
    }

    if let Some(name) = arg_opt_str(args, "source_name")? {
        return engine
            .collection
            .sources
            .iter()
            .find(|s| s.name == name)
            .map(|s| s.id)
            .ok_or_else(|| format!("source '{name}' not found"));
    }

    Err("missing required parameter 'source_name' or 'source_id'".to_owned())
}

fn infer_source_caps(type_id: &str) -> SourceCaps {
    let lower = type_id.to_ascii_lowercase();
    match lower.as_str() {
        "wasapi_input_capture"
        | "wasapi_output_capture"
        | "wasapi_process_output_capture"
        | "audio_input_capture"
        | "audio_output_capture"
        | "coreaudio_input_capture"
        | "coreaudio_output_capture"
        | "pulse_input_capture"
        | "pulse_output_capture"
        | "alsa_input_capture" => SourceCaps::AUDIO,
        "media_source" | "ffmpeg_source" | "vlc_source" => {
            SourceCaps::ASYNC_VIDEO | SourceCaps::AUDIO | SourceCaps::CONTROLLABLE_MEDIA
        }
        "browser_source" => {
            SourceCaps::VIDEO | SourceCaps::AUDIO | SourceCaps::INTERACTION | SourceCaps::CUSTOM_DRAW
        }
        "dshow_input" | "av_capture_input" | "v4l2_input" | "video_capture" => {
            SourceCaps::ASYNC_VIDEO | SourceCaps::AUDIO
        }
        "monitor_capture" | "display_capture" | "window_capture" | "game_capture"
        | "screen_capture" => SourceCaps::VIDEO | SourceCaps::CUSTOM_DRAW,
        "color_source" | "image_source" | "slideshow" | "text_source" | "text_gdiplus"
        | "text_ft2_source" | "test_pattern" => SourceCaps::VIDEO,
        _ if lower.contains("audio") || lower.contains("wasapi") || lower.contains("mic") => {
            SourceCaps::AUDIO
        }
        _ => SourceCaps::VIDEO,
    }
}

fn infer_filter_is_audio(filter_type: &str) -> bool {
    let lower = filter_type.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "gain"
            | "gain_filter"
            | "noise_gate"
            | "noise_gate_filter"
            | "noise_suppress"
            | "noise_suppress_filter"
            | "compressor"
            | "compressor_filter"
            | "limiter"
            | "limiter_filter"
            | "expander"
            | "expander_filter"
            | "eq_3band"
            | "eq_filter"
            | "invert_polarity"
            | "invert_polarity_filter"
            | "vst_filter"
    ) || lower.contains("audio")
}

fn parse_bounds_type(value: &str) -> Option<BoundsType> {
    let normalized = value.trim().to_ascii_uppercase();
    match normalized.as_str() {
        "NONE" | "OBS_BOUNDS_NONE" => Some(BoundsType::None),
        "STRETCH" | "OBS_BOUNDS_STRETCH" => Some(BoundsType::Stretch),
        "SCALE_INNER" | "SCALEINNER" | "OBS_BOUNDS_SCALE_INNER" => Some(BoundsType::ScaleInner),
        "SCALE_OUTER" | "SCALEOUTER" | "OBS_BOUNDS_SCALE_OUTER" => Some(BoundsType::ScaleOuter),
        "SCALE_TO_WIDTH" | "SCALETOWIDTH" | "OBS_BOUNDS_SCALE_TO_WIDTH" => {
            Some(BoundsType::ScaleToWidth)
        }
        "SCALE_TO_HEIGHT" | "SCALETOHEIGHT" | "OBS_BOUNDS_SCALE_TO_HEIGHT" => {
            Some(BoundsType::ScaleToHeight)
        }
        "MAX_ONLY" | "MAXONLY" | "OBS_BOUNDS_MAX_ONLY" => Some(BoundsType::MaxOnly),
        _ => None,
    }
}

fn bounds_type_label(bounds: BoundsType) -> &'static str {
    match bounds {
        BoundsType::None => "none",
        BoundsType::Stretch => "stretch",
        BoundsType::ScaleInner => "scale_inner",
        BoundsType::ScaleOuter => "scale_outer",
        BoundsType::ScaleToWidth => "scale_to_width",
        BoundsType::ScaleToHeight => "scale_to_height",
        BoundsType::MaxOnly => "max_only",
    }
}

fn serialize_mcp_transform(tf: &Transform2D) -> Value {
    json!({
        "pos_x": tf.pos.x,
        "pos_y": tf.pos.y,
        "scale_x": tf.scale.x,
        "scale_y": tf.scale.y,
        "rot_deg": tf.rot_deg,
        "bounds_x": tf.bounds.x,
        "bounds_y": tf.bounds.y,
        "bounds_type": bounds_type_label(tf.bounds_type),
        "crop_left": tf.crop.left,
        "crop_top": tf.crop.top,
        "crop_right": tf.crop.right,
        "crop_bottom": tf.crop.bottom,
    })
}

fn serialize_mcp_scene_item(engine: &StudioEngine, idx: usize, item: &SceneItem) -> Value {
    let source = engine.get_source(item.source_id);
    json!({
        "item_id": item.id.raw(),
        "index": idx,
        "source_id": item.source_id.to_string(),
        "source_name": item.name,
        "type_id": source.map(|s| s.type_id.as_str()),
        "visible": item.visible,
        "locked": item.locked,
        "selected": item.selected,
        "transform": serialize_mcp_transform(&item.transform),
    })
}

fn serialize_mcp_audio_source(src: &SourceRecord) -> Value {
    json!({
        "id": src.id.to_string(),
        "name": src.name,
        "type_id": src.type_id,
        "volume_mul": src.audio.volume,
        "volume_db": finite_volume_db(src.volume_db()),
        "muted": src.audio.muted,
        "balance": src.audio.balance,
        "force_mono": src.audio.force_mono,
        "sync_offset_ms": src.audio.sync_offset_ms,
        "mixers_mask": src.audio.mixers_mask,
        "monitoring": format!("{:?}", src.audio.monitoring),
        "hidden_in_mixer": src.audio.hidden_in_mixer,
        "pinned_in_mixer": src.audio.pinned_in_mixer,
        "volume_locked": src.audio.volume_locked,
    })
}

fn build_studio_status(engine: &StudioEngine) -> Value {
    let active_scene = engine.program_scene();
    let preview_scene = engine.preview_scene();
    let current_transition = engine.collection.current_transition.and_then(|tid| {
        engine
            .collection
            .transitions
            .iter()
            .find(|t| t.id == tid)
            .map(|t| t.name.as_str())
    });

    json!({
        "profile": engine.global.active_profile,
        "collection": engine.global.active_collection,
        "active_scene": active_scene.map(|s| s.name.as_str()),
        "active_scene_id": active_scene.map(|s| s.id.to_string()),
        "preview_scene": preview_scene.map(|s| s.name.as_str()),
        "preview_scene_id": preview_scene.map(|s| s.id.to_string()),
        "studio_mode": engine.global.ui.studio_mode,
        "recording": engine.recording,
        "recording_paused": engine.recording_paused,
        "streaming": engine.streaming,
        "replay_buffer": engine.replay_buffer_active,
        "virtual_cam": engine.virtual_cam_active,
        "active_fps": engine.telemetry.active_fps,
        "target_fps": engine.telemetry.target_fps,
        "cpu_usage_percent": engine.telemetry.cpu_usage_percent,
        "memory_usage_mb": engine.telemetry.memory_usage_mb,
        "render_missed_frames": engine.telemetry.render_missed_frames,
        "current_transition": current_transition,
        "transition_duration_ms": engine.collection.transition_duration_ms,
        "scene_count": engine.collection.scenes.len(),
        "source_count": engine.collection.sources.len(),
    })
}

// -----------------------------------------------------------------------------
// Tool Implementations (1..=26)
// -----------------------------------------------------------------------------

fn tool_update_appearance_settings(
    engine: &Arc<RwLock<StudioEngine>>,
    args: &Map<String, Value>,
) -> Result<Value, String> {
    let mut eng = engine.write();
    let ui = &mut eng.global.ui;
    if let Some(theme) = args.get("theme").and_then(Value::as_str) {
        if !theme.trim().is_empty() {
            ui.theme = theme.trim().to_owned();
        }
    }
    if let Some(variant) = args.get("theme_variant").and_then(Value::as_str) {
        if !variant.trim().is_empty() {
            ui.theme_variant = variant.trim().to_owned();
        }
    }
    if let Some(density_str) = args.get("density").and_then(Value::as_str) {
        ui.density = match density_str.trim().to_ascii_lowercase().as_str() {
            "compact" => robs_core::UiDensity::Compact,
            "classic" => robs_core::UiDensity::Classic,
            "comfortable" => robs_core::UiDensity::Comfortable,
            _ => robs_core::UiDensity::Normal,
        };
    }
    if let Some(scale) = args.get("font_scale").and_then(Value::as_f64) {
        if scale.is_finite() {
            ui.font_scale = (scale as f32).clamp(0.5, 2.5);
        }
    }
    Ok(json!({
        "theme": ui.theme,
        "theme_variant": ui.theme_variant,
        "density": format!("{:?}", ui.density),
        "font_scale": ui.font_scale,
    }))
}

fn tool_get_studio_status(engine: &Arc<RwLock<StudioEngine>>) -> Result<Value, String> {
    let guard = engine.read();
    Ok(build_studio_status(&guard))
}

fn tool_list_scenes(engine: &Arc<RwLock<StudioEngine>>) -> Result<Value, String> {
    let guard = engine.read();
    let active_id = guard.collection.current_scene;
    let preview_id = guard.collection.current_preview_scene;
    let scenes: Vec<Value> = guard
        .collection
        .scenes
        .iter()
        .enumerate()
        .map(|(index, s)| {
            json!({
                "index": index,
                "id": s.id.to_string(),
                "name": s.name,
                "item_count": s.items.len(),
                "is_active": Some(s.id) == active_id,
                "is_preview": Some(s.id) == preview_id,
                "is_group": s.is_group,
            })
        })
        .collect();

    Ok(json!({
        "studio_mode": guard.global.ui.studio_mode,
        "active_scene_id": active_id.map(|id| id.to_string()),
        "preview_scene_id": preview_id.map(|id| id.to_string()),
        "scenes": scenes,
    }))
}

fn tool_create_scene(
    engine: &Arc<RwLock<StudioEngine>>,
    args: &Map<String, Value>,
) -> Result<Value, String> {
    let name = arg_str(args, "name")?;
    let mut guard = engine.write();
    let id = guard.create_scene(name).map_err(|e| e.to_string())?;
    Ok(json!({
        "id": id.to_string(),
        "name": name,
    }))
}

fn tool_remove_scene(
    engine: &Arc<RwLock<StudioEngine>>,
    args: &Map<String, Value>,
) -> Result<Value, String> {
    let mut guard = engine.write();
    let scene_id = resolve_scene_id(&guard, args)?;
    let removed = guard.remove_scene(scene_id).map_err(|e| e.to_string())?;
    Ok(json!({
        "removed_id": removed.id.to_string(),
        "removed_name": removed.name,
    }))
}

fn tool_set_current_scene(
    engine: &Arc<RwLock<StudioEngine>>,
    args: &Map<String, Value>,
) -> Result<Value, String> {
    let preview_only = arg_opt_bool(args, "preview_only")?.unwrap_or(false);
    let mut guard = engine.write();
    let scene_id = resolve_scene_id(&guard, args)?;
    let scene_name = guard
        .get_scene(scene_id)
        .map(|s| s.name.clone())
        .unwrap_or_default();

    if preview_only {
        guard
            .set_preview_scene(scene_id)
            .map_err(|e| e.to_string())?;
    } else {
        guard
            .set_program_scene(scene_id)
            .map_err(|e| e.to_string())?;
    }

    Ok(json!({
        "scene_id": scene_id.to_string(),
        "scene_name": scene_name,
        "preview_only": preview_only,
    }))
}

fn tool_set_studio_mode(
    engine: &Arc<RwLock<StudioEngine>>,
    args: &Map<String, Value>,
) -> Result<Value, String> {
    let enabled = arg_bool(args, "enabled")?;
    let mut guard = engine.write();
    guard.set_studio_mode(enabled);
    Ok(json!({ "studio_mode": guard.global.ui.studio_mode }))
}

fn tool_trigger_transition(
    engine: &Arc<RwLock<StudioEngine>>,
    args: &Map<String, Value>,
) -> Result<Value, String> {
    let transition_name = arg_opt_str(args, "transition_name")?;
    let duration_ms = arg_opt_u32(args, "duration_ms")?;

    let mut guard = engine.write();
    if let Some(tr_name) = transition_name {
        let tr_id = guard
            .collection
            .transitions
            .iter()
            .find(|t| t.name == tr_name || t.name.eq_ignore_ascii_case(tr_name))
            .map(|t| t.id)
            .ok_or_else(|| format!("transition '{tr_name}' not found"))?;
        guard
            .set_current_transition(tr_id)
            .map_err(|e| e.to_string())?;
    }
    if let Some(dur) = duration_ms {
        guard.set_transition_duration(dur);
    }

    guard
        .trigger_studio_transition()
        .map_err(|e| e.to_string())?;

    let program = guard.program_scene();
    let active_tr = guard.collection.current_transition.and_then(|tid| {
        guard
            .collection
            .transitions
            .iter()
            .find(|t| t.id == tid)
            .map(|t| t.name.as_str())
    });

    Ok(json!({
        "program_scene": program.map(|s| s.name.as_str()),
        "program_scene_id": program.map(|s| s.id.to_string()),
        "transition_name": active_tr,
        "duration_ms": guard.collection.transition_duration_ms,
    }))
}

fn tool_list_sources(engine: &Arc<RwLock<StudioEngine>>) -> Result<Value, String> {
    let guard = engine.read();
    let sources: Vec<Value> = guard
        .collection
        .sources
        .iter()
        .map(|s| {
            let filters: Vec<Value> = s
                .filters
                .iter()
                .map(|f| {
                    json!({
                        "id": f.id.to_string(),
                        "name": f.name,
                        "type_id": f.type_id,
                        "enabled": f.enabled,
                        "is_audio": f.is_audio,
                    })
                })
                .collect();
            json!({
                "id": s.id.to_string(),
                "name": s.name,
                "type_id": s.type_id,
                "kind": format!("{:?}", s.kind),
                "has_video": s.has_video(),
                "has_audio": s.has_audio(),
                "width": s.width,
                "height": s.height,
                "enabled": s.enabled,
                "filter_count": s.filters.len(),
                "filters": filters,
            })
        })
        .collect();

    Ok(json!({ "sources": sources }))
}

fn tool_create_source(
    engine: &Arc<RwLock<StudioEngine>>,
    cmd_tx: Option<&mpsc::UnboundedSender<McpRuntimeCommand>>,
    args: &Map<String, Value>,
) -> Result<Value, String> {
    let type_id = arg_str(args, "type_id")?;
    let name = arg_str(args, "name")?;
    let settings_obj = match args.get("settings") {
        Some(Value::Object(map)) => Some(map.clone()),
        Some(Value::Null) | None => None,
        Some(_) => return Err("parameter 'settings' must be a JSON object".to_owned()),
    };

    let caps = infer_source_caps(type_id);
    let mut guard = engine.write();

    // Resolve target scene up-front before creating the source so an invalid `scene_name` fails
    // cleanly without leaving an orphaned source behind.
    let scene_id = resolve_optional_scene_id(&guard, args)?;
    let source_id = guard
        .create_source(type_id, name, SourceKind::Input, caps)
        .map_err(|e| e.to_string())?;

    if let Some(map) = settings_obj {
        let parsed_settings = Settings::from_json(Value::Object(map));
        if let Some(src) = guard.get_source_mut(source_id) {
            src.settings = parsed_settings;
        }
    }

    let item_id = guard
        .add_source_to_scene(scene_id, source_id)
        .map_err(|e| e.to_string())?;
    let scene_name = guard
        .get_scene(scene_id)
        .map(|s| s.name.clone())
        .unwrap_or_default();

    drop(guard);
    send_cmd(cmd_tx, McpRuntimeCommand::RebuildRuntimes);

    Ok(json!({
        "source_id": source_id.to_string(),
        "name": name,
        "type_id": type_id,
        "has_video": caps.contains(SourceCaps::VIDEO),
        "has_audio": caps.contains(SourceCaps::AUDIO),
        "scene_id": scene_id.to_string(),
        "scene_name": scene_name,
        "item_id": item_id.raw(),
    }))
}

fn tool_remove_source(
    engine: &Arc<RwLock<StudioEngine>>,
    cmd_tx: Option<&mpsc::UnboundedSender<McpRuntimeCommand>>,
    args: &Map<String, Value>,
) -> Result<Value, String> {
    let mut guard = engine.write();
    let source_id = resolve_source_id(&guard, args)?;
    let removed = guard.remove_source(source_id).map_err(|e| e.to_string())?;
    drop(guard);

    send_cmd(cmd_tx, McpRuntimeCommand::RebuildRuntimes);

    Ok(json!({
        "removed_id": removed.id.to_string(),
        "removed_name": removed.name,
    }))
}

fn tool_get_source_settings(
    engine: &Arc<RwLock<StudioEngine>>,
    args: &Map<String, Value>,
) -> Result<Value, String> {
    let guard = engine.read();
    let source_id = resolve_source_id(&guard, args)?;
    let src = guard
        .get_source(source_id)
        .ok_or_else(|| format!("source '{source_id}' not found"))?;

    Ok(json!({
        "source_id": src.id.to_string(),
        "name": src.name,
        "type_id": src.type_id,
        "settings": src.settings.to_json_with_defaults(),
        "user_settings": src.settings.to_json(),
    }))
}

fn tool_update_source_settings(
    engine: &Arc<RwLock<StudioEngine>>,
    cmd_tx: Option<&mpsc::UnboundedSender<McpRuntimeCommand>>,
    args: &Map<String, Value>,
) -> Result<Value, String> {
    let settings_map = match args.get("settings") {
        Some(Value::Object(map)) => map.clone(),
        Some(_) => return Err("parameter 'settings' must be a JSON object".to_owned()),
        None => return Err("missing required parameter 'settings'".to_owned()),
    };
    let replace = arg_opt_bool(args, "replace")?.unwrap_or(false);

    let mut guard = engine.write();
    let source_id = resolve_source_id(&guard, args)?;
    let patch = Settings::from_json(Value::Object(settings_map));

    let (name, updated_json) = {
        let src = guard
            .get_source_mut(source_id)
            .ok_or_else(|| format!("source '{source_id}' not found"))?;
        if replace {
            src.settings = patch;
        } else {
            src.settings.merge_from(&patch);
        }
        (src.name.clone(), src.settings.to_json_with_defaults())
    };
    drop(guard);

    send_cmd(cmd_tx, McpRuntimeCommand::ReloadSource(source_id));

    Ok(json!({
        "source_id": source_id.to_string(),
        "name": name,
        "replace": replace,
        "settings": updated_json,
    }))
}

fn tool_list_scene_items(
    engine: &Arc<RwLock<StudioEngine>>,
    args: &Map<String, Value>,
) -> Result<Value, String> {
    let guard = engine.read();
    let scene_id = resolve_optional_scene_id(&guard, args)?;
    let scene = guard
        .get_scene(scene_id)
        .ok_or_else(|| format!("scene '{scene_id}' not found"))?;

    let items: Vec<Value> = scene
        .items
        .iter()
        .enumerate()
        .map(|(idx, item)| serialize_mcp_scene_item(&guard, idx, item))
        .collect();

    Ok(json!({
        "scene_id": scene.id.to_string(),
        "scene_name": scene.name,
        "items": items,
    }))
}

fn tool_add_source_to_scene(
    engine: &Arc<RwLock<StudioEngine>>,
    args: &Map<String, Value>,
) -> Result<Value, String> {
    let mut guard = engine.write();
    let source_id = resolve_source_id(&guard, args)?;
    let scene_id = resolve_optional_scene_id(&guard, args)?;
    let item_id = guard
        .add_source_to_scene(scene_id, source_id)
        .map_err(|e| e.to_string())?;
    let scene_name = guard
        .get_scene(scene_id)
        .map(|s| s.name.clone())
        .unwrap_or_default();

    Ok(json!({
        "scene_id": scene_id.to_string(),
        "scene_name": scene_name,
        "source_id": source_id.to_string(),
        "item_id": item_id.raw(),
    }))
}

fn tool_remove_scene_item(
    engine: &Arc<RwLock<StudioEngine>>,
    args: &Map<String, Value>,
) -> Result<Value, String> {
    let item_id = SceneItemId::new(arg_u64(args, "item_id")?);
    let mut guard = engine.write();
    let scene_id = resolve_scene_id(&guard, args)?;
    let removed = guard
        .remove_scene_item(scene_id, item_id)
        .map_err(|e| e.to_string())?;

    Ok(json!({
        "scene_id": scene_id.to_string(),
        "removed_item_id": removed.id.raw(),
        "removed_name": removed.name,
    }))
}

fn tool_set_scene_item_transform(
    engine: &Arc<RwLock<StudioEngine>>,
    args: &Map<String, Value>,
) -> Result<Value, String> {
    let item_id = SceneItemId::new(arg_u64(args, "item_id")?);
    let pos_x = arg_opt_f32(args, "pos_x")?;
    let pos_y = arg_opt_f32(args, "pos_y")?;
    let scale_x = arg_opt_f32(args, "scale_x")?;
    let scale_y = arg_opt_f32(args, "scale_y")?;
    let rot_deg = arg_opt_f32(args, "rot_deg")?;
    let bounds_x = arg_opt_f32(args, "bounds_x")?;
    let bounds_y = arg_opt_f32(args, "bounds_y")?;
    let bounds_type_str = arg_opt_str(args, "bounds_type")?;
    let crop_left = arg_opt_i32(args, "crop_left")?;
    let crop_top = arg_opt_i32(args, "crop_top")?;
    let crop_right = arg_opt_i32(args, "crop_right")?;
    let crop_bottom = arg_opt_i32(args, "crop_bottom")?;

    if let Some(bx) = bounds_x {
        if bx < 0.0 {
            return Err("parameter 'bounds_x' must be non-negative".to_owned());
        }
    }
    if let Some(by) = bounds_y {
        if by < 0.0 {
            return Err("parameter 'bounds_y' must be non-negative".to_owned());
        }
    }
    let parsed_bounds_type = match bounds_type_str {
        Some(s) => Some(
            parse_bounds_type(s)
                .ok_or_else(|| format!("unknown bounds_type '{s}'"))?,
        ),
        None => None,
    };

    let mut guard = engine.write();
    let scene_id = resolve_scene_id(&guard, args)?;
    let mut tf = guard
        .get_scene(scene_id)
        .and_then(|s| s.get_item(item_id))
        .ok_or_else(|| format!("scene item '{item_id}' not found in scene"))?
        .transform
        .clone();

    if let Some(v) = pos_x {
        tf.pos.x = v;
    }
    if let Some(v) = pos_y {
        tf.pos.y = v;
    }
    if let Some(v) = scale_x {
        tf.scale.x = v;
    }
    if let Some(v) = scale_y {
        tf.scale.y = v;
    }
    if let Some(v) = rot_deg {
        tf.rot_deg = v;
    }
    if let Some(v) = bounds_x {
        tf.bounds.x = v;
    }
    if let Some(v) = bounds_y {
        tf.bounds.y = v;
    }
    if let Some(bt) = parsed_bounds_type {
        tf.bounds_type = bt;
    }
    if let Some(v) = crop_left {
        tf.crop.left = v;
    }
    if let Some(v) = crop_top {
        tf.crop.top = v;
    }
    if let Some(v) = crop_right {
        tf.crop.right = v;
    }
    if let Some(v) = crop_bottom {
        tf.crop.bottom = v;
    }

    guard
        .set_item_transform(scene_id, item_id, tf.clone())
        .map_err(|e| e.to_string())?;

    Ok(json!({
        "scene_id": scene_id.to_string(),
        "item_id": item_id.raw(),
        "transform": serialize_mcp_transform(&tf),
    }))
}

fn tool_set_scene_item_visible(
    engine: &Arc<RwLock<StudioEngine>>,
    args: &Map<String, Value>,
) -> Result<Value, String> {
    let item_id = SceneItemId::new(arg_u64(args, "item_id")?);
    let visible = arg_bool(args, "visible")?;
    let mut guard = engine.write();
    let scene_id = resolve_scene_id(&guard, args)?;
    guard
        .set_item_visible(scene_id, item_id, visible)
        .map_err(|e| e.to_string())?;

    Ok(json!({
        "scene_id": scene_id.to_string(),
        "item_id": item_id.raw(),
        "visible": visible,
    }))
}

fn tool_set_scene_item_locked(
    engine: &Arc<RwLock<StudioEngine>>,
    args: &Map<String, Value>,
) -> Result<Value, String> {
    let item_id = SceneItemId::new(arg_u64(args, "item_id")?);
    let locked = arg_bool(args, "locked")?;
    let mut guard = engine.write();
    let scene_id = resolve_scene_id(&guard, args)?;
    guard
        .set_item_locked(scene_id, item_id, locked)
        .map_err(|e| e.to_string())?;

    Ok(json!({
        "scene_id": scene_id.to_string(),
        "item_id": item_id.raw(),
        "locked": locked,
    }))
}

fn tool_list_audio_sources(engine: &Arc<RwLock<StudioEngine>>) -> Result<Value, String> {
    let guard = engine.read();
    let audio_sources: Vec<Value> = guard
        .collection
        .sources
        .iter()
        .filter(|s| s.has_audio())
        .map(serialize_mcp_audio_source)
        .collect();

    Ok(json!({ "audio_sources": audio_sources }))
}

fn tool_set_source_audio(
    engine: &Arc<RwLock<StudioEngine>>,
    cmd_tx: Option<&mpsc::UnboundedSender<McpRuntimeCommand>>,
    args: &Map<String, Value>,
) -> Result<Value, String> {
    let volume_mul = arg_opt_f32(args, "volume_mul")?;
    let volume_db = arg_opt_f32(args, "volume_db")?;
    let muted = arg_opt_bool(args, "muted")?;
    let balance = arg_opt_f32(args, "balance")?;
    let sync_offset_ms = arg_opt_i64(args, "sync_offset_ms")?;
    let hidden_in_mixer = arg_opt_bool(args, "hidden_in_mixer")?;
    let mixers_mask = match args.get("mixers_mask") {
        Some(Value::Null) | None => None,
        Some(v) => {
            let n = v
                .as_u64()
                .and_then(|u| u8::try_from(u).ok())
                .ok_or_else(|| "parameter 'mixers_mask' must be an integer in 0..=63".to_owned())?;
            if n > 0b0011_1111 {
                return Err("parameter 'mixers_mask' must be in 0..=63".to_owned());
            }
            Some(n)
        }
    };

    let mut guard = engine.write();
    let source_id = resolve_source_id(&guard, args)?;

    if let Some(db) = volume_db {
        let mul = if db <= -100.0 {
            0.0
        } else {
            10.0_f32.powf(db / 20.0).max(0.0)
        };
        guard
            .set_source_volume(source_id, mul)
            .map_err(|e| e.to_string())?;
    }
    if let Some(mul) = volume_mul {
        guard
            .set_source_volume(source_id, mul)
            .map_err(|e| e.to_string())?;
    }
    if let Some(m) = muted {
        guard
            .set_source_muted(source_id, m)
            .map_err(|e| e.to_string())?;
    }
    if let Some(b) = balance {
        guard
            .set_source_balance(source_id, b)
            .map_err(|e| e.to_string())?;
    }
    if let Some(offset) = sync_offset_ms {
        guard
            .set_source_sync_offset(source_id, offset)
            .map_err(|e| e.to_string())?;
    }
    if let Some(mask) = mixers_mask {
        guard
            .set_source_mixers(source_id, mask)
            .map_err(|e| e.to_string())?;
    }
    if let Some(hidden) = hidden_in_mixer {
        if let Some(src) = guard.get_source_mut(source_id) {
            src.audio.hidden_in_mixer = hidden;
        }
    }

    let snapshot = guard
        .get_source(source_id)
        .map(serialize_mcp_audio_source)
        .ok_or_else(|| format!("source '{source_id}' not found"))?;
    drop(guard);

    send_cmd(cmd_tx, McpRuntimeCommand::SyncSourceAudio(source_id));

    Ok(snapshot)
}

fn tool_add_filter(
    engine: &Arc<RwLock<StudioEngine>>,
    cmd_tx: Option<&mpsc::UnboundedSender<McpRuntimeCommand>>,
    args: &Map<String, Value>,
) -> Result<Value, String> {
    let filter_type = arg_str(args, "filter_type")?;
    let filter_name = arg_str(args, "filter_name")?;
    let settings_obj = match args.get("settings") {
        Some(Value::Object(map)) => Some(map.clone()),
        Some(Value::Null) | None => None,
        Some(_) => return Err("parameter 'settings' must be a JSON object".to_owned()),
    };

    let is_audio = infer_filter_is_audio(filter_type);
    let mut record = FilterRecord::new(filter_type, filter_name, is_audio);
    if let Some(map) = settings_obj {
        record.settings = Settings::from_json(Value::Object(map));
    }

    let mut guard = engine.write();
    let source_id = resolve_source_id(&guard, args)?;
    let filter_id = guard
        .add_filter(source_id, record)
        .map_err(|e| e.to_string())?;
    drop(guard);

    send_cmd(cmd_tx, McpRuntimeCommand::SyncSourceFilters(source_id));

    Ok(json!({
        "source_id": source_id.to_string(),
        "filter_id": filter_id.to_string(),
        "filter_name": filter_name,
        "filter_type": filter_type,
        "is_audio": is_audio,
    }))
}

fn tool_remove_filter(
    engine: &Arc<RwLock<StudioEngine>>,
    cmd_tx: Option<&mpsc::UnboundedSender<McpRuntimeCommand>>,
    args: &Map<String, Value>,
) -> Result<Value, String> {
    let filter_name = arg_str(args, "filter_name")?;

    let mut guard = engine.write();
    let source_id = resolve_source_id(&guard, args)?;
    let filter_id = {
        let src = guard
            .get_source(source_id)
            .ok_or_else(|| format!("source '{source_id}' not found"))?;
        src.filters
            .iter()
            .find(|f| f.name == filter_name || f.id.to_string() == filter_name)
            .map(|f| f.id)
            .ok_or_else(|| format!("filter '{filter_name}' not found on source '{}'", src.name))?
    };

    let removed = guard
        .remove_filter(source_id, filter_id)
        .map_err(|e| e.to_string())?;
    drop(guard);

    send_cmd(cmd_tx, McpRuntimeCommand::SyncSourceFilters(source_id));

    Ok(json!({
        "source_id": source_id.to_string(),
        "removed_filter_id": removed.id.to_string(),
        "removed_filter_name": removed.name,
    }))
}

fn tool_get_profile_settings(engine: &Arc<RwLock<StudioEngine>>) -> Result<Value, String> {
    let guard = engine.read();
    sanitize_profile_for_mcp(&guard.profile)
}

/// Serializes `profile` for MCP resources/tools with all streaming and WebSocket secrets
/// strictly redacted so credentials (stream keys, auth passwords, WebSocket passwords, or
/// inline URL credentials/passphrases) are never returned over MCP.
fn sanitize_profile_for_mcp(profile: &robs_core::ProfileConfig) -> Result<Value, String> {
    let mut val = serde_json::to_value(profile)
        .map_err(|e| format!("failed to serialize profile settings: {e}"))?;

    if let Some(stream_obj) = val.get_mut("stream").and_then(Value::as_object_mut) {
        let has_key = !profile.stream.stream_key.is_empty();
        stream_obj.insert(
            "stream_key".to_owned(),
            Value::String(if has_key {
                "[REDACTED]".to_owned()
            } else {
                String::new()
            }),
        );
        stream_obj.insert("stream_key_configured".to_owned(), Value::Bool(has_key));

        let has_pw = !profile.stream.auth_password.is_empty();
        stream_obj.insert(
            "auth_password".to_owned(),
            Value::String(if has_pw {
                "[REDACTED]".to_owned()
            } else {
                String::new()
            }),
        );
        stream_obj.insert("auth_password_configured".to_owned(), Value::Bool(has_pw));

        if let Some(server) = stream_obj.get("server").and_then(Value::as_str) {
            stream_obj.insert("server".to_owned(), Value::String(redact_url_secrets(server)));
        }
        if let Some(custom_server) = stream_obj.get("custom_server").and_then(Value::as_str) {
            stream_obj.insert(
                "custom_server".to_owned(),
                Value::String(redact_url_secrets(custom_server)),
            );
        }
    }

    if let Some(ws_obj) = val.get_mut("websocket").and_then(Value::as_object_mut) {
        let has_ws_pw = !profile.websocket.password.is_empty();
        ws_obj.insert(
            "password".to_owned(),
            Value::String(if has_ws_pw {
                "[REDACTED]".to_owned()
            } else {
                String::new()
            }),
        );
        ws_obj.insert("password_configured".to_owned(), Value::Bool(has_ws_pw));
    }

    if let Some(adv_obj) = val.get_mut("advanced_output").and_then(Value::as_object_mut) {
        if let Some(url) = adv_obj.get("ffmpeg_url").and_then(Value::as_str) {
            adv_obj.insert("ffmpeg_url".to_owned(), Value::String(redact_url_secrets(url)));
        }
    }

    Ok(val)
}

/// Redacts inline `user:password@` authority credentials and sensitive query parameters
/// (`passphrase`, `password`, `key`, `token`, `secret`, `streamid`) from a URL string.
fn redact_url_secrets(url: &str) -> String {
    let mut sanitized = if let Some(scheme_pos) = url.find("://") {
        let after_scheme = &url[scheme_pos + 3..];
        let auth_end = after_scheme
            .find(['/', '?', '#'])
            .unwrap_or(after_scheme.len());
        let authority = &after_scheme[..auth_end];
        if let Some(at_pos) = authority.rfind('@') {
            format!(
                "{}://[REDACTED]@{}",
                &url[..scheme_pos],
                &after_scheme[at_pos + 1..]
            )
        } else {
            url.to_owned()
        }
    } else {
        url.to_owned()
    };

    if let Some(q_pos) = sanitized.find('?') {
        let (base, query_and_frag) = sanitized.split_at(q_pos + 1);
        let (query, frag) = match query_and_frag.find('#') {
            Some(f_pos) => (&query_and_frag[..f_pos], &query_and_frag[f_pos..]),
            None => (query_and_frag, ""),
        };
        let redacted_pairs: Vec<String> = query
            .split('&')
            .map(|pair| {
                if let Some((k, v)) = pair.split_once('=') {
                    let lower = k.to_ascii_lowercase();
                    if !v.is_empty()
                        && (lower.contains("pass")
                            || lower.contains("secret")
                            || lower.contains("token")
                            || lower == "key"
                            || lower == "streamid")
                    {
                        format!("{k}=[REDACTED]")
                    } else {
                        pair.to_owned()
                    }
                } else {
                    pair.to_owned()
                }
            })
            .collect();
        sanitized = format!("{base}{}{frag}", redacted_pairs.join("&"));
    }

    sanitized
}

fn tool_update_video_settings(
    engine: &Arc<RwLock<StudioEngine>>,
    args: &Map<String, Value>,
) -> Result<Value, String> {
    let base_width = arg_opt_u32(args, "base_width")?;
    let base_height = arg_opt_u32(args, "base_height")?;
    let output_width = arg_opt_u32(args, "output_width")?;
    let output_height = arg_opt_u32(args, "output_height")?;
    let fps_num = arg_opt_u32(args, "fps_num")?;
    let fps_den = arg_opt_u32(args, "fps_den")?;

    let mut guard = engine.write();
    let mut video = guard.profile.video.clone();
    if let Some(v) = base_width {
        video.base_width = v;
    }
    if let Some(v) = base_height {
        video.base_height = v;
    }
    if let Some(v) = output_width {
        video.output_width = v;
    }
    if let Some(v) = output_height {
        video.output_height = v;
    }
    if let Some(v) = fps_num {
        video.fps_num = v;
    }
    if let Some(v) = fps_den {
        video.fps_den = v;
    }

    video.validate().map_err(|e| e.to_string())?;
    guard.collection.resolution = (video.base_width, video.base_height);
    guard.telemetry.target_fps = video.fps();
    guard.profile.video = video.clone();

    serde_json::to_value(&video).map_err(|e| format!("failed to serialize video settings: {e}"))
}

fn tool_update_output_settings(
    engine: &Arc<RwLock<StudioEngine>>,
    args: &Map<String, Value>,
) -> Result<Value, String> {
    let recording_path = arg_opt_str(args, "recording_path")?;
    let record_format = arg_opt_str(args, "record_format")?;
    let video_bitrate_kbps = arg_opt_u32(args, "video_bitrate_kbps")?;
    let audio_bitrate_kbps = arg_opt_u32(args, "audio_bitrate_kbps")?;
    let output_mode_str = arg_opt_str(args, "output_mode")?;

    let parsed_mode = match output_mode_str {
        Some(s) if s.eq_ignore_ascii_case("simple") => Some(OutputMode::Simple),
        Some(s) if s.eq_ignore_ascii_case("advanced") => Some(OutputMode::Advanced),
        Some(other) => {
            return Err(format!(
                "invalid output_mode '{other}': expected 'Simple' or 'Advanced'"
            ));
        }
        None => None,
    };

    if let Some(vb) = video_bitrate_kbps {
        if vb == 0 {
            return Err("parameter 'video_bitrate_kbps' must be greater than 0".to_owned());
        }
    }
    if let Some(ab) = audio_bitrate_kbps {
        if ab == 0 {
            return Err("parameter 'audio_bitrate_kbps' must be greater than 0".to_owned());
        }
    }

    let mut guard = engine.write();
    if let Some(mode) = parsed_mode {
        guard.profile.output_mode = mode;
    }
    if let Some(path) = recording_path {
        guard.profile.simple_output.recording_path = path.to_owned();
        guard.profile.advanced_output.record_path = path.to_owned();
    }
    if let Some(fmt) = record_format {
        guard.profile.simple_output.recording_format = fmt.to_owned();
        guard.profile.advanced_output.record_format = fmt.to_owned();
    }
    if let Some(vb) = video_bitrate_kbps {
        guard.profile.simple_output.video_bitrate_kbps = vb;
        guard.profile.advanced_output.bitrate_kbps = vb;
    }
    if let Some(ab) = audio_bitrate_kbps {
        guard.profile.simple_output.audio_bitrate_kbps = ab;
        guard.profile.advanced_output.track_bitrates[0] = ab;
    }

    let active_path = match guard.profile.output_mode {
        OutputMode::Simple => &guard.profile.simple_output.recording_path,
        OutputMode::Advanced => &guard.profile.advanced_output.record_path,
    };
    let active_format = match guard.profile.output_mode {
        OutputMode::Simple => &guard.profile.simple_output.recording_format,
        OutputMode::Advanced => &guard.profile.advanced_output.record_format,
    };

    Ok(json!({
        "output_mode": format!("{:?}", guard.profile.output_mode),
        "recording_path": active_path,
        "record_format": active_format,
        "video_bitrate_kbps": guard.profile.simple_output.video_bitrate_kbps,
        "audio_bitrate_kbps": guard.profile.simple_output.audio_bitrate_kbps,
    }))
}

fn tool_control_output(
    cmd_tx: Option<&mpsc::UnboundedSender<McpRuntimeCommand>>,
    args: &Map<String, Value>,
) -> Result<Value, String> {
    let action = arg_str(args, "action")?;
    let cmd = match action {
        "start_recording" => McpRuntimeCommand::StartRecording,
        "stop_recording" => McpRuntimeCommand::StopRecording,
        "pause_recording" => McpRuntimeCommand::PauseRecording,
        "resume_recording" => McpRuntimeCommand::ResumeRecording,
        "start_streaming" => McpRuntimeCommand::StartStreaming,
        "stop_streaming" => McpRuntimeCommand::StopStreaming,
        "start_replay_buffer" => McpRuntimeCommand::StartReplayBuffer,
        "stop_replay_buffer" => McpRuntimeCommand::StopReplayBuffer,
        "save_replay_buffer" => McpRuntimeCommand::SaveReplayBuffer,
        "take_screenshot" => McpRuntimeCommand::TakeScreenshot,
        "save_config" => McpRuntimeCommand::SaveConfig,
        other => return Err(format!("unknown control_output action '{other}'")),
    };

    let queued = cmd_tx.is_some();
    send_cmd(cmd_tx, cmd);

    Ok(json!({
        "action": action,
        "queued": queued,
    }))
}

// -----------------------------------------------------------------------------
// Lightweight Async HTTP/1.1 Server Implementation
// -----------------------------------------------------------------------------

struct ParsedHttpRequest {
    method: String,
    path: String,
    host: Option<String>,
    origin: Option<String>,
    authorization: Option<String>,
    body: Vec<u8>,
}

fn is_valid_loopback_host(host: &str) -> bool {
    let trimmed = host.trim();
    if trimmed.is_empty() {
        return false;
    }
    let host_only = if let Some(rest) = trimmed.strip_prefix('[') {
        let Some((ipv6, tail)) = rest.split_once(']') else {
            return false;
        };
        if !tail.is_empty()
            && !tail
                .strip_prefix(':')
                .is_some_and(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
        {
            return false;
        }
        ipv6
    } else {
        match trimmed.rsplit_once(':') {
            Some((h, port))
                if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) =>
            {
                h
            }
            _ => trimmed,
        }
    };

    host_only.eq_ignore_ascii_case("127.0.0.1")
        || host_only.eq_ignore_ascii_case("localhost")
        || host_only == "::1"
}

fn verify_bearer_token(auth_header: Option<&str>, expected_token: &str) -> bool {
    let Some(raw) = auth_header.map(str::trim) else {
        return false;
    };
    let Some((scheme, provided)) = raw.split_once(char::is_whitespace) else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("bearer") {
        return false;
    }
    let provided = provided.trim();
    if provided.is_empty() {
        return false;
    }
    constant_time_eq(provided.as_bytes(), expected_token.as_bytes())
}

async fn handle_http_connection(
    mut stream: TcpStream,
    peer_addr: SocketAddr,
    engine: Arc<RwLock<StudioEngine>>,
    cmd_tx: mpsc::UnboundedSender<McpRuntimeCommand>,
    expected_token: Arc<str>,
) {
    let req = match tokio::time::timeout(HTTP_READ_TIMEOUT, read_http_request(&mut stream)).await {
        Ok(Ok(Some(req))) => req,
        Ok(Ok(None)) => return,
        Ok(Err(err)) => {
            debug!(peer = %peer_addr, error = %err, "MCP HTTP bad request");
            let body = serde_json::to_vec(&json!({ "error": err })).unwrap_or_default();
            let _ = write_http_response(&mut stream, "400 Bad Request", None, Some(&body)).await;
            return;
        }
        Err(_) => {
            debug!(peer = %peer_addr, "MCP HTTP request timed out");
            let _ = write_http_response(&mut stream, "408 Request Timeout", None, None).await;
            return;
        }
    };

    // Reject browser cross-origin requests (CSRF) and non-loopback Host headers (DNS rebinding).
    if req.origin.is_some() {
        debug!(peer = %peer_addr, "MCP HTTP rejected cross-origin request");
        let body =
            serde_json::to_vec(&json!({ "error": "forbidden: browser Origin header is not allowed" }))
                .unwrap_or_default();
        let _ = write_http_response(&mut stream, "403 Forbidden", None, Some(&body)).await;
        return;
    }
    if let Some(host) = req.host.as_deref() {
        if !is_valid_loopback_host(host) {
            debug!(peer = %peer_addr, host = %host, "MCP HTTP rejected non-loopback Host header");
            let body = serde_json::to_vec(&json!({ "error": "forbidden: non-loopback Host header" }))
                .unwrap_or_default();
            let _ = write_http_response(&mut stream, "403 Forbidden", None, Some(&body)).await;
            return;
        }
    }

    // Require constant-time verified Bearer token on every endpoint.
    if !verify_bearer_token(req.authorization.as_deref(), &expected_token) {
        debug!(peer = %peer_addr, "MCP HTTP rejected unauthenticated request");
        let body = serde_json::to_vec(&json!({
            "error": "unauthorized: missing or invalid Authorization Bearer token"
        }))
        .unwrap_or_default();
        let _ = write_http_response(
            &mut stream,
            "401 Unauthorized",
            Some("WWW-Authenticate: Bearer realm=\"robs-studio-mcp\"\r\n"),
            Some(&body),
        )
        .await;
        return;
    }

    let path = req.path.split('?').next().unwrap_or(req.path.as_str());

    match (req.method.as_str(), path) {
        ("GET", "/health" | "/mcp") => {
            let payload = json!({
                "status": "ok",
                "server": "robs-studio-mcp",
                "version": env!("CARGO_PKG_VERSION"),
                "protocolVersion": MCP_PROTOCOL_VERSION,
            });
            let body = serde_json::to_vec(&payload).unwrap_or_default();
            let _ = write_http_response(&mut stream, "200 OK", None, Some(&body)).await;
        }
        ("POST", "/mcp" | "/") => {
            match serde_json::from_slice::<Value>(&req.body) {
                Ok(json_val) => {
                    match handle_mcp_payload(&engine, Some(&cmd_tx), &json_val) {
                        Some(resp_val) => {
                            let body = serde_json::to_vec(&resp_val).unwrap_or_default();
                            let _ =
                                write_http_response(&mut stream, "200 OK", None, Some(&body)).await;
                        }
                        None => {
                            let _ =
                                write_http_response(&mut stream, "202 Accepted", None, None).await;
                        }
                    }
                }
                Err(err) => {
                    let err_val =
                        jsonrpc_error(Value::Null, -32700, format!("Parse error: {err}"));
                    let body = serde_json::to_vec(&err_val).unwrap_or_default();
                    let _ =
                        write_http_response(&mut stream, "400 Bad Request", None, Some(&body))
                            .await;
                }
            }
        }
        _ => {
            let body = serde_json::to_vec(&json!({ "error": "not found" })).unwrap_or_default();
            let _ = write_http_response(&mut stream, "404 Not Found", None, Some(&body)).await;
        }
    }
}

async fn read_http_request(stream: &mut TcpStream) -> Result<Option<ParsedHttpRequest>, String> {
    let mut buf = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];

    // 1. Read until the end of HTTP headers (\r\n\r\n).
    let header_end = loop {
        if let Some(pos) = find_header_end(&buf) {
            break pos;
        }
        if buf.len() >= MAX_HTTP_REQUEST_BYTES {
            return Err("HTTP headers exceed maximum size".to_owned());
        }
        let n = stream
            .read(&mut chunk)
            .await
            .map_err(|e| format!("read error: {e}"))?;
        if n == 0 {
            if buf.is_empty() {
                return Ok(None);
            }
            return Err("unexpected EOF while reading HTTP headers".to_owned());
        }
        buf.extend_from_slice(&chunk[..n]);
    };

    let header_text = std::str::from_utf8(&buf[..header_end])
        .map_err(|_| "HTTP headers are not valid UTF-8".to_owned())?;
    let mut lines = header_text.lines();
    let request_line = lines
        .next()
        .ok_or_else(|| "empty HTTP request line".to_owned())?;
    let mut parts = request_line.split_whitespace();
    let method = parts
        .next()
        .ok_or_else(|| "missing HTTP method".to_owned())?
        .to_ascii_uppercase();
    let path = parts
        .next()
        .ok_or_else(|| "missing HTTP request target".to_owned())?
        .to_owned();

    let mut content_length: usize = 0;
    let mut host: Option<String> = None;
    let mut origin: Option<String> = None;
    let mut authorization: Option<String> = None;
    for line in lines {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some((name, value)) = trimmed.split_once(':') {
            let name = name.trim();
            let value = value.trim();
            if name.eq_ignore_ascii_case("content-length") {
                content_length = value
                    .parse::<usize>()
                    .map_err(|_| "invalid Content-Length header".to_owned())?;
            } else if name.eq_ignore_ascii_case("host") {
                host = Some(value.to_owned());
            } else if name.eq_ignore_ascii_case("origin") {
                origin = Some(value.to_owned());
            } else if name.eq_ignore_ascii_case("authorization") {
                authorization = Some(value.to_owned());
            }
        }
    }

    let total_needed = header_end
        .checked_add(content_length)
        .ok_or_else(|| "Content-Length overflow".to_owned())?;
    if total_needed > MAX_HTTP_REQUEST_BYTES {
        return Err("HTTP request body exceeds maximum size".to_owned());
    }

    // 2. Read any remaining body bytes up to Content-Length.
    while buf.len() < total_needed {
        let n = stream
            .read(&mut chunk)
            .await
            .map_err(|e| format!("body read error: {e}"))?;
        if n == 0 {
            return Err("unexpected EOF while reading HTTP body".to_owned());
        }
        buf.extend_from_slice(&chunk[..n]);
    }

    let body = buf[header_end..total_needed].to_vec();
    Ok(Some(ParsedHttpRequest {
        method,
        path,
        host,
        origin,
        authorization,
        body,
    }))
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|pos| pos + 4)
        .or_else(|| buf.windows(2).position(|w| w == b"\n\n").map(|pos| pos + 2))
}

async fn write_http_response(
    stream: &mut TcpStream,
    status: &str,
    extra_headers: Option<&str>,
    json_body: Option<&[u8]>,
) -> io::Result<()> {
    let mut header = format!(
        "HTTP/1.1 {status}\r\n\
         Cache-Control: no-store\r\n\
         Connection: close\r\n"
    );
    if let Some(extra) = extra_headers {
        header.push_str(extra);
    }
    match json_body {
        Some(body) => {
            header.push_str("Content-Type: application/json\r\n");
            header.push_str(&format!("Content-Length: {}\r\n\r\n", body.len()));
            stream.write_all(header.as_bytes()).await?;
            stream.write_all(body).await?;
        }
        None => {
            header.push_str("Content-Length: 0\r\n\r\n");
            stream.write_all(header.as_bytes()).await?;
        }
    }
    stream.flush().await
}

// -----------------------------------------------------------------------------
// Synchronous Loopback HTTP Forwarder for Stdio Bridge
// -----------------------------------------------------------------------------

fn forward_jsonrpc_over_http(http_port: u16, json_payload: &str) -> io::Result<Option<String>> {
    let token = std::env::var(MCP_AUTH_TOKEN_ENV)
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    forward_jsonrpc_over_http_with_token(http_port, token.as_deref(), json_payload)
}

fn forward_jsonrpc_over_http_with_token(
    http_port: u16,
    auth_token: Option<&str>,
    json_payload: &str,
) -> io::Result<Option<String>> {
    let addr = SocketAddr::from(([127, 0, 0, 1], http_port));
    let mut stream = StdTcpStream::connect_timeout(&addr, STDIO_LIVE_CONNECT_TIMEOUT)?;
    stream.set_read_timeout(Some(STDIO_LIVE_IO_TIMEOUT))?;
    stream.set_write_timeout(Some(STDIO_LIVE_IO_TIMEOUT))?;

    let auth_line = auth_token
        .map(|tok| format!("Authorization: Bearer {tok}\r\n"))
        .unwrap_or_default();
    let req = format!(
        "POST /mcp HTTP/1.1\r\n\
         Host: 127.0.0.1:{http_port}\r\n\
         {auth_line}\
         Content-Type: application/json\r\n\
         Accept: application/json\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\
         \r\n",
        json_payload.len()
    );
    stream.write_all(req.as_bytes())?;
    stream.write_all(json_payload.as_bytes())?;
    stream.flush()?;

    let mut raw = Vec::new();
    stream.read_to_end(&mut raw)?;

    let Some(header_end) = find_header_end(&raw) else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "malformed HTTP response from live ROBS Studio MCP server",
        ));
    };

    let header_str = std::str::from_utf8(&raw[..header_end]).map_err(|_| {
        io::Error::new(io::ErrorKind::InvalidData, "non-UTF8 HTTP response headers")
    })?;
    let status_code = header_str
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .unwrap_or(500);

    if status_code == 401 || status_code == 403 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("live ROBS Studio MCP server rejected request with HTTP {status_code}"),
        ));
    }
    if status_code >= 400 {
        return Err(io::Error::other(format!(
            "live ROBS Studio MCP server returned HTTP {status_code}"
        )));
    }

    let body = &raw[header_end..];
    if status_code == 202 || body.is_empty() {
        return Ok(None);
    }

    if let Ok(parsed) = serde_json::from_slice::<Value>(body) {
        let compact = serde_json::to_string(&parsed).map_err(|e| {
            io::Error::new(io::ErrorKind::InvalidData, format!("JSON re-encode error: {e}"))
        })?;
        Ok(Some(compact))
    } else {
        let text = String::from_utf8_lossy(body).trim().to_owned();
        if text.is_empty() {
            Ok(None)
        } else {
            Ok(Some(text))
        }
    }
}

// -----------------------------------------------------------------------------
// Unit & Async Integration Tests
// -----------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn call_tool(
        engine: &Arc<RwLock<StudioEngine>>,
        cmd_tx: Option<&mpsc::UnboundedSender<McpRuntimeCommand>>,
        id: u64,
        name: &str,
        arguments: Value,
    ) -> (bool, Value) {
        let req = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": {
                "name": name,
                "arguments": arguments
            }
        });
        let resp = handle_mcp_jsonrpc(engine, cmd_tx, &req).expect("tools/call must return response");
        assert_eq!(resp["jsonrpc"], "2.0");
        assert_eq!(resp["id"], id);
        let result = &resp["result"];
        let is_error = result["isError"].as_bool().expect("isError bool");
        let text = result["content"][0]["text"]
            .as_str()
            .expect("text content");
        let parsed = if is_error {
            Value::String(text.to_owned())
        } else {
            serde_json::from_str(text).expect("tool JSON text payload")
        };
        (is_error, parsed)
    }

    #[test]
    fn mcp_initialize_and_tools_list_and_resources_work() {
        let engine = Arc::new(RwLock::new(StudioEngine::new_default()));

        // 1. initialize
        let init_req = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": MCP_PROTOCOL_VERSION,
                "capabilities": {},
                "clientInfo": { "name": "test-client", "version": "1.0.0" }
            }
        });
        let init_resp = handle_mcp_jsonrpc(&engine, None, &init_req).expect("initialize response");
        assert_eq!(init_resp["id"], 1);
        assert_eq!(init_resp["result"]["protocolVersion"], MCP_PROTOCOL_VERSION);
        assert_eq!(init_resp["result"]["serverInfo"]["name"], "robs-studio-mcp");
        assert!(init_resp["result"]["capabilities"]["tools"].is_object());
        assert!(init_resp["result"]["capabilities"]["resources"].is_object());

        // 2. notifications/initialized -> None
        let notif = json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        });
        assert!(handle_mcp_jsonrpc(&engine, None, &notif).is_none());

        // 3. ping -> {}
        let ping_resp = handle_mcp_jsonrpc(
            &engine,
            None,
            &json!({ "jsonrpc": "2.0", "id": "ping-1", "method": "ping" }),
        )
        .expect("ping response");
        assert_eq!(ping_resp["id"], "ping-1");
        assert_eq!(ping_resp["result"], json!({}));

        // 4. tools/list -> all 26 tools with valid object schemas
        let tools_resp = handle_mcp_jsonrpc(
            &engine,
            None,
            &json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }),
        )
        .expect("tools/list response");
        let tools = tools_resp["result"]["tools"]
            .as_array()
            .expect("tools array");
        assert_eq!(tools.len(), 27);

        let expected_tools = [
            "get_studio_status",
            "list_scenes",
            "create_scene",
            "remove_scene",
            "set_current_scene",
            "set_studio_mode",
            "trigger_transition",
            "list_sources",
            "create_source",
            "remove_source",
            "get_source_settings",
            "update_source_settings",
            "list_scene_items",
            "add_source_to_scene",
            "remove_scene_item",
            "set_scene_item_transform",
            "set_scene_item_visible",
            "set_scene_item_locked",
            "list_audio_sources",
            "set_source_audio",
            "add_filter",
            "remove_filter",
            "get_profile_settings",
            "update_video_settings",
            "update_output_settings",
            "control_output",
        ];
        for tool_name in expected_tools {
            let def = tools
                .iter()
                .find(|t| t["name"] == tool_name)
                .unwrap_or_else(|| panic!("missing tool schema for '{tool_name}'"));
            assert!(!def["description"].as_str().unwrap_or("").is_empty());
            assert_eq!(def["inputSchema"]["type"], "object");
        }

        // 5. resources/list & resources/read for all 4 URIs
        let res_list = handle_mcp_jsonrpc(
            &engine,
            None,
            &json!({ "jsonrpc": "2.0", "id": 3, "method": "resources/list" }),
        )
        .expect("resources/list response");
        let resources = res_list["result"]["resources"]
            .as_array()
            .expect("resources array");
        assert_eq!(resources.len(), 4);

        for uri in [
            "robs://status",
            "robs://collection",
            "robs://profile",
            "robs://global",
        ] {
            let read_resp = handle_mcp_jsonrpc(
                &engine,
                None,
                &json!({
                    "jsonrpc": "2.0",
                    "id": 4,
                    "method": "resources/read",
                    "params": { "uri": uri }
                }),
            )
            .expect("resources/read response");
            let contents = read_resp["result"]["contents"]
                .as_array()
                .expect("contents array");
            assert_eq!(contents.len(), 1);
            assert_eq!(contents[0]["uri"], uri);
            assert_eq!(contents[0]["mimeType"], "application/json");
            let text = contents[0]["text"].as_str().expect("JSON text");
            let parsed: Value = serde_json::from_str(text).expect("valid resource JSON");
            assert!(parsed.is_object());
        }

        // Unknown resource returns JSON-RPC error -32002.
        let bad_res = handle_mcp_jsonrpc(
            &engine,
            None,
            &json!({
                "jsonrpc": "2.0",
                "id": 5,
                "method": "resources/read",
                "params": { "uri": "robs://does_not_exist" }
            }),
        )
        .expect("error response");
        assert_eq!(bad_res["error"]["code"], -32002);

        // Unknown method returns JSON-RPC error -32601.
        let bad_method = handle_mcp_jsonrpc(
            &engine,
            None,
            &json!({ "jsonrpc": "2.0", "id": 6, "method": "nonexistent/method" }),
        )
        .expect("error response");
        assert_eq!(bad_method["error"]["code"], -32601);
    }

    #[test]
    fn mcp_tools_create_edit_scene_source_transform_audio_and_settings() {
        let engine = Arc::new(RwLock::new(StudioEngine::new_default()));
        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();

        // Status & scenes
        let (err, status) = call_tool(&engine, Some(&cmd_tx), 1, "get_studio_status", json!({}));
        assert!(!err);
        assert_eq!(status["active_scene"], "Scene");
        assert_eq!(status["studio_mode"], false);

        let (err, created_scene) = call_tool(
            &engine,
            Some(&cmd_tx),
            2,
            "create_scene",
            json!({ "name": "Gameplay" }),
        );
        assert!(!err);
        assert_eq!(created_scene["name"], "Gameplay");

        let (err, _) = call_tool(
            &engine,
            Some(&cmd_tx),
            3,
            "set_studio_mode",
            json!({ "enabled": true }),
        );
        assert!(!err);

        let (err, _) = call_tool(
            &engine,
            Some(&cmd_tx),
            4,
            "set_current_scene",
            json!({ "scene_name": "Gameplay", "preview_only": true }),
        );
        assert!(!err);

        let (err, tr) = call_tool(
            &engine,
            Some(&cmd_tx),
            5,
            "trigger_transition",
            json!({ "transition_name": "Cut", "duration_ms": 0 }),
        );
        assert!(!err);
        assert_eq!(tr["program_scene"], "Gameplay");

        // Create video source + audio source
        let (err, color_src) = call_tool(
            &engine,
            Some(&cmd_tx),
            6,
            "create_source",
            json!({
                "type_id": "color_source",
                "name": "Backdrop",
                "scene_name": "Gameplay",
                "settings": { "color": 4278190335u32, "width": 1920, "height": 1080 }
            }),
        );
        assert!(!err);
        assert_eq!(color_src["has_video"], true);
        assert_eq!(color_src["has_audio"], false);
        let backdrop_item_id = color_src["item_id"].as_u64().expect("item_id");
        assert_eq!(cmd_rx.try_recv().ok(), Some(McpRuntimeCommand::RebuildRuntimes));

        let (err, mic_src) = call_tool(
            &engine,
            Some(&cmd_tx),
            7,
            "create_source",
            json!({
                "type_id": "wasapi_input_capture",
                "name": "Studio Mic",
                "scene_name": "Gameplay"
            }),
        );
        assert!(!err);
        assert_eq!(mic_src["has_audio"], true);
        let mic_id = SourceId::from_uuid(
            Uuid::parse_str(mic_src["source_id"].as_str().unwrap()).unwrap(),
        );
        assert_eq!(cmd_rx.try_recv().ok(), Some(McpRuntimeCommand::RebuildRuntimes));

        // Update source settings (merge then inspect)
        let (err, updated) = call_tool(
            &engine,
            Some(&cmd_tx),
            8,
            "update_source_settings",
            json!({
                "source_name": "Backdrop",
                "settings": { "width": 1280, "opacity": 0.9 }
            }),
        );
        assert!(!err);
        assert_eq!(updated["settings"]["width"], 1280);
        assert_eq!(updated["settings"]["height"], 1080);
        let backdrop_id = SourceId::from_uuid(
            Uuid::parse_str(color_src["source_id"].as_str().unwrap()).unwrap(),
        );
        assert_eq!(
            cmd_rx.try_recv().ok(),
            Some(McpRuntimeCommand::ReloadSource(backdrop_id))
        );

        let (err, fetched) = call_tool(
            &engine,
            Some(&cmd_tx),
            9,
            "get_source_settings",
            json!({ "source_name": "Backdrop" }),
        );
        assert!(!err);
        assert_eq!(fetched["settings"]["width"], 1280);

        // Transform, visibility, lock
        let (err, tf_out) = call_tool(
            &engine,
            Some(&cmd_tx),
            10,
            "set_scene_item_transform",
            json!({
                "scene_name": "Gameplay",
                "item_id": backdrop_item_id,
                "pos_x": 120.5,
                "pos_y": 64.0,
                "scale_x": 0.5,
                "scale_y": 0.5,
                "rot_deg": 15.0,
                "bounds_x": 960.0,
                "bounds_y": 540.0,
                "bounds_type": "scale_inner",
                "crop_left": 10,
                "crop_top": 20,
                "crop_right": 30,
                "crop_bottom": 40
            }),
        );
        assert!(!err);
        assert_eq!(tf_out["transform"]["pos_x"], 120.5);
        assert_eq!(tf_out["transform"]["bounds_type"], "scale_inner");
        assert_eq!(tf_out["transform"]["crop_bottom"], 40);

        let (err, _) = call_tool(
            &engine,
            Some(&cmd_tx),
            11,
            "set_scene_item_visible",
            json!({ "scene_name": "Gameplay", "item_id": backdrop_item_id, "visible": false }),
        );
        assert!(!err);

        let (err, _) = call_tool(
            &engine,
            Some(&cmd_tx),
            12,
            "set_scene_item_locked",
            json!({ "scene_name": "Gameplay", "item_id": backdrop_item_id, "locked": true }),
        );
        assert!(!err);

        let (err, items_resp) = call_tool(
            &engine,
            Some(&cmd_tx),
            13,
            "list_scene_items",
            json!({ "scene_name": "Gameplay" }),
        );
        assert!(!err);
        let items = items_resp["items"].as_array().unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0]["visible"], false);
        assert_eq!(items[0]["locked"], true);

        // Audio controls + filters
        let (err, audio_list) =
            call_tool(&engine, Some(&cmd_tx), 14, "list_audio_sources", json!({}));
        assert!(!err);
        assert_eq!(audio_list["audio_sources"].as_array().unwrap().len(), 1);

        let (err, audio_updated) = call_tool(
            &engine,
            Some(&cmd_tx),
            15,
            "set_source_audio",
            json!({
                "source_name": "Studio Mic",
                "volume_db": -6.0,
                "muted": true,
                "balance": 0.25,
                "sync_offset_ms": 45,
                "hidden_in_mixer": true,
                "mixers_mask": 0b0000_0111
            }),
        );
        assert!(!err);
        assert_eq!(audio_updated["muted"], true);
        assert_eq!(audio_updated["sync_offset_ms"], 45);
        assert_eq!(audio_updated["hidden_in_mixer"], true);
        assert_eq!(audio_updated["mixers_mask"], 7);
        assert_eq!(
            cmd_rx.try_recv().ok(),
            Some(McpRuntimeCommand::SyncSourceAudio(mic_id))
        );

        let (err, added_filter) = call_tool(
            &engine,
            Some(&cmd_tx),
            16,
            "add_filter",
            json!({
                "source_name": "Studio Mic",
                "filter_type": "gain_filter",
                "filter_name": "Mic Boost",
                "settings": { "db": 3.5 }
            }),
        );
        assert!(!err);
        assert_eq!(added_filter["is_audio"], true);
        assert_eq!(
            cmd_rx.try_recv().ok(),
            Some(McpRuntimeCommand::SyncSourceFilters(mic_id))
        );

        let (err, _) = call_tool(
            &engine,
            Some(&cmd_tx),
            17,
            "remove_filter",
            json!({ "source_name": "Studio Mic", "filter_name": "Mic Boost" }),
        );
        assert!(!err);
        assert_eq!(
            cmd_rx.try_recv().ok(),
            Some(McpRuntimeCommand::SyncSourceFilters(mic_id))
        );

        // Video, output, profile, and control_output
        let (err, vid) = call_tool(
            &engine,
            Some(&cmd_tx),
            18,
            "update_video_settings",
            json!({
                "base_width": 2560,
                "base_height": 1440,
                "output_width": 1920,
                "output_height": 1080,
                "fps_num": 60000,
                "fps_den": 1001
            }),
        );
        assert!(!err);
        assert_eq!(vid["base_width"], 2560);
        assert_eq!(vid["fps_den"], 1001);

        let (err, out) = call_tool(
            &engine,
            Some(&cmd_tx),
            19,
            "update_output_settings",
            json!({
                "recording_path": "/tmp/recordings",
                "record_format": "mkv",
                "video_bitrate_kbps": 8500,
                "audio_bitrate_kbps": 320,
                "output_mode": "Advanced"
            }),
        );
        assert!(!err);
        assert_eq!(out["output_mode"], "Advanced");
        assert_eq!(out["record_format"], "mkv");
        assert_eq!(out["video_bitrate_kbps"], 8500);

        let (err, prof) = call_tool(&engine, Some(&cmd_tx), 20, "get_profile_settings", json!({}));
        assert!(!err);
        assert_eq!(prof["video"]["base_width"], 2560);
        assert_eq!(prof["advanced_output"]["record_path"], "/tmp/recordings");

        let (err, ctrl) = call_tool(
            &engine,
            Some(&cmd_tx),
            21,
            "control_output",
            json!({ "action": "start_recording" }),
        );
        assert!(!err);
        assert_eq!(ctrl["queued"], true);
        assert_eq!(
            cmd_rx.try_recv().ok(),
            Some(McpRuntimeCommand::StartRecording)
        );

        // Add source to second scene, remove scene item, remove source, remove scene
        let (err, added_item) = call_tool(
            &engine,
            Some(&cmd_tx),
            22,
            "add_source_to_scene",
            json!({ "source_name": "Backdrop", "scene_name": "Scene" }),
        );
        assert!(!err);
        let item_in_scene = added_item["item_id"].as_u64().unwrap();

        let (err, _) = call_tool(
            &engine,
            Some(&cmd_tx),
            23,
            "remove_scene_item",
            json!({ "scene_name": "Scene", "item_id": item_in_scene }),
        );
        assert!(!err);

        let (err, _) = call_tool(
            &engine,
            Some(&cmd_tx),
            24,
            "remove_source",
            json!({ "source_name": "Backdrop" }),
        );
        assert!(!err);
        assert_eq!(cmd_rx.try_recv().ok(), Some(McpRuntimeCommand::RebuildRuntimes));

        let (err, _) = call_tool(
            &engine,
            Some(&cmd_tx),
            25,
            "remove_scene",
            json!({ "scene_name": "Gameplay" }),
        );
        assert!(!err);
        assert_eq!(engine.read().collection.scenes.len(), 1);
    }

    async fn send_http_request(addr: SocketAddr, raw_req: &str) -> (u16, String, String) {
        let mut stream = TcpStream::connect(addr).await.expect("connect to MCP HTTP");
        stream
            .write_all(raw_req.as_bytes())
            .await
            .expect("write HTTP request");
        stream.flush().await.expect("flush HTTP request");

        let mut buf = Vec::new();
        stream
            .read_to_end(&mut buf)
            .await
            .expect("read HTTP response");

        let header_end = find_header_end(&buf).expect("HTTP header separator");
        let headers = String::from_utf8(buf[..header_end].to_vec()).expect("UTF-8 headers");
        let body = String::from_utf8(buf[header_end..].to_vec()).expect("UTF-8 body");
        let status = headers
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|s| s.parse::<u16>().ok())
            .expect("HTTP status code");
        (status, headers, body)
    }

    async fn post_mcp(
        addr: SocketAddr,
        token: &str,
        payload: &Value,
    ) -> (u16, String, String) {
        let body = serde_json::to_string(payload).expect("serialize JSON");
        let req = format!(
            "POST /mcp HTTP/1.1\r\n\
             Host: {addr}\r\n\
             Authorization: Bearer {token}\r\n\
             Content-Type: application/json\r\n\
             Content-Length: {}\r\n\
             Connection: close\r\n\
             \r\n\
             {body}",
            body.len()
        );
        send_http_request(addr, &req).await
    }

    #[tokio::test]
    async fn mcp_http_server_roundtrip_over_loopback_tcp() {
        let engine = Arc::new(RwLock::new(StudioEngine::new_default()));
        let handle = start_mcp_server(
            Arc::clone(&engine),
            McpServerConfig {
                bind_addr: "127.0.0.1".to_owned(),
                port: 0,
                auth_token: None,
            },
        )
        .await
        .expect("start MCP HTTP server");

        let addr = handle.local_addr();
        let token = handle.auth_token().to_owned();
        assert_eq!(token.len(), 64, "auto-generated MCP token must be 256-bit hex");

        // 1. Authenticated GET /health must succeed and never emit wildcard CORS headers.
        let (status, headers, body) = send_http_request(
            addr,
            &format!(
                "GET /health HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert_eq!(status, 200);
        assert!(!headers.contains("Access-Control-Allow-Origin"));
        assert!(headers.contains("Cache-Control: no-store"));
        let health: Value = serde_json::from_str(&body).expect("health JSON");
        assert_eq!(health["status"], "ok");
        assert_eq!(health["server"], "robs-studio-mcp");

        // 2. POST /mcp initialize + notifications/initialized (202)
        let (status, _, body) = post_mcp(
            addr,
            &token,
            &json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize" }),
        )
        .await;
        assert_eq!(status, 200);
        let init: Value = serde_json::from_str(&body).expect("init JSON");
        assert_eq!(init["result"]["protocolVersion"], MCP_PROTOCOL_VERSION);

        let (notif_status, _, notif_body) = post_mcp(
            addr,
            &token,
            &json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
        )
        .await;
        assert_eq!(notif_status, 202);
        assert!(notif_body.is_empty());

        // 3. POST /mcp tools/list
        let (status, _, body) = post_mcp(
            addr,
            &token,
            &json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }),
        )
        .await;
        assert_eq!(status, 200);
        let tools_val: Value = serde_json::from_str(&body).expect("tools JSON");
        assert_eq!(tools_val["result"]["tools"].as_array().unwrap().len(), 27);

        // 4. POST /mcp batch creating scene + audio source + updating audio
        let (status, _, body) = post_mcp(
            addr,
            &token,
            &json!([
                {
                    "jsonrpc": "2.0",
                    "id": 10,
                    "method": "tools/call",
                    "params": {
                        "name": "create_scene",
                        "arguments": { "name": "Live Podcast" }
                    }
                },
                {
                    "jsonrpc": "2.0",
                    "id": 11,
                    "method": "tools/call",
                    "params": {
                        "name": "create_source",
                        "arguments": {
                            "type_id": "wasapi_input_capture",
                            "name": "Host Mic",
                            "scene_name": "Live Podcast"
                        }
                    }
                },
                {
                    "jsonrpc": "2.0",
                    "id": 12,
                    "method": "tools/call",
                    "params": {
                        "name": "set_source_audio",
                        "arguments": {
                            "source_name": "Host Mic",
                            "volume_mul": 0.75,
                            "muted": false,
                            "sync_offset_ms": 20
                        }
                    }
                }
            ]),
        )
        .await;
        assert_eq!(status, 200);
        let batch_resp: Value = serde_json::from_str(&body).expect("batch JSON");
        let responses = batch_resp.as_array().expect("batch array");
        assert_eq!(responses.len(), 3);
        for r in responses {
            assert_eq!(r["result"]["isError"], false);
        }

        // Verify live StudioEngine state and queued McpRuntimeCommands
        {
            let guard = engine.read();
            assert!(guard.collection.scenes.iter().any(|s| s.name == "Live Podcast"));
            let mic = guard
                .collection
                .sources
                .iter()
                .find(|s| s.name == "Host Mic")
                .expect("Host Mic created");
            assert!((mic.audio.volume - 0.75).abs() < 1e-6);
            assert_eq!(mic.audio.sync_offset_ms, 20);
        }

        let cmds = handle.drain_commands();
        assert_eq!(cmds.len(), 2);
        assert_eq!(cmds[0], McpRuntimeCommand::RebuildRuntimes);
        assert!(matches!(cmds[1], McpRuntimeCommand::SyncSourceAudio(_)));
        assert!(handle.drain_commands().is_empty());

        // 5. Verify synchronous forwarder requires valid token and works with it
        let port = addr.port();
        let unauth_fwd = tokio::task::spawn_blocking(move || {
            forward_jsonrpc_over_http_with_token(
                port,
                None,
                r#"{"jsonrpc":"2.0","id":98,"method":"tools/call","params":{"name":"list_scenes","arguments":{}}}"#,
            )
        })
        .await
        .expect("blocking join");
        assert!(
            matches!(unauth_fwd, Err(ref e) if e.kind() == io::ErrorKind::PermissionDenied),
            "unauthenticated stdio forwarder must be rejected"
        );

        let token_clone = token.clone();
        let fwd = tokio::task::spawn_blocking(move || {
            forward_jsonrpc_over_http_with_token(
                port,
                Some(&token_clone),
                r#"{"jsonrpc":"2.0","id":99,"method":"tools/call","params":{"name":"list_scenes","arguments":{}}}"#,
            )
        })
        .await
        .expect("blocking join")
        .expect("forward over loopback HTTP")
        .expect("JSON response line");
        let fwd_val: Value = serde_json::from_str(&fwd).expect("forwarded JSON");
        assert_eq!(fwd_val["id"], 99);
        assert_eq!(fwd_val["result"]["isError"], false);

        handle.shutdown().await;
    }

    #[tokio::test]
    async fn mcp_http_server_rejects_unauthenticated_wrong_token_origin_and_dns_rebinding() {
        let engine = Arc::new(RwLock::new(StudioEngine::new_default()));
        {
            let mut eng = engine.write();
            eng.profile.stream.stream_key = "live_super_secret_stream_key_999".to_owned();
            eng.profile.stream.auth_password = "rtmp_secret_pw".to_owned();
            eng.profile.websocket.password = "ws_secret_pw".to_owned();
        }
        let handle = start_mcp_server(
            Arc::clone(&engine),
            McpServerConfig {
                bind_addr: "127.0.0.1".to_owned(),
                port: 0,
                auth_token: None,
            },
        )
        .await
        .expect("start MCP HTTP server");
        let addr = handle.local_addr();
        let token = handle.auth_token().to_owned();

        let profile_req_body = serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "resources/read",
            "params": { "uri": "robs://profile" }
        }))
        .unwrap();

        // 1. Missing Authorization header -> 401 Unauthorized (never returns stream key).
        let (status, headers, body) = send_http_request(
            addr,
            &format!(
                "POST /mcp HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{profile_req_body}",
                profile_req_body.len()
            ),
        )
        .await;
        assert_eq!(status, 401);
        assert!(headers.contains("WWW-Authenticate: Bearer"));
        assert!(!body.contains("live_super_secret_stream_key_999"));

        // 2. Wrong Bearer token -> 401 Unauthorized.
        let (status, _, body) = post_mcp(
            addr,
            "wrong_token_value",
            &json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": { "name": "get_profile_settings", "arguments": {} }
            }),
        )
        .await;
        assert_eq!(status, 401);
        assert!(!body.contains("live_super_secret_stream_key_999"));

        // 3. Unauthenticated GET /health -> 401 Unauthorized.
        let (status, _, _) = send_http_request(
            addr,
            &format!("GET /health HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"),
        )
        .await;
        assert_eq!(status, 401);

        // 4. Browser cross-origin request with Origin header -> 403 Forbidden (even with valid token).
        let (status, headers, _) = send_http_request(
            addr,
            &format!(
                "POST /mcp HTTP/1.1\r\nHost: {addr}\r\nOrigin: https://evil.example\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{profile_req_body}",
                profile_req_body.len()
            ),
        )
        .await;
        assert_eq!(status, 403);
        assert!(!headers.contains("Access-Control-Allow-Origin"));

        // 5. Non-loopback Host header (DNS rebinding) -> 403 Forbidden.
        let (status, _, _) = send_http_request(
            addr,
            &format!(
                "POST /mcp HTTP/1.1\r\nHost: attacker.example:4456\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{profile_req_body}",
                profile_req_body.len()
            ),
        )
        .await;
        assert_eq!(status, 403);

        handle.shutdown().await;
    }

    #[test]
    fn mcp_profile_resource_and_tool_never_expose_stream_key_or_passwords() {
        let engine = Arc::new(RwLock::new(StudioEngine::new_default()));
        {
            let mut eng = engine.write();
            eng.profile.stream.service = "Twitch".to_owned();
            eng.profile.stream.server =
                "srt://ingest.example:9000?passphrase=top_secret_srt&streamid=secret_sid".to_owned();
            eng.profile.stream.custom_server =
                "rtmp://user:inline_pw@live.example/app".to_owned();
            eng.profile.stream.stream_key = "live_123456_ultra_secret_key".to_owned();
            eng.profile.stream.auth_password = "stream_auth_password_xyz".to_owned();
            eng.profile.websocket.password = "websocket_password_abc".to_owned();
            eng.profile.advanced_output.ffmpeg_url =
                "rtmp://enc:ffmpeg_pw@out.example/live?token=abc123".to_owned();
        }

        // 1. robs://profile resource must redact every secret.
        let res = handle_mcp_jsonrpc(
            &engine,
            None,
            &json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "resources/read",
                "params": { "uri": "robs://profile" }
            }),
        )
        .expect("resources/read response");
        let raw_text = res["result"]["contents"][0]["text"]
            .as_str()
            .expect("profile JSON text");
        for forbidden in [
            "live_123456_ultra_secret_key",
            "stream_auth_password_xyz",
            "websocket_password_abc",
            "top_secret_srt",
            "secret_sid",
            "inline_pw",
            "ffmpeg_pw",
            "abc123",
        ] {
            assert!(
                !raw_text.contains(forbidden),
                "robs://profile leaked secret '{forbidden}'"
            );
        }
        let parsed: Value = serde_json::from_str(raw_text).expect("valid JSON");
        assert_eq!(parsed["stream"]["stream_key"], "[REDACTED]");
        assert_eq!(parsed["stream"]["stream_key_configured"], true);
        assert_eq!(parsed["stream"]["auth_password"], "[REDACTED]");
        assert_eq!(parsed["stream"]["auth_password_configured"], true);
        assert_eq!(parsed["websocket"]["password"], "[REDACTED]");
        assert_eq!(parsed["websocket"]["password_configured"], true);

        // 2. get_profile_settings tool must also redact every secret.
        let (is_err, prof) = call_tool(&engine, None, 2, "get_profile_settings", json!({}));
        assert!(!is_err);
        let serialized = serde_json::to_string(&prof).unwrap();
        for forbidden in [
            "live_123456_ultra_secret_key",
            "stream_auth_password_xyz",
            "websocket_password_abc",
            "top_secret_srt",
            "inline_pw",
        ] {
            assert!(
                !serialized.contains(forbidden),
                "get_profile_settings leaked secret '{forbidden}'"
            );
        }
        assert_eq!(prof["stream"]["stream_key"], "[REDACTED]");
        assert_eq!(prof["stream"]["stream_key_configured"], true);
        assert_eq!(prof["websocket"]["password"], "[REDACTED]");
        assert_eq!(prof["websocket"]["password_configured"], true);
    }
}
