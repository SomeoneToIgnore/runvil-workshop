//! The quit menu accelerator and the shutdown-request half of quit against a
//! stubbed gateway: the sidecar snapshot receives the authenticated
//! `/shutdown`, a configured gateway is left running (no shutdown
//! authority), and a missing server is a no-op.

use std::time::Duration;

use super::{quit_accelerator, request_gateway_shutdown};
use crate::test_support::{validated_gateway, workshop_server};

/// How long a test waits for the stubbed gateway to report the shutdown.
const SHUTDOWN_OBSERVE_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a test waits to prove no shutdown was sent. The stub is a
/// separate process that reports only accepted shutdowns over a real
/// socket, after answering them, so no event marks the absence of one and
/// the proof needs a wall-clock window.
const NO_SHUTDOWN_TIMEOUT: Duration = Duration::from_millis(250);

const ACCELERATOR_CASES: &[(&str, bool, Option<&str>)] = &[
    ("macOS keeps CmdOrCtrl+Q", true, Some("CmdOrCtrl+Q")),
    ("Windows and Linux have no accelerator", false, None),
];

#[test]
fn quit_accelerator_matches_platform() {
    for &(label, macos, expected) in ACCELERATOR_CASES {
        assert_eq!(quit_accelerator(macos), expected, "{label}");
    }
}

#[test]
fn quit_requests_shutdown_from_the_current_sidecar_snapshot() {
    let mut gateway = validated_gateway("quit-key");
    let (_state_dir, server) = workshop_server(gateway.port(), "quit-key");
    let updater = server.gateway_updater();
    let sidecar = gateway.validate("quit-key", 1_778_000_001, "2026-09-15T18:00:01Z");
    updater
        .replace_sidecar(&sidecar)
        .expect("the sidecar identity publishes");

    request_gateway_shutdown(Some(updater));

    assert!(
        gateway.received_shutdown(SHUTDOWN_OBSERVE_TIMEOUT),
        "quit posts the authenticated shutdown to the current sidecar"
    );
    server.shutdown().expect("stop the Workshop fixture");
}

#[test]
fn quit_leaves_a_configured_gateway_running() {
    let mut gateway = validated_gateway("lan-key");
    let (_state_dir, server) = workshop_server(gateway.port(), "lan-key");

    request_gateway_shutdown(Some(server.gateway_updater()));

    assert!(
        !gateway.received_shutdown(NO_SHUTDOWN_TIMEOUT),
        "an explicitly configured gateway grants no shutdown authority"
    );
    server.shutdown().expect("stop the Workshop fixture");
}

#[test]
fn quit_without_a_server_requests_nothing() {
    request_gateway_shutdown(None);
}
