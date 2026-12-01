//! Progress-subscription tests: SSE framing, chunk boundaries, malformed
//! events, mid-stream read failures, oversized blocks, and non-success status.

use axum::Router;
use axum::response::IntoResponse;
use axum::routing::get;
use futures_util::StreamExt as _;

use super::*;
use crate::progress::Progress;

fn snapshot_json(busy: bool, text: &str) -> String {
    serde_json::json!({"busy": busy, "text": text}).to_string()
}

fn decoded(item: &Result<Progress, GatewayError>) -> (bool, String) {
    let snapshot = item.as_ref().expect("every item decodes");
    (snapshot.busy, snapshot.text.clone())
}

fn mock_progress_chunks(chunks: Vec<String>) -> Router {
    Router::new().route(
        "/admin/progress",
        get(move |headers: axum::http::HeaderMap| {
            let chunks: Vec<Result<String, std::convert::Infallible>> =
                chunks.iter().cloned().map(Ok).collect();
            async move {
                let auth = headers
                    .get(axum::http::header::AUTHORIZATION)
                    .and_then(|value| value.to_str().ok());
                if auth != Some("Bearer tok") {
                    return (axum::http::StatusCode::UNAUTHORIZED, "bad token").into_response();
                }
                (
                    [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                    axum::body::Body::from_stream(futures_util::stream::iter(chunks)),
                )
                    .into_response()
            }
        }),
    )
}

async fn collect_events(app: Router) -> Vec<Result<Progress, GatewayError>> {
    let base_url = serve(app).await;
    GatewayClient::new(&base_url, "tok")
        .expect("client builds")
        .subscribe_progress()
        .await
        .expect("stream subscribes")
        .collect()
        .await
}

#[tokio::test]
async fn subscribe_progress_decodes_sse_framing_and_chunk_boundaries() {
    type Case = (&'static str, Vec<String>, &'static [(bool, &'static str)]);

    let begun = snapshot_json(true, "Loading profile");
    let finished = snapshot_json(false, "");
    let split_wire = format!("data: {begun}\n\n");
    let (split_head, split_tail) = split_wire.split_at(split_wire.len() / 2);
    let byte_wire = format!("data: {begun}\r\n\r\n");

    let cases: [Case; 13] = [
        (
            "lf blocks with heartbeat comments",
            vec![format!(
                ": heartbeat\n\ndata: {}\n\ndata: {}\n\n: heartbeat\n\ndata: {finished}\n\n",
                snapshot_json(true, "Downloading qwen3-8b.gguf"),
                snapshot_json(true, "Downloading qwen3-8b.gguf 45%"),
            )],
            &[
                (true, "Downloading qwen3-8b.gguf"),
                (true, "Downloading qwen3-8b.gguf 45%"),
                (false, ""),
            ],
        ),
        (
            "crlf blocks",
            vec![format!("data: {begun}\r\n\r\ndata: {finished}\r\n\r\n")],
            &[(true, "Loading profile"), (false, "")],
        ),
        (
            "bare cr blocks with comment",
            vec![format!(
                "data: {begun}\r\r: heartbeat\rdata: {finished}\r\r"
            )],
            &[(true, "Loading profile"), (false, "")],
        ),
        (
            "mixed terminators",
            vec![format!(
                "data: {}\n\r\ndata: {}\r\n\n: heartbeat\rdata: {}\r\n\rdata: {finished}\n\r",
                snapshot_json(true, "Downloading"),
                snapshot_json(true, "Loading"),
                snapshot_json(true, "Warming"),
            )],
            &[
                (true, "Downloading"),
                (true, "Loading"),
                (true, "Warming"),
                (false, ""),
            ],
        ),
        (
            "split across two chunks",
            vec![split_head.to_owned(), split_tail.to_owned()],
            &[(true, "Loading profile")],
        ),
        (
            "orphaned lf of split crlf",
            vec![
                format!("data: {begun}\r\n\r"),
                format!("\ndata: {finished}\r\n\r\n"),
            ],
            &[(true, "Loading profile"), (false, "")],
        ),
        (
            "single-byte chunks",
            byte_wire.bytes().map(|b| (b as char).to_string()).collect(),
            &[(true, "Loading profile")],
        ),
        (
            "incomplete trailing block discarded",
            vec![format!("data: {begun}\n\ndata: {finished}")],
            &[(true, "Loading profile")],
        ),
        (
            "data without leading space",
            vec![format!("data:{begun}\n\n")],
            &[(true, "Loading profile")],
        ),
        (
            "multiline data joined with newline",
            vec!["data: {\"busy\":true,\ndata: \"text\":\"Split\"}\n\n".to_owned()],
            &[(true, "Split")],
        ),
        (
            "non-data fields ignored",
            vec![format!(
                "event: progress\nid: 7\nretry: 1000\ndata: {begun}\n\n"
            )],
            &[(true, "Loading profile")],
        ),
        ("empty stream", vec![String::new()], &[]),
        (
            "comments and blanks only",
            vec![": ping\n\n\n: pong\r\n\r\n".to_owned()],
            &[],
        ),
    ];

    for (label, chunks, expected) in cases {
        let events = collect_events(mock_progress_chunks(chunks)).await;
        let actual: Vec<(bool, String)> = events.iter().map(decoded).collect();
        let expected: Vec<(bool, String)> = expected
            .iter()
            .map(|&(busy, text)| (busy, text.to_owned()))
            .collect();
        assert_eq!(actual, expected, "{label}");
    }
}

#[tokio::test]
async fn subscribe_progress_classifies_a_non_success_status() {
    let base_url = serve(mock_progress_chunks(vec![String::new()])).await;
    let client = GatewayClient::new(&base_url, "wrong-token").expect("client builds");

    let Err(GatewayError::Status { status, body }) = client.subscribe_progress().await else {
        panic!("expected 401 Status error");
    };
    assert_eq!(status.as_u16(), 401);
    assert_eq!(body, "bad token");
}

#[tokio::test]
async fn subscribe_progress_yields_one_error_per_bad_event_and_continues() {
    let begun = snapshot_json(true, "Loading profile");
    let finished = snapshot_json(false, "");
    let body = format!("data: {begun}\n\ndata: {{not json\n\ndata: {finished}\n\n");

    let events = collect_events(mock_progress_chunks(vec![body])).await;
    assert_eq!(events.len(), 3);
    assert!(events[0].is_ok());
    assert!(matches!(events[1], Err(GatewayError::Malformed { .. })));
    assert!(events[2].is_ok());
}

#[tokio::test]
async fn subscribe_progress_yields_one_error_on_a_mid_stream_read_failure_then_ends() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let begun = snapshot_json(true, "Loading profile");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        if let Ok((mut sock, _)) = listener.accept().await {
            let mut buf = [0_u8; 1024];
            let _ = sock.read(&mut buf).await;
            let header = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: 1000000\r\n\r\n";
            let _ = sock.write_all(header.as_bytes()).await;
            let _ = sock
                .write_all(format!("data: {begun}\n\n").as_bytes())
                .await;
        }
    });
    let events: Vec<_> = GatewayClient::new(&format!("http://{addr}"), "tok")
        .expect("client builds")
        .subscribe_progress()
        .await
        .expect("stream subscribes")
        .collect()
        .await;

    assert_eq!(events.len(), 2);
    assert!(events[0].is_ok());
    assert!(matches!(events[1], Err(GatewayError::ReadBody(_))));
}

#[tokio::test]
async fn subscribe_progress_bounds_an_event_block_that_never_terminates() {
    let events = collect_events(mock_progress_chunks(vec!["x".repeat(MAX_EVENT_BLOCK + 1)])).await;

    assert_eq!(events.len(), 1);
    let error = events[0].as_ref().expect_err("oversized block refused");
    assert!(matches!(error, GatewayError::Malformed { .. }));
    assert!(error.to_string().contains("exceeds"));
}
