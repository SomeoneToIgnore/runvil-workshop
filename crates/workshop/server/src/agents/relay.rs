//! The buffered gateway relay: the `/v1/models` catalog passthrough and
//! the helper that shapes gateway error envelopes for the wire.

use axum::extract::State;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use workshop_protocol::{Activity, ErrorEnvelope};
use workshop_support::{LEAK_DETAIL, envelope_response, render_message};

use crate::websocket::SocketState;

/// Relays the gateway's model catalog to the caller verbatim.
///
/// While the heartbeat reports the gateway down, the route
/// short-circuits: it answers 502 with a user-visible message instead of
/// fetching the catalog.
pub(super) async fn models(State(state): State<SocketState>) -> Response {
    // An unregistered gateway subsystem reads as the health flag's
    // optimistic default; a registered one short-circuits while down.
    if state.health().is_some_and(|health| !health.is_reachable()) {
        return envelope(StatusCode::BAD_GATEWAY, "Gateway unreachable");
    }
    let push = state.push();
    push.push_status_update(
        "Loading models...",
        "fetching the gateway model catalog",
        Activity::General,
    );
    let Some(gateway) = state.gateway_snapshot() else {
        return envelope(StatusCode::BAD_GATEWAY, "Gateway unreachable");
    };
    match gateway.client().list_models().await {
        Ok(upstream) => {
            if upstream.status.is_success() {
                push.push_idle();
            } else {
                push.push_failure(
                    format!("Gateway error: {}", upstream.status),
                    "GET /v1/models answered a non-success status",
                    Activity::General,
                );
            }
            (
                upstream.status,
                [(header::CONTENT_TYPE, "application/json")],
                upstream.body,
            )
                .into_response()
        }
        Err(error) => {
            push.push_failure("Connection lost", error.to_string(), Activity::General);
            envelope(StatusCode::BAD_GATEWAY, render_message(&error, LEAK_DETAIL))
        }
    }
}

/// Renders one `gateway_unreachable` envelope at `status`.
fn envelope(status: StatusCode, message: impl Into<String>) -> Response {
    let envelope = ErrorEnvelope::new(message.into(), "gateway_unreachable");
    envelope_response(status, &envelope)
}

#[cfg(test)]
#[path = "relay-tests.rs"]
mod tests;
