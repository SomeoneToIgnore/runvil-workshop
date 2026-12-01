//! Shared fixtures for `workshop-run-log` integration tests.

#![expect(clippy::unwrap_used, reason = "test helpers fail by panicking")]

use std::path::Path;

use runvil::{RunSeed, Timestamp};
use serde_json::{Value, json};
use workshop_run_log::{Record, RecordFilter, RecordKind, RunLog, RunMeta};

pub(crate) const ALL: RecordFilter = RecordFilter {
    kind: None,
    last: None,
};
pub(crate) const AGENT: &str = "chat";
pub(crate) const STARTED_AT: Timestamp = Timestamp::from_unix_millis(1_700_000_000_000);

pub(crate) fn meta_at(started_at: Timestamp) -> RunMeta {
    RunMeta {
        seed: RunSeed::from_bytes([0xfe; 32]),
        flags: 0,
        started_at,
    }
}

pub(crate) fn meta() -> RunMeta {
    meta_at(STARTED_AT)
}

pub(crate) fn record_with(
    task_id: &str,
    task_seq: u32,
    kind: RecordKind,
    effect_id: Option<u64>,
    payload: Value,
) -> Record {
    Record {
        task_id: task_id.to_owned(),
        task_seq,
        kind,
        effect_id,
        payload,
    }
}

pub(crate) fn record(kind: RecordKind, task_seq: u32, effect_id: Option<u64>) -> Record {
    record_with(
        "0",
        task_seq,
        kind,
        effect_id,
        json!({ "task_seq": task_seq }),
    )
}

pub(crate) async fn connect(path: &Path) -> turso::Connection {
    turso::Builder::new_local(path.to_str().unwrap())
        .build()
        .await
        .unwrap()
        .connect()
        .unwrap()
}

pub(crate) async fn reopen(path: &Path) -> RunLog {
    RunLog::open(path).await.unwrap()
}
