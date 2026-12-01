//! Payload fidelity: a stored payload reads back as the identical value.

use runvil::event::{Event, ReplyOrigin};
use runvil::ids::{Provenance, RoundId, TaskId};
use runvil::metrics::{CallMetrics, ClientTiming, LlamaTimings, Usage, VllmMetrics};
use serde_json::{Map, Value, json};
use workshop_run_log::{RecordKind, RunLog};

use crate::support::{AGENT, ALL, meta, record_with};

/// A double whose shortest decimal text a plain parser reads back as `3.9078`.
const AWKWARD: f64 = 3.907_800_000_000_000_4;

fn assistant_reply_payload() -> Value {
    let provenance = Provenance::new("0".parse::<TaskId>().unwrap_or_else(|_| unreachable!()), 0);
    let event = Event::AssistantReply {
        section: "chat".to_owned(),
        provenance,
        turn: 2,
        round: RoundId::new(1),
        text: "hello".to_owned(),
        finish_reason: Some("stop".to_owned()),
        model: "llama-3".to_owned(),
        origin: ReplyOrigin::Chat,
        metrics: Some(
            CallMetrics::new()
                .with_usage(Some(
                    Usage::new(7, 3, 10)
                        .with_cached_tokens(Some(2))
                        .with_reasoning_tokens(Some(1)),
                ))
                .with_llama(Some(
                    LlamaTimings::new(7, AWKWARD, 560.0, 3, 30.5, 98.5)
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
                    ClientTiming::new(0.1 + 0.2)
                        .with_ttft_ms(Some(AWKWARD))
                        .with_mean_itl_ms(Some(8.25)),
                )),
        ),
    };
    serde_json::to_value(&event).unwrap_or_else(|_| unreachable!())
}

#[tokio::test]
async fn payloads_round_trip_with_exact_values_and_canonical_text() {
    // Deliberately unsorted insertion order: `Value` is a `BTreeMap`, so canonical
    // key order must survive serialization and read-back.
    let inner = Map::from_iter([
        ("zulu".to_owned(), json!(1)),
        ("alpha".to_owned(), json!({ "yankee": 2, "bravo": 3 })),
        ("mike".to_owned(), json!([{ "delta": 4, "charlie": 5 }])),
    ]);
    let nested_object = Value::Object(Map::from_iter([
        ("second".to_owned(), Value::Object(inner)),
        ("first".to_owned(), json!(true)),
    ]));

    let cases: [(&str, Value, Option<&str>); 6] = [
        (
            "awkward_floats",
            json!({ "sum": 0.1 + 0.2, "noise": AWKWARD, "tiny": 1e-7, "huge": 1e21, "max": f64::MAX, "negative_zero": -0.0 }),
            None,
        ),
        (
            "nested_objects_canonical_key_order",
            nested_object,
            Some(
                r#"{"first":true,"second":{"alpha":{"bravo":3,"yankee":2},"mike":[{"charlie":5,"delta":4}],"zulu":1}}"#,
            ),
        ),
        (
            "arrays_of_mixed_numbers",
            json!({ "mixed": [0, -1, 1.5, 0.1 + 0.2, AWKWARD, 1e21, i64::MIN, u64::MAX], "nested": [[1.25, 2], [3.5]] }),
            None,
        ),
        (
            "assistant_reply_with_metrics",
            assistant_reply_payload(),
            None,
        ),
        (
            "empty_containers_and_scalars",
            json!({ "obj": {}, "arr": [], "str": "", "null": null, "bools": [false, true], "nested": [{}, [], ""] }),
            None,
        ),
        (
            "unicode_and_escapes",
            json!({ "cjk": "日本語テスト", "emoji": "🦀🚀", "escapes": "a\nb\tc\"d\\e\u{0000}", "clé": "café" }),
            None,
        ),
    ];

    let mut log = RunLog::in_memory().await.unwrap();
    for (label, payload, expected_json) in cases {
        let written_json = serde_json::to_string(&payload).unwrap();
        if let Some(canonical) = expected_json {
            assert_eq!(
                written_json, canonical,
                "{label}: pre-write canonical order"
            );
        }
        let run = log.begin_run(meta(), AGENT).await.unwrap();
        let rec = record_with("0", 0, RecordKind::Event, None, payload.clone());
        log.append(run, rec).await.unwrap();

        let stored = log.records(run, ALL).await.unwrap();
        assert_eq!(stored.len(), 1, "{label}: one event stored");
        let returned = &stored[0].record.payload;
        assert_eq!(returned, &payload, "{label}: value survives round trip");
        assert_eq!(
            serde_json::to_string(returned).unwrap(),
            written_json,
            "{label}: canonical JSON text survives round trip"
        );
    }
}
