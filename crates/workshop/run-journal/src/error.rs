use std::io;

/// Error returned by journal operations.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum JournalError {
    /// Underlying database error.
    #[error("journal database")]
    Database {
        /// Underlying Turso error.
        #[source]
        source: turso::Error,
    },
    /// Filesystem I/O error.
    #[error("journal file: {context}")]
    Io {
        /// Operation description.
        context: String,
        /// Underlying I/O error.
        #[source]
        source: io::Error,
    },
    /// JSON serialization or deserialization error.
    #[error("journal payload")]
    Payload {
        /// Underlying `serde_json` error.
        #[source]
        source: serde_json::Error,
    },
    /// Requested run id does not exist.
    #[error("journal: unknown run {0}")]
    UnknownRun(i64),
    /// Requested run has already ended.
    #[error("journal: run {0} has ended, so it cannot be resumed")]
    RunEnded(i64),
    /// Stored row is malformed or inconsistent.
    #[error("journal: corrupt row: {0}")]
    Corrupt(String),
    /// Another session holds the journal lock.
    #[error("journal: another session writes to this journal")]
    InUse,
    /// Run changed on disk after being read for resume.
    #[error("journal: run {0} changed after this session read it, so resume it again")]
    Changed(i64),
    /// Session already began a run.
    #[error(
        "journal: a session makes one Harness and begins one run, so start or resume another session"
    )]
    Begun,
    /// Another run in the journal is still unfinished.
    #[error("journal: run {0} is unfinished, so resume or abandon it before a new run begins")]
    Unfinished(i64),
    /// Resumed run was not constructed via [`crate::Session::harness`].
    #[error("journal: a resumed run must be made by Session::harness, which binds its control")]
    Unbound,
}

impl From<turso::Error> for JournalError {
    fn from(source: turso::Error) -> Self {
        JournalError::Database { source }
    }
}

impl From<serde_json::Error> for JournalError {
    fn from(source: serde_json::Error) -> Self {
        JournalError::Payload { source }
    }
}
