//! Additive Workshop relay for Gateway Realtime transcription.

#![expect(
    clippy::expect_used,
    reason = "integration-test helpers panic with the failed wire invariant"
)]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use axum::Router;
use axum::extract::State;
use axum::extract::ws::{CloseFrame, Message, WebSocketUpgrade};
use axum::http::{HeaderMap, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use futures_util::{SinkExt as _, StreamExt as _};
use tokio::io::AsyncWriteExt as _;
use tokio::sync::Notify;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
use tokio_tungstenite::tungstenite::{Error as SocketError, Message as ClientMessage};

use crate::common::{RECV_TIMEOUT, TestServer, spawn_gateway};

#[derive(Clone, Debug, PartialEq, Eq)]
struct UpstreamRequest {
    path: String,
    query: String,
    has_origin: bool,
    has_subprotocol: bool,
}

#[derive(Default)]
struct ProbeData {
    request: Option<UpstreamRequest>,
    authorization: String,
    pings: Vec<Vec<u8>>,
    pongs: Vec<Vec<u8>>,
    browser_close: Option<(u16, String)>,
}

#[derive(Clone, Default)]
struct UpstreamProbe {
    data: Arc<Mutex<ProbeData>>,
    control_seen: Arc<Notify>,
    close_seen: Arc<Notify>,
    disconnected: Arc<Notify>,
}

impl UpstreamProbe {
    fn lock(&self) -> MutexGuard<'_, ProbeData> {
        self.data
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn request(&self) -> UpstreamRequest {
        self.lock()
            .request
            .clone()
            .expect("upstream handshake recorded")
    }

    fn authorization(&self) -> String {
        self.lock().authorization.clone()
    }

    fn pings(&self) -> Vec<Vec<u8>> {
        self.lock().pings.clone()
    }

    fn pongs(&self) -> Vec<Vec<u8>> {
        self.lock().pongs.clone()
    }

    fn browser_close(&self) -> Option<(u16, String)> {
        self.lock().browser_close.clone()
    }
}

#[derive(Clone)]
struct UpstreamConfig {
    expected_bearer: &'static str,
    prelude: Arc<Vec<String>>,
    echo_after_prelude: bool,
    send_control_on_binary: bool,
    probe: UpstreamProbe,
}

fn canonical_server_frames() -> Vec<String> {
    let fixtures: serde_json::Value =
        serde_json::from_slice(include_bytes!("../fixtures/realtime/valid-sequences.json"))
            .expect("canonical Realtime sequences parse");
    [
        "first_event_readiness",
        "hypothesis_negotiation",
        "overlapping_items_reverse_completion",
        "clear_retires_only_uncommitted_input",
        "saturated_commit_retry",
    ]
    .into_iter()
    .flat_map(|name| {
        fixtures[name]["events"]
            .as_array()
            .expect("canonical sequence has events")
            .iter()
            .filter(|entry| entry["direction"] == "server")
            .map(|entry| serde_json::to_string(&entry["message"]).expect("event serializes"))
            .collect::<Vec<_>>()
    })
    .collect()
}

async fn mock_upstream(
    State(config): State<UpstreamConfig>,
    headers: HeaderMap,
    uri: Uri,
    ws: WebSocketUpgrade,
) -> Response {
    let authorization = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    let authorized = authorization == config.expected_bearer;
    {
        let mut data = config.probe.lock();
        data.authorization = authorization;
        data.request = Some(UpstreamRequest {
            path: uri.path().to_owned(),
            query: uri.query().unwrap_or_default().to_owned(),
            has_origin: headers.contains_key(header::ORIGIN),
            has_subprotocol: headers.contains_key("sec-websocket-protocol"),
        });
    }
    if !authorized {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    ws.on_upgrade(move |mut socket| async move {
        for frame in config.prelude.iter() {
            if socket
                .send(Message::Text(frame.clone().into()))
                .await
                .is_err()
            {
                return;
            }
        }
        if !config.echo_after_prelude {
            return;
        }
        while let Some(Ok(message)) = socket.recv().await {
            match message {
                Message::Text(text) => {
                    if socket.send(Message::Text(text)).await.is_err() {
                        return;
                    }
                }
                Message::Binary(bytes) => {
                    if socket.send(Message::Binary(bytes)).await.is_err() {
                        return;
                    }
                    if config.send_control_on_binary
                        && (socket
                            .send(Message::Ping(vec![9, 8, 7].into()))
                            .await
                            .is_err()
                            || socket
                                .send(Message::Pong(vec![6, 5, 4].into()))
                                .await
                                .is_err())
                    {
                        return;
                    }
                }
                Message::Pong(bytes) => {
                    {
                        config.probe.lock().pongs.push(bytes.to_vec());
                    }
                    config.probe.control_seen.notify_one();
                }
                Message::Ping(bytes) => {
                    {
                        config.probe.lock().pings.push(bytes.to_vec());
                    }
                    config.probe.control_seen.notify_one();
                }
                Message::Close(frame) => {
                    if let Some(frame) = frame {
                        config.probe.lock().browser_close =
                            Some((frame.code, frame.reason.to_string()));
                    }
                    config.probe.close_seen.notify_one();
                    return;
                }
            }
        }
        config.probe.disconnected.notify_one();
    })
}

async fn spawn_upstream(
    expected_bearer: &'static str,
    prelude: Vec<String>,
    echo_after_prelude: bool,
    send_control_on_binary: bool,
) -> (String, UpstreamProbe) {
    let probe = UpstreamProbe::default();
    let config = UpstreamConfig {
        expected_bearer,
        prelude: Arc::new(prelude),
        echo_after_prelude,
        send_control_on_binary,
        probe: probe.clone(),
    };
    let app = Router::new()
        .route("/v1/realtime", get(mock_upstream))
        .with_state(config);
    (spawn_gateway(app).await, probe)
}

async fn spawn_probe() -> (String, UpstreamProbe) {
    spawn_upstream("Bearer test-key", Vec::new(), true, true).await
}

type WsStream =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn recv(socket: &mut WsStream) -> ClientMessage {
    tokio::time::timeout(RECV_TIMEOUT, socket.next())
        .await
        .expect("a frame arrives before the deadline")
        .expect("the relay socket stays open")
        .expect("the relayed frame is valid")
}

async fn assert_no_frame(socket: &mut WsStream) {
    let marker = "no-frame marker";
    socket
        .send(ClientMessage::Text(marker.into()))
        .await
        .expect("the marker sends");
    assert_eq!(recv(socket).await, ClientMessage::Text(marker.into()));
}

async fn upstream_close(ws: WebSocketUpgrade) -> Response {
    ws.on_upgrade(|mut socket| async move {
        let _ = socket
            .send(Message::Close(Some(CloseFrame {
                code: 4101,
                reason: "upstream finished".into(),
            })))
            .await;
    })
}

#[derive(Clone, Default)]
struct StalledPeerProbe {
    frame_sent: Arc<AtomicBool>,
    frame_sent_event: Arc<Notify>,
}

impl StalledPeerProbe {
    async fn wait_for_frame(&self) {
        let notified = self.frame_sent_event.notified();
        if self.frame_sent.load(Ordering::Acquire) {
            return;
        }
        notified.await;
    }
}

async fn send_large_frame_then_disconnect(
    State(probe): State<StalledPeerProbe>,
    ws: WebSocketUpgrade,
) -> Response {
    ws.on_upgrade(move |mut socket| async move {
        if socket
            .send(Message::Binary(vec![0x5a; 32 * 1024 * 1024].into()))
            .await
            .is_ok()
        {
            probe.frame_sent.store(true, Ordering::Release);
            probe.frame_sent_event.notify_one();
        }
    })
}

fn request_with(
    url: &str,
    origin: Option<&str>,
    subprotocol: Option<&str>,
) -> tokio_tungstenite::tungstenite::http::Request<()> {
    let mut request = url.into_client_request().expect("WebSocket request builds");
    if let Some(origin) = origin {
        request
            .headers_mut()
            .insert(header::ORIGIN, origin.parse().expect("valid Origin"));
    }
    if let Some(subprotocol) = subprotocol {
        request.headers_mut().insert(
            "sec-websocket-protocol",
            subprotocol.parse().expect("valid subprotocol"),
        );
    }
    request
}

async fn rejected_status(request: tokio_tungstenite::tungstenite::http::Request<()>) -> StatusCode {
    let error = tokio_tungstenite::connect_async(request)
        .await
        .expect_err("the WebSocket handshake is rejected");
    let SocketError::Http(response) = error else {
        panic!("the rejection is an HTTP response, got {error:?}");
    };
    StatusCode::from_u16(response.status().as_u16()).expect("standard status")
}

mod authentication;
mod canonical_sequence;
mod lifecycle;
mod overload;
mod protocol;
mod recovery;
