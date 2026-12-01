//! The run log: its Turso tables, the write path (open a log, begin a
//! run, append records, end the run), and the read path (one run's row
//! and its records, whole or sliced by kind).
//!
//! Two tables. `runs` holds one row per run: written at `begin_run`,
//! closed exactly once at `end_run` when `ended_at` and the result
//! columns fill. `status` is `completed`, `failed`, or `canceled`. A
//! completed run fills `final_text`; a failed or canceled run fills
//! `error_code` with its error's `ErrorCode::tag` and `error_message`
//! with its located message. `records` holds, per run, every effect,
//! answer, and event in effect-loop order. `seq` is the loop's order,
//! not the clock's; `at` is the wall clock at append, kept for display
//! only. `(task_id, task_seq)` is the record's `Provenance`, stored
//! beside the payload.
//!
//! Every integer that is a `u64` in Rust (`effect_id`) is stored as its
//! two's-complement `i64` reinterpretation, since SQLite integers are
//! signed; see [`signed`] and [`unsigned`]. `seed` is the run's 32-byte
//! seed as 64 lowercase hex characters. `task_id` is the Engine's
//! hierarchical task path (`0`, `0.2`, `0.2.1`) stored as text, since a
//! path of unbounded depth has no integer form. Timestamps are UTC
//! milliseconds since the Unix epoch.

use std::fmt;
use std::io;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use runvil::{Error, ErrorCode, Timestamp};

use crate::error::LogError;
use crate::record::{Record, RecordFilter, RecordKind, RunId, RunMeta, RunRow, Seq, StoredRecord};

/// The DDL, idempotent so an existing file opens without change.
const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS runs (
    run_id        INTEGER PRIMARY KEY,
    agent         TEXT    NOT NULL,
    seed          TEXT    NOT NULL,
    flags         INTEGER NOT NULL,
    started_at    INTEGER NOT NULL,
    ended_at      INTEGER,
    status        TEXT    CHECK (status IN ('completed', 'failed', 'canceled')),
    final_text    TEXT,
    error_code    TEXT,
    error_message TEXT
);

CREATE TABLE IF NOT EXISTS records (
    run_id    INTEGER NOT NULL REFERENCES runs (run_id),
    seq       INTEGER NOT NULL,
    task_id   TEXT    NOT NULL,
    task_seq  INTEGER NOT NULL,
    kind      TEXT    NOT NULL CHECK (kind IN ('effect', 'answer', 'event')),
    effect_id INTEGER,
    payload   TEXT    NOT NULL,
    at        INTEGER NOT NULL,
    PRIMARY KEY (run_id, seq)
);
";

/// Opens a run: every column of `runs` that `begin_run` knows.
const INSERT_RUN: &str = "INSERT INTO runs \
    (agent, seed, flags, started_at) \
    VALUES (?1, ?2, ?3, ?4)";

/// Whether a run exists and whether it has ended: one row with `ended_at`.
const SELECT_RUN_ENDED_AT: &str = "SELECT ended_at FROM runs WHERE run_id = ?1";

/// The next `seq` for a run: one past its maximum, `0` when it has none.
const SELECT_NEXT_SEQ: &str = "SELECT COALESCE(MAX(seq), -1) + 1 FROM records WHERE run_id = ?1";

/// Appends one record.
const INSERT_RECORD: &str = "INSERT INTO records \
    (run_id, seq, task_id, task_seq, kind, effect_id, payload, at) \
    VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)";

/// Closes a run. The `ended_at IS NULL` guard makes a second close a
/// no-op the caller detects through the change count.
const UPDATE_RUN_ENDED: &str = "UPDATE runs SET \
    ended_at = ?2, status = ?3, final_text = ?4, error_code = ?5, error_message = ?6 \
    WHERE run_id = ?1 AND ended_at IS NULL";

/// One run row, columns in [`RunLog::run`]'s order.
const SELECT_RUN: &str = "SELECT \
    agent, seed, flags, started_at, \
    ended_at, status, final_text, error_code, error_message \
    FROM runs WHERE run_id = ?1";

/// A run's records, newest first by `seq`, optionally one kind only
/// (`?2` null means every kind), at most `?3` of them (`-1` means all).
/// Newest first so `LIMIT` keeps the final records; the reader reverses.
/// Columns in [`RunLog::records`]'s order.
const SELECT_RECORDS: &str = "SELECT \
    seq, task_id, task_seq, kind, effect_id, payload, at \
    FROM records WHERE run_id = ?1 AND (?2 IS NULL OR kind = ?2) \
    ORDER BY seq DESC LIMIT ?3";

/// An open run log: one connection to one Turso database holding the
/// `runs` and `records` tables.
///
/// Every method takes `&mut self`: the effect loop is the log's one
/// writer, and exclusive access is what lets `append` read the next `seq`
/// and insert under it without a transaction. [`TursoRecorder`](crate::TursoRecorder)
/// serves several tasks and wraps the log in its own lock.
pub struct RunLog {
    conn: turso::Connection,
}

impl fmt::Debug for RunLog {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RunLog").finish_non_exhaustive()
    }
}

impl RunLog {
    /// Opens the log at `path`, creating the file and the schema when
    /// absent. The parent directory must already exist: this creates the
    /// file, never a directory.
    ///
    /// # Errors
    /// Returns [`LogError::Io`] when `path` is not UTF-8 (Turso addresses
    /// databases by string), and [`LogError::Database`] when the database
    /// cannot open the file or apply the schema.
    pub async fn open(path: &Path) -> Result<Self, LogError> {
        let name = path.to_str().ok_or_else(|| {
            LogError::io(
                format!("open {}", path.display()),
                io::Error::new(io::ErrorKind::InvalidInput, "run log path must be utf-8"),
            )
        })?;
        Self::open_str(name).await
    }

    /// Opens a log that lives only as long as this value: for tests and
    /// for Hosts that keep no history.
    ///
    /// # Errors
    /// Returns [`LogError::Database`] when the database cannot build the
    /// database or apply the schema.
    pub async fn in_memory() -> Result<Self, LogError> {
        Self::open_str(":memory:").await
    }

    async fn open_str(path: &str) -> Result<Self, LogError> {
        let database = turso::Builder::new_local(path).build().await?;
        let conn = database.connect()?;
        conn.execute_batch(SCHEMA).await?;
        Ok(Self { conn })
    }

    /// Opens a run of `agent`, the agent the Host launched, and returns its
    /// identity. `meta.started_at` is stored as its UTC milliseconds since
    /// the Unix epoch; the log stamps nothing at begin.
    ///
    /// # Errors
    /// Returns [`LogError::Database`] when the row cannot be written.
    pub async fn begin_run(&mut self, meta: RunMeta, agent: &str) -> Result<RunId, LogError> {
        self.conn
            .execute(
                INSERT_RUN,
                (
                    agent,
                    meta.seed.to_string(),
                    i64::from(meta.flags),
                    meta.started_at.unix_millis(),
                ),
            )
            .await?;
        Ok(RunId::from_raw(self.conn.last_insert_rowid()))
    }

    /// Appends one record to `run` and returns the position the log
    /// assigned it: one past the run's last, `0` for the first. The record
    /// is stamped with the wall clock at append.
    ///
    /// # Errors
    /// Returns [`LogError::UnknownRun`] when `run` was never begun here,
    /// [`LogError::RunEnded`] when it has ended, [`LogError::Payload`]
    /// when the payload does not serialize, and [`LogError::Database`]
    /// when the database refuses the write.
    pub async fn append(&mut self, run: RunId, record: Record) -> Result<Seq, LogError> {
        self.require_open(run).await?;
        let seq = {
            let mut rows = self.conn.query(SELECT_NEXT_SEQ, (run.get(),)).await?;
            let next = match rows.next().await? {
                Some(row) => row.get::<i64>(0)?,
                None => 0,
            };
            u64::try_from(next).map(Seq::from_raw).map_err(|_| {
                LogError::Corrupt(format!("expected a non-negative seq, found {next}"))
            })?
        };
        let payload = serde_json::to_string(&record.payload)?;
        self.conn
            .execute(
                INSERT_RECORD,
                (
                    run.get(),
                    signed(seq.get()),
                    record.task_id,
                    i64::from(record.task_seq),
                    record.kind.as_str(),
                    record.effect_id.map(signed),
                    payload,
                    now_ms(),
                ),
            )
            .await?;
        Ok(seq)
    }

    /// Closes `run` with its `result`, stamping `ended_at` with the wall
    /// clock. A run closes exactly once. `Ok` stores the final text under
    /// the status `completed`. `Err` stores the error's code tag and its
    /// located message under the status `canceled` when the error is a
    /// cancel, and `failed` otherwise.
    ///
    /// # Errors
    /// Returns [`LogError::UnknownRun`] when `run` was never begun here,
    /// [`LogError::RunEnded`] when it has already closed, and
    /// [`LogError::Database`] when the database refuses the write.
    pub async fn end_run(
        &mut self,
        run: RunId,
        result: Result<String, Error>,
    ) -> Result<(), LogError> {
        self.require_open(run).await?;
        let (status, final_text, error_code, error_message) = match result {
            Ok(final_text) => ("completed", Some(final_text), None, None),
            Err(error) => {
                let status = if error.is_canceled() {
                    "canceled"
                } else {
                    "failed"
                };
                let message = error.located_message();
                (status, None, Some(error.code.tag()), Some(message))
            }
        };
        let changed = self
            .conn
            .execute(
                UPDATE_RUN_ENDED,
                (
                    run.get(),
                    now_ms(),
                    status,
                    final_text,
                    error_code,
                    error_message,
                ),
            )
            .await?;
        // `require_open` saw the row open a moment ago and this value has
        // the only connection, so zero changes cannot happen; the check
        // keeps the exactly-once rule honest against a shared file.
        if changed == 0 {
            return Err(LogError::RunEnded(run));
        }
        Ok(())
    }

    /// Reads `run`'s row.
    ///
    /// # Errors
    /// Returns [`LogError::UnknownRun`] when `run` was never begun here,
    /// [`LogError::Corrupt`] when the row does not fit the schema, and
    /// [`LogError::Database`] when the database cannot read it.
    pub async fn run(&self, run: RunId) -> Result<RunRow, LogError> {
        let mut rows = self.conn.query(SELECT_RUN, (run.get(),)).await?;
        let Some(row) = rows.next().await? else {
            return Err(LogError::UnknownRun(run));
        };
        let seed = serde_json::from_value(serde_json::Value::String(row.get(1)?))
            .map_err(|error| LogError::Corrupt(format!("seed: {error}")))?;
        let meta = RunMeta {
            seed,
            flags: to_u32(row.get(2)?, "flags")?,
            started_at: Timestamp::from_unix_millis(row.get(3)?),
        };
        let agent = row.get(0)?;
        let ended_at: Option<i64> = row.get(4)?;
        let result = match row.get::<Option<String>>(5)? {
            None => None,
            Some(status) => {
                let final_text: Option<String> = row.get(6)?;
                let error_code: Option<String> = row.get(7)?;
                let error_message: Option<String> = row.get(8)?;
                if !matches!(status.as_str(), "completed" | "failed" | "canceled") {
                    return Err(LogError::Corrupt(format!(
                        "expected status completed, failed, or canceled, found {status:?}"
                    )));
                }
                let code = error_code.as_deref().map(to_code).transpose()?;
                // Three shapes read back: `completed` with its final text
                // and no error columns, `failed` with a code other than
                // `canceled` and a message, and `canceled` with the code
                // `canceled` and a message. The rebuilt error has its
                // code's default prose and no location or facts, since
                // the stored message already ends with any location.
                let outcome = match (status.as_str(), final_text, code, error_message) {
                    ("completed", Some(final_text), None, None) => Ok(final_text),
                    ("failed", None, Some(code), Some(message)) if code != ErrorCode::Canceled => {
                        Err(Error::new(code, message, code.prose()))
                    }
                    ("canceled", None, Some(code @ ErrorCode::Canceled), Some(message)) => {
                        Err(Error::new(code, message, code.prose()))
                    }
                    (status, final_text, _, error_message) => {
                        return Err(LogError::Corrupt(format!(
                            "expected result columns to match {status:?}, found final_text={final_text:?} \
                             error_code={error_code:?} error_message={error_message:?}"
                        )));
                    }
                };
                Some(outcome)
            }
        };
        Ok(RunRow {
            id: run,
            meta,
            agent,
            ended_at,
            result,
        })
    }

    /// Reads the records of `run` that `filter` selects, in the order
    /// [`RecordFilter`] documents. A run with nothing selected reads as
    /// empty; an unknown run is refused.
    ///
    /// # Errors
    /// Returns [`LogError::UnknownRun`] when `run` was never begun here,
    /// [`LogError::Corrupt`] when a row does not fit the schema,
    /// [`LogError::Payload`] when a payload does not parse, and
    /// [`LogError::Database`] when the database cannot read.
    pub async fn records(
        &self,
        run: RunId,
        filter: RecordFilter,
    ) -> Result<Vec<StoredRecord>, LogError> {
        self.run(run).await?;
        let kind = filter.kind.map(RecordKind::as_str);
        let limit = filter.last.map_or(-1, i64::from);
        let mut rows = self
            .conn
            .query(SELECT_RECORDS, (run.get(), kind, limit))
            .await?;
        // The query reads newest first so `LIMIT` keeps the final
        // records; oldest first is the order callers expect.
        let mut records = Vec::new();
        while let Some(row) = rows.next().await? {
            let kind: String = row.get(3)?;
            let kind = RecordKind::parse(&kind).ok_or_else(|| {
                LogError::Corrupt(format!(
                    "expected kind effect, answer, or event, found {kind:?}"
                ))
            })?;
            let payload: String = row.get(5)?;
            records.push(StoredRecord {
                seq: Seq::from_raw(unsigned(row.get(0)?)),
                at: row.get(6)?,
                record: Record {
                    task_id: row.get(1)?,
                    task_seq: to_u32(row.get(2)?, "task_seq")?,
                    kind,
                    effect_id: row.get::<Option<i64>>(4)?.map(unsigned),
                    payload: serde_json::from_str(&payload)?,
                },
            });
        }
        records.reverse();
        Ok(records)
    }

    /// Every `event` record of `run` in `seq` order, the loop's order:
    /// what a session view renders.
    ///
    /// # Errors
    /// Returns [`LogError::UnknownRun`] when `run` was never begun here,
    /// [`LogError::Corrupt`] when a row does not fit the schema,
    /// [`LogError::Payload`] when a payload does not parse, and
    /// [`LogError::Database`] when the database cannot read.
    pub async fn transcript(&self, run: RunId) -> Result<Vec<StoredRecord>, LogError> {
        let filter = RecordFilter {
            kind: Some(RecordKind::Event),
            last: None,
        };
        self.records(run, filter).await
    }

    /// Fails unless `run` exists and has not ended.
    async fn require_open(&self, run: RunId) -> Result<(), LogError> {
        let mut rows = self.conn.query(SELECT_RUN_ENDED_AT, (run.get(),)).await?;
        let Some(row) = rows.next().await? else {
            return Err(LogError::UnknownRun(run));
        };
        if row.get::<Option<i64>>(0)?.is_some() {
            return Err(LogError::RunEnded(run));
        }
        Ok(())
    }
}

/// A `u64` as the `i64` SQLite stores: the same bits, so the round trip
/// through [`unsigned`] is lossless. Values past `i64::MAX` read as
/// negative in raw SQL, which nothing here does.
const fn signed(value: u64) -> i64 {
    i64::from_le_bytes(value.to_le_bytes())
}

/// The inverse of [`signed`].
const fn unsigned(value: i64) -> u64 {
    u64::from_le_bytes(value.to_le_bytes())
}

/// The wall clock as UTC milliseconds since the Unix epoch; `0` on a clock
/// set before the epoch, which is a display column's problem.
fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| i64::try_from(elapsed.as_millis()).ok())
        .unwrap_or(0)
}

/// A stored `u32` column, refusing anything outside the type.
fn to_u32(value: i64, column: &str) -> Result<u32, LogError> {
    u32::try_from(value)
        .map_err(|_| LogError::Corrupt(format!("expected {column} to fit u32, found {value}")))
}

/// A stored `error_code` column, parsed as [`ErrorCode::from_tag`] reads it.
fn to_code(tag: &str) -> Result<ErrorCode, LogError> {
    ErrorCode::from_tag(tag).ok_or_else(|| {
        LogError::Corrupt(format!(
            "expected error_code to be an ErrorCode tag, found {tag:?}"
        ))
    })
}
