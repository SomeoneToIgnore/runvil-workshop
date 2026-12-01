//! The sidecar restart sequence of a `switch_profile` event and LAN
//! deferred-restart notices.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use axum::Router;
use axum::routing::post;
use serde_json::{Value, json};

use workshop_server::fixtures::{
    ValidatedGateway, gateway_updater, replace_gateway, run_validated_gateway_fixture_process,
    state_with_gateway, state_with_gateway_and_restart_bound,
};
use workshop_server::{AppState, ResolvedGateway};

use crate::common::{JsonSocket, serve_router, spawn_gateway, test_config};

use super::super::spawn_session_server;
use super::{
    MENU_WAIT, busy_frames, collect_until, ensure_frame, failed_switch_frames, profile_gateway,
    profile_routes, recording_switch, seed_profiles, seed_ready_menu, switching,
};

const SIDECAR_KEY: &str = "sidecar-key";
const SHUTDOWN_OBSERVATION: Duration = Duration::from_secs(10);

#[test]
#[ignore = "runs only as a named child process"]
fn validated_gateway_fixture_process() {
    run_validated_gateway_fixture_process();
}

fn dying_sidecar_api() -> Router {
    let dead = Arc::new(AtomicBool::new(false));
    let on_switch = Arc::clone(&dead);
    Router::new()
        .route(
            "/admin/switch-profile",
            post(move || {
                let dead = Arc::clone(&on_switch);
                async move {
                    dead.store(true, Ordering::Relaxed);
                    axum::Json(json!({"profile": "beta", "restart_required": true}))
                }
            }),
        )
        .merge(profile_gateway(
            Some("main"),
            json!([{"id": "model-before-restart", "object": "model"}]),
            Some(dead),
        ))
}

fn relaunched_sidecar_api() -> Router {
    profile_gateway(
        Some("beta"),
        json!([{"id": "model-after-restart", "object": "model"}]),
        None,
    )
}

async fn spawn_sidecar_server(
    api_url: &str,
    restart_bound: Option<Duration>,
) -> (String, tempfile::TempDir, AppState, ValidatedGateway) {
    let module = module_path!()
        .split_once("::")
        .map_or(module_path!(), |(_, rest)| rest);
    let gateway = ValidatedGateway::spawn_in(
        SIDECAR_KEY,
        &format!("{module}::validated_gateway_fixture_process"),
    );
    let identity = gateway.validate(SIDECAR_KEY, 1_778_000_001, "2026-09-15T18:00:01Z");
    let resolved = ResolvedGateway::from_validated(identity).with_base_url(api_url);
    let state_dir = tempfile::TempDir::new().expect("tempdir");
    let mut config = test_config(api_url, state_dir.path());
    config.gateway.api_key = SIDECAR_KEY.to_string();
    let state = match restart_bound {
        Some(bound) => state_with_gateway_and_restart_bound(&config, &resolved, bound),
        None => state_with_gateway(&config, &resolved),
    }
    .expect("state builds in tests");
    let base = serve_router(&state).await;
    (format!("{base}/ws"), state_dir, state, gateway)
}

async fn observe_shutdown(mut gateway: ValidatedGateway) -> (ValidatedGateway, bool) {
    tokio::task::spawn_blocking(move || {
        let hit = gateway.received_shutdown(SHUTDOWN_OBSERVATION);
        (gateway, hit)
    })
    .await
    .expect("observation thread completes")
}

#[tokio::test]
async fn a_sidecar_restart_climbs_the_ladder_and_refreshes_through_the_replacement() {
    let dying_url = spawn_gateway(dying_sidecar_api()).await;
    let (url, _state_dir, state, gateway) = spawn_sidecar_server(&dying_url, None).await;
    seed_profiles(&state, Some("main"));
    let mut socket = JsonSocket::connect(&url).await;

    socket
        .send_json(&json!({"type": "switch_profile", "name": "beta"}))
        .await;
    let mut frames = collect_until(&mut socket, |f| {
        f["type"] == "workbench" && f["switching"] == "beta"
    })
    .await;
    assert_eq!(frames.last().expect("pending")["switch_in_flight"], true);

    let (_gateway, shutdown_hit) = observe_shutdown(gateway).await;
    assert!(shutdown_hit, "authenticated shutdown posted to sidecar");

    let relaunched_url = spawn_gateway(relaunched_sidecar_api()).await;
    assert_ne!(relaunched_url, dying_url);
    replace_gateway(&gateway_updater(&state), &relaunched_url, SIDECAR_KEY)
        .expect("replacement generation publishes");

    frames.extend(
        collect_until(&mut socket, |f| {
            f["type"] == "workbench" && f["switching"].is_null() && f["active"] == "beta"
        })
        .await,
    );
    assert_eq!(busy_frames(&frames), [switching("\"beta\"")]);
    let catalog = frames
        .iter()
        .find(|f| f["type"] == "models")
        .expect("refetched catalog arrives");
    assert_eq!(
        catalog["models"],
        json!([{"id": "model-after-restart", "object": "model"}])
    );
    let settled = frames.last().expect("settled snapshot is last");
    assert_eq!(settled["selected"], "model-after-restart");
    assert_eq!(settled["chat_ready"], true);
    assert_eq!(settled["switch_in_flight"], false);
    ensure_frame(&mut socket, &mut frames, |f| {
        f["type"] == "status" && f["label"] == "Ready"
    })
    .await;
    socket.close().await;
}

#[tokio::test]
async fn a_replacement_that_never_appears_fails_within_the_bound() {
    let dying_url = spawn_gateway(dying_sidecar_api()).await;
    let (url, _state_dir, state, gateway) =
        spawn_sidecar_server(&dying_url, Some(Duration::from_millis(600))).await;
    seed_profiles(&state, Some("main"));
    let mut socket = JsonSocket::connect(&url).await;

    socket
        .send_json(&json!({"type": "switch_profile", "name": "beta"}))
        .await;
    socket
        .recv_until(MENU_WAIT, |f| f["type"] == "status" && f["busy"] == true)
        .await;
    let (_gateway, shutdown_hit) = observe_shutdown(gateway).await;
    assert!(shutdown_hit, "shutdown went out before the wait began");

    let failure = socket
        .recv_until(MENU_WAIT, |f| {
            f["type"] == "status" && f["severity"] == "error"
        })
        .await;
    assert_eq!(failure["label"], "Profile switch failed");
    assert_eq!(
        failure["description"],
        "gateway did not return after restart"
    );
    let restored = socket
        .recv_until(MENU_WAIT, |f| {
            f["type"] == "workbench" && f["switching"].is_null()
        })
        .await;
    assert_eq!(restored["active"], "main");
    socket.close().await;
}

#[tokio::test]
async fn a_sidecar_that_cannot_take_its_shutdown_fails_the_switch() {
    let dying_url = spawn_gateway(dying_sidecar_api()).await;
    let (url, _state_dir, state, gateway) = spawn_sidecar_server(&dying_url, None).await;
    drop(gateway);
    seed_profiles(&state, Some("main"));
    let (failure, restored) = failed_switch_frames(&url).await;
    assert!(
        failure["description"]
            .as_str()
            .expect("failure description")
            .starts_with("the gateway did not accept its shutdown request: "),
        "{failure}"
    );
    assert_eq!(restored["active"], "main");
}

struct DeferredNoticeCase {
    label: &'static str,
    initial_active: Option<&'static str>,
    target: Option<&'static str>,
    busy_target: &'static str,
    expected_notice: &'static str,
}

const DEFERRED_NOTICE_CASES: &[DeferredNoticeCase] = &[
    DeferredNoticeCase {
        label: "named-profile-from-main",
        initial_active: Some("main"),
        target: Some("beta"),
        busy_target: "\"beta\"",
        expected_notice: "profile \"beta\" selected; restart the gateway to load it",
    },
    DeferredNoticeCase {
        label: "no-profile-from-main",
        initial_active: Some("main"),
        target: None,
        busy_target: "no profile",
        expected_notice: "no profile selected; restart the gateway to unload the running profile",
    },
    DeferredNoticeCase {
        label: "named-profile-from-none",
        initial_active: None,
        target: Some("beta"),
        busy_target: "\"beta\"",
        expected_notice: "profile \"beta\" selected; restart the gateway to load it",
    },
    DeferredNoticeCase {
        label: "same-profile-from-main",
        initial_active: Some("main"),
        target: Some("main"),
        busy_target: "\"main\"",
        expected_notice: "profile \"main\" selected; restart the gateway to load it",
    },
    DeferredNoticeCase {
        label: "no-profile-from-none",
        initial_active: None,
        target: None,
        busy_target: "no profile",
        expected_notice: "no profile selected; restart the gateway to unload the running profile",
    },
];

#[tokio::test]
async fn lan_gateway_deferred_restart_notices() {
    for case in DEFERRED_NOTICE_CASES {
        let label = case.label;
        let (switch, received) = recording_switch(case.target, true);
        let base_url = spawn_gateway(switch.merge(profile_routes(case.initial_active))).await;
        let (url, _state_dir, state) = spawn_session_server(&base_url).await;
        seed_ready_menu(&state, case.initial_active, true);
        let mut socket = JsonSocket::connect(&url).await;

        socket
            .send_json(&json!({"type": "switch_profile", "name": case.target}))
            .await;
        let pending_frames = collect_until(&mut socket, |f| {
            f["type"] == "workbench" && f["switch_in_flight"] == true
        })
        .await;
        let mut post_pending = collect_until(&mut socket, |f| {
            f["type"] == "status" && f["label"] == "Profile selected"
        })
        .await;
        let notice = post_pending.last().expect("notice is last").clone();
        assert_eq!(notice["description"], case.expected_notice, "{label}");
        assert_eq!(notice["severity"], "info", "{label}");
        assert_eq!(notice["busy"], false, "{label}");
        let all_frames: Vec<Value> = pending_frames
            .into_iter()
            .chain(post_pending.iter().cloned())
            .collect();
        assert_eq!(
            busy_frames(&all_frames),
            [switching(case.busy_target)],
            "{label}"
        );
        assert_eq!(
            received.lock().expect("recorder lock").as_slice(),
            [json!({"name": case.target})],
            "{label}"
        );

        let settled = ensure_frame(&mut socket, &mut post_pending, |f| {
            f["type"] == "workbench" && f["switch_in_flight"] == false
        })
        .await;
        let expected_active = case
            .initial_active
            .map_or(Value::Null, |name| Value::String(name.to_owned()));
        assert_eq!(settled["active"], expected_active, "{label}");
        assert_eq!(settled["chat_ready"], true, "{label}");
        socket.close().await;
    }
}
