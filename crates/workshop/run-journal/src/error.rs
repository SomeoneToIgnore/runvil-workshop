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

impl JournalError {
    /// Returns whether the failure may succeed on retry without the journal files changing.
    #[must_use]
    pub fn is_transient(&self) -> bool {
        matches!(
            self,
            Self::Io { .. }
                | Self::InUse
                | Self::Changed(_)
                | Self::Database {
                    source: turso::Error::Busy(_)
                        | turso::Error::BusySnapshot(_)
                        | turso::Error::Interrupt(_)
                        | turso::Error::IoError(_, _),
                }
        )
    }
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

#[cfg(test)]
mod tests {
    use std::io;

    use super::JournalError;

    #[test]
    fn transient_errors_are_distinguished_from_corrupt_contents() {
        let transient = [
            JournalError::Io {
                context: String::from("read"),
                source: io::Error::new(io::ErrorKind::PermissionDenied, "denied"),
            },
            JournalError::InUse,
            JournalError::Changed(1),
            JournalError::from(turso::Error::Busy(String::from("busy"))),
            JournalError::from(turso::Error::BusySnapshot(String::from("snapshot"))),
            JournalError::from(turso::Error::IoError(io::ErrorKind::Interrupted, "read")),
        ];
        let permanent = [
            JournalError::Corrupt(String::from("bad row")),
            JournalError::from(turso::Error::Corrupt(String::from("bad db"))),
            JournalError::from(turso::Error::NotAdb(String::from("not a db"))),
            JournalError::from(turso::Error::Error(String::from("malformed"))),
        ];

        assert_eq!(
            transient
                .iter()
                .map(JournalError::is_transient)
                .collect::<Vec<_>>(),
            [true; 6]
        );
        assert_eq!(
            permanent
                .iter()
                .map(JournalError::is_transient)
                .collect::<Vec<_>>(),
            [false; 4]
        );
    }
}
