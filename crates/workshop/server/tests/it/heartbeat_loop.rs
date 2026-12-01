//! Heartbeat loop integration tests against real status, catalog, and menu buses.

#![expect(
    clippy::expect_used,
    reason = "test helpers fail by panicking with the invariant named"
)]

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use axum::Router;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use tokio::sync::{broadcast, watch};

use workshop_gateway::{GatewayBinding, GatewayHealth, Heartbeat};
use workshop_menu::{CatalogBus, MenuBus};
use workshop_protocol::{CatalogPush, Severity, StatusBarUpdate, WorkbenchSnapshot};
use workshop_registry::{Registration, Registry};
use workshop_status::StatusBus;
use workshop_support::ReconnectBackoff;

use crate::common::spawn_gateway as serve_gateway;

type Guards = (
    Registration,
    Registration,
    Registration,
    Registration,
    Registration,
    Registration,
);

const TEST_INTERVAL: Duration = Duration::from_millis(25);
const CATALOG: &str =
    r#"{"object":"list","data":[{"id":"test-model","object":"model","owned_by":"runvil"}]}"#;
const PROFILES: &str = r#"{"profiles":["coding","main"]}"#;
const PROFILE_STATUS: &str = r#"{"profile":"main","models":["test-model"]}"#;

fn json_response(body: &'static str) -> Response {
    (
        [(axum::http::header::CONTENT_TYPE, "application/json")],
        body,
    )
        .into_response()
}

#[derive(Clone)]
struct MockHealth {
    healthy: Arc<AtomicBool>,
    probes: watch::Sender<usize>,
}

async fn flippable_health(State(mock): State<MockHealth>) -> Response {
    mock.probes.send_modify(|served| *served += 1);
    if mock.healthy.load(Ordering::Relaxed) {
        StatusCode::OK.into_response()
    } else {
        StatusCode::SERVICE_UNAVAILABLE.into_response()
    }
}

fn health_only(healthy: Arc<AtomicBool>) -> (Router, watch::Receiver<usize>) {
    let (probes, served) = watch::channel(0);
    let router = Router::new()
        .route("/health", get(flippable_health))
        .with_state(MockHealth { healthy, probes });
    (router, served)
}

async fn mock_models() -> Response {
    json_response(CATALOG)
}

async fn mock_profiles() -> Response {
    json_response(PROFILES)
}

async fn mock_profile_status() -> Response {
    json_response(PROFILE_STATUS)
}

async fn spawn_flippable_gateway(healthy: Arc<AtomicBool>) -> String {
    spawn_probed_gateway(healthy).await.0
}

async fn spawn_probed_gateway(healthy: Arc<AtomicBool>) -> (String, watch::Receiver<usize>) {
    let (health, probes) = health_only(healthy);
    let app = health
        .route("/v1/models", get(mock_models))
        .route("/admin/profiles", get(mock_profiles))
        .route("/admin/status", get(mock_profile_status));
    (serve_gateway(app).await, probes)
}

async fn spawn_silent_gateway() -> (String, watch::Receiver<usize>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("a loopback port binds");
    let addr = listener.local_addr().expect("listener address");
    let (probes, served) = watch::channel(0);
    drop(tokio::spawn(async move {
        while let Ok((connection, _)) = listener.accept().await {
            probes.send_modify(|count| *count += 1);
            drop(connection);
        }
    }));
    (format!("http://{addr}"), served)
}

fn test_backoff() -> ReconnectBackoff {
    ReconnectBackoff::with_schedule(
        Duration::from_millis(10),
        Duration::from_millis(40),
        Duration::from_secs(60),
    )
}

struct HeartbeatHarness {
    heartbeat: Heartbeat,
    gateway: GatewayBinding,
    health: GatewayHealth,
    menu: MenuBus,
    catalog: CatalogBus,
    backoff: ReconnectBackoff,
    status_rx: broadcast::Receiver<StatusBarUpdate>,
    catalog_rx: broadcast::Receiver<CatalogPush>,
    _guards: Guards,
}

impl HeartbeatHarness {
    fn start(base_url: &str) -> Self {
        Self::start_with(
            base_url,
            "",
            CatalogBus::new(),
            TEST_INTERVAL,
            test_backoff(),
        )
    }

    fn start_with(
        base_url: &str,
        api_key: &str,
        catalog: CatalogBus,
        interval: Duration,
        backoff: ReconnectBackoff,
    ) -> Self {
        let status = StatusBus::new();
        let status_rx = status.subscribe();
        let catalog_rx = catalog.subscribe();
        let gateway = GatewayBinding::new_with_identity(base_url, api_key, None)
            .expect("binding builds in tests");
        let health = GatewayHealth::new();
        let menu = MenuBus::new(catalog.clone(), None);
        let registry = Registry::new();
        let s = workshop_status::register(&registry, &status);
        let m = workshop_menu::register(&registry, &catalog, &menu);
        let heartbeat = workshop_gateway::spawn_heartbeat(
            gateway.clone(),
            registry.push(),
            health.clone(),
            interval,
            backoff.clone(),
        );
        Self {
            heartbeat,
            gateway,
            health,
            menu,
            catalog,
            backoff,
            status_rx,
            catalog_rx,
            _guards: (
                s.channel,
                s.sink,
                s.state,
                m.catalog_sink,
                m.menu_sink,
                m.state,
            ),
        }
    }

    async fn next_status(&mut self) -> StatusBarUpdate {
        recv_status(&mut self.status_rx).await
    }

    async fn next_catalog(&mut self) -> CatalogPush {
        tokio::time::timeout(Duration::from_secs(5), self.catalog_rx.recv())
            .await
            .expect("refreshed catalog arrives within deadline")
            .expect("catalog bus is open")
    }

    async fn assert_quiet(&mut self, probes: &mut watch::Receiver<usize>) {
        await_probes(probes, 3).await;
        let quiet = self.status_rx.try_recv();
        assert!(
            matches!(quiet, Err(broadcast::error::TryRecvError::Empty)),
            "a steady state must not re-emit, got {quiet:?}"
        );
    }

    async fn snapshot_where(
        &self,
        accept: impl Fn(&WorkbenchSnapshot) -> bool,
    ) -> WorkbenchSnapshot {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(snapshot) = self.menu.latest()
                    && accept(&snapshot)
                {
                    return snapshot;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("matching snapshot retained within deadline")
    }

    async fn shutdown(self) {
        self.heartbeat.shutdown().await;
    }
}

async fn recv_status(rx: &mut broadcast::Receiver<StatusBarUpdate>) -> StatusBarUpdate {
    tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("status update arrives within deadline")
        .expect("status bus is open")
}

async fn await_probes(probes: &mut watch::Receiver<usize>, count: usize) {
    let target = *probes.borrow_and_update() + count;
    tokio::time::timeout(
        Duration::from_secs(5),
        probes.wait_for(|served| *served >= target),
    )
    .await
    .expect("probes served within deadline")
    .expect("mock gateway keeps counting");
}

#[tokio::test]
async fn a_healthy_gateway_fires_connected_once_and_stays_quiet() {
    let healthy = Arc::new(AtomicBool::new(true));
    let (base_url, mut probes) = spawn_probed_gateway(Arc::clone(&healthy)).await;
    let mut harness = HeartbeatHarness::start(&base_url);

    let update = harness.next_status().await;
    assert_eq!(update.label, "Connected to gateway");
    assert_eq!(update.severity, Severity::Info);
    assert_eq!(update.activity, workshop_protocol::Activity::General);
    assert!(harness.health.is_reachable());
    harness.assert_quiet(&mut probes).await;
    harness.shutdown().await;
}

#[tokio::test]
async fn an_unreachable_gateway_fires_unreachable_once_and_stays_quiet() {
    let (base_url, mut probes) = spawn_silent_gateway().await;
    let mut harness = HeartbeatHarness::start(&base_url);

    let update = harness.next_status().await;
    assert_eq!(update.label, "Gateway unreachable");
    assert_eq!(update.severity, Severity::Info);
    assert_eq!(update.activity, workshop_protocol::Activity::General);
    assert!(!harness.health.is_reachable());
    harness.assert_quiet(&mut probes).await;
    harness.shutdown().await;
}

#[tokio::test]
async fn each_transition_fires_exactly_one_update() {
    let healthy = Arc::new(AtomicBool::new(true));
    let (base_url, mut probes) = spawn_probed_gateway(Arc::clone(&healthy)).await;
    let mut harness = HeartbeatHarness::start(&base_url);

    assert_eq!(harness.next_status().await.label, "Connected to gateway");
    healthy.store(false, Ordering::Relaxed);
    assert_eq!(harness.next_status().await.label, "Gateway unreachable");
    assert!(!harness.health.is_reachable());
    healthy.store(true, Ordering::Relaxed);
    assert_eq!(harness.next_status().await.label, "Connected to gateway");
    assert!(harness.health.is_reachable());
    harness.assert_quiet(&mut probes).await;
    harness.shutdown().await;
}

#[tokio::test]
async fn reachability_transitions_flip_chat_ready() {
    let healthy = Arc::new(AtomicBool::new(true));
    let base_url = spawn_flippable_gateway(Arc::clone(&healthy)).await;
    let catalog = CatalogBus::new();
    catalog.publish(vec![serde_json::json!({"id": "test-model"})]);
    let mut harness =
        HeartbeatHarness::start_with(&base_url, "", catalog, TEST_INTERVAL, test_backoff());

    assert_eq!(harness.next_status().await.label, "Connected to gateway");
    harness
        .menu
        .set_selected("test-model")
        .expect("id in catalog");
    harness.snapshot_where(|s| s.chat_ready).await;

    healthy.store(false, Ordering::Relaxed);
    let down = harness.snapshot_where(|s| !s.chat_ready).await;
    assert_eq!(down.selected_model.as_deref(), Some("test-model"));

    healthy.store(true, Ordering::Relaxed);
    harness.snapshot_where(|s| s.chat_ready).await;
    harness.shutdown().await;
}

#[tokio::test]
async fn a_mere_connect_keeps_the_backoff_escalated() {
    let healthy = Arc::new(AtomicBool::new(false));
    let base_url = spawn_flippable_gateway(Arc::clone(&healthy)).await;
    let mut harness = HeartbeatHarness::start(&base_url);

    assert_eq!(harness.next_status().await.label, "Gateway unreachable");
    healthy.store(true, Ordering::Relaxed);
    assert_eq!(harness.next_status().await.label, "Connected to gateway");
    assert!(harness.health.is_reachable());
    assert!(harness.backoff.is_escalated_for_test());
    harness.shutdown().await;
}

#[tokio::test]
async fn an_exhausted_budget_stops_reconnect_probes_with_a_give_up_report() {
    let healthy = Arc::new(AtomicBool::new(false));
    let base_url = spawn_flippable_gateway(Arc::clone(&healthy)).await;
    let backoff = ReconnectBackoff::with_schedule(
        Duration::from_millis(10),
        Duration::from_millis(20),
        Duration::from_millis(50),
    );
    let HeartbeatHarness {
        heartbeat,
        health,
        mut status_rx,
        _guards,
        ..
    } = HeartbeatHarness::start_with(&base_url, "", CatalogBus::new(), TEST_INTERVAL, backoff);
    let mut verdict = health.subscribe();
    drop(health);

    assert_eq!(
        recv_status(&mut status_rx).await.label,
        "Gateway unreachable"
    );
    let report = recv_status(&mut status_rx).await;
    assert_eq!(report.label, "Gateway reconnect stopped");
    assert_eq!(report.severity, Severity::Error);
    healthy.store(true, Ordering::Relaxed);
    tokio::time::timeout(Duration::from_secs(5), async {
        while verdict.changed().await.is_ok() {}
    })
    .await
    .expect("the loop ends with its give-up report");
    assert!(matches!(
        status_rx.try_recv(),
        Err(broadcast::error::TryRecvError::Empty)
    ));
    assert!(!*verdict.borrow());
    heartbeat.shutdown().await;
}

#[tokio::test]
async fn shutdown_stops_the_task_without_waiting_out_the_interval() {
    let harness = HeartbeatHarness::start_with(
        "http://127.0.0.1:1",
        "",
        CatalogBus::new(),
        Duration::from_secs(60),
        ReconnectBackoff::new(),
    );
    tokio::time::timeout(Duration::from_secs(5), harness.shutdown())
        .await
        .expect("shutdown does not wait out the interval");
}

mod recovery;
mod refresh_on_reconnect;
mod startup_convergence;
