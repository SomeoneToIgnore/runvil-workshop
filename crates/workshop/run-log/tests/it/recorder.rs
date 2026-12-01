//! `TursoRecorder`: a whole run goes in through a per-run handle's
//! recorder trait and comes back out through `RunLog`.

#![expect(clippy::unwrap_used, reason = "test helpers fail by panicking")]

use std::fs;
use std::sync::Arc;

use runvil::harness::{Record, RecordKind, RunId, RunRecorder};
use runvil::{Error, ErrorCode, Timestamp};
use serde_json::json;
use workshop_run_log::{LogError, TursoRecorder};

use crate::support::{AGENT, ALL, STARTED_AT, meta, meta_at, record_with, reopen};

const SECOND: Timestamp = Timestamp::from_unix_millis(1_700_000_000_001);

fn tagged(kind: RecordKind, task_seq: u32, effect_id: Option<u64>, owner: &str) -> Record {
    record_with(
        "0",
        task_seq,
        kind,
        effect_id,
        json!({ "owner": owner, "task_seq": task_seq }),
    )
}

fn log_failure(error: &Error) -> &str {
    assert_eq!(error.code, ErrorCode::RecorderFailed);
    let Some(cause) = error.message.strip_prefix("the run recorder failed: ") else {
        panic!("a recorder error carries its cause in its message: {error:?}");
    };
    cause
}

#[tokio::test]
async fn a_whole_run_goes_in_through_the_recorder_and_reads_back_through_the_log() {
    let dir = tempfile::TempDir::new().unwrap();
    let state = dir.path().join("harness");
    let turso = Arc::new(TursoRecorder::new(&state));
    let path = turso.path().to_path_buf();
    assert_eq!(path.parent(), Some(state.as_path()));
    let recorder = turso.for_agent(AGENT);
    assert!(!state.exists(), "building the recorder touches no file");

    let run = recorder.begin_run(meta()).await.unwrap();
    for (kind, task_seq, effect_id) in [
        (RecordKind::Effect, 0, Some(7)),
        (RecordKind::Answer, 1, Some(7)),
        (RecordKind::Event, 2, None),
    ] {
        recorder
            .append(run, tagged(kind, task_seq, effect_id, "a"))
            .await
            .unwrap();
    }
    recorder.end_run(run, Ok("done".to_owned())).await.unwrap();
    drop((recorder, turso));

    let log = reopen(&path).await;
    let row = log.run(run).await.unwrap();
    assert_eq!(row.meta, meta());
    assert_eq!(row.agent, AGENT, "the handle writes its agent");
    assert_eq!(row.result, Some(Ok("done".to_owned())));
    assert!(row.ended_at.is_some());

    let records = log.records(run, ALL).await.unwrap();
    assert!(
        records
            .iter()
            .map(|s| (s.record.kind, s.record.task_seq, s.record.effect_id))
            .eq([
                (RecordKind::Effect, 0, Some(7)),
                (RecordKind::Answer, 1, Some(7)),
                (RecordKind::Event, 2, None),
            ])
    );
    for (index, stored) in records.iter().enumerate() {
        let task_seq = u32::try_from(index).unwrap();
        assert_eq!(
            stored.record.payload,
            json!({ "owner": "a", "task_seq": task_seq })
        );
    }
}

#[tokio::test]
async fn each_handle_writes_its_own_agent_into_the_shared_log() {
    let dir = tempfile::TempDir::new().unwrap();
    let turso = Arc::new(TursoRecorder::new(dir.path().join("harness")));
    let path = turso.path().to_path_buf();
    let chat = turso.for_agent("chat");
    let echo = turso.for_agent("echo");

    let first = chat.begin_run(meta()).await.unwrap();
    let second = echo.begin_run(meta_at(SECOND)).await.unwrap();
    assert_ne!(first, second, "both handles write one log");
    chat.end_run(first, Err(Error::canceled())).await.unwrap();
    echo.end_run(second, Err(Error::canceled())).await.unwrap();
    drop((chat, echo, turso));

    let log = reopen(&path).await;
    for (run, started_at, agent) in [(first, STARTED_AT, "chat"), (second, SECOND, "echo")] {
        let row = log.run(run).await.unwrap();
        assert_eq!(row.meta.started_at, started_at);
        assert_eq!(row.agent, agent, "run {run} names its own handle's agent");
    }
}

#[tokio::test]
async fn a_failed_open_is_retried_by_the_next_call() {
    let dir = tempfile::TempDir::new().unwrap();
    let state = dir.path().join("harness");
    fs::write(&state, b"a file where the state directory belongs").unwrap();
    let turso = Arc::new(TursoRecorder::new(&state));
    let recorder = turso.for_agent(AGENT);

    let error = recorder.begin_run(meta()).await.unwrap_err();
    assert!(
        log_failure(&error).starts_with("run log file: "),
        "{error:?}"
    );

    fs::remove_file(&state).unwrap();
    let run = recorder.begin_run(meta()).await.unwrap();
    recorder
        .append(run, tagged(RecordKind::Event, 0, None, "a"))
        .await
        .unwrap();
    recorder.end_run(run, Err(Error::canceled())).await.unwrap();
    let path = turso.path().to_path_buf();
    drop((recorder, turso));

    let log = reopen(&path).await;
    assert!(matches!(log.run(run).await.unwrap().result, Some(Err(e)) if e.is_canceled()));
    assert_eq!(log.records(run, ALL).await.unwrap().len(), 1);
}

#[tokio::test]
async fn the_same_file_reopens_with_its_rows() {
    let dir = tempfile::TempDir::new().unwrap();
    let state = dir.path().join("harness");

    let first = Arc::new(TursoRecorder::new(&state));
    let handle = first.for_agent(AGENT);
    let earlier = handle.begin_run(meta()).await.unwrap();
    handle
        .append(earlier, tagged(RecordKind::Event, 0, None, "first"))
        .await
        .unwrap();
    handle
        .end_run(earlier, Err(Error::canceled()))
        .await
        .unwrap();
    drop((handle, first));

    let second = Arc::new(TursoRecorder::new(&state));
    let later = second
        .for_agent(AGENT)
        .begin_run(meta_at(SECOND))
        .await
        .unwrap();
    assert_ne!(later, earlier, "a reopened file issues a fresh run id");
    let path = second.path().to_path_buf();
    drop(second);

    let log = reopen(&path).await;
    let kept = log.run(earlier).await.unwrap();
    assert_eq!(kept.meta.started_at, STARTED_AT);
    assert!(matches!(kept.result, Some(Err(e)) if e.is_canceled()));
    assert_eq!(log.records(earlier, ALL).await.unwrap().len(), 1);
    let open = log.run(later).await.unwrap();
    assert_eq!(open.meta.started_at, SECOND);
    assert_eq!(open.result, None);
}

#[tokio::test]
async fn a_write_the_log_refuses_reaches_the_caller_as_a_recorder_error() {
    let dir = tempfile::TempDir::new().unwrap();
    let recorder = Arc::new(TursoRecorder::new(dir.path().join("harness"))).for_agent(AGENT);

    let unknown = RunId::from_raw(41);
    let error = recorder
        .append(unknown, tagged(RecordKind::Event, 0, None, "a"))
        .await
        .unwrap_err();
    assert_eq!(
        log_failure(&error),
        LogError::UnknownRun(unknown).to_string(),
        "{error:?}"
    );

    let run = recorder.begin_run(meta()).await.unwrap();
    recorder.end_run(run, Err(Error::canceled())).await.unwrap();
    let error = recorder
        .end_run(run, Err(Error::canceled()))
        .await
        .unwrap_err();
    assert_eq!(
        log_failure(&error),
        LogError::RunEnded(run).to_string(),
        "{error:?}"
    );
}

async fn whole_run(recorder: &impl RunRecorder, owner: &str) -> RunId {
    let run = recorder.begin_run(meta()).await.unwrap();
    for task_seq in 0..3 {
        recorder
            .append(run, tagged(RecordKind::Event, task_seq, None, owner))
            .await
            .unwrap();
    }
    recorder.end_run(run, Err(Error::canceled())).await.unwrap();
    run
}

#[tokio::test]
async fn runs_that_overlap_keep_their_own_records() {
    let dir = tempfile::TempDir::new().unwrap();
    let turso = Arc::new(TursoRecorder::new(dir.path().join("harness")));
    let recorder = turso.for_agent(AGENT);

    let (one, two) = tokio::join!(whole_run(&recorder, "one"), whole_run(&recorder, "two"));
    assert_ne!(one, two);
    let path = turso.path().to_path_buf();
    drop((recorder, turso));

    let log = reopen(&path).await;
    for (run, owner) in [(one, "one"), (two, "two")] {
        let records = log.records(run, ALL).await.unwrap();
        assert!(
            records
                .iter()
                .map(|s| s.record.payload["owner"].as_str().unwrap())
                .eq([owner; 3])
        );
        assert!(records.iter().map(|s| s.record.task_seq).eq([0, 1, 2]));
    }
}
