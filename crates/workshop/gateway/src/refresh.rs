//! Gateway profile and model-catalog refresh after reachability.

use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use workshop_protocol::is_chat_capable;
use workshop_registry::Push;

use crate::client::{GatewayClient, GatewayError, GatewayResponse};

/// The decoded body of `GET /v1/models`, reduced to the catalog array.
#[derive(Deserialize)]
struct ModelCatalog {
    /// Every model record the gateway advertises.
    data: Vec<Value>,
}

/// The decoded body of `GET /admin/profiles`.
#[derive(Deserialize)]
struct ProfileList {
    /// Every profile name the gateway can serve, in gateway order.
    profiles: Vec<String>,
}

/// The decoded body of `GET /admin/status`, reduced to the one field the
/// menu needs.
#[derive(Deserialize)]
struct ProfileStatus {
    /// The profile the gateway is serving.
    profile: Option<String>,
}

/// Decodes a buffered gateway JSON response, logging and returning `None` on
/// transport, non-success status, or deserialization failure.
fn fetch_json<T: DeserializeOwned>(
    result: Result<GatewayResponse, GatewayError>,
    label: &str,
) -> Option<T> {
    let response = match result {
        Ok(response) => response,
        Err(error) => {
            tracing::warn!(%error, "{label} fetch failed");
            return None;
        }
    };
    if !response.status.is_success() {
        tracing::warn!(status = %response.status, "{label} was declined");
        return None;
    }
    match serde_json::from_slice(&response.body) {
        Ok(body) => Some(body),
        Err(error) => {
            tracing::warn!(%error, "{label} was not the expected JSON");
            None
        }
    }
}

/// Re-fetches the gateway's model catalog and pushes it to every session.
///
/// A failed, declined, or malformed catalog is logged and skipped rather
/// than pushed: pushing a bad snapshot would clear pickers that still hold
/// a usable list.
pub async fn refresh_catalog(client: &GatewayClient, push: &Push) -> bool {
    let Some(catalog) = fetch_json::<ModelCatalog>(client.list_models().await, "catalog refresh")
    else {
        return false;
    };
    let selectable = catalog.data.iter().any(is_chat_capable);
    push.push_models_catalog(catalog.data);
    selectable
}

/// Fetches the gateway's profile list and active profile and publishes
/// them into the workbench snapshot.
///
/// A failed or declined profile fetch is a state, not an error: it
/// degrades its half to empty, as a malformed answer does, so the menu
/// shows no profiles rather than stale names.
pub async fn refresh_profiles(client: &GatewayClient, push: &Push) -> bool {
    let (list, status) = tokio::join!(client.list_profiles(), client.profile_status());
    let profiles = fetch_json::<ProfileList>(list, "profile list").map(|list| list.profiles);
    let active =
        fetch_json::<ProfileStatus>(status, "profile status").and_then(|status| status.profile);
    let ready = profiles.as_ref().is_some_and(|profiles| {
        !profiles.is_empty()
            && active
                .as_ref()
                .is_some_and(|active| profiles.contains(active))
    });
    push.menu()
        .set_profiles(profiles.unwrap_or_default(), active);
    ready
}
