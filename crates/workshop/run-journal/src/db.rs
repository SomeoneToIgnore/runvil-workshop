use std::fmt;
use std::io;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use runvil::harness::{Record, RecordKind, StopAt, StopCheck};
use runvil::{RunSeed, Timestamp};
use serde_json::Value;

use crate::error::JournalError;
use crate::journal::Launch;

pub(crate) struct Db {
    database: turso::Database,
    conn: turso::Connection,
}

pub(crate) struct RunRow {
    pub(crate) id: i64,
    pub(crate) launch: Launch,
    pub(crate) started_at: Timestamp,
    pub(crate) ended: bool,
    seed: String,
}

impl RunRow {
    pub(crate) fn seed(&self) -> Result<RunSeed, JournalError> {
        serde_json::from_value::<RunSeed>(Value::String(self.seed.clone()))
            .map_err(|error| JournalError::Corrupt(format!("expected a run seed: {error}")))
    }
}

pub(crate) struct Stored {
    pub(crate) record: Record,
    pub(crate) answer: Option<Value>,
}

impl Db {
    pub(crate) async fn open(path: &Path) -> Result<Db, JournalError> {
        Self::open_inner(path, true).await?.ok_or_else(|| {
            JournalError::Corrupt("journal schema missing after creation".to_owned())
        })
    }

    pub(crate) async fn open_existing(path: &Path) -> Result<Option<Db>, JournalError> {
        Self::open_inner(path, false).await
    }

    async fn open_inner(path: &Path, create_schema: bool) -> Result<Option<Db>, JournalError> {
        let name = utf8(path)?;
        let database = turso::Builder::new_local(name).build().await?;
        let conn = connection(&database)?;
        let mut tables = conn.query(SELECT_TABLES, ()).await?;
        let present = match tables.next().await? {
            Some(row) => row.get::<i64>(0)?,
            None => 0,
        };
        drop(tables);
        if present < TABLES {
            if !create_schema {
                return Ok(None);
            }
            conn.execute_batch(SCHEMA).await?;
        }
        Ok(Some(Db { database, conn }))
    }

    pub(crate) fn connect(&self) -> Result<Db, JournalError> {
        Ok(Db {
            database: self.database.clone(),
            conn: connection(&self.database)?,
        })
    }

    pub(crate) async fn begin(
        &mut self,
        launch: &Launch,
        seed: RunSeed,
        started_at: Timestamp,
    ) -> Result<i64, JournalError> {
        self.conn
            .execute(
                INSERT_RUN,
                (
                    launch.prompt.as_str(),
                    launch.args.as_str(),
                    launch.model.clone(),
                    seed.to_string(),
                    started_at.unix_millis(),
                ),
            )
            .await?;
        Ok(self.conn.last_insert_rowid())
    }

    pub(crate) async fn append(
        &mut self,
        run: i64,
        seq: u64,
        record: &Record,
        answer: Option<&Value>,
    ) -> Result<(), JournalError> {
        let payload = serde_json::to_string(&record.payload)?;
        let answer = answer.map(serde_json::to_string).transpose()?;
        self.conn
            .execute(
                INSERT_RECORD,
                (
                    run,
                    signed(seq),
                    record.task_id.as_str(),
                    i64::from(record.task_seq),
                    record.kind.as_str(),
                    record.effect_id.map(signed),
                    payload,
                    answer,
                ),
            )
            .await?;
        Ok(())
    }

    pub(crate) async fn end(
        &mut self,
        run: i64,
        status: &str,
        result: &str,
    ) -> Result<(), JournalError> {
        let changed = self
            .conn
            .execute(UPDATE_RUN_ENDED, (run, now_ms(), status, result))
            .await?;
        if changed == 0 {
            return Err(JournalError::RunEnded(run));
        }
        Ok(())
    }

    pub(crate) async fn bind(&mut self, run: i64, model: &str) -> Result<(), JournalError> {
        self.conn.execute(UPDATE_RUN_MODEL, (run, model)).await?;
        Ok(())
    }

    pub(crate) async fn stop(&mut self, run: i64, stop: StopAt) -> Result<(), JournalError> {
        self.conn
            .execute(
                INSERT_STOP,
                (
                    run,
                    signed(stop.after),
                    i64::from(stop.check),
                    stop.at.as_str(),
                    i64::from(stop.reached),
                ),
            )
            .await?;
        Ok(())
    }

    pub(crate) async fn stops(&mut self, run: i64) -> Result<Vec<StopAt>, JournalError> {
        let mut rows = self.conn.query(SELECT_STOPS, (run,)).await?;
        let mut stops = Vec::new();
        while let Some(row) = rows.next().await? {
            let place = row
                .get::<String>(2)
                .map_err(|error| corrupt_stop("place", &error))?;
            let at = StopCheck::parse(&place).ok_or_else(|| {
                JournalError::Corrupt(format!(
                    "expected a stop's check, before_step, after_step, or waiting, found {place:?}"
                ))
            })?;
            let position = row
                .get::<i64>(0)
                .map_err(|error| corrupt_stop("position", &error))?;
            let check = narrow(
                row.get::<i64>(1)
                    .map_err(|error| corrupt_stop("ordinal", &error))?,
                "check",
            )?;
            if position < 0 || check == 0 {
                return Err(JournalError::Corrupt(format!(
                    "expected a stop after record 0 or later at check 1 or later, found record {position} and check {check}"
                )));
            }
            stops.push(StopAt {
                after: unsigned(position),
                check,
                at,
                reached: narrow(
                    row.get::<i64>(3)
                        .map_err(|error| corrupt_stop("dropped", &error))?,
                    "dropped count",
                )?,
            });
        }
        Ok(stops)
    }

    pub(crate) async fn count(&mut self, run: i64) -> Result<(usize, usize), JournalError> {
        let mut counts = [0; 2];
        for (count, query) in counts.iter_mut().zip([COUNT_RECORDS, COUNT_STOPS]) {
            let mut rows = self.conn.query(query, (run,)).await?;
            let found = match rows.next().await? {
                Some(row) => row.get::<i64>(0)?,
                None => 0,
            };
            *count = usize::try_from(found).map_err(|_| {
                JournalError::Corrupt(format!("expected a row count, found {found}"))
            })?;
        }
        Ok((counts[0], counts[1]))
    }

    pub(crate) async fn latest(&mut self) -> Result<Option<RunRow>, JournalError> {
        let mut rows = self.conn.query(SELECT_LATEST_RUN, ()).await?;
        match rows.next().await? {
            Some(row) => Ok(Some(run_row(&row)?)),
            None => Ok(None),
        }
    }

    pub(crate) async fn run(&mut self, run: i64) -> Result<RunRow, JournalError> {
        let mut rows = self.conn.query(SELECT_RUN, (run,)).await?;
        match rows.next().await? {
            Some(row) => run_row(&row),
            None => Err(JournalError::UnknownRun(run)),
        }
    }

    pub(crate) async fn records(&mut self, run: i64) -> Result<Vec<Stored>, JournalError> {
        let mut rows = self.conn.query(SELECT_RECORDS, (run,)).await?;
        let mut records = Vec::new();
        while let Some(row) = rows.next().await? {
            let seq = row.get::<i64>(6)?;
            let index = records.len();
            if usize::try_from(seq).ok() != Some(index) {
                return Err(JournalError::Corrupt(format!(
                    "expected the records' seq to count from 0 without a gap, found {seq} at record {index}"
                )));
            }
            let kind = row.get::<String>(2)?;
            let kind = RecordKind::parse(&kind).ok_or_else(|| {
                JournalError::Corrupt(format!(
                    "expected kind effect, answer, or event, found {kind:?}"
                ))
            })?;
            let task_seq = row.get::<i64>(1)?;
            let task_seq = u32::try_from(task_seq).map_err(|_| {
                JournalError::Corrupt(format!("expected task_seq to fit u32, found {task_seq}"))
            })?;
            let answer = row
                .get::<Option<String>>(5)?
                .map(|text| serde_json::from_str::<Value>(&text))
                .transpose()?;
            records.push(Stored {
                record: Record {
                    task_id: row.get::<String>(0)?,
                    task_seq,
                    kind,
                    effect_id: row.get::<Option<i64>>(3)?.map(unsigned),
                    payload: serde_json::from_str::<Value>(&row.get::<String>(4)?)?,
                },
                answer,
            });
        }
        Ok(records)
    }

    pub(crate) async fn first_event(
        &mut self,
        run: i64,
        task_id: &str,
        kind: &str,
    ) -> Result<Option<Value>, JournalError> {
        let mut rows = self
            .conn
            .query(SELECT_FIRST_EVENT, (run, task_id, kind))
            .await?;
        match rows.next().await? {
            Some(row) => Ok(Some(serde_json::from_str::<Value>(&row.get::<String>(0)?)?)),
            None => Ok(None),
        }
    }

    pub(crate) async fn find_event<T>(
        &mut self,
        run: i64,
        task_id: &str,
        kind: &str,
        mut pick: impl FnMut(&Value) -> Option<T>,
    ) -> Result<Option<T>, JournalError> {
        let mut rows = self.conn.query(SELECT_EVENTS, (run, task_id, kind)).await?;
        while let Some(row) = rows.next().await? {
            let payload = serde_json::from_str::<Value>(&row.get::<String>(0)?)?;
            if let Some(found) = pick(&payload) {
                return Ok(Some(found));
            }
        }
        Ok(None)
    }
}

impl fmt::Debug for Db {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("Db").finish_non_exhaustive()
    }
}

pub(crate) fn utf8(path: &Path) -> Result<&str, JournalError> {
    path.to_str().ok_or_else(|| JournalError::Io {
        context: format!("open {}", path.display()),
        source: io::Error::new(io::ErrorKind::InvalidInput, "journal path must be utf-8"),
    })
}

fn connection(database: &turso::Database) -> Result<turso::Connection, JournalError> {
    let conn = database.connect()?;
    conn.busy_timeout(BUSY_TIMEOUT)?;
    Ok(conn)
}

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS runs (
    run_id     INTEGER PRIMARY KEY,
    prompt     TEXT    NOT NULL,
    args       TEXT    NOT NULL,
    model      TEXT,
    seed       TEXT    NOT NULL,
    started_at INTEGER NOT NULL,
    ended_at   INTEGER,
    status     TEXT    CHECK (status IN ('completed', 'failed', 'canceled')),
    result     TEXT
);

CREATE TABLE IF NOT EXISTS records (
    run_id    INTEGER NOT NULL REFERENCES runs (run_id),
    seq       INTEGER NOT NULL,
    task_id   TEXT    NOT NULL,
    task_seq  INTEGER NOT NULL,
    kind      TEXT    NOT NULL CHECK (kind IN ('effect', 'answer', 'event')),
    effect_id INTEGER,
    payload   TEXT    NOT NULL,
    answer    TEXT,
    PRIMARY KEY (run_id, seq)
);

CREATE TABLE IF NOT EXISTS stops (
    run_id   INTEGER NOT NULL REFERENCES runs (run_id),
    position INTEGER NOT NULL,
    ordinal  INTEGER NOT NULL,
    place    TEXT    NOT NULL,
    dropped  INTEGER NOT NULL,
    PRIMARY KEY (run_id, position, ordinal)
);
";

const TABLES: i64 = 3;

const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

const SELECT_TABLES: &str = "SELECT count(*) FROM sqlite_schema \
    WHERE type = 'table' AND name IN ('runs', 'records', 'stops')";

const INSERT_STOP: &str = "INSERT INTO stops \
    (run_id, position, ordinal, place, dropped) \
    VALUES (?1, ?2, ?3, ?4, ?5)";

const SELECT_STOPS: &str = "SELECT position, ordinal, place, dropped \
    FROM stops WHERE run_id = ?1 ORDER BY position, ordinal";

const COUNT_RECORDS: &str = "SELECT count(*) FROM records WHERE run_id = ?1";

const COUNT_STOPS: &str = "SELECT count(*) FROM stops WHERE run_id = ?1";

const INSERT_RUN: &str = "INSERT INTO runs \
    (prompt, args, model, seed, started_at) \
    VALUES (?1, ?2, ?3, ?4, ?5)";

const INSERT_RECORD: &str = "INSERT INTO records \
    (run_id, seq, task_id, task_seq, kind, effect_id, payload, answer) \
    VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)";

const UPDATE_RUN_ENDED: &str = "UPDATE runs SET \
    ended_at = ?2, status = ?3, result = ?4 \
    WHERE run_id = ?1 AND ended_at IS NULL";

const UPDATE_RUN_MODEL: &str = "UPDATE runs SET model = ?2 \
    WHERE run_id = ?1 AND model IS NULL";

const SELECT_LATEST_RUN: &str = "SELECT \
    run_id, prompt, args, model, started_at, ended_at, seed \
    FROM runs ORDER BY run_id DESC LIMIT 1";

const SELECT_RUN: &str = "SELECT \
    run_id, prompt, args, model, started_at, ended_at, seed \
    FROM runs WHERE run_id = ?1";

const SELECT_RECORDS: &str = "SELECT \
    task_id, task_seq, kind, effect_id, payload, answer, seq \
    FROM records WHERE run_id = ?1 ORDER BY seq";

const SELECT_FIRST_EVENT: &str = "SELECT payload FROM records \
    WHERE run_id = ?1 AND task_id = ?2 AND kind = 'event' \
    AND json_extract(payload, '$.kind') = ?3 \
    ORDER BY seq LIMIT 1";

const SELECT_EVENTS: &str = "SELECT payload FROM records \
    WHERE run_id = ?1 AND task_id = ?2 AND kind = 'event' \
    AND json_extract(payload, '$.kind') = ?3 \
    ORDER BY seq";

fn run_row(row: &turso::Row) -> Result<RunRow, JournalError> {
    Ok(RunRow {
        id: row.get::<i64>(0)?,
        launch: Launch {
            prompt: row.get::<String>(1)?,
            args: row.get::<String>(2)?,
            model: row.get::<Option<String>>(3)?,
        },
        started_at: Timestamp::from_unix_millis(row.get::<i64>(4)?),
        ended: row.get::<Option<i64>>(5)?.is_some(),
        seed: row.get::<String>(6)?,
    })
}

fn corrupt_stop(column: &str, error: &turso::Error) -> JournalError {
    JournalError::Corrupt(format!(
        "expected the {column} of a stop as stored, found a value of another type: {error}"
    ))
}

fn narrow(value: i64, what: &str) -> Result<u32, JournalError> {
    u32::try_from(value).map_err(|_| {
        JournalError::Corrupt(format!(
            "expected a stop's {what} to fit u32, found {value}"
        ))
    })
}

const fn signed(value: u64) -> i64 {
    i64::from_le_bytes(value.to_le_bytes())
}

const fn unsigned(value: i64) -> u64 {
    u64::from_le_bytes(value.to_le_bytes())
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| i64::try_from(elapsed.as_millis()).ok())
        .unwrap_or(0)
}
