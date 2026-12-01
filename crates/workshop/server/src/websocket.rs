//! What the server's two WebSocket endpoints share: the frame-sending
//! helpers, the generic broadcast forwarder, and [`SocketState`], the
//! route state shared by the `/ws` workshop socket
//! ([`crate::workshop_socket`]) and the sessions subsystem's routes
//! ([`crate::agents`]).

use std::sync::Arc;

use axum::extract::ws::{Message, WebSocket};
use axum::http::HeaderMap;
use serde::Serialize;
use serde_json::Value;
use tokio::sync::broadcast;
use tokio::sync::broadcast::error::RecvError;
use workshop_gateway::{GatewayHandles, GatewayHealth, GatewaySnapshot};
use workshop_protocol::ErrorFrame;
use workshop_registry::{Push, Registry};

use crate::agents::AgentSessions;

/// The route state every socket route draws from: the subsystem registry
/// its handles are read through, and the server's WebSocket origin
/// policy. Each handle is read through the registry's type-keyed state
/// collection at the point of use, an `Option` whose `None` degrades the
/// feature rather than failing the route.
///
/// The origin policy is injected by the server as a plain function: the
/// cross-site guard is the server's security boundary (its `cross_site`
/// module), and the socket routes apply it to every upgrade without
/// owning the policy.
#[derive(Debug, Clone)]
pub(crate) struct SocketState {
    registry: Registry,
    origin_allowed: fn(&HeaderMap) -> bool,
}

impl SocketState {
    /// Builds the state over the subsystem registry and the server's
    /// origin policy.
    #[must_use]
    pub(crate) fn new(registry: Registry, origin_allowed: fn(&HeaderMap) -> bool) -> Self {
        Self {
            registry,
            origin_allowed,
        }
    }

    /// The subsystem registry: the status push channel and the push
    /// facade are reached through its collections.
    pub(crate) fn registry(&self) -> &Registry {
        &self.registry
    }

    /// The push facade over the status, catalog, and menu sinks.
    pub(crate) fn push(&self) -> Push {
        self.registry.push()
    }

    /// Shared gateway reachability, published by the heartbeat; `None`
    /// while the gateway subsystem has not registered reads as the
    /// flag's optimistic default.
    pub(crate) fn health(&self) -> Option<GatewayHealth> {
        self.registry
            .state::<GatewayHandles>()
            .map(|handles| handles.health().clone())
    }

    /// One atomic Gateway endpoint and credential generation, or `None`
    /// while the gateway subsystem has not registered.
    pub(crate) fn gateway_snapshot(&self) -> Option<Arc<GatewaySnapshot>> {
        self.registry
            .state::<GatewayHandles>()
            .map(|handles| handles.binding().snapshot())
    }

    /// The agent-session opener behind `/agents/ws`, or `None` while
    /// the sessions subsystem has not registered.
    pub(crate) fn agents(&self) -> Option<AgentSessions> {
        self.registry
            .state::<AgentSessions>()
            .map(|agents| (*agents).clone())
    }

    /// The server's WebSocket origin policy, applied to every upgrade.
    pub(crate) fn origin_allowed(&self, headers: &HeaderMap) -> bool {
        (self.origin_allowed)(headers)
    }
}

/// Serializes one wire frame to JSON text; returns `None` only if
/// serialization fails (which cannot happen for the crate's wire shapes).
pub(crate) fn encode_frame<F: Serialize>(frame: &F) -> Option<String> {
    serde_json::to_string(frame).ok()
}

/// Forwards one broadcast delivery as a JSON frame when `encode` yields
/// `Some`, drops the receiver on `Closed`, and logs skipped items on
/// `Lagged`. A `false` return means the client is gone.
pub(crate) async fn forward_broadcast<T>(
    received: Result<T, RecvError>,
    rx: &mut Option<broadcast::Receiver<T>>,
    socket: &mut WebSocket,
    stream: &str,
    encode: impl FnOnce(T) -> Option<String>,
) -> bool {
    let text = match received {
        Ok(item) => {
            let Some(text) = encode(item) else {
                return true;
            };
            text
        }
        Err(RecvError::Lagged(skipped)) => {
            tracing::debug!(skipped, stream, "broadcast receiver lagged; skipped items");
            return true;
        }
        Err(RecvError::Closed) => {
            *rx = None;
            return true;
        }
    };
    socket.send(Message::Text(text.into())).await.is_ok()
}

/// Sends one JSON text frame; a false return means the client is gone.
pub(crate) async fn send_frame<F: Serialize>(socket: &mut WebSocket, frame: &F) -> bool {
    // Serializing the protocol frames cannot fail: strings, integers, and
    // JSON values only. A frame that somehow cannot serialize is skipped,
    // which is not a gone client.
    let Some(text) = encode_frame(frame) else {
        return true;
    };
    socket.send(Message::Text(text.into())).await.is_ok()
}

/// Sends one `error` frame with `message`, tagged with the request's
/// `id` when there is one, ignoring a dead client.
pub(crate) async fn send_error(
    socket: &mut WebSocket,
    id: Option<&Value>,
    message: impl Into<String>,
) {
    let _ = send_frame(socket, &ErrorFrame::new(message.into(), id)).await;
}
