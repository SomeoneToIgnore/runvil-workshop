//! Non-baseline wire-shape pins and inbound parse refusals. Baseline
//! frame shapes are pinned against `tests/fixtures/workshop-frames.json`
//! in `workshop_frames.rs`.

use workshop_protocol::{
    Activity, ErrorEnvelope, ErrorFrame, InputResponse, SelectModelFrame, Severity,
    StatusBarUpdate, SwitchProfileFrame, WorkbenchSnapshot,
};

/// Non-baseline `StatusBarUpdate` variants.
const STATUS_VARIANT_CASES: &[(&str, bool, Severity, Activity, &str, &str)] = {
    use Activity as A;
    use Severity as S;
    &[
        (
            "err_think",
            true,
            S::Error,
            A::Thinking,
            "error",
            "thinking",
        ),
        (
            "dbg_gen",
            false,
            S::Debug,
            A::Generating,
            "debug",
            "generating",
        ),
        ("info_think", true, S::Info, A::Thinking, "info", "thinking"),
        (
            "err_gen",
            false,
            S::Error,
            A::Generating,
            "error",
            "generating",
        ),
        ("dbg_busy", true, S::Debug, A::General, "debug", "general"),
    ]
};

/// Malformed inbound payloads: `(label, frame_kind, raw_json)`.
const INBOUND_REFUSAL_CASES: &[(&str, &str, &str)] = &[
    ("input_no_text", "input", r#"{"type":"input_response"}"#),
    (
        "input_int_text",
        "input",
        r#"{"type":"input_response","text":42}"#,
    ),
    ("switch_no_name", "switch", r#"{"type":"switch_profile"}"#),
    (
        "switch_int_name",
        "switch",
        r#"{"type":"switch_profile","name":7}"#,
    ),
    ("select_no_model", "select", r#"{"type":"select_model"}"#),
    (
        "select_null",
        "select",
        r#"{"type":"select_model","model":null}"#,
    ),
    (
        "select_int",
        "select",
        r#"{"type":"select_model","model":7}"#,
    ),
];

#[test]
fn status_frame_variants_serialize_busy_severity_and_activity() {
    for &(label, busy, severity, activity, wire_severity, wire_activity) in STATUS_VARIANT_CASES {
        let update = StatusBarUpdate {
            label: label.to_string(),
            description: String::new(),
            busy,
            severity,
            activity,
        };
        let frame = serde_json::to_value(update.frame()).expect("status frame serializes");
        assert_eq!(frame["busy"], serde_json::json!(busy), "{label}: busy");
        assert!(frame.get("progress").is_none(), "{label}: no progress");
        assert_eq!(frame["severity"], wire_severity, "{label}: severity");
        assert_eq!(frame["activity"], wire_activity, "{label}: activity");
    }
}

#[test]
fn workbench_in_flight_switches_preserve_target_and_flag() {
    for (label, switching) in [
        ("to_no_profile", None),
        ("to_named_profile", Some("coding")),
    ] {
        let snapshot = WorkbenchSnapshot {
            profiles: vec!["main".to_string()],
            active: Some("main".to_string()),
            switching: switching.map(str::to_string),
            switch_in_flight: true,
            selected_model: Some("claude-sonnet-4-6".to_string()),
            chat_ready: false,
        };
        let frame = serde_json::to_value(snapshot.frame()).expect("workbench frame serializes");
        assert_eq!(
            frame["switching"],
            switching.map_or(serde_json::Value::Null, serde_json::Value::from),
            "{label}: switching"
        );
        assert_eq!(frame["switch_in_flight"], true, "{label}: switch_in_flight");
        assert_eq!(frame["chat_ready"], false, "{label}: chat_ready");
    }
}

#[test]
fn inbound_frames_accept_valid_variants_and_refuse_malformed_payloads() {
    let gnarly = "line1\r\nline2 \"quoted\" {\"text\":\"decoy\"} \\slash 🦀";
    let response: InputResponse =
        serde_json::from_value(serde_json::json!({"type": "input_response", "text": gnarly}))
            .expect("input_response parses");
    assert_eq!(response.text, gnarly);

    let named: SwitchProfileFrame = serde_json::from_value(
        serde_json::json!({"type": "switch_profile", "name": "beta", "id": 4}),
    )
    .expect("named switch_profile parses");
    assert_eq!(named.name.as_deref(), Some("beta"));

    let none: SwitchProfileFrame =
        serde_json::from_value(serde_json::json!({"type": "switch_profile", "name": null}))
            .expect("null selects no profile");
    assert_eq!(none.name, None);

    for &(label, kind, raw) in INBOUND_REFUSAL_CASES {
        let refused = match kind {
            "input" => serde_json::from_str::<InputResponse>(raw).is_err(),
            "switch" => serde_json::from_str::<SwitchProfileFrame>(raw).is_err(),
            "select" => serde_json::from_str::<SelectModelFrame>(raw).is_err(),
            _ => unreachable!("unknown kind {kind}"),
        };
        assert!(refused, "{label}: malformed payload must be refused");
    }
}

#[test]
fn error_frame_omits_absent_id_and_error_envelope_wraps_message_and_code() {
    let untagged = serde_json::to_value(ErrorFrame::new("Gateway unreachable".to_string(), None))
        .expect("untagged error frame serializes");
    assert_eq!(
        untagged,
        serde_json::json!({"type": "error", "message": "Gateway unreachable"})
    );

    let id = serde_json::json!(7);
    let tagged = serde_json::to_value(ErrorFrame::new(
        "Gateway unreachable".to_string(),
        Some(&id),
    ))
    .expect("tagged error frame serializes");
    assert_eq!(
        tagged,
        serde_json::json!({"type": "error", "message": "Gateway unreachable", "id": 7})
    );

    let envelope = ErrorEnvelope::new("file cannot be read", "read_file");
    assert_eq!(
        serde_json::to_value(&envelope).expect("envelope serializes"),
        serde_json::json!({"error": {"message": "file cannot be read", "code": "read_file"}})
    );
}
