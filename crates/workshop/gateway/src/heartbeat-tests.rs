//! Heartbeat unit tests: the join-line recompute, the probe bound, and
//! the stop signal and binding replacement ending an in-flight probe or
//! refresh.

use std::sync::Arc;

use axum::http::StatusCode;
use axum::routing::get;
use tokio::sync::Notify;

use super::*;
use crate::client::GatewayClient;
use crate::test_support::{StatusRecorder, serve, stalled_gateway};

async fn notified(notify: &Notify, what: &str) {
    tokio::time::timeout(Duration::from_secs(5), notify.notified())
        .await
        .unwrap_or_else(|_| panic!("{what} within the deadline"));
}

#[test]
fn join_status_recomputes_retained_frames() {
    type Frame = (&'static str, &'static str, bool);
    type Case = (&'static str, Option<Frame>, bool, Option<Frame>);
    const READY: Frame = ("Ready", "idle", false);
    const DOWN: Frame = (UNREACHABLE_LABEL, UNREACHABLE_DESCRIPTION, false);
    const WORK: Frame = ("Downloading model", "ggml-large-v3.bin", true);
    const CASES: &[Case] = &[
        ("none when reachable", None, true, None),
        ("none when unreachable", None, false, None),
        (
            "connect when reachable",
            Some((CONNECTED_LABEL, "", false)),
            true,
            Some(READY),
        ),
        (
            "connect when unreachable",
            Some((CONNECTED_LABEL, "", false)),
            false,
            Some(DOWN),
        ),
        ("outage when reachable", Some(DOWN), true, Some(READY)),
        (
            "outage when unreachable",
            Some((UNREACHABLE_LABEL, "", false)),
            false,
            Some(DOWN),
        ),
        ("work when reachable", Some(WORK), true, Some(WORK)),
        ("work when unreachable", Some(WORK), false, Some(WORK)),
    ];
    let frame = |(label, desc, busy): Frame| StatusBarUpdate {
        label: label.to_owned(),
        description: desc.to_owned(),
        busy,
        severity: Severity::Info,
        activity: Activity::General,
    };

    for &(label, retained, reachable, expected) in CASES {
        let health = GatewayHealth::new();
        health.publish(reachable);
        assert_eq!(
            join_status(retained.map(frame), &health),
            expected.map(frame),
            "{label}"
        );
    }
}

#[test]
fn the_probe_bound_is_shorter_than_the_heartbeat_interval() {
    assert!(crate::client::HEALTH_PROBE_TIMEOUT < HEARTBEAT_INTERVAL);
}

#[tokio::test]
async fn a_wait_with_no_reachability_watch_runs_its_future_to_completion() {
    let (_stop_tx, mut stop) = oneshot::channel();
    let (_gateway_tx, mut gateway_changed) = watch::channel(0_u64);
    let mut signals = Signals {
        stop: &mut stop,
        reachable: None,
        gateway_changed: &mut gateway_changed,
    };
    let output = until(
        async {
            tokio::time::sleep(Duration::from_millis(20)).await;
            7
        },
        &mut signals,
    )
    .await;
    assert!(matches!(output, Ok(7)));
}

#[tokio::test]
async fn a_stalled_gateway_reads_unreachable_within_the_probe_bound() {
    let (stalled, _accepted) = stalled_gateway().await;
    let client = GatewayClient::new(&stalled, "")
        .expect("client builds")
        .with_timeouts_for_test(Duration::from_millis(100), Duration::from_millis(100));
    let mut recorder = StatusRecorder::new();
    let heartbeat = spawn(
        GatewayBinding::from_client(client),
        recorder.push.clone(),
        GatewayHealth::new(),
        Duration::from_millis(25),
        ReconnectBackoff::with_schedule(
            Duration::from_millis(10),
            Duration::from_millis(40),
            Duration::from_secs(60),
        ),
    );
    assert_eq!(recorder.next_label().await, UNREACHABLE_LABEL);
    heartbeat.shutdown().await;
}

#[tokio::test]
async fn a_binding_replacement_cancels_a_stalled_probe() {
    let (stalled, accepted) = stalled_gateway().await;
    let healthy =
        serve(axum::Router::new().route("/health", get(|| async { StatusCode::OK }))).await;
    let client = GatewayClient::new(&stalled, "")
        .expect("client builds")
        .with_timeouts_for_test(Duration::from_secs(60), Duration::from_secs(60));
    let gateway = GatewayBinding::from_client(client);
    let mut recorder = StatusRecorder::new();
    let heartbeat = spawn(
        gateway.clone(),
        recorder.push.clone(),
        GatewayHealth::new(),
        Duration::from_secs(60),
        ReconnectBackoff::new(),
    );

    notified(&accepted, "first probe reaches stalled stub").await;
    gateway
        .replace(&healthy, "")
        .expect("replacement publishes");
    assert_eq!(recorder.next_label().await, CONNECTED_LABEL);
    heartbeat.shutdown().await;
}

#[tokio::test]
async fn shutdown_cancels_a_stalled_refresh() {
    let refreshing = Arc::new(Notify::new());
    let app = axum::Router::new()
        .route("/health", get(|| async { StatusCode::OK }))
        .route(
            "/v1/models",
            get({
                let refreshing = Arc::clone(&refreshing);
                move || {
                    refreshing.notify_one();
                    std::future::pending::<StatusCode>()
                }
            }),
        )
        .route("/admin/profiles", get(std::future::pending::<StatusCode>))
        .route("/admin/status", get(std::future::pending::<StatusCode>));
    let base_url = serve(app).await;
    let mut recorder = StatusRecorder::new();
    let heartbeat = spawn(
        GatewayBinding::new(&base_url, "").expect("binding builds"),
        recorder.push.clone(),
        GatewayHealth::new(),
        Duration::from_secs(60),
        ReconnectBackoff::new(),
    );

    assert_eq!(recorder.next_label().await, CONNECTED_LABEL);
    notified(&refreshing, "catalog refresh reaches gateway").await;
    tokio::time::timeout(Duration::from_secs(5), heartbeat.shutdown())
        .await
        .expect("shutdown cancels stalled refresh");
}
