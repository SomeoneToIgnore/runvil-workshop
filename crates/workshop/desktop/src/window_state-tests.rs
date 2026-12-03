//! Window geometry without a window: the physical-to-logical mapping the
//! saver applies under a scale factor, the maximized merge that keeps the
//! normal rectangle, the empty-size guard on a saved geometry, the debounce
//! that turns a drag's burst of events into one save, and the wire shape
//! the server's workspace-file routes speak.

use std::sync::mpsc;
use std::time::Duration;

use tauri::{PhysicalPosition, PhysicalSize};

use super::{
    CurrentResponse, Debouncer, SavedResponse, ServerClient, WindowState, geometry, merge, usable,
};

const DELIVERY_TIMEOUT: Duration = Duration::from_secs(5);
const TEST_DEBOUNCE: Duration = Duration::from_millis(150);

const fn state(width: u32, height: u32, x: i32, y: i32, maximized: bool) -> WindowState {
    WindowState {
        width,
        height,
        x,
        y,
        maximized,
    }
}

type GeometryRow = (&'static str, (u32, u32), (i32, i32), f64, bool, WindowState);

const GEOMETRY_CASES: &[GeometryRow] = &[
    (
        "200% scale",
        (2560, 1600),
        (200, -100),
        2.0,
        false,
        state(1280, 800, 100, -50, false),
    ),
    (
        "100% identity",
        (1024, 768),
        (40, 60),
        1.0,
        false,
        state(1024, 768, 40, 60, false),
    ),
    (
        "150% maximized",
        (3840, 2100),
        (-8, -8),
        1.5,
        true,
        state(2560, 1400, -5, -5, true),
    ),
    (
        "125% fractional",
        (1250, 1000),
        (-125, 250),
        1.25,
        false,
        state(1000, 800, -100, 200, false),
    ),
    (
        "100% maximized",
        (1920, 1080),
        (0, 0),
        1.0,
        true,
        state(1920, 1080, 0, 0, true),
    ),
];

const NORMAL: WindowState = state(1280, 800, 100, 50, false);
const MAXIMIZED_SCREEN: WindowState = state(2560, 1400, -8, -8, true);
const MOVED: WindowState = state(1000, 700, 300, 200, false);

const MERGE_CASES: &[(&str, Option<WindowState>, WindowState, WindowState)] = &[
    (
        "maximize keeps normal",
        Some(NORMAL),
        MAXIMIZED_SCREEN,
        state(1280, 800, 100, 50, true),
    ),
    (
        "unmaximize takes fresh",
        Some(state(1280, 800, 100, 50, true)),
        MOVED,
        MOVED,
    ),
    (
        "maximize with no prior",
        None,
        MAXIMIZED_SCREEN,
        MAXIMIZED_SCREEN,
    ),
    ("normal replaces prior", Some(NORMAL), MOVED, MOVED),
    ("normal with no prior", None, NORMAL, NORMAL),
];

const USABLE_CASES: &[(&str, WindowState, bool)] = &[
    ("zero width", state(0, 800, 100, 50, false), false),
    ("zero height", state(1280, 0, 100, 50, false), false),
    ("zero maximized", state(0, 0, 0, 0, true), false),
    (
        "nonzero offscreen",
        state(1, 1, -32_000, -32_000, false),
        true,
    ),
    ("nonzero maximized", state(1280, 800, 0, 0, true), true),
];

#[test]
fn physical_geometry_maps_to_logical_under_the_scale_factor() {
    for &(label, (w, h), (x, y), scale, maximized, expected) in GEOMETRY_CASES {
        let mapped = geometry(
            PhysicalSize::new(w, h),
            PhysicalPosition::new(x, y),
            scale,
            maximized,
        );
        assert_eq!(mapped, expected, "{label}");
    }
}

#[test]
fn a_maximized_snapshot_keeps_the_last_normal_rectangle() {
    for &(label, previous, current, expected) in MERGE_CASES {
        assert_eq!(merge(previous, current), expected, "{label}");
    }
}

#[test]
fn a_saved_geometry_with_an_empty_side_is_not_applied() {
    for &(label, candidate, expected) in USABLE_CASES {
        assert_eq!(usable(candidate), expected, "{label}");
    }
}

#[test]
fn a_burst_of_geometry_events_coalesces_into_one_save() {
    let (sink, saved) = mpsc::channel();
    let debouncer = Debouncer::spawn(TEST_DEBOUNCE, move |value: WindowState| {
        sink.send(value).expect("the test holds the receiver");
    });

    for x in 0..50 {
        debouncer.push(state(1280, 800, x, 0, false));
    }

    let first = saved.recv_timeout(DELIVERY_TIMEOUT).expect("one save");
    assert_eq!(first, state(1280, 800, 49, 0, false), "the last value wins");
    assert!(
        saved.recv_timeout(TEST_DEBOUNCE * 3).is_err(),
        "no intermediate value reaches the sink"
    );

    debouncer.push(state(1000, 700, 5, 5, true));
    let second = saved.recv_timeout(DELIVERY_TIMEOUT).expect("later save");
    assert_eq!(second, state(1000, 700, 5, 5, true));
}

#[test]
fn the_wire_shape_matches_the_server_fixture() {
    let request = serde_json::to_value(state(1280, 800, 100, -50, false))
        .expect("a five-field struct of plain values serializes");
    assert_eq!(
        request,
        serde_json::json!({
            "width": 1280,
            "height": 800,
            "x": 100,
            "y": -50,
            "maximized": false
        })
    );

    let current: CurrentResponse = serde_json::from_str(
        r#"{"path":"C:\\ws\\Name.rvwork","name":"Name","grants":[{"path":"C:\\src","exists":true}],"window_state":{"width":1280,"height":800,"x":100,"y":-50,"maximized":true}}"#,
    )
    .expect("the current-file answer parses");
    assert_eq!(current.window_state, Some(state(1280, 800, 100, -50, true)));

    let ephemeral: CurrentResponse =
        serde_json::from_str(r#"{"path":null,"name":"Untitled","grants":[],"window_state":null}"#)
            .expect("the ephemeral answer parses");
    assert_eq!(ephemeral.window_state, None);

    let saved: SavedResponse =
        serde_json::from_str(r#"{"saved":false}"#).expect("the window-state answer parses");
    assert!(!saved.saved);
}

#[test]
fn the_server_client_carries_the_token_the_server_requires_and_hides_it() {
    let state_dir = tempfile::TempDir::new().expect("create Workshop state directory");
    let server = workshop_server_api::fixtures::spawn(workshop_server_api::Config {
        gateway: workshop_server_api::GatewayConfig {
            base_url: "http://127.0.0.1:1".to_owned(),
            api_key: String::new(),
        },
        server: workshop_server_api::ServerConfig {
            bind: "127.0.0.1:0".to_owned(),
            state_dir: state_dir.path().to_owned(),
            token: Some("secret".to_owned()),
        },
        agents: workshop_server_api::AgentsConfig::default(),
    })
    .expect("spawn Workshop fixture");
    let url = url::Url::parse(server.url()).expect("the server URL parses");
    let current = |token: &str| {
        let client = ServerClient::new(&url, token).expect("the client builds");
        tauri::async_runtime::block_on(client.current())
            .map(drop)
            .map_err(drop)
    };
    let (carried, wrong) = (current("secret"), current("wrong"));
    server.shutdown().expect("graceful shutdown succeeds");
    let shown = format!(
        "{:?}",
        ServerClient::new(&url, "secret").expect("the client builds")
    );

    assert_eq!(
        (carried, wrong, shown.matches("secret").count()),
        (Ok(()), Err(()), 0)
    );
}
