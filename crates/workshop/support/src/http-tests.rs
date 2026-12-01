//! Tests for the HTTP support helpers: route deadlines and shared
//! error-message and error-envelope rendering.

use std::io;

use axum::body::Body;
use axum::routing::get;
use tower::ServiceExt;

use super::*;

/// A nested test error, so the source-chain walk has a cause to append.
#[derive(Debug, thiserror::Error)]
#[error("read failed")]
struct TestError {
    /// The injected cause.
    #[source]
    source: io::Error,
}

/// An envelope whose serialization always fails, so the response takes
/// its fallback body.
struct Unserializable;

impl serde::Serialize for Unserializable {
    fn serialize<S: serde::Serializer>(&self, _serializer: S) -> Result<S::Ok, S::Error> {
        Err(serde::ser::Error::custom("refused"))
    }
}

/// Collects a response body already buffered in memory.
async fn body_bytes(response: axum::response::Response) -> axum::body::Bytes {
    axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the body is in memory already")
}

#[tokio::test(start_paused = true)]
async fn a_stalled_route_answers_408_at_its_deadline() {
    // The handler stalls far past the deadline; the layer must answer
    // for it rather than let the caller hang. Time is paused, so the
    // stall and the deadline advance virtually and cost no wall clock;
    // the socketless oneshot does no real I/O that paused time would
    // freeze.
    let app = with_deadline(
        Router::new().route(
            "/stalled",
            get(|| async {
                tokio::time::sleep(Duration::from_secs(30)).await;
                "unreachable"
            }),
        ),
        Duration::from_secs(1),
    );
    let request = Request::builder()
        .uri("/stalled")
        .body(Body::empty())
        .expect("static request parts are valid");
    let response = app
        .oneshot(request)
        .await
        .expect("the router is infallible");
    assert_eq!(response.status(), StatusCode::REQUEST_TIMEOUT);
    assert_eq!(
        response
            .headers()
            .get(axum::http::header::CONTENT_TYPE)
            .map(axum::http::HeaderValue::as_bytes),
        Some(b"application/json".as_slice()),
        "the deadline answers JSON"
    );
    let body: serde_json::Value =
        serde_json::from_slice(&body_bytes(response).await).expect("the body is JSON");
    assert_eq!(
        body,
        serde_json::json!({
            "error": {
                "message": deadline_elapsed_message(Duration::from_secs(1)),
                "code": DEADLINE_ELAPSED_CODE,
            }
        }),
        "the 408 body is the error envelope"
    );
}

#[tokio::test]
async fn a_quick_route_passes_through_its_deadline_untouched() {
    let app = with_deadline(
        Router::new().route("/quick", get(|| async { "ok" })),
        DEFAULT_DEADLINE,
    );
    let request = Request::builder()
        .uri("/quick")
        .body(Body::empty())
        .expect("static request parts are valid");
    let response = app
        .oneshot(request)
        .await
        .expect("the router is infallible");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(&body_bytes(response).await[..], b"ok");
}

#[test]
fn production_messages_stay_at_the_variant_text() {
    let error = TestError {
        source: io::Error::other("disk gone"),
    };
    assert_eq!(render_message(&error, false), "read failed");
}

#[test]
fn debug_messages_append_the_source_chain() {
    let error = TestError {
        source: io::Error::other("disk gone"),
    };
    assert_eq!(render_message(&error, true), "read failed: disk gone");
}

#[test]
fn the_leak_flag_tracks_debug_assertions() {
    assert_eq!(LEAK_DETAIL, cfg!(debug_assertions));
}

#[tokio::test]
async fn an_envelope_that_cannot_serialize_answers_the_status_text() {
    let response = envelope_response(StatusCode::BAD_GATEWAY, &Unserializable);
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    let body = body_bytes(response).await;
    assert_eq!(&body[..], b"Bad Gateway");
}
