#![cfg(test)]
//! Helpers the crate's unit tests share: a workspace over one granted
//! tempdir, canonical grant paths, HTTP request/response helpers,
//! directory and WAL probes, sample UI state values, and workspace-file
//! readers.

use std::fs;
use std::path::{Path, PathBuf};

use axum::body::Body;
use axum::http::Request;
use axum::response::Response;
use serde_json::json;
use tower::ServiceExt as _;

use crate::handlers::routes;
use crate::workspace::Workspace;
use crate::workspace_file::{
    WorkspaceContents, WorkspaceFile, create_alien_database_for_test, empty_ui_state, open_database,
};

/// A workspace with one granted tempdir, returned alongside so the
/// directory outlives the test.
pub(crate) fn granted_dir() -> (Workspace, tempfile::TempDir) {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let workspace = Workspace::new();
    workspace.grant(dir.path()).expect("grant the tempdir");
    (workspace, dir)
}

/// The canonical, verbatim-prefix-free form grants are stored in.
pub(crate) fn simplified(path: &Path) -> PathBuf {
    dunce::simplified(&path.canonicalize().expect("canonical")).to_path_buf()
}

/// Collects a response body already buffered in memory.
pub(crate) async fn body_bytes(response: Response) -> axum::body::Bytes {
    axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the body is in memory already")
}

/// Collects a response body already buffered in memory and parses it.
pub(crate) async fn json_body(response: Response) -> serde_json::Value {
    serde_json::from_slice(&body_bytes(response).await).expect("the body is JSON")
}

/// Builds an HTTP request with an `application/json` content type and raw body.
pub(crate) fn json_request(method: &str, uri: &str, body: impl Into<Body>) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .header(axum::http::header::CONTENT_TYPE, "application/json")
        .body(body.into())
        .expect("static request parts are valid")
}

/// Sends `request` through a fresh router over `workspace`.
pub(crate) async fn send(workspace: &Workspace, request: Request<Body>) -> Response {
    routes(workspace.clone())
        .oneshot(request)
        .await
        .expect("the router is infallible")
}

/// The sorted names of every entry directly inside `dir`.
pub(crate) fn names_in(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .expect("the directory lists")
        .map(|entry| {
            entry
                .expect("entry reads")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    names.sort();
    names
}

/// The `-wal` sidecar the database keeps beside `path`.
pub(crate) fn wal_of(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push("-wal");
    PathBuf::from(name)
}

/// One distinct value per allow-listed workspace UI-state key.
pub(crate) fn sample_values() -> [(&'static str, serde_json::Value); 3] {
    [
        ("layout", json!({ "version": 3, "zones": { "tree": 240 } })),
        ("tree", json!({ "expanded": ["C:\\projects\\zebra"] })),
        (
            "closed_editors",
            json!({ "paths": ["C:\\projects\\zebra\\a.md"] }),
        ),
    ]
}

/// A workspace-file contents value with no grants, window, or UI state.
pub(crate) fn empty_contents(name: &str) -> WorkspaceContents {
    WorkspaceContents {
        name: name.to_string(),
        grants: Vec::new(),
        window_state: None,
        ui_state: empty_ui_state(),
    }
}

/// Opens `path` directly, reads its contents, and closes it again.
pub(crate) async fn reopen_contents(path: &Path) -> WorkspaceContents {
    let file = WorkspaceFile::open(path)
        .await
        .expect("the workspace file reopens on its own");
    let contents = file.contents().await.expect("contents read");
    file.close().await;
    contents
}

/// Opens `path` directly and returns its grant paths in file order.
pub(crate) async fn file_grants(path: &Path) -> Vec<PathBuf> {
    reopen_contents(path)
        .await
        .grants
        .into_iter()
        .map(|grant| grant.path)
        .collect()
}

/// Creates a valid SQLite database at `path` that lacks the workspace stamp.
pub(crate) async fn seed_alien_database(path: &Path) {
    create_alien_database_for_test(path)
        .await
        .expect("the alien database creates");
}

/// How many rows the `kv` table of the closed file at `path` holds.
pub(crate) async fn kv_row_count(path: &Path) -> i64 {
    let conn = open_database(path).await.expect("the closed file opens");
    let mut rows = conn
        .query("SELECT count(*) FROM kv", ())
        .await
        .expect("kv counts");
    let row = rows
        .next()
        .await
        .expect("the count row reads")
        .expect("count yields one row");
    row.get(0).expect("count is an integer")
}
