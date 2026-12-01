//! Tests for the shared state-bucket validator: each refusal, an accepted
//! put, and the cheapest-refusal-first order the route boundary promises.

use super::*;

const KEYS: [&str; 2] = ["alpha", "beta"];
const CAP: usize = 16;

/// Valid put cases: `(label, key, body, expected_compact_text)`.
const ACCEPTED_PUT_CASES: &[(&str, &str, &[u8], &str)] = &[
    ("alpha_object", "alpha", br#"{"n":1}"#, r#"{"n":1}"#),
    (
        "beta_compacted",
        "beta",
        br#"{ "n" : [1, 2] }"#,
        r#"{"n":[1,2]}"#,
    ),
    ("null_value", "alpha", b"null", "null"),
    ("empty_array", "beta", b" [ ] ", "[]"),
    ("string_value", "alpha", br#""ok""#, r#""ok""#),
];

/// Refusal cases: `(label, key, body_or_oversized, expected_tag)` where `None` uses an oversized body.
const REFUSAL_CASES: &[(&str, &str, Option<&[u8]>, &str)] = &[
    ("unknown_key_valid", "gamma", Some(b"{}"), "key"),
    ("unknown_key_beats_bad_json", "gamma", Some(b"{"), "key"),
    ("unknown_key_beats_oversized", "gamma", None, "key"),
    ("oversized_beats_bad_json", "alpha", None, "too_large"),
    ("truncated_json", "alpha", Some(b"{"), "not_json"),
    ("empty_body", "alpha", Some(b""), "not_json"),
];

#[test]
fn valid_keys_caps_and_puts_are_accepted_in_compact_form() {
    assert_eq!(
        resolve_bucket_key("beta", &KEYS).expect("beta allowed"),
        "beta"
    );
    assert!(check_bucket_cap(CAP, CAP).is_ok());

    for &(label, key, body, expected_text) in ACCEPTED_PUT_CASES {
        let put = StateBucketValue::new(key, &KEYS, body)
            .unwrap_or_else(|err| panic!("{label}: rejected: {err:?}"));
        let expected: serde_json::Value = serde_json::from_str(expected_text).expect("valid json");
        assert_eq!(put.key(), key, "{label}: key");
        assert_eq!(put.text(), expected_text, "{label}: text");
        assert_eq!(put.value(), &expected, "{label}: value");
        assert_eq!(put.into_value(), expected, "{label}: into_value");
    }
}

#[test]
fn refusals_follow_cheapest_check_first_order() {
    assert!(
        matches!(resolve_bucket_key("gamma", &KEYS), Err(StateBucketError::Key(ref k)) if k == "gamma")
    );
    assert!(
        matches!(check_bucket_cap(CAP + 1, CAP), Err(StateBucketError::TooLarge { actual, cap }) if actual == CAP + 1 && cap == CAP)
    );

    let oversized = vec![b'x'; STATE_BUCKET_VALUE_CAP + 1];
    for &(label, key, body, expected) in REFUSAL_CASES {
        let err = StateBucketValue::new(key, &KEYS, body.unwrap_or(&oversized))
            .expect_err(&format!("{label}: expected refusal"));
        let matched = match (expected, &err) {
            ("key", StateBucketError::Key(got)) => got == key,
            ("too_large", StateBucketError::TooLarge { .. })
            | ("not_json", StateBucketError::NotJson { .. }) => true,
            _ => false,
        };
        assert!(matched, "{label}: expected {expected}, got {err:?}");
    }
}

#[test]
fn a_body_whose_compact_text_passes_the_cap_is_refused() {
    // `1e15` is four bytes of body but eighteen of compact text (`1000000000000000.0`).
    let body = format!(
        "[{}]",
        vec!["1e15"; STATE_BUCKET_VALUE_CAP / 18 + 1].join(",")
    );
    assert!(body.len() <= STATE_BUCKET_VALUE_CAP, "the body fits");
    assert!(matches!(
        StateBucketValue::new("alpha", &KEYS, body.as_bytes()),
        Err(StateBucketError::TooLarge { actual, cap })
            if actual > STATE_BUCKET_VALUE_CAP && cap == STATE_BUCKET_VALUE_CAP
    ));
}
