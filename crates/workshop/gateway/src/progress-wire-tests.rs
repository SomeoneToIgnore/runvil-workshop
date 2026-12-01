//! The progress wire contract, pinned by golden JSON.

use super::*;

#[test]
fn progress_wire_json_decodes_valid_documents_and_rejects_malformed_ones() {
    const VALID: &[(&str, &str, bool, &str)] = &[
        (
            "canonical busy document",
            r#"{"busy":true,"text":"Downloading qwen3-8b.gguf 45%"}"#,
            true,
            "Downloading qwen3-8b.gguf 45%",
        ),
        ("idle document", r#"{"busy":false,"text":""}"#, false, ""),
        (
            "tolerates unknown scalar field",
            r#"{"busy":true,"text":"Loading","fraction":0.45}"#,
            true,
            "Loading",
        ),
        (
            "tolerates unknown nested field",
            r#"{"busy":false,"text":"","extra":{"nested":[1,2]}}"#,
            false,
            "",
        ),
    ];
    const INVALID: &[(&str, &str)] = &[
        ("missing text field", r#"{"busy":true}"#),
        ("missing busy field", r#"{"text":"Loading"}"#),
        ("empty object", "{}"),
        ("busy is string", r#"{"busy":"yes","text":""}"#),
        ("text is number", r#"{"busy":false,"text":7}"#),
        ("null text", r#"{"busy":false,"text":null}"#),
    ];

    for &(label, document, busy, text) in VALID {
        let snapshot: Progress = serde_json::from_str(document)
            .unwrap_or_else(|error| panic!("{label}: expected valid JSON: {error}"));
        assert_eq!(
            snapshot,
            Progress {
                busy,
                text: text.to_owned(),
            },
            "{label}"
        );
    }

    for &(label, document) in INVALID {
        let decoded = serde_json::from_str::<Progress>(document);
        assert!(
            decoded.is_err(),
            "{label}: must fail to decode: {decoded:?}"
        );
    }
}
