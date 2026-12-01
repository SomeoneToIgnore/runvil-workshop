//! The embedded workshop UI assets and the routes that serve them.

use std::path;

use axum::Router;
use axum::extract::Path;
use axum::http::header;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use serde_json::Value;

use crate::error::AppError;

/// The workshop UI assets under `$OUT_DIR/ui-dist/`, written by the crate's
/// build script (the esbuild bundle plus copies of the static files). Debug
/// builds read the files from disk at request time, so UI edits need no Rust
/// recompile; release builds embed them into the binary.
#[derive(rust_embed::Embed)]
#[folder = "$OUT_DIR/ui-dist/"]
struct UiAssets;

/// How long a cache may hold one asset.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CachePolicy {
    /// A stable URL whose content changes between builds (`index.html`,
    /// the logical `app.js` route): force revalidation on every load, so
    /// a heuristic cache never serves a stale script against a newer
    /// server.
    Revalidate,
    /// A content-hashed URL (`bundle/app-<hash>.js`, the chunks): the
    /// name changes when the content does, so the response may be cached
    /// forever.
    Immutable,
}

impl CachePolicy {
    /// The Cache-Control header value for the policy.
    fn header_value(self) -> &'static str {
        match self {
            Self::Revalidate => "no-cache",
            Self::Immutable => "public, max-age=31536000, immutable",
        }
    }
}

/// The UI asset routes: the index page, the bundled script and styles
/// (stable logical routes resolving through the build's manifest, plus
/// the content-hashed `bundle/` files the stamped index page loads
/// directly), the code-split chunks the bundle lazy-loads, the PCM
/// worklet, and the program icon at 1x and 2x. Stateless: every response
/// comes straight from [`UiAssets`].
pub(crate) fn routes() -> Router {
    Router::new()
        .route(
            "/",
            get(|| async {
                ui_asset(
                    "index.html",
                    "text/html; charset=utf-8",
                    CachePolicy::Revalidate,
                )
            }),
        )
        .route(
            "/app.js",
            get(|| async { logical_asset("app.js", "text/javascript; charset=utf-8") }),
        )
        .route(
            "/app.css",
            get(|| async { logical_asset("app.css", "text/css; charset=utf-8") }),
        )
        .route(
            "/style.css",
            get(|| async {
                ui_asset(
                    "style.css",
                    "text/css; charset=utf-8",
                    CachePolicy::Revalidate,
                )
            }),
        )
        .route(
            "/pcm-worklet.js",
            get(|| async {
                ui_asset(
                    "pcm-worklet.js",
                    "text/javascript; charset=utf-8",
                    CachePolicy::Revalidate,
                )
            }),
        )
        .route(
            "/bundle/{*name}",
            get(|Path(name): Path<String>| async move { hashed_asset("bundle", &name) }),
        )
        .route(
            "/chunks/{*name}",
            get(|Path(name): Path<String>| async move { hashed_asset("chunks", &name) }),
        )
        .route(
            "/icons/runvil-icon.png",
            get(|| async {
                ui_asset(
                    "icons/runvil-icon.png",
                    "image/png",
                    CachePolicy::Revalidate,
                )
            }),
        )
        .route(
            "/icons/runvil-icon@2x.png",
            get(|| async {
                ui_asset(
                    "icons/runvil-icon@2x.png",
                    "image/png",
                    CachePolicy::Revalidate,
                )
            }),
        )
}

/// Serves one embedded UI asset with the given content type and cache
/// policy.
fn ui_asset(path: &str, content_type: &'static str, cache: CachePolicy) -> Response {
    match UiAssets::get(path) {
        Some(asset) => (
            [
                (header::CONTENT_TYPE, content_type),
                (header::CACHE_CONTROL, cache.header_value()),
            ],
            asset.data,
        )
            .into_response(),
        None => AppError::AssetMissing(path.to_string()).into_response(),
    }
}

/// Serves one logical bundle route by resolving the build's `manifest.json`
/// to the current content-hashed file. A parse failure or missing manifest
/// degrades to the same `AssetMissing` 404 rather than panicking.
fn logical_asset(logical: &str, content_type: &'static str) -> Response {
    let manifest = UiAssets::get("manifest.json")
        .and_then(|asset| serde_json::from_slice::<Value>(&asset.data).ok());
    match manifest
        .as_ref()
        .and_then(|value| value.get(logical))
        .and_then(Value::as_str)
    {
        Some(target) => ui_asset(target, content_type, CachePolicy::Revalidate),
        None => AppError::AssetMissing(logical.to_string()).into_response(),
    }
}

/// Serves one content-hashed entry or code-split chunk under `prefix`
/// (`bundle` or `chunks`). Only the two kinds esbuild emits (`.js`, `.css`)
/// are served, and the responses are cached immutably.
fn hashed_asset(prefix: &str, name: &str) -> Response {
    let full = format!("{prefix}/{name}");
    let extension = path::Path::new(name).extension();
    let content_type = if extension.is_some_and(|ext| ext.eq_ignore_ascii_case("js")) {
        "text/javascript; charset=utf-8"
    } else if extension.is_some_and(|ext| ext.eq_ignore_ascii_case("css")) {
        "text/css; charset=utf-8"
    } else {
        return AppError::AssetMissing(full).into_response();
    };
    ui_asset(&full, content_type, CachePolicy::Immutable)
}

#[cfg(test)]
#[path = "assets-tests.rs"]
mod tests;
