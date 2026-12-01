//! HTTP support helpers: route deadline tiers and middleware, plus
//! shared error-message and JSON error-envelope rendering.

use std::error::Error;
use std::fmt::{Display, Write as _};
use std::time::Duration;

use axum::Router;
use axum::extract::Request;
use axum::http::{StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use serde::Serialize;
use tokio::time::timeout;

/// Deadline for ordinary HTTP routes: local, fast work. A response not
/// produced in time answers 408.
pub const DEFAULT_DEADLINE: Duration = Duration::from_secs(10);

/// Deadline for routes that relay a buffered gateway call: longer than the
/// gateway client's own request timeout, so a stalled gateway surfaces as
/// the relay's 502 with its failure shape rather than a blunt 408 from the
/// route deadline.
pub const RELAY_DEADLINE: Duration = Duration::from_secs(35);

/// The machine-readable wire code of a deadline-elapsed failure. Both UIs
/// key on this string, so it is a wire contract.
pub const DEADLINE_ELAPSED_CODE: &str = "deadline_elapsed";

/// Whether wire bodies include internal failure detail. Debug builds append
/// the source chain to the envelope message; production bodies stay at
/// the variant's own message.
pub const LEAK_DETAIL: bool = cfg!(debug_assertions);

/// The user-visible message a deadline-elapsed failure answers with: the
/// elapsed deadline in seconds, and that the abandoned operation may
/// still complete - a blocking write cannot be canceled.
#[must_use]
pub fn deadline_elapsed_message(limit: Duration) -> String {
    format!(
        "the request did not finish within its {}s deadline; the operation may still complete",
        limit.as_secs()
    )
}

/// Bounds every route already in `router` on `limit`: a response not
/// produced by the deadline is abandoned and answered with 408 instead.
///
/// The WebSocket upgrade routes are deliberately left outside this layer
/// by their feature modules: an upgrade answers immediately and the
/// session then lives as long as the client stays connected.
pub fn with_deadline<S>(router: Router<S>, limit: Duration) -> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    router.layer(middleware::from_fn(
        move |request: Request, next: Next| async move {
            let uri = request.uri().clone();
            match timeout(limit, next.run(request)).await {
                Ok(response) => response,
                Err(_elapsed) => {
                    tracing::warn!(%uri, ?limit, "request deadline elapsed");
                    let body = serde_json::json!({
                        "error": {
                            "message": deadline_elapsed_message(limit),
                            "code": DEADLINE_ELAPSED_CODE,
                        }
                    });
                    envelope_response(StatusCode::REQUEST_TIMEOUT, &body)
                }
            }
        },
    ))
}

/// Renders the envelope message for `error`: its own `Display` text, with
/// the source chain appended as `: cause` segments when `leak_detail` is
/// set.
#[must_use]
pub fn render_message<E>(error: &E, leak_detail: bool) -> String
where
    E: Display + Error,
{
    let mut message = error.to_string();
    if leak_detail {
        let mut source = error.source();
        while let Some(cause) = source {
            // fmt::Write to a String cannot fail; the Result is a trait
            // artifact.
            let _ = write!(message, ": {cause}");
            source = cause.source();
        }
    }
    message
}

/// Answers `envelope` as the JSON body of a `status` response; an
/// envelope that cannot serialize degrades to the status line's own text.
/// Generic because this crate may not name `workshop-protocol`'s
/// `ErrorEnvelope`.
#[must_use]
pub fn envelope_response<T: Serialize>(status: StatusCode, envelope: &T) -> Response {
    let body = serde_json::to_string(envelope)
        .unwrap_or_else(|_| status.canonical_reason().unwrap_or("error").to_string());
    (status, [(header::CONTENT_TYPE, "application/json")], body).into_response()
}

#[cfg(test)]
#[path = "http-tests.rs"]
mod tests;
