//! Model-menu behavior of the `/ws` workshop socket: `select_model` and
//! `switch_profile` orchestration, the selection sequence without a
//! restart, the no-profile selection, and the single-flight refusal. The
//! sidecar restart sequence sits in `restart`, and pre-outcome failures
//! sit in `failures`.

mod failures;
mod restart;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde_json::{Value, json};
use workshop_server::AppState;

use crate::common::{JsonSocket, spawn_gateway};

use super::spawn_session_server;

const MENU_WAIT: Duration = Duration::from_secs(30);
type ReceivedBodies = Arc<Mutex<Vec<Value>>>;

async fn collect_until(socket: &mut JsonSocket, keep: impl Fn(&Value) -> bool) -> Vec<Value> {
    socket.recv_frames_until(MENU_WAIT, keep).await
}

async fn ensure_frame(
    socket: &mut JsonSocket,
    frames: &mut Vec<Value>,
    keep: impl Fn(&Value) -> bool,
) -> Value {
    if !frames.iter().any(&keep) {
        frames.extend(collect_until(socket, &keep).await);
    }
    frames
        .iter()
        .find(|frame| keep(frame))
        .expect("a matching frame was collected")
        .clone()
}

fn seed_profiles(state: &AppState, active: Option<&str>) {
    state.menu().set_gateway_reachable(true);
    state.menu().set_profiles(
        vec!["main".to_string(), "beta".to_string()],
        active.map(str::to_owned),
    );
}

fn seed_ready_catalog(state: &AppState) {
    state.catalog().publish(vec![
        json!({"id": "test-model", "object": "model", "owned_by": "runvil"}),
    ]);
    state.menu().set_gateway_reachable(true);
}

fn seed_ready_menu(state: &AppState, active: Option<&str>, select_model: bool) {
    seed_ready_catalog(state);
    seed_profiles(state, active);
    if select_model {
        state
            .menu()
            .set_selected("test-model")
            .expect("the id is in the catalog");
    }
}

fn recording_switch(profile: Option<&'static str>, restart: bool) -> (Router, ReceivedBodies) {
    let received = ReceivedBodies::default();
    let sink = Arc::clone(&received);
    let router = Router::new().route(
        "/admin/switch-profile",
        post(move |axum::Json(body): axum::Json<Value>| {
            let sink = Arc::clone(&sink);
            async move {
                sink.lock().expect("recorder lock is healthy").push(body);
                axum::Json(json!({"profile": profile, "restart_required": restart}))
            }
        }),
    );
    (router, received)
}

async fn mock_switch_declined() -> Response {
    (
        StatusCode::BAD_REQUEST,
        axum::Json(json!({
            "error": {"message": "profile \"beta\" is not defined", "code": "switch_failed"}
        })),
    )
        .into_response()
}

#[derive(Clone)]
struct ProfileGatewayMock {
    active: Option<&'static str>,
    models: Value,
    dead: Option<Arc<AtomicBool>>,
}

impl ProfileGatewayMock {
    fn respond(&self, body: Value) -> Response {
        if self
            .dead
            .as_ref()
            .is_some_and(|d| d.load(Ordering::Relaxed))
        {
            StatusCode::SERVICE_UNAVAILABLE.into_response()
        } else {
            axum::Json(body).into_response()
        }
    }
}

fn profile_gateway(
    active: Option<&'static str>,
    models: Value,
    dead: Option<Arc<AtomicBool>>,
) -> Router {
    let mock = ProfileGatewayMock {
        active,
        models,
        dead,
    };
    Router::new()
        .route(
            "/admin/profiles",
            get(|State(m): State<ProfileGatewayMock>| async move {
                m.respond(json!({"profiles": ["main", "beta"]}))
            }),
        )
        .route(
            "/admin/status",
            get(|State(m): State<ProfileGatewayMock>| async move {
                m.respond(json!({"profile": m.active}))
            }),
        )
        .route(
            "/v1/models",
            get(|State(m): State<ProfileGatewayMock>| async move {
                m.respond(json!({"object": "list", "data": m.models}))
            }),
        )
        .with_state(mock)
}

fn profile_routes(active: Option<&'static str>) -> Router {
    profile_gateway(
        active,
        json!([{"id": "test-model", "object": "model", "owned_by": "runvil"}]),
        None,
    )
}

fn busy_frames(frames: &[Value]) -> Vec<(String, String)> {
    frames
        .iter()
        .filter(|frame| frame["type"] == "status" && frame["busy"] == true)
        .map(|frame| {
            (
                frame["label"].as_str().expect("busy label").to_string(),
                frame["description"]
                    .as_str()
                    .expect("busy description")
                    .to_string(),
            )
        })
        .collect()
}

fn switching(name: &str) -> (String, String) {
    (
        "Switching profile...".to_string(),
        format!("switching to {name}"),
    )
}

async fn assert_refusal(socket: &mut JsonSocket, payload: &Value, id: Option<u64>, needle: &str) {
    socket.send_json(payload).await;
    let refusal = socket
        .recv_until(MENU_WAIT, |frame| frame["type"] == "error")
        .await;
    if let Some(id) = id {
        assert_eq!(refusal["id"], id, "refusal echoes event id: {refusal}");
    }
    assert!(
        refusal["message"]
            .as_str()
            .expect("refusal message")
            .contains(needle),
        "expected {needle:?} in refusal: {refusal}"
    );
}

async fn failed_switch_frames(url: &str) -> (Value, Value) {
    let mut socket = JsonSocket::connect(url).await;
    socket
        .send_json(&json!({"type": "switch_profile", "name": "beta"}))
        .await;
    collect_until(&mut socket, |f| {
        f["type"] == "workbench" && f["switching"] == "beta"
    })
    .await;
    let mut frames = collect_until(&mut socket, |f| {
        f["type"] == "status" && f["label"] == "Profile switch failed"
    })
    .await;
    let failure = frames.last().expect("failure status is last").clone();
    assert_eq!(failure["severity"], "error");
    let restored = ensure_frame(&mut socket, &mut frames, |f| {
        f["type"] == "workbench" && f["switching"].is_null()
    })
    .await;
    assert_eq!(
        restored["switch_in_flight"], false,
        "in-flight cleared: {restored}"
    );
    socket.close().await;
    (failure, restored)
}

#[tokio::test]
async fn a_select_model_event_round_trips_and_refusals_answer_errors() {
    let (url, _state_dir, state) = spawn_session_server("http://127.0.0.1:1").await;
    state.catalog().publish(vec![json!({"id": "test-model"})]);
    let mut socket = JsonSocket::connect(&url).await;

    socket
        .send_json(&json!({"type": "select_model", "model": "test-model"}))
        .await;
    let published = socket
        .recv_until(MENU_WAIT, |frame| frame["type"] == "workbench")
        .await;
    assert_eq!(published["selected"], "test-model");

    assert_refusal(
        &mut socket,
        &json!({"type": "select_model", "model": "bogus", "id": 3}),
        Some(3),
        "unknown model",
    )
    .await;
    assert_refusal(&mut socket, &json!({"type": "select_model"}), None, "model").await;
    socket.close().await;
}

#[tokio::test]
async fn a_selection_served_without_a_restart_completes_after_one_step() {
    let (switch, received) = recording_switch(Some("beta"), false);
    let base_url = spawn_gateway(switch.merge(profile_routes(Some("beta")))).await;
    let (url, _state_dir, state) = spawn_session_server(&base_url).await;
    seed_ready_catalog(&state);
    let mut socket = JsonSocket::connect(&url).await;

    socket
        .send_json(&json!({"type": "switch_profile", "name": "beta"}))
        .await;
    let mut frames = collect_until(&mut socket, |f| {
        f["type"] == "workbench" && f["switching"].is_null() && f["active"] == "beta"
    })
    .await;

    let pending = frames
        .iter()
        .find(|f| f["type"] == "workbench" && f["switching"] == "beta")
        .expect("pending snapshot pushed before settle");
    assert_eq!(pending["chat_ready"], false, "{pending}");
    assert_eq!(pending["switch_in_flight"], true, "{pending}");
    assert_eq!(busy_frames(&frames), [switching("\"beta\"")]);
    assert_eq!(
        received.lock().expect("recorder lock").as_slice(),
        [json!({"name": "beta"})]
    );
    assert!(frames.iter().any(|f| f["type"] == "models"), "{frames:?}");

    let settled = frames.last().expect("settled snapshot is last");
    assert_eq!(settled["selected"], "test-model");
    assert_eq!(settled["chat_ready"], true);
    assert_eq!(settled["switch_in_flight"], false);
    assert_eq!(settled["profiles"], json!(["main", "beta"]));

    ensure_frame(&mut socket, &mut frames, |f| {
        f["type"] == "status" && f["label"] == "Ready"
    })
    .await;
    socket.close().await;
}

#[tokio::test]
async fn a_null_name_selects_no_profile_and_converges_on_a_null_active_profile() {
    let (switch, received) = recording_switch(None, false);
    let base_url = spawn_gateway(switch.merge(profile_routes(None))).await;
    let (url, _state_dir, state) = spawn_session_server(&base_url).await;
    seed_ready_menu(&state, Some("main"), false);
    let mut socket = JsonSocket::connect(&url).await;

    socket
        .send_json(&json!({"type": "switch_profile", "name": null}))
        .await;
    let pending = socket
        .recv_until(MENU_WAIT, |f| {
            f["type"] == "workbench" && f["switch_in_flight"] == true
        })
        .await;
    assert_eq!(pending["switching"], Value::Null, "{pending}");
    assert_eq!(pending["chat_ready"], false, "{pending}");
    let settled = socket
        .recv_until(MENU_WAIT, |f| {
            f["type"] == "workbench" && f["active"].is_null() && f["chat_ready"] == true
        })
        .await;

    assert_eq!(
        received.lock().expect("recorder lock").as_slice(),
        [json!({"name": null})]
    );
    assert_eq!(settled["selected"], "test-model");
    assert_eq!(settled["switch_in_flight"], false);
    socket.close().await;
}

#[tokio::test]
async fn a_declined_selection_restores_the_menu_and_reports_the_gateway_message() {
    let base_url = spawn_gateway(
        Router::new()
            .route("/admin/switch-profile", post(mock_switch_declined))
            .merge(profile_routes(Some("main"))),
    )
    .await;
    let (url, _state_dir, state) = spawn_session_server(&base_url).await;
    seed_ready_menu(&state, Some("main"), true);
    let mut socket = JsonSocket::connect(&url).await;

    socket
        .send_json(&json!({"type": "switch_profile", "name": "beta"}))
        .await;
    collect_until(&mut socket, |f| {
        f["type"] == "workbench" && f["switching"] == "beta"
    })
    .await;
    let mut frames = collect_until(&mut socket, |f| {
        f["type"] == "workbench" && f["switching"].is_null()
    })
    .await;

    let restored = frames.last().expect("restored snapshot is last");
    assert_eq!(restored["active"], "main", "{restored}");
    assert_eq!(restored["selected"], "test-model");
    assert_eq!(restored["chat_ready"], true);

    let failure = ensure_frame(&mut socket, &mut frames, |f| {
        f["type"] == "status" && f["severity"] == "error"
    })
    .await;
    assert_eq!(failure["label"], "Profile switch failed");
    assert_eq!(failure["description"], "profile \"beta\" is not defined");
    socket.close().await;
}

#[tokio::test]
async fn a_switch_while_one_runs_is_refused_with_an_error_frame() {
    let (url, _state_dir, state) = spawn_session_server("http://127.0.0.1:1").await;
    state
        .menu()
        .begin_switch(Some("running"))
        .expect("no switch is in flight");
    let mut socket = JsonSocket::connect(&url).await;

    assert_refusal(
        &mut socket,
        &json!({"type": "switch_profile", "name": "beta", "id": 9}),
        Some(9),
        "already in progress",
    )
    .await;
    assert_refusal(
        &mut socket,
        &json!({"type": "switch_profile", "id": 10}),
        Some(10),
        "null for no profile",
    )
    .await;
    socket.close().await;
}
