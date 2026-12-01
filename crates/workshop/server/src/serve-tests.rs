//! Server lifecycle tests: readiness, graceful shutdown under held connections, and port release.

use std::path::{Path, PathBuf};

use super::*;
use crate::app::test_helpers::config_for;

const TEST_GRACE: Duration = Duration::from_millis(200);

fn test_config(bind: &str, state_dir: &Path) -> Config {
    let mut config = config_for("http://127.0.0.1:1", state_dir);
    config.server.bind = bind.to_string();
    config
}

fn spawn_with_grace(config: Config, grace: Duration) -> Result<ServerHandle, SpawnError> {
    let gateway = ResolvedGateway::from_config(&config.gateway);
    spawn_inner(config, Some(gateway), grace)
}

fn spawn_test_server(grace: Duration) -> (ServerHandle, tempfile::TempDir) {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let server =
        spawn_with_grace(test_config("127.0.0.1:0", dir.path()), grace).expect("server spawns");
    (server, dir)
}

fn bind_address(server: &ServerHandle) -> &str {
    server.url().strip_prefix("http://").expect("URL is http")
}

fn wal_of(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push("-wal");
    PathBuf::from(name)
}

/// A saved workspace file pointed to by `state_dir/last-workspace`, keeping
/// all three tempdirs alive for the duration of the test.
struct AuthoredWorkspace {
    state_dir: tempfile::TempDir,
    _home: tempfile::TempDir,
    _root: tempfile::TempDir,
    file: PathBuf,
    granted: PathBuf,
}

impl AuthoredWorkspace {
    async fn new() -> Self {
        let state_dir = tempfile::TempDir::new().expect("tempdir");
        let home = tempfile::TempDir::new().expect("tempdir");
        let root = tempfile::TempDir::new().expect("tempdir");
        let file = home.path().join("mine.rvwork");
        let author = workshop_workspace::Workspace::new();
        let granted = author.grant(root.path()).expect("grant the root");
        author.save_as(&file).await.expect("save as creates");
        author.close_backing_for_test().await;
        std::fs::write(
            state_dir.path().join("last-workspace"),
            file.to_string_lossy().as_bytes(),
        )
        .expect("pointer writes");
        Self {
            state_dir,
            _home: home,
            _root: root,
            file,
            granted,
        }
    }
}

async fn hold_ws_open(
    server: &ServerHandle,
) -> tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>> {
    let (socket, _) = tokio_tungstenite::connect_async(format!("ws://{}/ws", bind_address(server)))
        .await
        .expect("chat socket connects");
    socket
}

async fn wedge_http_connection(server: &ServerHandle) -> tokio::net::TcpStream {
    use tokio::io::AsyncWriteExt as _;

    let mut wedged = tokio::net::TcpStream::connect(bind_address(server))
        .await
        .expect("raw connection opens");
    wedged
        .write_all(
            b"POST /workspace/grant HTTP/1.1\r\nhost: 127.0.0.1\r\n\
              content-type: application/json\r\ncontent-length: 64\r\n\r\n{",
        )
        .await
        .expect("wedged request head sends");
    tokio::time::sleep(Duration::from_millis(50)).await;
    wedged
}

#[tokio::test]
async fn readiness_means_the_health_endpoint_answers() {
    let (server, _dir) = spawn_test_server(SHUTDOWN_GRACE);
    let url = server.url().to_string();
    assert!(url.starts_with("http://127.0.0.1:"), "{url}");

    let response = reqwest::get(format!("{url}/health"))
        .await
        .expect("health answers once spawn returns");
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    assert_eq!(
        response.text().await.expect("health body"),
        r#"{"status":"serving"}"#
    );
    server.shutdown().expect("graceful shutdown succeeds");
}

#[tokio::test]
async fn the_server_boots_and_serves_the_ui_with_an_unreachable_gateway() {
    let (server, _dir) = spawn_test_server(SHUTDOWN_GRACE);
    let url = server.url().to_string();
    for path in ["/health", "/"] {
        let response = reqwest::get(format!("{url}{path}"))
            .await
            .unwrap_or_else(|e| panic!("{path} answers: {e}"));
        assert_eq!(response.status(), reqwest::StatusCode::OK, "{path}");
    }
    server.shutdown().expect("graceful shutdown succeeds");
}

#[tokio::test]
async fn spawn_reopens_the_pointed_workspace_before_readiness() {
    let authored = AuthoredWorkspace::new().await;
    let server = spawn_with_grace(
        test_config("127.0.0.1:0", authored.state_dir.path()),
        SHUTDOWN_GRACE,
    )
    .expect("server spawns");

    let response = reqwest::get(format!("{}/workspace/file/current", server.url()))
        .await
        .expect("workspace file endpoint answers once spawn returns");
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let current: serde_json::Value = response.json().await.expect("JSON body");
    assert_eq!(current["path"], serde_json::json!(authored.file));
    assert_eq!(current["name"], "mine");
    assert_eq!(
        current["grants"],
        serde_json::json!([{ "path": authored.granted, "exists": true }])
    );
    server.shutdown().expect("graceful shutdown succeeds");
}

#[tokio::test]
async fn a_held_websocket_does_not_block_shutdown_past_the_grace_window() {
    let (server, _dir) = spawn_test_server(TEST_GRACE);
    let _held = hold_ws_open(&server).await;

    let begun = std::time::Instant::now();
    server
        .shutdown()
        .expect("shutdown returns despite held socket");
    assert!(
        begun.elapsed() < Duration::from_secs(3),
        "took {:?}",
        begun.elapsed()
    );
}

#[tokio::test]
async fn a_wedged_http_connection_is_forced_out_at_the_grace_window() {
    let (server, _dir) = spawn_test_server(TEST_GRACE);
    let _wedged = wedge_http_connection(&server).await;

    let begun = std::time::Instant::now();
    let outcome = server
        .shutdown()
        .expect("shutdown returns despite wedged connection");
    assert_eq!(outcome, Termination::Forced);
    assert!(
        begun.elapsed() < Duration::from_secs(3),
        "took {:?}",
        begun.elapsed()
    );
}

#[tokio::test]
async fn an_idle_shutdown_completes_gracefully_without_spending_the_window() {
    let (server, _dir) = spawn_test_server(SHUTDOWN_GRACE);
    let begun = std::time::Instant::now();
    assert_eq!(
        server.shutdown().expect("graceful shutdown"),
        Termination::Graceful
    );
    assert!(
        begun.elapsed() < SHUTDOWN_GRACE,
        "took {:?}",
        begun.elapsed()
    );
}

#[test]
fn server_shutdown_permanently_closes_every_host_updater_clone() {
    let (server, _dir) = spawn_test_server(SHUTDOWN_GRACE);
    let updater = server.gateway_updater();
    let clone = updater.clone();
    server.shutdown().expect("graceful shutdown");
    assert!(updater.publication_closed());
    assert!(clone.publication_closed());
}

#[test]
fn server_handle_reports_the_identity_initially_published_into_state() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let gateway = workshop_gateway::test_gateway::ValidatedGateway::spawn_in(
        "initial-key",
        "fixtures::validated_gateway_fixture_process",
    );
    let identity = gateway.validate("initial-key", 1_778_000_001, "2026-09-08T18:00:01Z");
    let resolved = ResolvedGateway::from_validated(identity.clone());
    let server = spawn_inner(
        test_config("127.0.0.1:0", dir.path()),
        Some(resolved),
        SHUTDOWN_GRACE,
    )
    .expect("server spawns");

    assert!(
        server
            .initial_gateway_identity()
            .is_some_and(|published| published.same_boot(&identity))
    );
    server.shutdown().expect("graceful shutdown");
}

#[tokio::test]
async fn the_stopped_barrier_reports_after_serving_has_ended() {
    let (server, _dir) = spawn_test_server(TEST_GRACE);
    let address = bind_address(&server).to_string();
    let _wedged = wedge_http_connection(&server).await;

    assert_eq!(
        server.shutdown().expect("shutdown returns"),
        Termination::Forced
    );
    assert!(
        tokio::net::TcpStream::connect(&address).await.is_err(),
        "{address} still accepted after shutdown"
    );
}

#[tokio::test]
async fn shutdown_releases_the_bound_port() {
    let (server, _dir) = spawn_test_server(SHUTDOWN_GRACE);
    let address = bind_address(&server).to_string();
    server.shutdown().expect("graceful shutdown");

    let listener = tokio::net::TcpListener::bind(&address)
        .await
        .expect("port is free after shutdown");
    drop(listener);
}

#[test]
fn a_bind_conflict_fails_spawn_with_io_error() {
    let blocker = std::net::TcpListener::bind("127.0.0.1:0").expect("bind blocker");
    let address = blocker.local_addr().expect("blocker address");
    let dir = tempfile::TempDir::new().expect("tempdir");
    let error = spawn_with_grace(
        test_config(&address.to_string(), dir.path()),
        SHUTDOWN_GRACE,
    )
    .expect_err("a taken port must fail spawn");
    assert!(
        matches!(error, SpawnError::Io(_)),
        "expected Io, got {error:?}"
    );
}

#[tokio::test]
async fn a_bind_conflict_leaves_the_pointed_workspace_unopened() {
    let blocker = std::net::TcpListener::bind("127.0.0.1:0").expect("bind blocker");
    let address = blocker.local_addr().expect("blocker address");
    let authored = AuthoredWorkspace::new().await;

    let error = spawn_with_grace(
        test_config(&address.to_string(), authored.state_dir.path()),
        SHUTDOWN_GRACE,
    )
    .expect_err("a taken port must fail spawn");
    assert!(
        matches!(error, SpawnError::Io(_)),
        "expected Io, got {error:?}"
    );
    assert!(
        !wal_of(&authored.file).exists(),
        "failed bind stranded wal sidecar"
    );
}

#[tokio::test]
async fn a_non_loopback_bind_fails_spawn_before_state_is_composed() {
    let authored = AuthoredWorkspace::new().await;
    let orphan = authored
        .state_dir
        .path()
        .join("workshop-state.json.42-7.rv-tmp");
    std::fs::write(&orphan, "partial").expect("simulated crash residue writes");

    let error = spawn_with_grace(
        test_config("0.0.0.0:0", authored.state_dir.path()),
        SHUTDOWN_GRACE,
    )
    .expect_err("a non-loopback bind must fail spawn");
    assert!(
        matches!(&error, SpawnError::Io(io) if io.kind() == std::io::ErrorKind::InvalidInput),
        "expected InvalidInput Io error, got {error:?}"
    );
    assert!(orphan.exists(), "boot temp sweep ran before loopback check");
    assert!(
        !wal_of(&authored.file).exists(),
        "workspace opened before loopback check"
    );
}

#[tokio::test]
async fn non_loopback_binds_are_refused_with_invalid_input() {
    const CASES: &[(&str, &str)] = &[
        ("ipv4-wildcard", "0.0.0.0:0"),
        ("ipv6-wildcard", "[::]:0"),
        ("lan-ipv4", "192.168.1.10:0"),
        ("private-ipv4", "10.0.0.1:0"),
        ("link-local-ipv6", "[fe80::1]:0"),
    ];
    for &(label, address) in CASES {
        let Err(error) = reuse_bind(address) else {
            panic!("{label}: refusing {address} must fail");
        };
        assert_eq!(
            error.kind(),
            std::io::ErrorKind::InvalidInput,
            "{label}: {address}"
        );
    }
}

#[tokio::test]
async fn a_loopback_address_binds() {
    let listener = reuse_bind("127.0.0.1:0").expect("a loopback address binds");
    drop(listener);
}

#[tokio::test]
async fn an_ipv6_loopback_bind_is_not_refused_with_invalid_input() {
    match reuse_bind("[::1]:0") {
        Ok(listener) => drop(listener),
        Err(error) => assert_ne!(error.kind(), std::io::ErrorKind::InvalidInput),
    }
}
