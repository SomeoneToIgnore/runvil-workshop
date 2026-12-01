//! The `/workspace/file/state` routes over HTTP: three nulls before any
//! put, a put-then-get round trip per key that also survives closing and
//! reopening the file, the three refusals (unknown key, over-cap body,
//! non-JSON body) each answering the envelope and leaving the state
//! untouched, and the ephemeral put that says `saved: false`.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use workshop_support::STATE_BUCKET_VALUE_CAP;

use crate::test_support::{json_body, json_request, sample_values, send};
use crate::workspace::Workspace;

/// Builds a `GET /workspace/file/state` request.
fn get_request() -> Request<Body> {
    Request::builder()
        .uri("/workspace/file/state")
        .body(Body::empty())
        .expect("static request parts are valid")
}

/// Builds a `PUT /workspace/file/state/{key}` request with a raw body.
fn put_request(key: &str, body: impl Into<Body>) -> Request<Body> {
    json_request("PUT", &format!("/workspace/file/state/{key}"), body)
}

/// The GET body of `workspace` as it stands.
async fn state_of(workspace: &Workspace) -> serde_json::Value {
    let response = send(workspace, get_request()).await;
    assert_eq!(response.status(), StatusCode::OK);
    json_body(response).await
}

/// What every key reads as before any put.
fn all_null() -> serde_json::Value {
    serde_json::json!({ "layout": null, "tree": null, "closed_editors": null })
}

/// A workspace backed by a fresh file under `home`.
async fn file_backed(home: &tempfile::TempDir) -> (Workspace, std::path::PathBuf) {
    let path = home.path().join("mine.rvwork");
    let workspace = Workspace::new();
    workspace.save_as(&path).await.expect("save as creates");
    (workspace, path)
}

#[derive(Clone, Copy)]
enum RefusalKind {
    Key,
    TooLarge,
    NotJson,
}

struct Case(
    &'static str,
    &'static str,
    Option<&'static [u8]>,
    RefusalKind,
);

const STATE_REFUSALS: &[Case] = &[
    Case("unknown_key", "scroll", Some(b"{}"), RefusalKind::Key),
    Case(
        "unknown_key_wrong_case",
        "Layout",
        Some(b"{}"),
        RefusalKind::Key,
    ),
    Case(
        "unknown_key_beats_bad_json",
        "scroll",
        Some(b"{"),
        RefusalKind::Key,
    ),
    Case(
        "unknown_key_beats_over_cap",
        "scroll",
        None,
        RefusalKind::Key,
    ),
    Case("over_cap_body", "layout", None, RefusalKind::TooLarge),
    Case("truncated_json", "layout", Some(b"{"), RefusalKind::NotJson),
    Case("empty_body", "layout", Some(b""), RefusalKind::NotJson),
    Case(
        "plain_text_body",
        "layout",
        Some(b"not json at all"),
        RefusalKind::NotJson,
    ),
    Case(
        "trailing_garbage_json",
        "tree",
        Some(b"{} extra"),
        RefusalKind::NotJson,
    ),
    Case(
        "non_utf8_body",
        "layout",
        Some(&[0xff, 0xfe, b'"']),
        RefusalKind::NotJson,
    ),
];

#[tokio::test]
async fn get_with_no_file_returns_three_nulls() {
    let workspace = Workspace::new();

    assert_eq!(
        state_of(&workspace).await,
        all_null(),
        "every allow-listed key is present and null while ephemeral"
    );
}

#[tokio::test]
async fn put_then_get_round_trips_each_key_and_survives_reopen() {
    let home = tempfile::TempDir::new().expect("tempdir");
    let (workspace, path) = file_backed(&home).await;
    assert_eq!(state_of(&workspace).await, all_null());

    for (key, value) in sample_values() {
        let response = send(&workspace, put_request(key, value.to_string())).await;
        assert_eq!(response.status(), StatusCode::OK, "for {key}");
        assert_eq!(
            json_body(response).await,
            serde_json::json!({ "saved": true })
        );
        assert_eq!(
            state_of(&workspace).await[key],
            value,
            "{key} reads back exactly as put"
        );
    }
    let expected: serde_json::Value = sample_values()
        .into_iter()
        .map(|(key, value)| (key.to_owned(), value))
        .collect::<serde_json::Map<_, _>>()
        .into();
    assert_eq!(state_of(&workspace).await, expected);
    workspace.close_backing_for_test().await;

    let reopened = Workspace::new();
    reopened.open_file(&path).await.expect("the file reopens");
    assert_eq!(
        state_of(&reopened).await,
        expected,
        "the route wrote through to the file, not only to memory"
    );
}

#[tokio::test]
async fn a_put_replaces_the_earlier_value() {
    let home = tempfile::TempDir::new().expect("tempdir");
    let (workspace, _path) = file_backed(&home).await;
    let first = send(
        &workspace,
        put_request("tree", r#"{"expanded":["C:\\one"]}"#),
    )
    .await;
    assert_eq!(first.status(), StatusCode::OK, "the first put must land");
    assert_eq!(json_body(first).await, serde_json::json!({ "saved": true }));
    assert_eq!(
        state_of(&workspace).await["tree"],
        serde_json::json!({ "expanded": ["C:\\one"] }),
        "the value being replaced was actually stored"
    );

    let response = send(&workspace, put_request("tree", r#"{"expanded":[]}"#)).await;

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        state_of(&workspace).await["tree"],
        serde_json::json!({ "expanded": [] })
    );
}

#[tokio::test]
async fn refused_puts_return_error_envelopes_and_leave_state_unchanged() {
    let home = tempfile::TempDir::new().expect("tempdir");
    let (backed, _path) = file_backed(&home).await;
    let ephemeral = Workspace::new();
    let over_cap = format!("\"{}\"", "x".repeat(STATE_BUCKET_VALUE_CAP - 1));
    assert_eq!(over_cap.len(), STATE_BUCKET_VALUE_CAP + 1);

    for (mode, workspace) in [("file_backed", &backed), ("ephemeral", &ephemeral)] {
        for &Case(label, key, raw, kind) in STATE_REFUSALS {
            let (status, code) = match kind {
                RefusalKind::Key => (StatusCode::BAD_REQUEST, "ui_state_key"),
                RefusalKind::TooLarge => (StatusCode::PAYLOAD_TOO_LARGE, "ui_state_too_large"),
                RefusalKind::NotJson => (StatusCode::BAD_REQUEST, "ui_state_not_json"),
            };
            let row = format!("{mode}/{label}");
            let body = raw.map_or_else(|| Body::from(over_cap.clone()), Body::from);
            let response = send(workspace, put_request(key, body)).await;
            assert_eq!(response.status(), status, "{row}");

            let json = json_body(response).await;
            assert_eq!(json["error"]["code"], code, "{row}");
            let message = json["error"]["message"]
                .as_str()
                .unwrap_or_else(|| panic!("{row}: envelope missing message"));
            match kind {
                RefusalKind::Key => assert!(
                    message.contains("layout, tree, closed_editors"),
                    "{row}: {message}"
                ),
                RefusalKind::TooLarge => assert!(
                    message.contains(&format!("{} bytes", STATE_BUCKET_VALUE_CAP + 1))
                        && message.contains(&format!("{STATE_BUCKET_VALUE_CAP} bytes")),
                    "{row}: {message}"
                ),
                RefusalKind::NotJson => {}
            }
            assert_eq!(state_of(workspace).await, all_null(), "{row}");
        }
    }
}

#[tokio::test]
async fn a_body_exactly_at_the_cap_is_accepted() {
    let home = tempfile::TempDir::new().expect("tempdir");
    let (workspace, _path) = file_backed(&home).await;
    let body = format!("\"{}\"", "x".repeat(STATE_BUCKET_VALUE_CAP - 2));
    assert_eq!(body.len(), STATE_BUCKET_VALUE_CAP);

    let response = send(&workspace, put_request("layout", body)).await;

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        state_of(&workspace).await["layout"],
        serde_json::Value::String("x".repeat(STATE_BUCKET_VALUE_CAP - 2))
    );
}

#[tokio::test]
async fn put_while_ephemeral_answers_saved_false_and_keeps_nothing() {
    let workspace = Workspace::new();

    let response = send(&workspace, put_request("layout", r#"{"version":3}"#)).await;

    assert_eq!(
        response.status(),
        StatusCode::OK,
        "an ephemeral put is not a failure"
    );
    assert_eq!(
        json_body(response).await,
        serde_json::json!({ "saved": false }),
        "the caller is told nothing was written"
    );
    assert_eq!(state_of(&workspace).await, all_null());
}
