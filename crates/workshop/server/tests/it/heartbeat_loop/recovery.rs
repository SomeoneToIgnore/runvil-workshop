//! Heartbeat recovery: a replaced endpoint wakes the heartbeat and refreshes with its new key.

use super::*;

/// Catalog route that accepts only the replacement sidecar bearer.
async fn replacement_models(headers: axum::http::HeaderMap) -> Response {
    if headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        != Some("Bearer replacement-key")
    {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    mock_models().await
}

#[tokio::test]
async fn a_replaced_endpoint_wakes_the_heartbeat_and_refreshes_with_its_new_key() {
    let replacement = serve_gateway(
        Router::new()
            .route("/health", get(|| async { StatusCode::OK }))
            .route("/v1/models", get(replacement_models))
            .route("/admin/profiles", get(mock_profiles))
            .route("/admin/status", get(mock_profile_status)),
    )
    .await;
    let mut harness = HeartbeatHarness::start_with(
        "http://127.0.0.1:1",
        "old-key",
        CatalogBus::new(),
        Duration::from_secs(60),
        test_backoff(),
    );

    assert_eq!(harness.next_status().await.label, "Gateway unreachable");
    harness
        .gateway
        .replace(&replacement, "replacement-key")
        .expect("the replacement publishes");
    assert_eq!(
        harness.next_status().await.label,
        "Connected to gateway",
        "publication wakes the heartbeat without waiting out its backoff"
    );
    let models = harness.next_catalog().await;
    assert_eq!(models.models[0]["id"], "test-model");
    assert!(harness.health.is_reachable());
    harness.shutdown().await;
}
