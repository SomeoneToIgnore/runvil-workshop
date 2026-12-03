//! The gateway-config panel's server side.
//!
//! Two routes serve the workshop UI's embedded config panel. `GET
//! /gateway/origin` reports the gateway's base URL so the UI can build
//! the panel iframe's address. `/gateway/api/{*path}` is the narrow
//! proxy the panel's postMessage bridge calls: it forwards the
//! gateway's `/admin/` surface (minus the progress stream) and the two
//! cache reads to the gateway with the bearer key attached and every `tkn`
//! pair dropped from the query, so the key never reaches any browser
//! context and the workshop token never reaches the gateway. The routes mount
//! inside the API group, so the [`crate::cross_site`] guard applies and
//! a non-loopback `Host` is refused; the workshop listener itself binds
//! loopback only, which keeps the whole proxy unreachable from the LAN.

use axum::body::{Body, Bytes};
use axum::extract::{Path, RawQuery, State};
use axum::http::{Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get};
use axum::{Json, Router};
use serde::Serialize;
use workshop_gateway::ForwardedResponse;
use workshop_support::{DEFAULT_DEADLINE, with_deadline};

use crate::app::AppState;
use crate::cross_site::without_token;
use crate::error::AppError;

/// The gateway-config panel routes. The origin probe is local and
/// instant, so it has the default deadline. The forward route and the two
/// config-asset routes are added after the layer and have none: a
/// forwarded cache download or config apply legitimately runs for
/// minutes, and for every proxied request the gateway client already
/// bounds the header phase.
pub(crate) fn routes(state: AppState) -> Router {
    with_deadline(
        Router::new().route("/gateway/origin", get(gateway_origin)),
        DEFAULT_DEADLINE,
    )
    .route("/gateway/api/{*path}", any(gateway_forward))
    // The config SPA assets, proxied same-origin so the panel iframe
    // loads from the workshop's own origin instead of the gateway's
    // port. A cross-origin iframe makes Chromium spawn renderer
    // processes that flash a console window on some Windows configs.
    .route("/gateway/config/", get(gateway_config_index))
    .route("/gateway/config/{*path}", get(gateway_config_assets))
    .with_state(state)
}

/// Whether the proxy forwards `method` and `path`. The rule: any method
/// on a path under `/admin/` forwards, with one exception - `GET
/// /admin/progress` is refused because the workshop owns progress
/// display, so the panel must never subscribe - plus two admitted routes
/// outside `/admin/`: `GET /v1/cache` and `DELETE /v1/cache/<digest>`
/// for a well-formed 64-hex digest. Everything else is refused: chat
/// completions, the model list, `/health`, `/shutdown`, the config UI
/// assets, and `POST /v1/cache`. Dot segments are refused outright,
/// because the forwarding URL parse would normalize them and
/// a `..` under `/admin/` could otherwise escape onto a refused path;
/// backslashes are refused for the same reason (the WHATWG parse folds
/// them into slashes). A forwarded `/admin/` path the gateway does not
/// serve is the gateway's 404 or 405 to answer.
fn forward_allowed(method: &Method, path: &str) -> bool {
    if has_normalizing_segment(path) {
        return false;
    }
    if path.starts_with("/admin/") {
        return !(*method == Method::GET && path == "/admin/progress");
    }
    match *method {
        Method::GET => path == "/v1/cache",
        Method::DELETE => path.strip_prefix("/v1/cache/").is_some_and(|digest| {
            digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit())
        }),
        _ => false,
    }
}

/// Whether `path` holds a `.` or `..` segment or a backslash: parts the
/// forwarding URL parse would normalize, letting a path escape the prefix
/// it was admitted under.
fn has_normalizing_segment(path: &str) -> bool {
    path.split('/')
        .any(|segment| segment == "." || segment == ".." || segment.contains('\\'))
}

/// Relays a forwarded gateway response - status, content type, and body
/// byte-for-byte - adding `cache_control` when given.
fn relay(forwarded: ForwardedResponse, cache_control: Option<&'static str>) -> Response {
    let status = StatusCode::from_u16(forwarded.status.as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let mut builder = Response::builder().status(status);
    if let Some(content_type) = &forwarded.content_type {
        builder = builder.header(header::CONTENT_TYPE, content_type);
    }
    if let Some(cache_control) = cache_control {
        builder = builder.header(header::CACHE_CONTROL, cache_control);
    }
    // The parts are valid by construction (the status came off the wire,
    // the content type round-tripped a valid header), so the build
    // cannot fail; a failure would be a bug, answered as a plain 502.
    builder
        .body(Body::from(forwarded.body))
        .unwrap_or_else(|_| StatusCode::BAD_GATEWAY.into_response())
}

/// Answers the gateway's base URL, so the workshop UI can point the
/// config panel's iframe at `<origin>/config/?mode=panel`.
async fn gateway_origin(State(state): State<AppState>) -> Response {
    #[derive(Serialize)]
    struct Origin<'a> {
        origin: &'a str,
    }

    let gateway = state.gateway_snapshot();
    Json(Origin {
        origin: gateway.base_url(),
    })
    .into_response()
}

/// Proxies the config SPA's index page from the gateway so the panel
/// iframe loads same-origin.
async fn gateway_config_index(State(state): State<AppState>) -> Result<Response, AppError> {
    proxy_config_asset(&state, "/config/").await
}

/// Proxies the config SPA's sub-assets (JS, CSS, icons) from the gateway.
async fn gateway_config_assets(
    State(state): State<AppState>,
    Path(path): Path<String>,
) -> Result<Response, AppError> {
    let path = format!("/config/{path}");
    if has_normalizing_segment(&path) {
        return Err(AppError::ForwardDenied);
    }
    proxy_config_asset(&state, &path).await
}

/// The shared proxy core: GET the gateway's config asset and relay it.
async fn proxy_config_asset(state: &AppState, path: &str) -> Result<Response, AppError> {
    let gateway = state.gateway_snapshot();
    let forwarded = gateway
        .client()
        .forward(reqwest::Method::GET, path, None)
        .await
        .map_err(AppError::Gateway)?;
    // The relayed SPA assets are unversioned; force revalidation so the
    // panel never runs a cached script against a newer gateway.
    Ok(relay(forwarded, Some("no-cache")))
}

/// Forwards one admitted request to the gateway with the bearer key
/// attached, minus every `tkn` pair of its query, relaying status, content
/// type, and body byte-for-byte.
async fn gateway_forward(
    State(state): State<AppState>,
    Path(path): Path<String>,
    RawQuery(query): RawQuery,
    method: Method,
    body: Bytes,
) -> Result<Response, AppError> {
    let mut path_and_query = format!("/{path}");
    if !forward_allowed(&method, &path_and_query) {
        return Err(AppError::ForwardDenied);
    }
    if let Some(query) = query.as_deref().map(without_token)
        && !query.is_empty()
    {
        path_and_query.push('?');
        path_and_query.push_str(&query);
    }
    // The axum and reqwest method types come from potentially different
    // `http` crate versions, so the conversion goes through the name; a
    // name reqwest cannot represent is refused rather than forwarded.
    let method = reqwest::Method::from_bytes(method.as_str().as_bytes())
        .map_err(|_| AppError::ForwardDenied)?;
    let gateway = state.gateway_snapshot();
    let forwarded = gateway
        .client()
        .forward(
            method,
            &path_and_query,
            (!body.is_empty()).then(|| Vec::from(body)),
        )
        .await
        .map_err(AppError::Gateway)?;
    Ok(relay(forwarded, None))
}

#[cfg(test)]
#[path = "gateway_config-tests.rs"]
mod tests;
