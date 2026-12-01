//! Subscriber tests against a mock `GET /admin/progress`: snapshots
//! reach the status bar as busy frames under the anti-flicker policy,
//! a malformed snapshot is skipped, a closed stream resubscribes after
//! the delay, an unreachable gateway holds no subscription, and a
//! reconnect rests the bar and resubscribes once.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::extract::State;
use axum::response::{IntoResponse, Response};
use tokio::sync::broadcast;

use super::*;
use crate::test_support::{StatusRecorder, serve};

/// The anti-flicker policy the mock-gateway tests run under: short
/// enough that a test waits milliseconds, long enough that a snapshot
/// still has to outlive the show delay to reach the bar.
const FAST_POLICY: Policy = Policy {
    show_delay: Duration::from_millis(40),
    min_visible: Duration::from_millis(20),
};

/// The production resubscribe delay is seconds; the tests inject this.
const FAST_TIMING: Timing = Timing {
    resubscribe_delay: Duration::from_millis(50),
    policy: FAST_POLICY,
};

/// A replaceable binding for one mock gateway.
fn binding(base_url: &str) -> GatewayBinding {
    GatewayBinding::new(base_url, "").expect("the test binding builds")
}

/// A mock `GET /admin/progress`: every payload published to the feed
/// streams to every connected subscriber as an SSE `data:` frame, and
/// `connections` counts how often the endpoint was hit.
struct MockProgress {
    connections: AtomicUsize,
    feeds: Mutex<broadcast::Sender<String>>,
}

impl MockProgress {
    fn new() -> Self {
        Self {
            connections: AtomicUsize::new(0),
            feeds: Mutex::new(broadcast::channel(16).0),
        }
    }

    fn router(self: Arc<Self>) -> axum::Router {
        axum::Router::new()
            .route("/admin/progress", axum::routing::get(serve_feed))
            .with_state(self)
    }

    /// Publishes one snapshot to every connected subscriber.
    fn send(&self, busy: bool, text: &str) {
        self.send_raw(serde_json::json!({"busy": busy, "text": text}).to_string());
    }

    /// Publishes one raw payload to every connected subscriber.
    fn send_raw(&self, payload: String) {
        self.feeds
            .lock()
            .expect("the feed lock is not poisoned")
            .send(payload)
            .expect("the mock has a subscriber");
    }

    /// Ends every live stream; later connections subscribe to the
    /// fresh feed.
    fn close(&self) {
        *self.feeds.lock().expect("the feed lock is not poisoned") = broadcast::channel(16).0;
    }
}

async fn serve_feed(State(mock): State<Arc<MockProgress>>) -> Response {
    let rx = mock
        .feeds
        .lock()
        .expect("the feed lock is not poisoned")
        .subscribe();
    mock.connections.fetch_add(1, Ordering::Relaxed);
    let stream = futures_util::stream::unfold(rx, |mut rx| async move {
        loop {
            match rx.recv().await {
                Ok(payload) => {
                    return Some((
                        Ok::<_, std::convert::Infallible>(format!("data: {payload}\n\n")),
                        rx,
                    ));
                }
                Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => return None,
            }
        }
    });
    (
        [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
        axum::body::Body::from_stream(stream),
    )
        .into_response()
}

/// Polls the mock's connection count until it reaches `n`.
async fn wait_for_connections(mock: &MockProgress, n: usize) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while mock.connections.load(Ordering::Relaxed) < n {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the subscriber connects within the deadline");
}

/// Spawns a mock progress server, recording sink, and subscriber task.
async fn spawn_fixture(health: GatewayHealth) -> (Arc<MockProgress>, StatusRecorder, Heartbeat) {
    let mock = Arc::new(MockProgress::new());
    let base_url = serve(Arc::clone(&mock).router()).await;
    let recorder = StatusRecorder::new();
    let subscriber = spawn_with_timing(
        binding(&base_url),
        recorder.push.clone(),
        health,
        FAST_TIMING,
    );
    (mock, recorder, subscriber)
}

#[tokio::test]
async fn a_busy_snapshot_reaches_the_status_bar_as_a_busy_frame_with_the_gateway_text() {
    let (mock, recorder, subscriber) = spawn_fixture(GatewayHealth::new()).await;

    wait_for_connections(&mock, 1).await;
    mock.send(true, "Downloading qwen3-8b.gguf 45%");

    let pushed = recorder.frames_where(|frames| !frames.is_empty()).await;
    assert_eq!(
        pushed,
        [("Downloading qwen3-8b.gguf 45%".to_owned(), true)],
        "the gateway's text is the bar's label and the frame is busy"
    );

    mock.send(false, "");
    let pushed = recorder.frames_where(|frames| frames.len() == 2).await;
    assert_eq!(
        pushed[1],
        ("Ready".to_owned(), false),
        "the idle snapshot rests the bar once the minimum visible time passes"
    );
    subscriber.shutdown().await;
}

#[tokio::test]
async fn a_malformed_snapshot_is_skipped_and_the_stream_continues() {
    let (mock, recorder, subscriber) = spawn_fixture(GatewayHealth::new()).await;

    wait_for_connections(&mock, 1).await;
    mock.send_raw("{not valid json".to_owned());
    mock.send(true, "Loading profile");

    let pushed = recorder.frames_where(|frames| !frames.is_empty()).await;
    assert_eq!(
        pushed,
        [("Loading profile".to_owned(), true)],
        "the snapshot after the malformed one still reaches the bar"
    );
    assert_eq!(
        mock.connections.load(Ordering::Relaxed),
        1,
        "a malformed snapshot never drops the subscription"
    );
    subscriber.shutdown().await;
}

#[tokio::test]
async fn a_stream_that_ends_while_reachable_rests_the_bar_and_resubscribes_after_the_delay() {
    let (mock, recorder, subscriber) = spawn_fixture(GatewayHealth::new()).await;

    wait_for_connections(&mock, 1).await;
    mock.send(true, "Downloading");
    recorder.frames_where(|frames| frames.len() == 1).await;

    let closed = std::time::Instant::now();
    mock.close();
    let pushed = recorder.frames_where(|frames| frames.len() == 2).await;
    assert_eq!(
        pushed[1],
        ("Ready".to_owned(), false),
        "a lost subscription rests the bar: its progress is stale"
    );
    wait_for_connections(&mock, 2).await;
    assert!(
        closed.elapsed() >= FAST_TIMING.resubscribe_delay,
        "the resubscribe waits out the delay rather than spinning"
    );
    subscriber.shutdown().await;
}

#[tokio::test]
async fn an_unreachable_gateway_holds_no_subscription_and_pushes_nothing() {
    let health = GatewayHealth::new();
    health.publish(false);
    let (mock, recorder, subscriber) = spawn_fixture(health.clone()).await;

    let quiet = tokio::time::timeout(Duration::from_millis(200), async {
        wait_for_connections(&mock, 1).await;
    })
    .await;
    assert!(
        quiet.is_err(),
        "an unreachable gateway must not be subscribed"
    );
    assert!(
        recorder.pushed().is_empty(),
        "a subscriber that never connected pushes nothing"
    );

    health.publish(true);
    wait_for_connections(&mock, 1).await;
    subscriber.shutdown().await;
}

#[tokio::test]
async fn a_reconnect_rests_the_bar_and_resubscribes_once() {
    let health = GatewayHealth::new();
    let (mock, recorder, subscriber) = spawn_fixture(health.clone()).await;

    wait_for_connections(&mock, 1).await;
    mock.send(true, "Downloading");
    recorder.frames_where(|frames| frames.len() == 1).await;

    health.publish(false);
    let pushed = recorder.frames_where(|frames| frames.len() == 2).await;
    assert_eq!(
        pushed[1],
        ("Ready".to_owned(), false),
        "an unreachable verdict rests the bar"
    );

    health.publish(true);
    wait_for_connections(&mock, 2).await;
    mock.send(true, "Starting models");
    let pushed = recorder.frames_where(|frames| frames.len() == 3).await;
    assert_eq!(
        pushed[2],
        ("Starting models".to_owned(), true),
        "the fresh subscription's snapshots reach the bar"
    );
    assert_eq!(
        mock.connections.load(Ordering::Relaxed),
        2,
        "the reconnect resubscribes exactly once"
    );
    subscriber.shutdown().await;
}

#[path = "tests-presenter.rs"]
mod presenter;
#[path = "tests-recovery.rs"]
mod recovery;
#[path = "../progress-wire-tests.rs"]
mod wire;
