//! The user-state store: the in-memory document, its tolerant load, and
//! the off-executor atomic rewrite on every put.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::Path;
use std::sync::Arc;

use serde_json::{Map, Value};
use tokio::sync::Mutex;
use tokio::task::spawn_blocking;
use workshop_support::{StateBucketValue, write_atomic};

use crate::error::UserStateError;

/// The keys the user bucket accepts.
pub const USER_STATE_KEYS: [&str; 5] = [
    "editor_settings",
    "zoom",
    "recent_files",
    "commands_history",
    "ephemeral_layout",
];

/// Name of the persisted user-state file, written in the server's state
/// directory.
pub(crate) const USER_STATE_FILE: &str = "ui-state.json";

/// The account-scoped UI state document: one JSON object in the state
/// directory, held in memory and rewritten whole on every put.
///
/// The in-memory map is the source of truth. A key this build does not
/// know is kept in the map and rewritten with the rest, so a newer
/// build's value survives a round trip through this one, but only the
/// allow-listed keys are served.
#[derive(Debug)]
pub struct UserStateStore {
    /// Where the document persists: `state_dir/ui-state.json`.
    path: Arc<Path>,
    /// The current document, under the single writer's lock. The lock is
    /// held across the write so two puts cannot land their rewrites out
    /// of order.
    state: Mutex<Map<String, Value>>,
}

impl UserStateStore {
    /// Opens the store over `state_dir/ui-state.json`, reading the file
    /// tolerantly: a missing, unreadable, or corrupt file means "no state
    /// yet" - logged and tolerated. Nothing is created until
    /// the first put.
    #[must_use]
    pub fn new(state_dir: &Path) -> Self {
        let path: Arc<Path> = Arc::from(state_dir.join(USER_STATE_FILE));
        let state = match fs::read(&path) {
            Ok(raw) => match serde_json::from_slice::<Value>(&raw) {
                Ok(Value::Object(document)) => document,
                Ok(other) => {
                    let found = match other {
                        Value::Null => "null",
                        Value::Bool(_) => "boolean",
                        Value::Number(_) => "number",
                        Value::String(_) => "string",
                        Value::Array(_) => "array",
                        Value::Object(_) => "object",
                    };
                    tracing::warn!(
                        path = %path.display(),
                        found,
                        "user state is not a JSON object; starting with no state"
                    );
                    Map::new()
                }
                Err(error) => {
                    tracing::warn!(
                        %error,
                        path = %path.display(),
                        "user state corrupt; starting with no state"
                    );
                    Map::new()
                }
            },
            Err(error) => {
                if error.kind() != io::ErrorKind::NotFound {
                    tracing::warn!(
                        %error,
                        path = %path.display(),
                        "user state unreadable; starting with no state"
                    );
                }
                Map::new()
            }
        };
        Self {
            path,
            state: Mutex::new(state),
        }
    }

    /// Every allow-listed key with its stored value, `None` when never
    /// saved.
    pub async fn all(&self) -> BTreeMap<&'static str, Option<Value>> {
        let state = self.state.lock().await;
        USER_STATE_KEYS
            .into_iter()
            .map(|key| (key, state.get(key).cloned()))
            .collect()
    }

    /// Stores the validated `put` under its key, replacing any earlier
    /// value, and rewrites the whole document atomically. A failed write
    /// leaves the new value in memory: the map is the source of truth and
    /// the file is its mirror.
    ///
    /// # Errors
    /// Returns [`UserStateError::Io`] when the write fails.
    pub async fn put(&self, put: StateBucketValue) -> Result<(), UserStateError> {
        let key = put.key();
        let value = put.into_value();
        let mut state = self.state.lock().await;
        if let Some(slot) = state.get_mut(key) {
            *slot = value;
        } else {
            state.insert(key.to_owned(), value);
        }
        // Serializing a map of already-parsed values cannot fail; a
        // failure here is a serde_json invariant break, reported as I/O
        // rather than panicking the server.
        let bytes =
            serde_json::to_vec(&*state).map_err(|error| UserStateError::Io(error.into()))?;
        let path = Arc::clone(&self.path);
        let written = spawn_blocking(move || write_atomic(&path, &bytes))
            .await
            .unwrap_or_else(|join| Err(io::Error::other(join)));
        drop(state);
        written.map_err(|error| {
            tracing::warn!(
                %error,
                path = %self.path.display(),
                "user state write failed; value kept in memory, not persisted"
            );
            UserStateError::Io(error)
        })
    }
}

#[cfg(test)]
#[path = "store-tests.rs"]
mod tests;
