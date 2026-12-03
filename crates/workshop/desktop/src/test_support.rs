#![cfg(test)]

//! Shared unit-test fixtures for the desktop crate.

use workshop_server_api::fixtures::ValidatedGateway;
use workshop_server_api::{AgentsConfig, Config, GatewayConfig, ServerConfig, ServerHandle};

/// Starts the shared named-process Gateway fixture in this test binary.
pub(crate) fn validated_gateway(expected_key: &str) -> ValidatedGateway {
    ValidatedGateway::spawn_in(
        expected_key,
        "test_support::validated_gateway_fixture_process",
    )
}

#[test]
#[ignore = "runs only as a named child process"]
fn validated_gateway_fixture_process() {
    workshop_server_api::fixtures::run_validated_gateway_fixture_process();
}

/// Spawns a Workshop fixture server configured against the gateway at `port`.
pub(crate) fn workshop_server(port: u16, api_key: &str) -> (tempfile::TempDir, ServerHandle) {
    let state_dir = tempfile::TempDir::new().expect("create Workshop state directory");
    let server = workshop_server_api::fixtures::spawn(Config {
        gateway: GatewayConfig {
            base_url: format!("http://127.0.0.1:{port}"),
            api_key: api_key.to_owned(),
        },
        server: ServerConfig {
            bind: "127.0.0.1:0".to_owned(),
            state_dir: state_dir.path().to_owned(),
            token: None,
        },
        agents: AgentsConfig::default(),
    })
    .expect("spawn Workshop fixture");
    (state_dir, server)
}
