//! Wire-shape pins for the agent-session frames and shared SPA fixture parity.

use std::path::Path;

use runvil::ToolId;
use runvil::event::{Event, ReplyOrigin};
use runvil::ids::{ChainId, Provenance, RoundId, TaskId};
use runvil::metrics::{CallMetrics, ClientTiming, LlamaTimings, ToolCallEvent, Usage, VllmMetrics};
use serde_json::{Value, json};
use workshop_protocol::InputResponse;

use super::*;

fn agent_fixture() -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/agent-frames.json");
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("the fixture {} is readable: {error}", path.display()));
    serde_json::from_str(&text).unwrap_or_else(|error| panic!("the fixture is valid JSON: {error}"))
}

fn provenance() -> Provenance {
    Provenance::new(TaskId::from(ChainId::root()), 0)
}

fn task_provenance() -> Provenance {
    Provenance::new(TaskId::from(ChainId::root().child(0)), 0)
}

fn operator_message(text: &str) -> Event {
    Event::InboxMessage {
        section: "chat".to_owned(),
        provenance: provenance(),
        text: text.to_owned(),
    }
}

fn awaiting() -> Event {
    Event::InboxWaiting {
        section: "chat".to_owned(),
        provenance: provenance(),
    }
}

fn run_succeeded() -> Event {
    Event::RunSucceeded {
        section: "chat".to_owned(),
        provenance: provenance(),
    }
}

fn assistant_reply(text: &str, finish_reason: Option<&str>, metrics: Option<CallMetrics>) -> Event {
    Event::AssistantReply {
        section: "chat".to_owned(),
        provenance: provenance(),
        turn: 2,
        round: RoundId::new(1),
        text: text.to_owned(),
        finish_reason: finish_reason.map(str::to_owned),
        model: "llama-3".to_owned(),
        origin: ReplyOrigin::Chat,
        metrics,
    }
}

fn stamped_fixture_event() -> Event {
    assistant_reply(
        "hello",
        Some("stop"),
        Some(
            CallMetrics::new()
                .with_usage(Some(
                    Usage::new(7, 3, 10)
                        .with_cached_tokens(Some(2))
                        .with_reasoning_tokens(Some(1)),
                ))
                .with_llama(Some(
                    LlamaTimings::new(7, 12.5, 560.0, 3, 30.5, 98.5)
                        .with_draft_n(4)
                        .with_draft_n_accepted(2),
                ))
                .with_vllm(Some(
                    VllmMetrics::new()
                        .with_time_to_first_token_ms(Some(8.5))
                        .with_generation_time_ms(Some(22.5))
                        .with_queue_time_ms(Some(1.5))
                        .with_mean_itl_ms(Some(7.5))
                        .with_tokens_per_second(Some(133.5)),
                ))
                .with_client(Some(
                    ClientTiming::new(41.5)
                        .with_ttft_ms(Some(9.5))
                        .with_mean_itl_ms(Some(8.25)),
                )),
        ),
    )
}

fn tool_result(
    tool_call_id: &str,
    alias: &str,
    tool: &str,
    vendor: Option<&str>,
    content: &str,
) -> Event {
    Event::ToolResult {
        section: "chat".to_owned(),
        provenance: provenance(),
        turn: 2,
        tool_call_id: tool_call_id.to_owned(),
        alias: alias.to_owned(),
        tool: ToolId::parse(tool).expect("a valid tool id"),
        vendor: vendor.map(str::to_owned),
        content: content.to_owned(),
        trusted: false,
    }
}

fn wire(frame: &impl Serialize) -> Value {
    serde_json::to_value(frame).expect("the frame serializes")
}

#[test]
fn agent_event_projections_match_wire_contract() {
    let cases: [(&str, u64, Option<u64>, Event, Value); 11] = [
        (
            "user_message_plain",
            3,
            None,
            operator_message("two words"),
            json!({"kind": "user_message", "section": "chat", "turn": 0, "content": "two words"}),
        ),
        (
            "user_message_stamped",
            4,
            Some(1),
            operator_message("hi"),
            json!({"kind": "user_message", "section": "chat", "turn": 0, "content": "hi"}),
        ),
        (
            "awaiting_input",
            0,
            None,
            awaiting(),
            json!({"kind": "awaiting_input", "section": "chat", "turn": 0, "content": ""}),
        ),
        (
            "run_succeeded",
            5,
            None,
            run_succeeded(),
            json!({"kind": "run_ended", "section": "chat", "turn": 0, "content": ""}),
        ),
        (
            "run_failed",
            5,
            None,
            Event::RunFailed {
                section: "chat".to_owned(),
                provenance: provenance(),
            },
            json!({"kind": "run_ended", "section": "chat", "turn": 0, "content": ""}),
        ),
        (
            "assistant_reply_minimal_omits_optional_fields",
            8,
            None,
            assistant_reply("bare", None, None),
            json!({"kind": "agent_message", "section": "chat", "turn": 2, "content": "bare", "model": "llama-3"}),
        ),
        (
            "assistant_reply_finish_reason_without_metrics",
            9,
            Some(4),
            assistant_reply("cut", Some("length"), None),
            json!({"kind": "agent_message", "section": "chat", "turn": 2, "content": "cut", "model": "llama-3", "finish_reason": "length"}),
        ),
        (
            "tool_call_batch",
            0,
            Some(0),
            Event::AssistantToolCalls {
                section: "chat".to_owned(),
                provenance: provenance(),
                turn: 1,
                round: RoundId::new(0),
                model: "llama-3".to_owned(),
                calls: vec![ToolCallEvent::new(
                    "call_1",
                    "read_file",
                    json!({ "path": "notes.txt" }),
                )],
            },
            json!({
                "kind": "tool_call", "section": "chat", "turn": 1, "model": "llama-3",
                "content": r#"[{"id":"call_1","name":"read_file","arguments":{"path":"notes.txt"}}]"#,
            }),
        ),
        (
            "thinking_keeps_model_and_omits_tool_call_id",
            5,
            Some(2),
            Event::Thinking {
                section: "chat".to_owned(),
                provenance: provenance(),
                turn: 2,
                round: RoundId::new(1),
                model: "llama-3".to_owned(),
                text: "weighing the options".to_owned(),
            },
            json!({"kind": "agent_thought", "section": "chat", "turn": 2, "content": "weighing the options", "model": "llama-3"}),
        ),
        (
            "tool_result_keeps_call_id_and_omits_model",
            6,
            None,
            tool_result("call_7", "read_file", "files/read", None, "the file's text"),
            json!({"kind": "tool_call_update", "section": "chat", "turn": 2, "content": "the file's text", "tool_call_id": "call_7"}),
        ),
        (
            "script_tool_result_stays_tool_call_update",
            7,
            None,
            tool_result("", "fetch", "web/fetch", Some("runvil"), "the page"),
            json!({"kind": "tool_call_update", "section": "chat", "turn": 2, "content": "the page", "tool_call_id": ""}),
        ),
    ];

    for (label, index, reply, event, expected_event) in cases {
        let frame = AgentEventFrame::new(index, reply, &event)
            .unwrap_or_else(|| panic!("{label}: event must project onto a wire frame"));
        let mut expected = json!({"type": "agent_event", "index": index, "event": expected_event});
        if let Some(reply_id) = reply {
            expected["reply"] = json!(reply_id);
        }
        assert_eq!(wire(&frame), expected, "{label}");
    }
}

#[test]
fn non_wire_events_do_not_frame() {
    let cases: [(&str, Event); 5] = [
        (
            "task_inbox_message",
            Event::InboxMessage {
                section: "Worker".to_owned(),
                provenance: task_provenance(),
                text: "also cover the tests".to_owned(),
            },
        ),
        (
            "task_inbox_waiting",
            Event::InboxWaiting {
                section: "Worker".to_owned(),
                provenance: task_provenance(),
            },
        ),
        (
            "task_run_succeeded",
            Event::RunSucceeded {
                section: "Worker".to_owned(),
                provenance: task_provenance(),
            },
        ),
        (
            "task_run_failed",
            Event::RunFailed {
                section: "Worker".to_owned(),
                provenance: task_provenance(),
            },
        ),
        (
            "lifecycle_section_started",
            Event::SectionStarted {
                section: "chat".to_owned(),
                provenance: provenance(),
            },
        ),
    ];

    for (label, event) in cases {
        assert!(
            AgentEventFrame::new(0, None, &event).is_none(),
            "{label}: non-wire event must not frame"
        );
    }
}

#[test]
fn each_request_frame_parses_into_its_variant() {
    let cases = [
        (
            "launch",
            json!({"type": "launch", "agent": "chat"}),
            SessionRequest::Launch {
                agent: "chat".to_owned(),
            },
        ),
        (
            "attach",
            json!({"type": "attach", "session": "a1b2"}),
            SessionRequest::Attach {
                session: "a1b2".to_owned(),
            },
        ),
        (
            "resume",
            json!({"type": "resume", "session": "c3d4"}),
            SessionRequest::Resume {
                session: "c3d4".to_owned(),
            },
        ),
        (
            "cancel_bare",
            json!({"type": "cancel"}),
            SessionRequest::Cancel,
        ),
        (
            "cancel_with_id",
            json!({"type": "cancel", "id": 4}),
            SessionRequest::Cancel,
        ),
        ("close", json!({"type": "close"}), SessionRequest::Close),
        (
            "discard",
            json!({"type": "discard", "session": "c3d4"}),
            SessionRequest::Discard {
                session: "c3d4".to_owned(),
            },
        ),
        ("list", json!({"type": "list"}), SessionRequest::List),
    ];
    for (label, frame, expected) in cases {
        assert_eq!(
            SessionRequest::parse(&frame),
            Ok(expected),
            "{label}: {frame}"
        );
    }
}

#[test]
fn malformed_request_frames_are_refused_with_the_socket_messages() {
    const UNKNOWN: &str = "unknown frame type; expected \"launch\", \"attach\", \"resume\", \
                           \"input_response\", \"cancel\", \"close\", \"discard\", or \"list\"";
    const CASES: &[(&str, &str, &str)] = &[
        (
            "launch-missing-agent",
            r#"{"type":"launch"}"#,
            "launch frame without an agent name",
        ),
        (
            "launch-numeric-agent",
            r#"{"type":"launch","agent":7}"#,
            "launch frame without an agent name",
        ),
        (
            "attach-missing-session",
            r#"{"type":"attach"}"#,
            "attach frame without a session id",
        ),
        (
            "attach-null-session",
            r#"{"type":"attach","session":null}"#,
            "attach frame without a session id",
        ),
        (
            "resume-missing-session",
            r#"{"type":"resume"}"#,
            "resume frame without a session id",
        ),
        (
            "discard-numeric-session",
            r#"{"type":"discard","session":7}"#,
            "discard frame without a session id",
        ),
        ("unknown-type", r#"{"type":"mystery"}"#, UNKNOWN),
        ("missing-type", r#"{"agent":"chat"}"#, UNKNOWN),
        ("numeric-type", r#"{"type":7}"#, UNKNOWN),
        ("array-frame", r#"["cancel"]"#, UNKNOWN),
        ("string-frame", r#""cancel""#, UNKNOWN),
    ];
    for &(label, raw, expected) in CASES {
        let frame: Value =
            serde_json::from_str(raw).unwrap_or_else(|e| panic!("{label}: valid JSON: {e}"));
        let Err(refusal) = SessionRequest::parse(&frame) else {
            panic!("{label}: {frame} must be refused");
        };
        assert_eq!(refusal.to_string(), expected, "{label}: {frame}");
    }
}

#[test]
fn the_shared_fixture_pins_exactly_the_agreed_case_list() {
    let fixture = agent_fixture();
    let mut cases: Vec<&str> = fixture
        .as_object()
        .expect("the fixture is one object keyed by case name")
        .keys()
        .map(String::as_str)
        .collect();
    cases.sort_unstable();
    assert_eq!(
        cases,
        [
            "agent_delta_reasoning",
            "agent_delta_text",
            "agent_event_awaiting",
            "agent_event_minimal",
            "agent_event_run_ended",
            "agent_event_stamped",
            "agent_session",
            "agents",
            "attach",
            "cancel",
            "close",
            "discard",
            "discard_refused",
            "discarded",
            "input_response",
            "launch",
            "list",
            "resume",
            "session_ended",
        ],
        "both suites pin exactly the same case list, so a case added on one side fails the other"
    );
}

#[test]
fn server_to_client_agent_frames_match_the_shared_fixture() {
    let fixture = agent_fixture();
    assert_eq!(
        wire(&AgentsFrame::new(
            vec!["chat".to_owned(), "research".to_owned()],
            vec![ResumableConversation::new(
                "c3d4".to_owned(),
                "research".to_owned(),
                "What do the notes say?".to_owned(),
            )],
        )),
        fixture["agents"]
    );
    assert_eq!(
        wire(&AgentSessionFrame::new("a1b2", "chat")),
        fixture["agent_session"]
    );
    let discarded = DiscardedFrame::new("c3d4".to_owned());
    assert_eq!(wire(&discarded), fixture["discarded"]);
    let refused = DiscardRefusedFrame::new(
        "c3d4".to_owned(),
        "the conversation is open in a chat tab; close that tab to delete it".to_owned(),
        false,
    );
    assert_eq!(wire(&refused), fixture["discard_refused"]);
    let ended = SessionEndedFrame::new(
        "c3d4".to_owned(),
        "the run could not be recorded: the run recorder failed: replay diverged at record 7 of \
         run 1"
            .to_owned(),
    );
    assert_eq!(wire(&ended), fixture["session_ended"]);
    assert_eq!(
        wire(&AgentEventFrame::new(3, None, &operator_message("hi"))),
        fixture["agent_event_minimal"]
    );
    assert_eq!(
        wire(&AgentEventFrame::new(2, None, &awaiting())),
        fixture["agent_event_awaiting"]
    );
    assert_eq!(
        wire(&AgentEventFrame::new(5, None, &run_succeeded())),
        fixture["agent_event_run_ended"]
    );
    assert_eq!(
        wire(&AgentEventFrame::new(4, Some(1), &stamped_fixture_event())),
        fixture["agent_event_stamped"],
        "the event serializes in its wire shape, metrics and all"
    );
    assert_eq!(
        wire(&AgentDeltaFrame::new(
            AgentDeltaKind::Text,
            "po".to_owned(),
            2
        )),
        fixture["agent_delta_text"]
    );
    assert_eq!(
        wire(&AgentDeltaFrame::new(
            AgentDeltaKind::Reasoning,
            "hmm".to_owned(),
            2
        )),
        fixture["agent_delta_reasoning"]
    );
}

#[test]
fn client_to_server_agent_frames_match_the_shared_fixture() {
    let fixture = agent_fixture();
    let response: InputResponse = serde_json::from_value(fixture["input_response"].clone())
        .expect("the fixture input_response parses");
    assert_eq!(response.text, "two words");
    assert_eq!(
        SessionRequest::parse(&fixture["launch"]),
        Ok(SessionRequest::Launch {
            agent: "chat".to_owned()
        })
    );
    assert_eq!(
        SessionRequest::parse(&fixture["attach"]),
        Ok(SessionRequest::Attach {
            session: "a1b2".to_owned()
        })
    );
    assert_eq!(
        SessionRequest::parse(&fixture["resume"]),
        Ok(SessionRequest::Resume {
            session: "c3d4".to_owned()
        })
    );
    assert_eq!(
        SessionRequest::parse(&fixture["cancel"]),
        Ok(SessionRequest::Cancel)
    );
    assert_eq!(
        SessionRequest::parse(&fixture["close"]),
        Ok(SessionRequest::Close)
    );
    assert_eq!(
        SessionRequest::parse(&fixture["discard"]),
        Ok(SessionRequest::Discard {
            session: "c3d4".to_owned()
        })
    );
    assert_eq!(
        SessionRequest::parse(&fixture["list"]),
        Ok(SessionRequest::List)
    );
}
