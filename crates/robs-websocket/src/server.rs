//! Asynchronous Tokio + `tokio-tungstenite` OBS WebSocket v5 server.
//!
//! Binds a TCP listener, upgrades incoming clients to WebSocket sessions, enforces
//! the `Hello` -> `Identify` (with optional SHA-256 challenge/salt authentication) ->
//! `Identified` handshake, dispatches `Request` / `RequestBatch` / `Reidentify` frames,
//! and streams live [`EngineEvent`] notifications matching each client's subscription mask.

use std::io;
use std::net::SocketAddr;
use std::sync::Arc;

use futures_util::{SinkExt, StreamExt};
use parking_lot::RwLock;
use robs_core::{EngineEvent, EventSubscription, StudioEngine};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{broadcast, oneshot};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tracing::{debug, warn};

use crate::auth::{generate_salt_and_challenge, verify_auth_response};
use crate::handler::{dispatch_batch, dispatch_request};
use crate::protocol::{
    AuthChallenge, CLOSE_CODE_ALREADY_IDENTIFIED, CLOSE_CODE_AUTH_FAILED,
    CLOSE_CODE_INVALID_DATA_FIELD_TYPE, CLOSE_CODE_NOT_IDENTIFIED, CLOSE_CODE_UNABLE_TO_DECODE,
    CLOSE_CODE_UNKNOWN_OPCODE, CLOSE_CODE_UNSUPPORTED_RPC_VERSION, HelloData, IdentifiedData,
    IdentifyData, OBS_WEBSOCKET_VERSION, RPC_VERSION, ReidentifyData, RequestBatchData,
    RequestData, WsMessage, WsOpCode, engine_event_to_ws,
};

/// Configuration for starting the embedded OBS WebSocket v5 server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WsServerConfig {
    /// Local network interface address to bind (e.g. `"127.0.0.1"` or `"0.0.0.0"`).
    pub bind_addr: String,
    /// TCP listening port (`0` requests an OS-assigned ephemeral port; OBS default is `4455`).
    pub port: u16,
    /// Optional shared secret password enabling SHA-256 authentication on every session.
    pub password: Option<String>,
}

impl Default for WsServerConfig {
    fn default() -> Self {
        Self {
            bind_addr: "127.0.0.1".to_owned(),
            port: 4455,
            password: None,
        }
    }
}

/// Handle to a running OBS WebSocket v5 server instance.
#[derive(Debug)]
pub struct WebSocketServerHandle {
    local_addr: SocketAddr,
    shutdown_tx: Option<oneshot::Sender<()>>,
    join_handle: Option<tokio::task::JoinHandle<()>>,
}

impl WebSocketServerHandle {
    /// Returns the actual socket address the server is bound to.
    #[must_use]
    pub const fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Gracefully stops the WebSocket server, disconnects active sessions, and waits
    /// for the server accept task to exit.
    pub async fn shutdown(mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        if let Some(handle) = self.join_handle.take() {
            let _ = handle.await;
        }
    }
}

impl Drop for WebSocketServerHandle {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
    }
}

/// Starts the asynchronous OBS WebSocket v5 server bound to `config.bind_addr:config.port`.
///
/// # Errors
///
/// Returns an [`io::Error`] if binding the TCP listener fails.
pub async fn start_server(
    engine: Arc<RwLock<StudioEngine>>,
    config: WsServerConfig,
) -> io::Result<WebSocketServerHandle> {
    let listener = TcpListener::bind((config.bind_addr.as_str(), config.port)).await?;
    let local_addr = listener.local_addr()?;

    let (shutdown_tx, mut shutdown_rx) = oneshot::channel::<()>();
    let (client_shutdown_tx, _) = broadcast::channel::<()>(16);
    let (event_tx, _) = broadcast::channel::<EngineEvent>(1024);

    // Bridge the synchronous robs-core EventBus into an async Tokio broadcast channel.
    let (bus_sub_id, bus_rx) = engine.read().events.subscribe(EventSubscription::all());
    let bridge_tx = event_tx.clone();
    let bridge_handle = tokio::task::spawn_blocking(move || {
        while let Ok(ev) = bus_rx.recv() {
            let _ = bridge_tx.send(ev);
        }
    });

    let password = config.password;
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
                            let conn_password = password.clone();
                            let conn_events = event_tx.clone();
                            let conn_shutdown = client_shutdown_tx.subscribe();
                            tokio::spawn(async move {
                                handle_connection(
                                    stream,
                                    peer_addr,
                                    conn_engine,
                                    conn_password,
                                    conn_events,
                                    conn_shutdown,
                                )
                                .await;
                            });
                        }
                        Err(err) => {
                            warn!(error = %err, "websocket accept error");
                        }
                    }
                }
            }
        }

        // Notify all connected clients to terminate and unsubscribe from the EventBus
        // so the blocking bridge thread wakes and exits immediately.
        let _ = client_shutdown_tx.send(());
        engine.read().events.unsubscribe(bus_sub_id);
        let _ = bridge_handle.await;
    });

    Ok(WebSocketServerHandle {
        local_addr,
        shutdown_tx: Some(shutdown_tx),
        join_handle: Some(join_handle),
    })
}

async fn send_ws_json<S>(
    sink: &mut S,
    op: WsOpCode,
    payload: &impl serde::Serialize,
) -> Result<(), tokio_tungstenite::tungstenite::Error>
where
    S: SinkExt<Message, Error = tokio_tungstenite::tungstenite::Error> + Unpin,
{
    let msg = WsMessage::from_payload(op, payload).expect("protocol payload serialization");
    let text = serde_json::to_string(&msg).expect("WsMessage JSON serialization");
    sink.send(Message::Text(text.into())).await
}

async fn send_close<S>(sink: &mut S, code: u16, reason: &'static str)
where
    S: SinkExt<Message, Error = tokio_tungstenite::tungstenite::Error> + Unpin,
{
    let frame = CloseFrame {
        code: CloseCode::Library(code),
        reason: reason.into(),
    };
    let _ = sink.send(Message::Close(Some(frame))).await;
    let _ = sink.flush().await;
}

async fn handle_connection(
    stream: TcpStream,
    peer_addr: SocketAddr,
    engine: Arc<RwLock<StudioEngine>>,
    password: Option<String>,
    event_tx: broadcast::Sender<EngineEvent>,
    mut shutdown_rx: broadcast::Receiver<()>,
) {
    let ws_stream = match tokio_tungstenite::accept_async(stream).await {
        Ok(ws) => ws,
        Err(err) => {
            debug!(peer = %peer_addr, error = %err, "websocket handshake failed");
            return;
        }
    };

    let (mut sink, mut reader) = ws_stream.split();

    // Step 1: Send Hello (op 0) with optional SHA-256 auth challenge.
    let auth_state = password.as_ref().map(|_| generate_salt_and_challenge());
    let hello = HelloData {
        obs_web_socket_version: OBS_WEBSOCKET_VERSION.to_owned(),
        rpc_version: RPC_VERSION,
        authentication: auth_state.as_ref().map(|(salt, challenge)| AuthChallenge {
            challenge: challenge.clone(),
            salt: salt.clone(),
        }),
    };
    if send_ws_json(&mut sink, WsOpCode::Hello, &hello)
        .await
        .is_err()
    {
        return;
    }

    // Step 2: Receive and validate Identify (op 1).
    let mut subscription_mask = loop {
        let next_frame = tokio::select! {
            _ = shutdown_rx.recv() => {
                let _ = sink.send(Message::Close(None)).await;
                return;
            }
            frame = reader.next() => frame,
        };

        let Some(Ok(msg)) = next_frame else {
            return;
        };

        match msg {
            Message::Ping(payload) => {
                if sink.send(Message::Pong(payload)).await.is_err() {
                    return;
                }
            }
            Message::Pong(_) => {}
            Message::Close(_) => return,
            Message::Text(text) => {
                let parsed: WsMessage = match serde_json::from_str(&text) {
                    Ok(m) => m,
                    Err(_) => {
                        send_close(&mut sink, CLOSE_CODE_UNABLE_TO_DECODE, "Unable to decode message.").await;
                        return;
                    }
                };
                if parsed.op_code() != Some(WsOpCode::Identify) {
                    send_close(&mut sink, CLOSE_CODE_NOT_IDENTIFIED, "Client must identify first.").await;
                    return;
                }
                let identify: IdentifyData = match serde_json::from_value(parsed.d) {
                    Ok(id) => id,
                    Err(_) => {
                        send_close(
                            &mut sink,
                            CLOSE_CODE_INVALID_DATA_FIELD_TYPE,
                            "Invalid Identify payload.",
                        )
                        .await;
                        return;
                    }
                };
                if identify.rpc_version != RPC_VERSION {
                    send_close(
                        &mut sink,
                        CLOSE_CODE_UNSUPPORTED_RPC_VERSION,
                        "Unsupported RPC version.",
                    )
                    .await;
                    return;
                }
                if let (Some(expected_pw), Some((salt, challenge))) =
                    (password.as_deref(), auth_state.as_ref())
                {
                    let provided = identify.authentication.as_deref().unwrap_or("");
                    if !verify_auth_response(expected_pw, salt, challenge, provided) {
                        send_close(&mut sink, CLOSE_CODE_AUTH_FAILED, "Authentication failed.").await;
                        return;
                    }
                }
                let mask = match identify.event_subscriptions {
                    Some(bits) => EventSubscription::from_bits_truncate(bits),
                    None => EventSubscription::ALL_STANDARD,
                };
                break mask;
            }
            Message::Binary(_) | Message::Frame(_) => {
                send_close(&mut sink, CLOSE_CODE_UNABLE_TO_DECODE, "Binary frames are not supported.").await;
                return;
            }
        }
    };

    // Subscribe to the live event broadcast BEFORE sending Identified so no events
    // emitted immediately after identification are missed.
    let mut event_rx = event_tx.subscribe();

    // Step 3: Send Identified (op 2).
    let identified = IdentifiedData {
        negotiated_rpc_version: RPC_VERSION,
    };
    if send_ws_json(&mut sink, WsOpCode::Identified, &identified)
        .await
        .is_err()
    {
        return;
    }

    // Step 4: Main identified session loop (requests, batches, reidentify, and live events).
    loop {
        tokio::select! {
            _ = shutdown_rx.recv() => {
                let _ = sink.send(Message::Close(None)).await;
                break;
            }
            ev_res = event_rx.recv() => {
                match ev_res {
                    Ok(ev) => {
                        if subscription_mask.intersects(ev.subscription()) {
                            let ws_event = engine_event_to_ws(&ev);
                            if send_ws_json(&mut sink, WsOpCode::Event, &ws_event).await.is_err() {
                                break;
                            }
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        debug!(peer = %peer_addr, skipped, "websocket client lagged behind event bus");
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            incoming = reader.next() => {
                let Some(Ok(msg)) = incoming else {
                    break;
                };
                match msg {
                    Message::Ping(payload) => {
                        if sink.send(Message::Pong(payload)).await.is_err() {
                            break;
                        }
                    }
                    Message::Pong(_) => {}
                    Message::Close(_) => break,
                    Message::Text(text) => {
                        let parsed: WsMessage = match serde_json::from_str(&text) {
                            Ok(m) => m,
                            Err(_) => {
                                send_close(&mut sink, CLOSE_CODE_UNABLE_TO_DECODE, "Unable to decode message.").await;
                                break;
                            }
                        };
                        match parsed.op_code() {
                            Some(WsOpCode::Identify) => {
                                send_close(&mut sink, CLOSE_CODE_ALREADY_IDENTIFIED, "Session already identified.").await;
                                break;
                            }
                            Some(WsOpCode::Reidentify) => {
                                match serde_json::from_value::<ReidentifyData>(parsed.d) {
                                    Ok(reid) => {
                                        if let Some(bits) = reid.event_subscriptions {
                                            subscription_mask = EventSubscription::from_bits_truncate(bits);
                                        }
                                        let ack = IdentifiedData {
                                            negotiated_rpc_version: RPC_VERSION,
                                        };
                                        if send_ws_json(&mut sink, WsOpCode::Identified, &ack).await.is_err() {
                                            break;
                                        }
                                    }
                                    Err(_) => {
                                        send_close(&mut sink, CLOSE_CODE_INVALID_DATA_FIELD_TYPE, "Invalid Reidentify payload.").await;
                                        break;
                                    }
                                }
                            }
                            Some(WsOpCode::Request) => {
                                match serde_json::from_value::<RequestData>(parsed.d) {
                                    Ok(req) => {
                                        let response = dispatch_request(&engine, &req);
                                        if send_ws_json(&mut sink, WsOpCode::RequestResponse, &response).await.is_err() {
                                            break;
                                        }
                                    }
                                    Err(_) => {
                                        send_close(&mut sink, CLOSE_CODE_INVALID_DATA_FIELD_TYPE, "Invalid Request payload.").await;
                                        break;
                                    }
                                }
                            }
                            Some(WsOpCode::RequestBatch) => {
                                match serde_json::from_value::<RequestBatchData>(parsed.d) {
                                    Ok(batch) => {
                                        let response = dispatch_batch(&engine, &batch);
                                        if send_ws_json(&mut sink, WsOpCode::RequestBatchResponse, &response).await.is_err() {
                                            break;
                                        }
                                    }
                                    Err(_) => {
                                        send_close(&mut sink, CLOSE_CODE_INVALID_DATA_FIELD_TYPE, "Invalid RequestBatch payload.").await;
                                        break;
                                    }
                                }
                            }
                            _ => {
                                send_close(&mut sink, CLOSE_CODE_UNKNOWN_OPCODE, "Unknown or unsupported opcode.").await;
                                break;
                            }
                        }
                    }
                    Message::Binary(_) | Message::Frame(_) => {
                        send_close(&mut sink, CLOSE_CODE_UNABLE_TO_DECODE, "Binary frames are not supported.").await;
                        break;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use serde_json::json;
    use tokio::time::timeout;
    use tokio_tungstenite::connect_async;

    use super::*;
    use crate::auth::compute_auth_response;
    use crate::protocol::{EventData, RequestBatchResponseData, RequestResponseData};

    async fn read_ws_msg<S>(stream: &mut S) -> WsMessage
    where
        S: StreamExt<Item = Result<Message, tokio_tungstenite::tungstenite::Error>> + Unpin,
    {
        let frame = timeout(Duration::from_secs(5), stream.next())
            .await
            .expect("timed out waiting for websocket frame")
            .expect("websocket stream ended")
            .expect("websocket frame error");
        match frame {
            Message::Text(text) => serde_json::from_str(&text).expect("valid WsMessage JSON"),
            other => panic!("expected text frame, got {other:?}"),
        }
    }

    async fn send_client_msg<S>(stream: &mut S, op: WsOpCode, payload: &impl serde::Serialize)
    where
        S: SinkExt<Message, Error = tokio_tungstenite::tungstenite::Error> + Unpin,
    {
        let msg = WsMessage::from_payload(op, payload).expect("serialize");
        let text = serde_json::to_string(&msg).expect("json");
        stream
            .send(Message::Text(text.into()))
            .await
            .expect("send frame");
    }

    #[tokio::test]
    async fn full_auth_handshake_requests_batch_and_live_events() {
        let engine = Arc::new(RwLock::new(StudioEngine::new_default()));
        let password = "robs-test-secret-password";

        let handle = start_server(
            Arc::clone(&engine),
            WsServerConfig {
                bind_addr: "127.0.0.1".to_owned(),
                port: 0,
                password: Some(password.to_owned()),
            },
        )
        .await
        .expect("start server");

        let url = format!("ws://{}", handle.local_addr());

        // 1. Verify bad password is rejected with close code 4009.
        {
            let (mut bad_ws, _) = connect_async(&url).await.expect("connect bad client");
            let hello_msg = read_ws_msg(&mut bad_ws).await;
            assert_eq!(hello_msg.op_code(), Some(WsOpCode::Hello));
            let hello: HelloData = serde_json::from_value(hello_msg.d).expect("HelloData");
            let challenge = hello.authentication.expect("auth challenge present");

            let wrong_auth =
                compute_auth_response("wrong-password", &challenge.salt, &challenge.challenge);
            send_client_msg(
                &mut bad_ws,
                WsOpCode::Identify,
                &IdentifyData {
                    rpc_version: RPC_VERSION,
                    authentication: Some(wrong_auth),
                    event_subscriptions: Some(EventSubscription::ALL_STANDARD.bits()),
                },
            )
            .await;

            let close_frame = timeout(Duration::from_secs(5), bad_ws.next())
                .await
                .expect("close timeout")
                .expect("close item")
                .expect("close ok");
            match close_frame {
                Message::Close(Some(frame)) => {
                    assert_eq!(frame.code, CloseCode::Library(CLOSE_CODE_AUTH_FAILED));
                }
                other => panic!("expected Close(4009), got {other:?}"),
            }
        }

        // 2. Connect with valid SHA-256 auth and subscribe to SCENES | UI.
        let (mut ws, _) = connect_async(&url).await.expect("connect valid client");
        let hello_msg = read_ws_msg(&mut ws).await;
        assert_eq!(hello_msg.op_code(), Some(WsOpCode::Hello));
        let hello: HelloData = serde_json::from_value(hello_msg.d).expect("HelloData");
        let auth_challenge = hello.authentication.expect("auth challenge present");
        let auth_digest =
            compute_auth_response(password, &auth_challenge.salt, &auth_challenge.challenge);

        let subs = EventSubscription::SCENES | EventSubscription::UI;
        send_client_msg(
            &mut ws,
            WsOpCode::Identify,
            &IdentifyData {
                rpc_version: RPC_VERSION,
                authentication: Some(auth_digest),
                event_subscriptions: Some(subs.bits()),
            },
        )
        .await;

        let identified_msg = read_ws_msg(&mut ws).await;
        assert_eq!(identified_msg.op_code(), Some(WsOpCode::Identified));
        let identified: IdentifiedData =
            serde_json::from_value(identified_msg.d).expect("IdentifiedData");
        assert_eq!(identified.negotiated_rpc_version, RPC_VERSION);

        // 3. Create a scene via Request and receive both RequestResponse and live SceneCreated Event.
        send_client_msg(
            &mut ws,
            WsOpCode::Request,
            &RequestData {
                request_type: "CreateScene".to_owned(),
                request_id: "create-1".to_owned(),
                request_data: Some(json!({ "sceneName": "LiveScene" })),
            },
        )
        .await;

        let mut got_create_resp = false;
        let mut got_scene_created_event = false;
        while !(got_create_resp && got_scene_created_event) {
            let msg = read_ws_msg(&mut ws).await;
            match msg.op_code() {
                Some(WsOpCode::RequestResponse) => {
                    let resp: RequestResponseData =
                        serde_json::from_value(msg.d).expect("RequestResponseData");
                    assert_eq!(resp.request_id, "create-1");
                    assert!(resp.request_status.result);
                    got_create_resp = true;
                }
                Some(WsOpCode::Event) => {
                    let ev: EventData = serde_json::from_value(msg.d).expect("EventData");
                    if ev.event_type == "SceneCreated" {
                        assert_eq!(ev.event_data["sceneName"], "LiveScene");
                        assert_eq!(ev.event_intent, EventSubscription::SCENES.bits());
                        got_scene_created_event = true;
                    }
                }
                other => panic!("unexpected opcode {other:?}"),
            }
        }

        // 4. Toggle Studio Mode and confirm live StudioModeStateChanged event arrives.
        send_client_msg(
            &mut ws,
            WsOpCode::Request,
            &RequestData {
                request_type: "SetStudioModeEnabled".to_owned(),
                request_id: "studio-1".to_owned(),
                request_data: Some(json!({ "studioModeEnabled": true })),
            },
        )
        .await;

        let mut got_studio_resp = false;
        let mut got_studio_event = false;
        while !(got_studio_resp && got_studio_event) {
            let msg = read_ws_msg(&mut ws).await;
            match msg.op_code() {
                Some(WsOpCode::RequestResponse) => {
                    let resp: RequestResponseData =
                        serde_json::from_value(msg.d).expect("RequestResponseData");
                    assert_eq!(resp.request_id, "studio-1");
                    assert!(resp.request_status.result);
                    got_studio_resp = true;
                }
                Some(WsOpCode::Event) => {
                    let ev: EventData = serde_json::from_value(msg.d).expect("EventData");
                    if ev.event_type == "StudioModeStateChanged" {
                        assert_eq!(ev.event_data["studioModeEnabled"], true);
                        assert_eq!(ev.event_intent, EventSubscription::UI.bits());
                        got_studio_event = true;
                    }
                }
                other => panic!("unexpected opcode {other:?}"),
            }
        }

        // 5. Reidentify to mute all events (NONE), then run a RequestBatch with halt_on_failure.
        send_client_msg(
            &mut ws,
            WsOpCode::Reidentify,
            &ReidentifyData {
                event_subscriptions: Some(EventSubscription::NONE.bits()),
            },
        )
        .await;
        let reid_ack = read_ws_msg(&mut ws).await;
        assert_eq!(reid_ack.op_code(), Some(WsOpCode::Identified));

        send_client_msg(
            &mut ws,
            WsOpCode::RequestBatch,
            &RequestBatchData {
                request_id: "batch-99".to_owned(),
                halt_on_failure: Some(true),
                execution_type: Some(0),
                requests: vec![
                    RequestData {
                        request_type: "SetCurrentPreviewScene".to_owned(),
                        request_id: "step-1".to_owned(),
                        request_data: Some(json!({ "sceneName": "LiveScene" })),
                    },
                    RequestData {
                        request_type: "TriggerStudioModeTransition".to_owned(),
                        request_id: "step-2".to_owned(),
                        request_data: None,
                    },
                    RequestData {
                        request_type: "GetCurrentProgramScene".to_owned(),
                        request_id: "step-3".to_owned(),
                        request_data: None,
                    },
                ],
            },
        )
        .await;

        let batch_msg = read_ws_msg(&mut ws).await;
        assert_eq!(batch_msg.op_code(), Some(WsOpCode::RequestBatchResponse));
        let batch_resp: RequestBatchResponseData =
            serde_json::from_value(batch_msg.d).expect("RequestBatchResponseData");
        assert_eq!(batch_resp.request_id, "batch-99");
        assert_eq!(batch_resp.results.len(), 3);
        assert!(batch_resp.results.iter().all(|r| r.request_status.result));
        assert_eq!(
            batch_resp.results[2].response_data.as_ref().unwrap()["sceneName"],
            "LiveScene"
        );

        drop(ws);
        handle.shutdown().await;
    }

    #[tokio::test]
    async fn passwordless_server_allows_identify_without_auth() {
        let engine = Arc::new(RwLock::new(StudioEngine::new_default()));
        let handle = start_server(
            Arc::clone(&engine),
            WsServerConfig {
                bind_addr: "127.0.0.1".to_owned(),
                port: 0,
                password: None,
            },
        )
        .await
        .expect("start passwordless server");

        let url = format!("ws://{}", handle.local_addr());
        let (mut ws, _) = connect_async(&url).await.expect("connect");

        let hello_msg = read_ws_msg(&mut ws).await;
        let hello: HelloData = serde_json::from_value(hello_msg.d).expect("HelloData");
        assert!(hello.authentication.is_none());

        send_client_msg(
            &mut ws,
            WsOpCode::Identify,
            &IdentifyData {
                rpc_version: RPC_VERSION,
                authentication: None,
                event_subscriptions: None,
            },
        )
        .await;

        let id_msg = read_ws_msg(&mut ws).await;
        assert_eq!(id_msg.op_code(), Some(WsOpCode::Identified));

        send_client_msg(
            &mut ws,
            WsOpCode::Request,
            &RequestData {
                request_type: "GetVersion".to_owned(),
                request_id: "v1".to_owned(),
                request_data: None,
            },
        )
        .await;
        let ver_msg = read_ws_msg(&mut ws).await;
        assert_eq!(ver_msg.op_code(), Some(WsOpCode::RequestResponse));
        let resp: RequestResponseData = serde_json::from_value(ver_msg.d).expect("response");
        assert!(resp.request_status.result);

        drop(ws);
        handle.shutdown().await;
    }
}
