//! The `/workspace/*` route handlers: confined filesystem endpoints,
//! `/workspace/file/*` document lifecycle routes, and the `/workspace/file/state`
//! opaque ui-state bucket, plus the router constructor the subsystem registers
//! into the registry. Query paths arrive decoded once by the query layer, like
//! the undecoded JSON body paths, so a surviving `%XX` is part of a literal name.
//!
//! For `/workspace/file/state/{key}`, the body is taken raw rather than through
//! the `Json` extractor so that every refusal - an unknown key, a body over the
//! cap, a body that is not JSON - reaches the wire as the crate's own
//! [`WorkspaceError`] envelope instead of axum's plain-text rejection. The key
//! is judged first, then the body's size, then its shape, so the client is told
//! about the cheapest mistake. The raw body still passes through axum's default
//! body limit (2 MiB) before it reaches the handler; that hard stop answers
//! axum's own 413, as `PUT /workspace/file` already does for oversized writes.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{Path as RoutePath, Query, State};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use workshop_support::{DEFAULT_DEADLINE, StateBucketValue, with_deadline};

use crate::blocking::try_blocking;
use crate::error::WorkspaceError;
use crate::workspace::{FileContents, TreeListing, Workspace, WorkspaceSummary};
use crate::workspace_file::{UI_STATE_KEYS, WindowState};

/// The workspace routes, narrowed to the [`Workspace`] service - the only
/// state their handlers use: the confined filesystem routes, the
/// `/workspace/file/*` document routes, and the `/workspace/file/state`
/// ui-state bucket. Every route runs under the default deadline tier.
pub(crate) fn routes(state: Workspace) -> Router {
    build(state, DEFAULT_DEADLINE)
}

/// The workspace routes bound on an explicit deadline, exposed only to
/// tests so the 408 is reachable without waiting out the production
/// 10-second default.
#[cfg(feature = "test-fixtures")]
pub fn routes_with_deadline(state: Workspace, limit: Duration) -> Router {
    build(state, limit)
}

/// Assembles the workspace routes and bounds them on `limit`.
fn build(state: Workspace, limit: Duration) -> Router {
    with_deadline(
        Router::new()
            .route("/workspace/tree", get(tree))
            .route("/workspace/file", get(read_file).put(write_file))
            .route("/workspace/grant", post(grant))
            .route("/workspace/revoke", post(revoke))
            .route("/workspace/file/current", get(current_file))
            .route("/workspace/file/open", post(open_file))
            .route("/workspace/file/save-as", post(save_as_file))
            .route("/workspace/file/duplicate", post(duplicate_file))
            .route("/workspace/file/window-state", put(put_window_state))
            .route("/workspace/file/state", get(get_state))
            .route("/workspace/file/state/{key}", put(put_state))
            .with_state(state),
        limit,
    )
}

/// The query string of `GET /workspace/tree`.
#[derive(Debug, Deserialize)]
struct TreeQuery {
    /// The directory to list; absent or empty lists the granted roots.
    path: Option<String>,
}

/// Shared single-path query or JSON body for file reads, grants, revokes,
/// and workspace-file open/save-as/duplicate operations.
#[derive(Debug, Deserialize)]
struct PathRequest {
    /// The target path.
    path: String,
}

/// The JSON body of `PUT /workspace/file`.
#[derive(Debug, Deserialize)]
struct WriteRequest {
    /// The file to write.
    path: String,
    /// The new UTF-8 contents.
    text: String,
    /// The conflict token the writer last read; required to match when
    /// the file already exists.
    expected_token: Option<String>,
}

/// The JSON body of a successful grant.
#[derive(Debug, Serialize)]
struct GrantResponse {
    /// The root that was registered.
    granted: PathBuf,
}

/// The JSON body of a successful revoke.
#[derive(Debug, Serialize)]
struct RevokeResponse {
    /// The root that was removed.
    revoked: PathBuf,
}

/// The JSON body of a `PUT /workspace/file/window-state` or
/// `PUT /workspace/file/state/{key}` answer.
#[derive(Debug, Serialize)]
struct SavedResponse {
    /// Whether the value was written; `false` when the workspace is
    /// ephemeral and has nowhere to keep it.
    saved: bool,
}

/// Lists one level of a workspace directory, or the granted roots when the
/// query has no path. The listing is filesystem work and runs on the
/// blocking pool; the confinement check runs inside the same call, so the
/// check-then-use window is no wider than before.
async fn tree(
    State(workspace): State<Workspace>,
    Query(query): Query<TreeQuery>,
) -> Result<Json<TreeListing>, WorkspaceError> {
    let listing = try_blocking(
        move || workspace.tree(query.path.as_deref().map(Path::new)),
        |source| WorkspaceError::ListDirectory { source },
    )
    .await?;
    Ok(Json(listing))
}

/// Reads a confined UTF-8 text file with its metadata. Confinement and
/// the read run together on the blocking pool.
async fn read_file(
    State(workspace): State<Workspace>,
    Query(query): Query<PathRequest>,
) -> Result<Json<FileContents>, WorkspaceError> {
    let contents = try_blocking(
        move || workspace.read_file(Path::new(&query.path)),
        |source| WorkspaceError::ReadFile { source },
    )
    .await?;
    Ok(Json(contents))
}

/// Writes a confined file after path, size, and conflict-token validation.
/// Confinement, the token check, and the write run together on the
/// blocking pool.
async fn write_file(
    State(workspace): State<Workspace>,
    Json(body): Json<WriteRequest>,
) -> Result<Json<FileContents>, WorkspaceError> {
    let contents = try_blocking(
        move || {
            workspace.write_file(
                Path::new(&body.path),
                body.text,
                body.expected_token.as_deref(),
            )
        },
        |source| WorkspaceError::WriteFile { source },
    )
    .await?;
    Ok(Json(contents))
}

/// Registers a dropped path as a granted root, mirrored into the open
/// workspace file when there is one.
async fn grant(
    State(workspace): State<Workspace>,
    Json(body): Json<PathRequest>,
) -> Result<Json<GrantResponse>, WorkspaceError> {
    let granted = workspace.grant_and_persist(Path::new(&body.path)).await?;
    Ok(Json(GrantResponse { granted }))
}

/// Removes a granted root, mirrored into the open workspace file when
/// there is one; paths under it fail their next operation.
async fn revoke(
    State(workspace): State<Workspace>,
    Json(body): Json<PathRequest>,
) -> Result<Json<RevokeResponse>, WorkspaceError> {
    let revoked = workspace.revoke_and_persist(Path::new(&body.path)).await?;
    Ok(Json(RevokeResponse { revoked }))
}

/// Reports the workspace as it stands: its file, name, grants, and
/// saved window geometry.
async fn current_file(State(workspace): State<Workspace>) -> Json<WorkspaceSummary> {
    Json(workspace.current().await)
}

/// Opens a workspace file, replacing every grant with its contents, and
/// answers with the workspace as opened. A refused or missing file
/// changes nothing.
async fn open_file(
    State(workspace): State<Workspace>,
    Json(body): Json<PathRequest>,
) -> Result<Json<WorkspaceSummary>, WorkspaceError> {
    workspace.open_file(Path::new(&body.path)).await?;
    Ok(Json(workspace.current().await))
}

/// Creates a new workspace file holding the current grants and switches
/// to it; the previous file, if any, stays where it is.
async fn save_as_file(
    State(workspace): State<Workspace>,
    Json(body): Json<PathRequest>,
) -> Result<Json<WorkspaceSummary>, WorkspaceError> {
    workspace.save_as(Path::new(&body.path)).await?;
    Ok(Json(workspace.current().await))
}

/// Copies the current workspace file and its siblings to a new path and
/// switches to the copy.
async fn duplicate_file(
    State(workspace): State<Workspace>,
    Json(body): Json<PathRequest>,
) -> Result<Json<WorkspaceSummary>, WorkspaceError> {
    workspace.duplicate(Path::new(&body.path)).await?;
    Ok(Json(workspace.current().await))
}

/// Saves the desktop app's window geometry into the open workspace file. An
/// ephemeral workspace answers success with `saved: false` and writes
/// nothing.
async fn put_window_state(
    State(workspace): State<Workspace>,
    Json(state): Json<WindowState>,
) -> Result<Json<SavedResponse>, WorkspaceError> {
    let saved = workspace.put_window_state(state).await?;
    Ok(Json(SavedResponse { saved }))
}

/// Reports every ui-state value the open workspace file holds, keyed by
/// its allow-listed name, `null` where nothing has been put. An
/// ephemeral workspace answers every key as `null`.
async fn get_state(
    State(workspace): State<Workspace>,
) -> Json<BTreeMap<&'static str, Option<Value>>> {
    Json(workspace.ui_state())
}

/// Stores the JSON body under `key` in the open workspace file. An
/// ephemeral workspace answers success with `saved: false` and writes
/// nothing; a refused key or body answers the envelope and changes
/// nothing, ephemeral or not.
async fn put_state(
    State(workspace): State<Workspace>,
    RoutePath(key): RoutePath<String>,
    body: Bytes,
) -> Result<Json<SavedResponse>, WorkspaceError> {
    let value = StateBucketValue::new(&key, &UI_STATE_KEYS, &body)?;
    let saved = workspace.put_ui_state(value).await;
    Ok(Json(SavedResponse { saved }))
}

#[cfg(test)]
mod tests;
