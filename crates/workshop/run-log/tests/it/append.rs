//! The write path: a run begins, records append in loop order, the run ends.

use std::num::NonZeroU32;

use runvil::{Error, ErrorCode, ErrorFact, RunSeed, SourceLoc};
use serde_json::json;
use workshop_run_log::{LogError, RecordFilter, RecordKind, RunId, RunLog, RunMeta};

use crate::support::{AGENT, ALL, connect, meta, record, record_with, reopen};

use RecordKind::{Answer, Effect, Event};

type FilterCase = (
    &'static str,
    Option<RecordKind>,
    Option<u32>,
    &'static [(&'static str, u32)],
);

const FILTER_CASES: &[FilterCase] = &[
    (
        "all_events",
        Some(Event),
        None,
        &[("0", 0), ("0.0", 1), ("0.0", 0), ("0", 2)],
    ),
    ("all_effects", Some(Effect), None, &[("0", 1)]),
    ("absent_answer", Some(Answer), None, &[]),
    ("last_two_any", None, Some(2), &[("0.0", 0), ("0", 2)]),
    ("last_one_event", Some(Event), Some(1), &[("0", 2)]),
    ("last_zero", None, Some(0), &[]),
    (
        "last_over_total",
        None,
        Some(10),
        &[("0", 0), ("0.0", 1), ("0", 1), ("0.0", 0), ("0", 2)],
    ),
];

#[tokio::test]
async fn a_new_log_has_neither_a_name_nor_a_prompt_hash_column() {
    let dir = tempfile::TempDir::new().unwrap();
    let path = dir.path().join("runs.db");
    drop(RunLog::open(&path).await.unwrap());

    let conn = connect(&path).await;
    let mut rows = conn.query("PRAGMA table_info(runs)", ()).await.unwrap();
    let mut columns = Vec::new();
    while let Some(row) = rows.next().await.unwrap() {
        columns.push(row.get::<String>(1).unwrap());
    }
    assert!(
        columns.iter().any(|c| c == "agent"),
        "runs columns: {columns:?}"
    );
    assert!(
        !columns.iter().any(|c| c == "name" || c == "prompt_hash"),
        "no name or prompt_hash column: {columns:?}"
    );
}

#[tokio::test]
async fn a_run_with_three_records_round_trips_through_an_in_memory_log() {
    let mut log = RunLog::in_memory().await.unwrap();
    let run = log.begin_run(meta(), AGENT).await.unwrap();

    for (kind, task_seq, effect_id) in [
        (RecordKind::Effect, 0, Some(7)),
        (RecordKind::Answer, 1, Some(7)),
        (RecordKind::Event, 2, None),
    ] {
        log.append(run, record(kind, task_seq, effect_id))
            .await
            .unwrap();
    }

    let row = log.run(run).await.unwrap();
    assert_eq!(row.id, run);
    assert_eq!(row.meta, meta());
    assert_eq!(row.agent, AGENT, "the agent is stored beside the meta");
    assert_eq!(row.ended_at, None);
    assert_eq!(row.result, None);

    let records = log.records(run, ALL).await.unwrap();
    assert_eq!(records.len(), 3);
    assert!(
        records
            .iter()
            .map(|stored| (stored.record.kind, stored.record.effect_id))
            .eq([
                (RecordKind::Effect, Some(7)),
                (RecordKind::Answer, Some(7)),
                (RecordKind::Event, None),
            ])
    );
    for (index, stored) in records.iter().enumerate() {
        let task_seq = u32::try_from(index).unwrap();
        assert_eq!(stored.record.task_id, "0");
        assert_eq!(stored.record.task_seq, task_seq);
        assert_eq!(stored.record.payload, json!({ "task_seq": task_seq }));
        assert!(stored.at >= row.meta.started_at.unix_millis());
    }
}

#[tokio::test]
async fn seq_is_assigned_in_call_order_and_strictly_increases() {
    let mut log = RunLog::in_memory().await.unwrap();
    let run = log.begin_run(meta(), AGENT).await.unwrap();

    let mut seqs = Vec::new();
    for task_seq in 0..5 {
        seqs.push(
            log.append(run, record(RecordKind::Event, task_seq, None))
                .await
                .unwrap()
                .get(),
        );
    }
    assert_eq!(seqs, [0, 1, 2, 3, 4]);
    assert!(
        log.records(run, ALL)
            .await
            .unwrap()
            .iter()
            .map(|s| s.seq.get())
            .eq(seqs)
    );
}

#[tokio::test]
async fn seq_is_per_run_so_two_runs_each_start_at_zero() {
    let mut log = RunLog::in_memory().await.unwrap();
    let first = log.begin_run(meta(), AGENT).await.unwrap();
    let second = log.begin_run(meta(), AGENT).await.unwrap();
    assert_ne!(first, second);

    log.append(first, record(RecordKind::Event, 0, None))
        .await
        .unwrap();
    let seq = log
        .append(second, record(RecordKind::Event, 0, None))
        .await
        .unwrap();
    assert_eq!(seq.get(), 0);
    assert_eq!(log.records(first, ALL).await.unwrap().len(), 1);
    assert_eq!(log.records(second, ALL).await.unwrap().len(), 1);
}

#[tokio::test]
async fn a_filter_selects_by_kind_and_keeps_the_last_n() {
    let mut log = RunLog::in_memory().await.unwrap();
    let run = log.begin_run(meta(), AGENT).await.unwrap();
    // Two tasks interleaved; records come back in loop order.
    for (task_id, task_seq, kind) in [
        ("0", 0, RecordKind::Event),
        ("0.0", 1, RecordKind::Event),
        ("0", 1, RecordKind::Effect),
        ("0.0", 0, RecordKind::Event),
        ("0", 2, RecordKind::Event),
    ] {
        let rec = record_with(
            task_id,
            task_seq,
            kind,
            None,
            json!({ "task_seq": task_seq }),
        );
        log.append(run, rec).await.unwrap();
    }

    for &(label, kind, last, expected) in FILTER_CASES {
        let records = log.records(run, RecordFilter { kind, last }).await.unwrap();
        let actual: Vec<(&str, u32)> = records
            .iter()
            .map(|s| (s.record.task_id.as_str(), s.record.task_seq))
            .collect();
        assert_eq!(actual, expected, "{label}");
    }
}

#[tokio::test]
async fn end_run_fills_ended_at_and_the_result() {
    let mut log = RunLog::in_memory().await.unwrap();
    let run = log.begin_run(meta(), AGENT).await.unwrap();
    log.end_run(run, Ok("done".to_owned())).await.unwrap();

    let row = log.run(run).await.unwrap();
    assert!(
        row.ended_at
            .is_some_and(|at| at >= row.meta.started_at.unix_millis())
    );
    assert_eq!(row.result, Some(Ok("done".to_owned())));
}

#[tokio::test]
async fn a_failed_run_keeps_its_code_and_located_message() {
    let mut log = RunLog::in_memory().await.unwrap();
    let run = log.begin_run(meta(), AGENT).await.unwrap();
    let mut error = Error::new(
        ErrorCode::ToolBackend,
        "expected a reply, got nothing",
        "the tool's own prose",
    );
    error.at = Some(SourceLoc::line("prompt.md", NonZeroU32::new(7).unwrap()));
    error.facts.insert(ErrorFact::Path, json!("/notes.md"));
    log.end_run(run, Err(error.clone())).await.unwrap();

    let Some(Err(read)) = log.run(run).await.unwrap().result else {
        panic!("a failed run reads back as an error");
    };
    assert_eq!(read.code, error.code);
    assert_eq!(read.located_message(), error.located_message());
    assert!(
        read.located_message().ends_with("(at prompt.md:7)"),
        "location in message: {read:?}"
    );
    assert_eq!(
        read.prose,
        error.code.prose(),
        "the prose is the code's default"
    );
    assert_eq!(read.at, None, "the location is stored only in the message");
    assert!(read.facts.is_empty(), "facts are not stored: {read:?}");
}

#[tokio::test]
async fn a_canceled_run_reads_back_as_a_cancel() {
    let mut log = RunLog::in_memory().await.unwrap();
    let run = log.begin_run(meta(), AGENT).await.unwrap();
    log.end_run(run, Err(Error::canceled())).await.unwrap();

    let Some(Err(read)) = log.run(run).await.unwrap().result else {
        panic!("a canceled run reads back as an error");
    };
    assert!(
        read.is_canceled(),
        "the error read back is a cancel: {read:?}"
    );
    assert_eq!(read.located_message(), Error::canceled().located_message());
}

#[tokio::test]
async fn a_run_ends_exactly_once() {
    let mut log = RunLog::in_memory().await.unwrap();
    let run = log.begin_run(meta(), AGENT).await.unwrap();
    log.end_run(run, Err(Error::canceled())).await.unwrap();

    assert!(
        matches!(log.end_run(run, Err(Error::canceled())).await, Err(LogError::RunEnded(id)) if id == run)
    );
    assert!(
        matches!(log.append(run, record(RecordKind::Event, 0, None)).await, Err(LogError::RunEnded(id)) if id == run)
    );
}

#[tokio::test]
async fn an_unknown_run_is_refused() {
    let mut log = RunLog::in_memory().await.unwrap();
    let ghost = RunId::from_raw(41);

    assert!(
        matches!(log.append(ghost, record(RecordKind::Event, 0, None)).await, Err(LogError::UnknownRun(id)) if id == ghost)
    );
    assert!(
        matches!(log.end_run(ghost, Err(Error::canceled())).await, Err(LogError::UnknownRun(id)) if id == ghost)
    );
    assert!(matches!(log.run(ghost).await, Err(LogError::UnknownRun(id)) if id == ghost));
}

#[tokio::test]
async fn a_32_byte_seed_survives_a_run_log_round_trip() {
    // Distinct bytes from leading `07` to trailing `ff`.
    let seed = RunSeed::from_bytes(std::array::from_fn(|i| u8::try_from(i * 8 + 7).unwrap()));
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("runs.db");
    let run = reopen(&path)
        .await
        .begin_run(RunMeta { seed, ..meta() }, AGENT)
        .await
        .unwrap();

    let log = reopen(&path).await;
    assert_eq!(
        log.run(run).await.unwrap().meta.seed.as_bytes(),
        seed.as_bytes()
    );
    drop(log);

    let raw = connect(&path).await;
    let mut rows = raw
        .query("SELECT seed FROM runs WHERE run_id = ?1", (run.get(),))
        .await
        .unwrap();
    let stored: String = rows.next().await.unwrap().unwrap().get(0).unwrap();
    assert_eq!(
        stored,
        seed.to_string(),
        "the column holds the 64 hex digits"
    );
    drop(rows);
    raw.execute(
        "UPDATE runs SET seed = 'not a seed' WHERE run_id = ?1",
        (run.get(),),
    )
    .await
    .unwrap();
    drop(raw);

    let refused = reopen(&path).await.run(run).await;
    assert!(
        matches!(&refused, Err(LogError::Corrupt(message)) if message.contains("seed")),
        "a malformed seed is a read error naming the column: {refused:?}"
    );
}

#[tokio::test]
async fn a_log_on_disk_keeps_its_rows_across_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("runs.db");

    let run = {
        let mut log = reopen(&path).await;
        let run = log.begin_run(meta(), AGENT).await.unwrap();
        log.append(run, record(RecordKind::Event, 0, None))
            .await
            .unwrap();
        log.end_run(run, Err(Error::canceled())).await.unwrap();
        run
    };

    let log = reopen(&path).await;
    let row = log.run(run).await.unwrap();
    assert!(matches!(row.result, Some(Err(error)) if error.is_canceled()));
    assert_eq!(log.records(run, ALL).await.unwrap().len(), 1);
}
