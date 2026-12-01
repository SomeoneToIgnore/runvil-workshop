//! The stored form of a run's result: the raw columns `end_run` writes,
//! and the rows `run` refuses because they fit no result.

use std::num::NonZeroU32;

use runvil::{Error, ErrorCode, SourceLoc};
use workshop_run_log::{LogError, RunId, RunLog};

use crate::support::{AGENT, connect, meta, reopen};

const DONE: Option<&str> = Some("done");
const TB: Option<&str> = Some("tool_backend");
const CAN: Option<&str> = Some("canceled");
const MSG: Option<&str> = Some("failed");

type BadShape = (
    &'static str,
    &'static str,
    Option<&'static str>,
    Option<&'static str>,
    Option<&'static str>,
);

/// Every result-column combination that fits no valid outcome.
const CORRUPT_SHAPES: &[BadShape] = &[
    ("completed_no_text", "completed", None, None, None),
    ("completed_with_err", "completed", DONE, TB, MSG),
    ("completed_with_msg", "completed", DONE, None, MSG),
    ("failed_no_msg", "failed", None, TB, None),
    ("failed_no_code", "failed", None, None, MSG),
    ("failed_with_text", "failed", DONE, TB, MSG),
    ("failed_canceled", "failed", None, CAN, CAN),
    ("canceled_bad_code", "canceled", None, TB, MSG),
    ("canceled_no_code", "canceled", None, None, CAN),
    ("canceled_no_msg", "canceled", None, CAN, None),
    ("canceled_with_text", "canceled", DONE, CAN, CAN),
];

/// Corrupt scalar columns, ordered so each triggers its own validation check.
const CORRUPT_COLUMNS: &[(&str, &str, &[&str])] = &[
    (
        "unknown_code",
        "status = 'failed', final_text = NULL, error_code = 'exploded', error_message = 'failed'",
        &["error_code", "exploded"],
    ),
    (
        "unknown_status",
        "status = 'exploded'",
        &["status", "exploded"],
    ),
    ("negative_flags", "flags = -1", &["flags", "-1"]),
    ("overflow_flags", "flags = 4294967296", &["flags"]),
];

async fn record_ended(log: &mut RunLog, result: Result<String, Error>) -> Result<RunId, LogError> {
    let run = log.begin_run(meta(), AGENT).await?;
    log.end_run(run, result).await?;
    Ok(run)
}

#[tokio::test]
async fn the_status_and_error_code_columns_hold_the_status_and_the_code_tag() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("runs.db");
    let mut located = Error::new(
        ErrorCode::NotFound,
        "expected /notes.md to exist, found nothing",
        ErrorCode::NotFound.prose(),
    );
    located.at = Some(SourceLoc::line("prompt.md", NonZeroU32::new(3).unwrap()));

    let mut log = reopen(&path).await;
    let failed = record_ended(&mut log, Err(located.clone())).await.unwrap();
    let canceled = record_ended(&mut log, Err(Error::canceled()))
        .await
        .unwrap();
    let completed = record_ended(&mut log, Ok("done".to_owned())).await.unwrap();
    drop(log);

    let raw = connect(&path).await;
    let expected = [
        (
            "failed",
            failed,
            "failed",
            None,
            Some(ErrorCode::NotFound.tag()),
            Some(located.located_message()),
        ),
        (
            "canceled",
            canceled,
            "canceled",
            None,
            Some(ErrorCode::Canceled.tag()),
            Some(Error::canceled().located_message()),
        ),
        (
            "completed",
            completed,
            "completed",
            Some("done"),
            None,
            None,
        ),
    ];
    for (label, run, status, final_text, error_code, error_message) in expected {
        let mut rows = raw
            .query(
                "SELECT status, final_text, error_code, error_message FROM runs WHERE run_id = ?1",
                (run.get(),),
            )
            .await
            .unwrap();
        let row = rows.next().await.unwrap().unwrap();
        assert_eq!(row.get::<String>(0).unwrap(), status, "{label}: status");
        assert_eq!(
            row.get::<Option<String>>(1).unwrap().as_deref(),
            final_text,
            "{label}: final_text"
        );
        assert_eq!(
            row.get::<Option<String>>(2).unwrap().as_deref(),
            error_code,
            "{label}: error_code"
        );
        assert_eq!(
            row.get::<Option<String>>(3).unwrap(),
            error_message,
            "{label}: error_message"
        );
    }
}

#[tokio::test]
async fn corrupt_run_rows_read_as_corrupt() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("runs.db");
    let mut log = reopen(&path).await;
    let run = record_ended(&mut log, Ok("done".to_owned())).await.unwrap();

    let raw = connect(&path).await;
    assert!(
        raw.execute(
            "UPDATE runs SET status = 'exploded' WHERE run_id = ?1",
            (run.get(),)
        )
        .await
        .is_err(),
        "the schema refuses an unknown status"
    );
    raw.execute("PRAGMA ignore_check_constraints = ON", ())
        .await
        .unwrap();

    for &(label, status, final_text, error_code, error_message) in CORRUPT_SHAPES {
        raw.execute(
            "UPDATE runs SET status = ?2, final_text = ?3, error_code = ?4, \
             error_message = ?5 WHERE run_id = ?1",
            (run.get(), status, final_text, error_code, error_message),
        )
        .await
        .unwrap();
        let refused = log.run(run).await;
        assert!(
            matches!(&refused, Err(LogError::Corrupt(msg)) if msg.contains(status)),
            "{label}: expected Corrupt naming {status:?}, got {refused:?}"
        );
    }

    for &(label, set_clause, tokens) in CORRUPT_COLUMNS {
        let sql = format!("UPDATE runs SET {set_clause} WHERE run_id = ?1");
        raw.execute(&sql, (run.get(),)).await.unwrap();
        let refused = log.run(run).await;
        let Err(LogError::Corrupt(message)) = refused else {
            panic!("{label}: expected LogError::Corrupt, got {refused:?}");
        };
        for &token in tokens {
            assert!(
                message.contains(token),
                "{label}: expected {token:?} in {message:?}"
            );
        }
    }
}
