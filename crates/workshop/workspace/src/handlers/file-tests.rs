//! The `/workspace/file/*` routes over HTTP: the happy path of every
//! endpoint against tempdir files, the refusals the client can act on
//! (alien file, missing path, taken path, malformed bodies), and the
//! ephemeral no-op of the window-state write.

use std::path::{Path, PathBuf};

use axum::body::Body;
use axum::http::{Request, StatusCode};

use crate::test_support::{
    json_body, json_request, names_in, seed_alien_database, send, simplified,
};
use crate::workspace::{Workspace, WorkspaceSummary};

/// Builds a `GET /workspace/file/current` request.
fn current_request() -> Request<Body> {
    Request::builder()
        .uri("/workspace/file/current")
        .body(Body::empty())
        .expect("static request parts are valid")
}

/// A JSON body naming `path`.
fn path_body(path: &Path) -> String {
    serde_json::json!({ "path": path }).to_string()
}

/// A window geometry distinguished by `width`, as the desktop app would send it.
fn window_body(width: u32) -> String {
    serde_json::json!({
        "width": width,
        "height": 700,
        "x": 5,
        "y": 6,
        "maximized": false,
    })
    .to_string()
}

#[derive(Clone, Copy)]
enum ReqBody {
    Alien,
    Missing,
    Taken,
    Bad,
}

struct Case(&'static str, &'static str, &'static str, ReqBody);

const FILE_REFUSALS: &[Case] = &[
    Case("open_alien", "POST", "/workspace/file/open", ReqBody::Alien),
    Case(
        "open_missing",
        "POST",
        "/workspace/file/open",
        ReqBody::Missing,
    ),
    Case(
        "save_as_taken",
        "POST",
        "/workspace/file/save-as",
        ReqBody::Taken,
    ),
    Case(
        "duplicate_taken",
        "POST",
        "/workspace/file/duplicate",
        ReqBody::Taken,
    ),
    Case(
        "malformed_open",
        "POST",
        "/workspace/file/open",
        ReqBody::Bad,
    ),
    Case(
        "malformed_save_as",
        "POST",
        "/workspace/file/save-as",
        ReqBody::Bad,
    ),
    Case(
        "malformed_duplicate",
        "POST",
        "/workspace/file/duplicate",
        ReqBody::Bad,
    ),
    Case(
        "malformed_window_state",
        "PUT",
        "/workspace/file/window-state",
        ReqBody::Bad,
    ),
];

#[tokio::test]
async fn current_on_an_ephemeral_workspace_reports_no_file_and_its_grants() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let workspace = Workspace::new();
    let root = workspace.grant(dir.path()).expect("grant the tempdir");

    let response = send(&workspace, current_request()).await;

    assert_eq!(response.status(), StatusCode::OK);
    let json = json_body(response).await;
    assert_eq!(json["path"], serde_json::Value::Null);
    assert_eq!(json["name"], "Untitled");
    assert_eq!(json["window_state"], serde_json::Value::Null);
    assert_eq!(
        json["grants"],
        serde_json::json!([{ "path": root, "exists": true }])
    );
}

/// Pins the whole `GET /workspace/file/current` body, ephemeral and
/// file-backed: exactly these four keys, each in this wire shape.
#[tokio::test]
async fn current_answers_the_pinned_json_shape() {
    let home = tempfile::TempDir::new().expect("tempdir");
    let file_path = home.path().join("pinned.rvwork");
    let dir = tempfile::TempDir::new().expect("tempdir");
    let workspace = Workspace::new();
    let root = workspace.grant(dir.path()).expect("grant the tempdir");

    assert_eq!(
        json_body(send(&workspace, current_request()).await).await,
        serde_json::json!({
            "path": null,
            "name": "Untitled",
            "grants": [{ "path": root, "exists": true }],
            "window_state": null,
        }),
        "the ephemeral body"
    );

    workspace
        .save_as(&file_path)
        .await
        .expect("save as creates");
    let saved = send(
        &workspace,
        json_request("PUT", "/workspace/file/window-state", window_body(1111)),
    )
    .await;
    assert_eq!(saved.status(), StatusCode::OK);
    assert_eq!(
        json_body(send(&workspace, current_request()).await).await,
        serde_json::json!({
            "path": file_path.to_string_lossy(),
            "name": "pinned",
            "grants": [{ "path": root, "exists": true }],
            "window_state": {
                "width": 1111,
                "height": 700,
                "x": 5,
                "y": 6,
                "maximized": false,
            },
        }),
        "the file-backed body"
    );
}

/// A path that is not valid Unicode: a lone `0xff` byte.
#[cfg(unix)]
fn non_unicode_path() -> PathBuf {
    use std::os::unix::ffi::OsStrExt as _;
    PathBuf::from(std::ffi::OsStr::from_bytes(b"/home/lost-\xff.rvwork"))
}

/// A path that is not valid Unicode: an unpaired surrogate.
#[cfg(windows)]
fn non_unicode_path() -> PathBuf {
    use std::os::windows::ffi::OsStringExt as _;
    let mut wide: Vec<u16> = "C:\\lost-".encode_utf16().collect();
    wide.push(0xd800);
    wide.extend(".rvwork".encode_utf16());
    PathBuf::from(std::ffi::OsString::from_wide(&wide))
}

#[cfg(any(unix, windows))]
#[test]
fn a_non_unicode_workspace_path_serializes_lossily() {
    let path = non_unicode_path();
    let summary = WorkspaceSummary {
        path: Some(path.clone()),
        name: "lost".to_owned(),
        grants: Vec::new(),
        window_state: None,
    };

    let json = serde_json::to_value(&summary).expect("a non-Unicode path still serializes");

    assert_eq!(json["path"], path.to_string_lossy().as_ref());
    assert!(
        json["path"]
            .as_str()
            .is_some_and(|text| text.contains('\u{fffd}')),
        "the invalid part is replaced, not dropped: {json}"
    );
}

#[tokio::test]
async fn save_as_then_current_shows_the_new_path_and_name() {
    let home = tempfile::TempDir::new().expect("tempdir");
    let file_path = home.path().join("mine.rvwork");
    let dir = tempfile::TempDir::new().expect("tempdir");
    let workspace = Workspace::new();
    let root = workspace.grant(dir.path()).expect("grant the tempdir");

    let response = send(
        &workspace,
        json_request("POST", "/workspace/file/save-as", path_body(&file_path)),
    )
    .await;

    assert_eq!(response.status(), StatusCode::OK);
    let json = json_body(response).await;
    assert_eq!(json["path"], file_path.to_string_lossy().as_ref());
    assert_eq!(json["name"], "mine");
    assert_eq!(
        json["grants"],
        serde_json::json!([{ "path": root, "exists": true }])
    );

    let current = json_body(send(&workspace, current_request()).await).await;
    assert_eq!(current["path"], file_path.to_string_lossy().as_ref());
    assert_eq!(current["name"], "mine");
    workspace.close_backing_for_test().await;
    assert_eq!(
        names_in(home.path()),
        ["mine.rvwork"],
        "save as creates exactly the file"
    );
}

#[tokio::test]
async fn open_replaces_the_grants_with_the_files() {
    let home = tempfile::TempDir::new().expect("tempdir");
    let file_path = home.path().join("theirs.rvwork");
    let theirs = tempfile::TempDir::new().expect("tempdir");
    let mine = tempfile::TempDir::new().expect("tempdir");
    let author = Workspace::new();
    author.grant(theirs.path()).expect("grant their root");
    author.save_as(&file_path).await.expect("save as creates");
    author.close_backing_for_test().await;

    let workspace = Workspace::new();
    workspace.grant(mine.path()).expect("grant my root");
    let response = send(
        &workspace,
        json_request("POST", "/workspace/file/open", path_body(&file_path)),
    )
    .await;

    assert_eq!(response.status(), StatusCode::OK);
    let json = json_body(response).await;
    assert_eq!(json["path"], file_path.to_string_lossy().as_ref());
    assert_eq!(json["name"], "theirs");
    assert_eq!(
        json["grants"],
        serde_json::json!([{ "path": simplified(theirs.path()), "exists": true }]),
        "open is wholesale: the prior grant is gone and the file's grant is in"
    );
    assert_eq!(
        workspace.granted_roots(),
        vec![simplified(theirs.path())],
        "the router shares the workspace's grant set"
    );
}

#[tokio::test]
async fn file_route_refusals_keep_backing_grants_and_disk_intact() {
    let home = tempfile::TempDir::new().expect("tempdir");
    let file_path = home.path().join("mine.rvwork");
    let alien = home.path().join("alien.rvwork");
    let missing = home.path().join("nowhere.rvwork");
    let taken = home.path().join("taken.rvwork");
    seed_alien_database(&alien).await;
    std::fs::write(&taken, b"already here").expect("placeholder writes");

    let mine = tempfile::TempDir::new().expect("tempdir");
    let workspace = Workspace::new();
    let root = workspace.grant(mine.path()).expect("grant mine");
    workspace
        .save_as(&file_path)
        .await
        .expect("save as creates");

    for &Case(label, method, uri, kind) in FILE_REFUSALS {
        let (body, status, code) = match kind {
            ReqBody::Alien => (
                path_body(&alien),
                StatusCode::BAD_REQUEST,
                Some("workspace_file_refused"),
            ),
            ReqBody::Missing => (
                path_body(&missing),
                StatusCode::NOT_FOUND,
                Some("not_found"),
            ),
            ReqBody::Taken => (
                path_body(&taken),
                StatusCode::CONFLICT,
                Some("workspace_file_taken"),
            ),
            ReqBody::Bad => ("{".to_owned(), StatusCode::BAD_REQUEST, None),
        };
        let response = send(&workspace, json_request(method, uri, body)).await;
        assert_eq!(response.status(), status, "{label}");

        if let Some(expected_code) = code {
            let json = json_body(response).await;
            assert_eq!(json["error"]["code"], expected_code, "{label}");
            if expected_code == "workspace_file_refused" {
                let message = json["error"]["message"]
                    .as_str()
                    .unwrap_or_else(|| panic!("{label}: envelope missing message"));
                assert!(
                    message.contains("is not a runvil workspace file"),
                    "{label}: {message}"
                );
            }
        }
        let current = json_body(send(&workspace, current_request()).await).await;
        assert_eq!(
            current["path"],
            file_path.to_string_lossy().as_ref(),
            "{label}: backing stands"
        );
        assert_eq!(
            current["grants"],
            serde_json::json!([{ "path": root, "exists": true }]),
            "{label}: grants stand"
        );
        assert_eq!(
            std::fs::read(&taken).expect("placeholder reads"),
            b"already here",
            "{label}: taken placeholder untouched"
        );
        assert!(!missing.exists(), "{label}: missing path stays absent");
    }
}

#[tokio::test]
async fn put_window_state_while_ephemeral_is_a_no_op() {
    let workspace = Workspace::new();

    let response = send(
        &workspace,
        json_request("PUT", "/workspace/file/window-state", window_body(800)),
    )
    .await;

    assert_eq!(
        response.status(),
        StatusCode::OK,
        "an ephemeral save is not a failure"
    );
    let json = json_body(response).await;
    assert_eq!(
        json["saved"], false,
        "the caller is told nothing was written"
    );
    let current = json_body(send(&workspace, current_request()).await).await;
    assert_eq!(current["window_state"], serde_json::Value::Null);
}

#[tokio::test]
async fn put_window_state_on_a_file_backed_workspace_persists() {
    let home = tempfile::TempDir::new().expect("tempdir");
    let file_path = home.path().join("mine.rvwork");
    let workspace = Workspace::new();
    workspace
        .save_as(&file_path)
        .await
        .expect("save as creates");

    let response = send(
        &workspace,
        json_request("PUT", "/workspace/file/window-state", window_body(1111)),
    )
    .await;

    assert_eq!(response.status(), StatusCode::OK);
    let json = json_body(response).await;
    assert_eq!(json["saved"], true);
    let current = json_body(send(&workspace, current_request()).await).await;
    assert_eq!(
        current["window_state"],
        serde_json::json!({
            "width": 1111,
            "height": 700,
            "x": 5,
            "y": 6,
            "maximized": false,
        })
    );
}

#[tokio::test]
async fn duplicate_switches_current_to_the_copy() {
    let home = tempfile::TempDir::new().expect("tempdir");
    let original_path = home.path().join("original.rvwork");
    let copy_path = home.path().join("copy.rvwork");
    let dir = tempfile::TempDir::new().expect("tempdir");
    let workspace = Workspace::new();
    let root = workspace.grant(dir.path()).expect("grant the tempdir");
    workspace
        .save_as(&original_path)
        .await
        .expect("save as creates");

    let response = send(
        &workspace,
        json_request("POST", "/workspace/file/duplicate", path_body(&copy_path)),
    )
    .await;

    assert_eq!(response.status(), StatusCode::OK);
    let json = json_body(response).await;
    assert_eq!(json["path"], copy_path.to_string_lossy().as_ref());
    assert_eq!(
        json["name"], "original",
        "the copy keeps the original's display name"
    );
    assert_eq!(
        json["grants"],
        serde_json::json!([{ "path": root, "exists": true }])
    );
    let current = json_body(send(&workspace, current_request()).await).await;
    assert_eq!(
        current["path"],
        copy_path.to_string_lossy().as_ref(),
        "duplicate switches to the copy"
    );
    workspace.close_backing_for_test().await;
    assert_eq!(
        names_in(home.path()),
        ["copy.rvwork", "original.rvwork"],
        "both files exist and neither left a sidecar once closed"
    );
}
