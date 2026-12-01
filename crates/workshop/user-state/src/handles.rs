//! The user-state subsystem's registration, handle types, and `/user/state`
//! route handlers: the opaque account-scoped ui-state bucket. `GET` answers
//! every allow-listed key with its value or `null`; `PUT /{key}` stores one
//! value and answers `saved: true`.
//!
//! The body is taken raw rather than through the `Json` extractor so
//! that every refusal - an unknown key, a body over the cap, a body that
//! is not JSON - reaches the wire as the crate's own [`UserStateError`]
//! envelope instead of axum's plain-text rejection. The key is judged
//! first, then the body's size, then its shape, so the client is told
//! about the cheapest mistake. The raw body still passes through axum's
//! default body limit (2 MiB) before it reaches the handler; that hard
//! stop answers axum's own 413.

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::routing::{get, put};
use axum::{Json, Router};
use serde_json::{Value, json};
use workshop_registry::{Registration, Registry, RouteRegistrarAdapter};
use workshop_support::{DEFAULT_DEADLINE, StateBucketValue, with_deadline};

use crate::error::UserStateError;
use crate::store::{USER_STATE_KEYS, UserStateStore};

/// The user-state subsystem's registration guards: its routes and its
/// state handle. Dropping them deregisters the subsystem.
#[derive(Debug)]
#[must_use = "dropping the registrations deregisters the subsystem"]
pub struct UserStateRegistrations {
    /// The `/user/state` route registrar.
    pub routes: Registration,
    /// The store as the subsystem's state handle.
    pub state: Registration,
}

/// Registers the user-state subsystem into the registry: its
/// `/user/state` routes, merged into the server's API router, and the
/// store as the subsystem's state handle, so the composition root
/// fetches it by slot instead of holding it by name. The returned guards
/// keep the registrations alive; the composition root holds them for the
/// process lifetime.
pub fn register(registry: &Registry, store: Arc<UserStateStore>) -> UserStateRegistrations {
    let routes = registry.register_routes(Arc::new(RouteRegistrarAdapter::new({
        let store = Arc::clone(&store);
        move || routes(Arc::clone(&store))
    })));
    let state = registry.register_state::<UserStateStore>(store);
    UserStateRegistrations { routes, state }
}

/// The user-state routes, narrowed to the [`UserStateStore`] - the only
/// state their handlers use - under the default deadline tier. The
/// subsystem registers this constructor into the registry; the server
/// merges its result into the API router.
pub fn routes(store: Arc<UserStateStore>) -> Router {
    with_deadline(
        Router::new()
            .route("/user/state", get(get_state))
            .route("/user/state/{key}", put(put_state))
            .with_state(store),
        DEFAULT_DEADLINE,
    )
}

/// Reports every user-state value the store holds, keyed by its
/// allow-listed name, `null` where nothing has been put.
async fn get_state(
    State(store): State<Arc<UserStateStore>>,
) -> Json<BTreeMap<&'static str, Option<Value>>> {
    Json(store.all().await)
}

/// Stores the JSON body under `key`. A refused key or body answers the
/// envelope and changes nothing; a failed write answers the server-error
/// envelope while the value stands in memory.
async fn put_state(
    State(store): State<Arc<UserStateStore>>,
    Path(key): Path<String>,
    body: Bytes,
) -> Result<Json<Value>, UserStateError> {
    let value = StateBucketValue::new(&key, &USER_STATE_KEYS, &body)?;
    store.put(value).await?;
    Ok(Json(json!({ "saved": true })))
}

#[cfg(test)]
#[path = "handlers-tests.rs"]
mod tests;
