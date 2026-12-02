//! Tests for the `POST /prompts/contract` route: the wire contract the
//! Run window renders, and the `422` parse-failure envelope and its
//! message.

use std::num::NonZeroU32;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use runvil::{Error, ErrorCode, SourceLoc};
use tower::ServiceExt as _;

use crate::app::router;
use crate::app::test_helpers::{body_bytes, state_for};
use crate::error::AppError;

/// Posts `body` to `/prompts/contract` on the assembled server router and
/// returns the status with the decoded JSON body.
async fn post_contract(body: serde_json::Value) -> (StatusCode, serde_json::Value) {
    let (state, _state_dir) = state_for("http://127.0.0.1:1");
    let request = Request::builder()
        .method("POST")
        .uri("/prompts/contract")
        .header(axum::http::header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .expect("static request parts are valid");
    let response = router(state)
        .oneshot(request)
        .await
        .expect("the router is infallible");
    let status = response.status();
    let bytes = body_bytes(response).await;
    let json = serde_json::from_slice(&bytes).expect("the body is JSON");
    (status, json)
}

/// A prompt exercising every frontmatter key in the contract.
const FULL_PROMPT: &str = r"---
name: full
description: does everything
runvil: 0
max_tool_iterations: 5
uses:
  - web
  - fs
  - acme/poop
args:
  type: object
  properties:
    topic:
      type: string
      description: the topic
    count:
      type: integer
      default: 3
  required:
    - topic
models:
  strong:
    min_context: 200000
    thinking: true
  fast: {}
---

## Only

Body text.
";

#[tokio::test]
async fn a_full_frontmatter_prompt_answers_every_contract_section() {
    let body = serde_json::json!({ "name": "full", "text": FULL_PROMPT });
    let (status, json) = post_contract(body).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json["name"], "full");
    assert_eq!(json["description"], "does everything");
    assert_eq!(json["runvil"], 0);
    assert_eq!(json["max_tool_iterations"], 5);
    // Packs keep declaration order, each sent by its Pack id alone; the
    // map-backed sections are sorted by name or label.
    assert_eq!(
        json["uses"],
        serde_json::json!([
            { "id": "web" },
            { "id": "fs" },
            { "id": "poop" },
        ])
    );
    // The declaration is sent as JSON Schema under `input_schema`: every
    // object node writes `additionalProperties`, and `required` lists the
    // fields a caller must send.
    assert_eq!(
        json["input_schema"],
        serde_json::json!({
            "type": "object",
            "properties": {
                "count": { "type": "integer", "default": 3 },
                "topic": { "type": "string", "description": "the topic" },
            },
            "required": ["topic"],
            "additionalProperties": false,
        })
    );
    assert_eq!(
        json["models"],
        serde_json::json!([
            { "label": "strong", "min_context": 200_000, "thinking": true },
            { "label": "fast", "min_context": null, "thinking": null },
        ])
    );
}

#[tokio::test]
async fn a_broken_yaml_key_answers_parse_frontmatter_with_the_line() {
    let text = "---\nname: [unclosed\ndescription: x\n---\n\n## S\n\np\n";
    let body = serde_json::json!({ "name": "broken", "text": text });
    let (status, json) = post_contract(body).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(json["error"]["code"], "parse_frontmatter");
    let message = json["error"]["message"].as_str().expect("a message");
    assert!(
        message.starts_with("line 2: "),
        "the YAML failure line is prefixed: {message}"
    );
}

#[test]
fn an_internal_parse_failure_names_no_prompt_line() {
    // An internal failure's location is a Rust line, never a prompt line.
    let internal = ErrorCode::Internal;
    let mut error = Error::new(
        internal,
        "internal invariant violated: a test fault",
        internal.prose(),
    );
    error.at = NonZeroU32::new(9).map(|line| SourceLoc::line("crates/x/src/lib.rs", line));
    let AppError::PromptParse { message, code } = AppError::prompt_parse(&error) else {
        panic!("a parse failure answers as a prompt-parse wire error");
    };
    assert_eq!(code, "parse_internal");
    assert_eq!(message, "internal invariant violated: a test fault");
}

#[tokio::test]
async fn a_prompt_without_args_yields_the_default_declaration() {
    let text = "---\nname: plain\ndescription: no args\n---\n\n## S\n\np\n";
    let body = serde_json::json!({ "name": "plain", "text": text });
    let (status, json) = post_contract(body).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        json["input_schema"],
        serde_json::json!({
            "type": "object",
            "properties": {
                "text": { "type": "string", "description": "Freeform text for this prompt" },
            },
            "additionalProperties": false,
        })
    );
    assert_eq!(
        json["models"],
        serde_json::json!([]),
        "a prompt with no models key declares no role requirements"
    );
}

#[tokio::test]
async fn a_prompt_that_lists_prompts_answers_its_own_contract() {
    let text = "---\nname: lists\ndescription: runs another prompt\n\
        prompts:\n  - review.md\n  - summarize.md\n---\n\n## S\n\n\
        ```lua\nreturn execute('review.md', {})\n```\n";
    let body = serde_json::json!({ "name": "lists.md", "text": text });
    let (status, json) = post_contract(body).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "the listed prompts are not at hand, and the parse still succeeds: {json}"
    );
    assert_eq!(json["name"], "lists");
    assert_eq!(json["description"], "runs another prompt");
}

#[tokio::test]
async fn a_lua_error_answers_parse_lua() {
    let text = "---\nname: badlua\ndescription: bad lua\n---\n\n## S\n\n```lua\nreturn (\n```\n";
    let body = serde_json::json!({ "name": "badlua", "text": text });
    let (status, json) = post_contract(body).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(json["error"]["code"], "parse_lua");
}

#[tokio::test]
async fn the_contract_has_no_tools_section() {
    let body = serde_json::json!({ "name": "full", "text": FULL_PROMPT });
    let (status, json) = post_contract(body).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        json.get("tools").is_none(),
        "the contract carries no tools key: {json}"
    );
}

#[tokio::test]
async fn the_dto_serializes_absent_declarations_as_nulls() {
    let text = "---\nname: nulls\ndescription: absent keys\n---\n\n## S\n\np\n";
    let body = serde_json::json!({ "name": "nulls", "text": text });
    let (status, json) = post_contract(body).await;
    assert_eq!(status, StatusCode::OK);
    // Absent declarations serialize as explicit nulls, not missing keys.
    assert!(json["max_tool_iterations"].is_null());
    assert!(json["runvil"].is_null());
    // Optional ToolInfo fields that the prompt leaves out are omitted.
    for omitted in [
        "title",
        "read_only_hint",
        "destructive_hint",
        "idempotent_hint",
        "open_world_hint",
    ] {
        assert!(
            json.get(omitted).is_none(),
            "an unset {omitted} is omitted from the flattened ToolInfo: {json}"
        );
    }
}

#[tokio::test]
async fn title_and_annotations_flatten_onto_the_contract_through_tool_info() {
    let text = r"---
name: annotated
title: Paper Screener
description: screens a submission
annotations:
  readOnlyHint: true
  destructiveHint: false
  idempotentHint: true
  openWorldHint: false
---

## S

p
";
    let body = serde_json::json!({ "name": "annotated", "text": text });
    let (status, json) = post_contract(body).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json["name"], "annotated");
    assert_eq!(json["title"], "Paper Screener");
    assert_eq!(json["description"], "screens a submission");
    assert_eq!(json["read_only_hint"], true);
    assert_eq!(json["destructive_hint"], false);
    assert_eq!(json["idempotent_hint"], true);
    assert_eq!(json["open_world_hint"], false);
}
