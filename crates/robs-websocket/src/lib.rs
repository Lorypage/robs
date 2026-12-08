//! Clean-room OBS WebSocket v5 remote-control server and MCP JSON-RPC 2.0 server for ROBS.
//!
//! Provides the exact OBS WebSocket v5 wire protocol ([`protocol`]), two-stage SHA-256
//! challenge-response authentication ([`auth`]), a 50+ request RPC and batch dispatcher
//! operating directly on [`robs_core::StudioEngine`] ([`handler`]), an asynchronous
//! Tokio + `tokio-tungstenite` server streaming live engine events ([`server`]), and a
//! Model Context Protocol (MCP) Streamable HTTP + stdio JSON-RPC 2.0 server ([`mcp`]).

#![warn(missing_docs)]

pub mod auth;
pub mod handler;
pub mod mcp;
pub mod protocol;
pub mod server;

pub use crate::auth::{compute_auth_response, generate_salt_and_challenge, verify_auth_response};
pub use crate::handler::{AVAILABLE_REQUESTS, dispatch_batch, dispatch_request};
pub use crate::mcp::{
    DEFAULT_MCP_PORT, MCP_PROTOCOL_VERSION, McpRuntimeCommand, McpServerConfig, McpServerHandle,
    generate_mcp_auth_token, handle_mcp_jsonrpc, run_mcp_stdio_bridge, start_mcp_server,
};
pub use crate::protocol::{
    AuthChallenge, CLOSE_CODE_ALREADY_IDENTIFIED, CLOSE_CODE_AUTH_FAILED,
    CLOSE_CODE_INVALID_DATA_FIELD_TYPE, CLOSE_CODE_MISSING_DATA_FIELD, CLOSE_CODE_NOT_IDENTIFIED,
    CLOSE_CODE_UNABLE_TO_DECODE, CLOSE_CODE_UNKNOWN_OPCODE, CLOSE_CODE_UNSUPPORTED_RPC_VERSION,
    EventData, HelloData, IdentifiedData, IdentifyData, OBS_WEBSOCKET_VERSION, RPC_VERSION,
    ReidentifyData, RequestBatchData, RequestBatchResponseData, RequestData, RequestResponseData,
    RequestStatus, RequestStatusCode, WsMessage, WsOpCode, engine_event_to_ws,
};
pub use crate::server::{WebSocketServerHandle, WsServerConfig, start_server};
