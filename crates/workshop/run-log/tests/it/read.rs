//! The read path: the whole transcript for session views.

use serde_json::json;
use workshop_run_log::{LogError, RecordKind, RunId, RunLog};

use crate::support::{AGENT, meta, record_with};

/// Two tasks interleaved in loop order (the main walk `0` and its first
/// child `0.0`), each task's events arriving out of `task_seq` order, with
/// an effect and its answer mixed in so the event-only transcript has
/// something to exclude.
async fn interleaved_run(log: &mut RunLog) -> Result<RunId, LogError> {
    let run = log.begin_run(meta(), AGENT).await?;
    for (task_id, task_seq, kind) in [
        ("0", 0, RecordKind::Event),
        ("0.0", 2, RecordKind::Event),
        ("0", 1, RecordKind::Effect),
        ("0.0", 0, RecordKind::Event),
        ("0", 2, RecordKind::Answer),
        ("0", 3, RecordKind::Event),
        ("0.0", 1, RecordKind::Event),
        ("0", 4, RecordKind::Event),
    ] {
        let effect_id = (kind != RecordKind::Event).then_some(u64::from(task_seq));
        log.append(
            run,
            record_with(task_id, task_seq, kind, effect_id, json!({})),
        )
        .await?;
    }
    Ok(run)
}

#[tokio::test]
async fn transcript_returns_every_event_in_seq_order_and_nothing_else() {
    let mut log = RunLog::in_memory().await.unwrap();
    let run = interleaved_run(&mut log).await.unwrap();

    let transcript = log.transcript(run).await.unwrap();
    assert!(
        transcript
            .iter()
            .map(|stored| stored.seq.get())
            .eq([0, 1, 3, 5, 6, 7])
    );
    assert!(
        transcript
            .iter()
            .map(|stored| (stored.record.task_id.as_str(), stored.record.task_seq))
            .eq([
                ("0", 0),
                ("0.0", 2),
                ("0.0", 0),
                ("0", 3),
                ("0.0", 1),
                ("0", 4),
            ])
    );
    assert!(
        transcript
            .iter()
            .all(|stored| stored.record.kind == RecordKind::Event)
    );
}

#[tokio::test]
async fn transcript_of_a_run_with_no_events_is_empty() {
    let mut log = RunLog::in_memory().await.unwrap();
    let run = log.begin_run(meta(), AGENT).await.unwrap();
    log.append(
        run,
        record_with("0", 0, RecordKind::Effect, Some(0), json!({})),
    )
    .await
    .unwrap();
    assert!(log.transcript(run).await.unwrap().is_empty());
}

#[tokio::test]
async fn the_event_readers_refuse_an_unknown_run() {
    let log = RunLog::in_memory().await.unwrap();
    let ghost = RunId::from_raw(41);

    let transcript = log.transcript(ghost).await;
    assert!(matches!(transcript, Err(LogError::UnknownRun(id)) if id == ghost));
}
