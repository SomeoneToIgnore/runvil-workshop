//! The workspace file: the single Turso database (`.rvwork`) that mirrors
//! the in-memory grant set and holds window state and opaque ui-state
//! values between sessions.
//!
//! This is the persistence seam of the workspace subsystem. The in-memory
//! grant set stays the confinement source of truth; nothing here is
//! consulted on a request path. All database I/O is async because turso's
//! API is async-native, and it all runs on one actor task that owns the
//! one connection ([`run_actor`]): channel order is disk order.
//!
//! Schema v1 holds three tables: `meta`, `grants`, and `kv`. The `kv`
//! table holds the window geometry and the opaque ui-state values the
//! SPA owns ([`UI_STATE_KEYS`]).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::{fs, io};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::{mpsc, oneshot};

use crate::blocking::{blocking, try_blocking};
use crate::error::WorkspaceError;
use crate::rfc3339::now_rfc3339;

/// The kv keys the workspace bucket accepts.
pub(crate) const UI_STATE_KEYS: [&str; 3] = ["layout", "tree", "closed_editors"];

/// Meta key naming the file format; always [`FORMAT_NAME`].
const META_FORMAT: &str = "format";
/// Meta key holding the schema version; always [`SUPPORTED_VERSION`]
/// for files this build writes.
const META_VERSION: &str = "version";
/// Meta key holding the display name; a file without it is refused.
const META_NAME: &str = "name";
/// Meta key holding the RFC 3339 creation time.
const META_CREATED_AT: &str = "created_at";
/// The kv key holding the desktop app's saved geometry as JSON; the other kv
/// keys are the opaque ui-state values in [`UI_STATE_KEYS`].
const KV_WINDOW: &str = "window";

/// The value every workspace file stores under [`META_FORMAT`].
const FORMAT_NAME: &str = "runvil-workspace";
/// The schema version this build reads and writes, as both the `meta`
/// text and the `user_version` pragma.
const SUPPORTED_VERSION: &str = "1";
/// [`SUPPORTED_VERSION`] as the pragma integer.
const SUPPORTED_USER_VERSION: i64 = 1;

/// The size of a WAL file that holds a header and no frames. A sidecar
/// this small holds nothing the main file lacks.
const WAL_HEADER_SIZE: u64 = 32;

/// The v1 schema, as applied at create time. `user_version` holds the
/// schema version; `meta` stores the format stamp and display name;
/// `grants` mirrors the in-memory grant set in tree order; `kv` holds
/// JSON values keyed by name (`window` and the ui-state keys).
const SCHEMA_V1: &str = "\
PRAGMA user_version = 1;

CREATE TABLE meta (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

CREATE TABLE grants (
    path     TEXT PRIMARY KEY,
    position INTEGER NOT NULL,
    added_at TEXT NOT NULL
);

CREATE TABLE kv (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
";

/// How many commands may wait in the channel before senders back off.
/// Grants arrive at user-gesture rate and geometry saves are debounced,
/// so a small bound is ample; a full channel is a symptom.
const COMMAND_QUEUE_DEPTH: usize = 32;

/// The create-time insert: a path given twice is a caller bug and fails
/// on the primary key rather than silently collapsing.
const INSERT_GRANT: &str = "INSERT INTO grants (path, position, added_at) VALUES (?1, ?2, ?3)";
/// The `add_grant` insert: a held path moves to the new position.
const REPLACE_GRANT: &str =
    "INSERT OR REPLACE INTO grants (path, position, added_at) VALUES (?1, ?2, ?3)";

/// The entries a workspace may grow beside its file, each created
/// lazily by its own project; duplicate copies whichever exist, minus
/// [`DERIVED_SIBLINGS`].
const WORKSPACE_SIBLINGS: &[&str] = &["agents", "runs", "terminals", "plugins", "index.db"];
/// Siblings derived from the others and rebuilt on demand; duplicate
/// never copies them.
const DERIVED_SIBLINGS: &[&str] = &["index.db"];

/// A reply slot for a command that answers with success or failure.
type Ack = oneshot::Sender<Result<(), WorkspaceFileError>>;

/// A workspace-file operation failure. Public because [`WorkspaceError`]
/// wraps it at the route boundary; nothing outside the crate constructs
/// one.
///
/// [`WorkspaceError`]: crate::WorkspaceError
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum WorkspaceFileError {
    /// The path could not be handed to the database, or does
    /// not name a usable file.
    #[error("workspace file path cannot be used")]
    Io {
        /// The underlying I/O failure.
        #[source]
        source: io::Error,
    },

    /// The database refused the operation.
    #[error("workspace database operation failed")]
    Database {
        /// The underlying database failure.
        #[source]
        source: turso::Error,
    },

    /// The file is not a Runvil workspace: not a database, or a
    /// database without the `meta` stamp.
    #[error("{} is not a runvil workspace file", path.display())]
    NotAWorkspace {
        /// The refused path.
        path: PathBuf,
    },

    /// The file is a workspace written by a build with a different
    /// schema version.
    #[error(
        "workspace file version {found} is unsupported; this build supports version {supported}"
    )]
    UnsupportedVersion {
        /// The version the file declares.
        found: String,
        /// The version this build supports.
        supported: &'static str,
    },

    /// The actor behind the handle has stopped.
    #[error("workspace file is closed")]
    Closed,
}

impl From<turso::Error> for WorkspaceFileError {
    fn from(source: turso::Error) -> Self {
        Self::Database { source }
    }
}

/// Everything a workspace file holds between sessions.
#[derive(Debug, Clone)]
pub(crate) struct WorkspaceContents {
    /// Display name (meta 'name').
    pub(crate) name: String,
    /// Granted roots in tree order (grants table, ordered by position).
    pub(crate) grants: Vec<GrantRow>,
    /// Saved window geometry (kv 'window'), absent when never saved.
    pub(crate) window_state: Option<WindowState>,
    /// The opaque ui-state values (kv rows named by [`UI_STATE_KEYS`]),
    /// one entry per key, `None` when never saved.
    pub(crate) ui_state: BTreeMap<&'static str, Option<Value>>,
}

/// One row of the grants table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GrantRow {
    /// Canonical granted root, verbatim-prefix-free.
    pub(crate) path: PathBuf,
    /// Stable tree order.
    pub(crate) position: u32,
    /// RFC 3339 grant time.
    pub(crate) added_at: String,
}

/// The kv 'window' value: the desktop app's saved geometry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct WindowState {
    /// Logical width.
    pub(crate) width: u32,
    /// Logical height.
    pub(crate) height: u32,
    /// Logical x position.
    pub(crate) x: i32,
    /// Logical y position.
    pub(crate) y: i32,
    /// Whether the window is maximized.
    pub(crate) maximized: bool,
}

/// One unit of work for the actor. Each variant that answers holds a
/// `oneshot` reply; a dropped reply means the caller gave up, which the
/// actor ignores.
#[derive(Debug)]
enum Command {
    /// Reads everything the file holds.
    Contents {
        /// Where the contents go.
        reply: oneshot::Sender<Result<WorkspaceContents, WorkspaceFileError>>,
    },
    /// Inserts or replaces one grant; the file assigns its `position`.
    AddGrant {
        /// The grant to persist.
        row: GrantRow,
        /// Fires once the row is written.
        reply: Ack,
    },
    /// Deletes the grant at `path`; the survivors keep their positions.
    RemoveGrant {
        /// The canonical root to forget.
        path: PathBuf,
        /// Fires once the row is gone.
        reply: Ack,
    },
    /// Inserts or replaces the saved window geometry.
    PutWindowState {
        /// The geometry to persist.
        state: WindowState,
        /// Fires once the value is written.
        reply: Ack,
    },
    /// Inserts or replaces one opaque ui-state value. The key is already
    /// allow-listed and the text already validated at the route.
    PutUiState {
        /// The allow-listed kv key.
        key: &'static str,
        /// The JSON text to store verbatim.
        json_text: String,
        /// Fires once the row is written.
        reply: Ack,
    },
    /// Folds the WAL into the main file, then copies the main file to
    /// `destination`, all on the actor so no write lands in between and
    /// no checkpoint runs during the copy.
    Snapshot {
        /// Where the complete copy goes; must not exist.
        destination: Arc<Path>,
        /// Fires once the copy is on disk.
        reply: Ack,
    },
    /// Stops the loop and closes the connection; the reply fires once the
    /// connection is dropped, so a caller can reopen the file safely.
    Shutdown {
        /// Fires after the connection closes.
        reply: oneshot::Sender<()>,
    },
}

/// A handle to an open workspace file: a clone-cheap sender into the
/// actor that owns the connection. Dropping every handle ends the actor
/// and closes the file; [`WorkspaceFile::close`] does the same and waits
/// for it.
#[derive(Debug, Clone)]
pub(crate) struct WorkspaceFile {
    tx: mpsc::Sender<Command>,
    path: Arc<Path>,
}

impl WorkspaceFile {
    /// Creates a new workspace file at `path` holding `contents`, and
    /// returns a handle to it.
    ///
    /// Writes exactly one file at the chosen path: the parent directory
    /// must exist and the path must not. The schema is applied first;
    /// the `meta` stamp, the grants, the window state, and any ui-state
    /// values then land in one transaction. A failure after the file appears
    /// removes it again, so a retry at the same path is not refused.
    pub(crate) async fn create(
        path: &Path,
        contents: &WorkspaceContents,
    ) -> Result<Self, WorkspaceFileError> {
        let probe = path.to_path_buf();
        if blocking(move || probe.exists()).await.map_err(io_failure)? {
            return Err(already_taken("workspace file path is already taken"));
        }
        let conn = open_database(path).await?;
        if let Err(error) = initialize(&conn, contents).await {
            // The connection must go before the file can; a failed
            // removal cannot say more than the write failure did.
            drop(conn);
            let created = path.to_path_buf();
            let _ = blocking(move || {
                let _ = fs::remove_file(wal_sidecar_of(&created));
                let _ = fs::remove_file(&created);
            })
            .await;
            return Err(error);
        }
        Ok(Self::spawn(conn, path))
    }

    /// Opens the workspace file at `path` after validating its stamp.
    ///
    /// Validation reads `user_version`, `meta.format`, and
    /// `meta.version` before anything else and writes nothing; a file
    /// that fails it is left byte-identical. The path must already
    /// exist: opening never creates.
    pub(crate) async fn open(path: &Path) -> Result<Self, WorkspaceFileError> {
        let probe = path.to_path_buf();
        if !blocking(move || probe.is_file())
            .await
            .map_err(io_failure)?
        {
            return Err(WorkspaceFileError::Io {
                source: io::Error::new(io::ErrorKind::NotFound, "workspace file does not exist"),
            });
        }
        let conn = match open_database(path).await {
            Ok(conn) => conn,
            Err(error) if is_not_a_database(&error) => {
                return Err(WorkspaceFileError::NotAWorkspace {
                    path: path.to_path_buf(),
                });
            }
            Err(error) => return Err(error),
        };
        let refused = || WorkspaceFileError::NotAWorkspace {
            path: path.to_path_buf(),
        };
        let user_version = match read_user_version(&conn).await {
            Ok(version) => version,
            // A file with a foreign header fails here rather than at open.
            Err(error) if is_not_a_database(&error) => return Err(refused()),
            Err(error) => return Err(error),
        };
        let mut meta_rows = conn
            .query(
                "SELECT count(*) FROM sqlite_schema WHERE type = 'table' AND name = 'meta'",
                (),
            )
            .await?;
        let has_meta = match meta_rows.next().await? {
            Some(row) => row.get::<i64>(0)? > 0,
            None => false,
        };
        if !has_meta {
            return Err(refused());
        }
        match read_meta(&conn, META_FORMAT).await? {
            Some(format) if format == FORMAT_NAME => {}
            _ => return Err(refused()),
        }
        let version = read_meta(&conn, META_VERSION).await?.ok_or_else(refused)?;
        if version != SUPPORTED_VERSION {
            return Err(WorkspaceFileError::UnsupportedVersion {
                found: version,
                supported: SUPPORTED_VERSION,
            });
        }
        if user_version != SUPPORTED_USER_VERSION {
            return Err(WorkspaceFileError::UnsupportedVersion {
                found: user_version.to_string(),
                supported: SUPPORTED_VERSION,
            });
        }
        Ok(Self::spawn(conn, path))
    }

    /// Where the file lives on disk.
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// Reads everything the file holds.
    pub(crate) async fn contents(&self) -> Result<WorkspaceContents, WorkspaceFileError> {
        self.request(|reply| Command::Contents { reply }).await
    }

    /// Persists one grant at one past the file's current maximum
    /// position, so grants reopen in the order they were made. The
    /// row's own `position` is not consulted; only the file knows its
    /// maximum. Re-granting a held path moves it to the end.
    pub(crate) async fn add_grant(&self, row: GrantRow) -> Result<(), WorkspaceFileError> {
        self.request(|reply| Command::AddGrant { row, reply }).await
    }

    /// Forgets the grant at `path`; the other grants keep their
    /// positions. Removing a path the file does not hold succeeds.
    pub(crate) async fn remove_grant(&self, path: &Path) -> Result<(), WorkspaceFileError> {
        let path = path.to_path_buf();
        self.request(|reply| Command::RemoveGrant { path, reply })
            .await
    }

    /// Saves the window geometry, replacing any earlier save.
    pub(crate) async fn put_window_state(
        &self,
        state: WindowState,
    ) -> Result<(), WorkspaceFileError> {
        self.request(|reply| Command::PutWindowState { state, reply })
            .await
    }

    /// Stores validated JSON text under `key`, replacing any earlier value.
    ///
    /// # Errors
    /// Returns [`WorkspaceError::WorkspaceFileFailed`] when the write fails.
    pub(crate) async fn put_ui_state(
        &self,
        key: &'static str,
        json_text: String,
    ) -> Result<(), WorkspaceError> {
        self.request(|reply| Command::PutUiState {
            key,
            json_text,
            reply,
        })
        .await?;
        Ok(())
    }

    /// Copies this workspace to `destination` and opens the copy.
    ///
    /// The actor drains every pending write, checkpoints the WAL into
    /// the main file, and copies the file in one command, so no write
    /// lands between the checkpoint and the copy and the copy is
    /// complete without a sidecar. The siblings the workspace has grown
    /// then follow (never the derived index, never anything else in the
    /// folder), and the copy is opened through the usual validation.
    /// Like create, this writes exactly the file at the chosen path and
    /// refuses a path already taken; a destination folder that already
    /// holds a sibling of the same name is refused too, before anything
    /// is written, so another workspace's data is never merged into. A
    /// failure after the copy appears removes the file and every
    /// sibling this call created.
    ///
    /// The probes and the sibling copies are synchronous filesystem work
    /// and run on the blocking pool; the snapshot itself runs on the actor.
    pub(crate) async fn duplicate_to(
        &self,
        destination: &Path,
    ) -> Result<Self, WorkspaceFileError> {
        let source = Arc::clone(&self.path);
        let target: Arc<Path> = Arc::from(destination);
        let siblings = {
            let target = Arc::clone(&target);
            try_blocking(
                move || {
                    if target.exists() {
                        return Err(already_taken("workspace file path is already taken"));
                    }
                    let (Some(source_dir), Some(destination_dir)) =
                        (source.parent(), target.parent())
                    else {
                        return Ok(Vec::new());
                    };
                    if source_dir == destination_dir {
                        return Ok(Vec::new());
                    }
                    let mut siblings = Vec::new();
                    for name in WORKSPACE_SIBLINGS {
                        if DERIVED_SIBLINGS.contains(name) {
                            continue;
                        }
                        let from = source_dir.join(name);
                        if !from.exists() {
                            continue;
                        }
                        let to = destination_dir.join(name);
                        if to.exists() {
                            return Err(already_taken(
                                "destination folder already holds a workspace sibling of the same name",
                            ));
                        }
                        siblings.push((from, to));
                    }
                    Ok(siblings)
                },
                io_failure,
            )
            .await?
        };
        let snapshot_target = Arc::clone(&target);
        self.request(|reply| Command::Snapshot {
            destination: snapshot_target,
            reply,
        })
        .await?;
        try_blocking(
            move || {
                let copy_result: io::Result<()> = (|| {
                    for (from, to) in &siblings {
                        if from.is_dir() {
                            copy_dir_recursive(from, to)?;
                        } else {
                            fs::copy(from, to)?;
                        }
                    }
                    Ok(())
                })();
                if let Err(source) = copy_result {
                    for (_, to) in &siblings {
                        let _ = if to.is_dir() {
                            fs::remove_dir_all(to)
                        } else {
                            fs::remove_file(to)
                        };
                    }
                    let _ = fs::remove_file(&target);
                    return Err(io_failure(source));
                }
                Ok(())
            },
            io_failure,
        )
        .await?;
        Self::open(destination).await
    }

    /// Stops the actor and waits for the connection to close, so the
    /// file can be reopened, copied, or removed immediately afterwards.
    /// A handle whose actor already stopped returns at once.
    pub(crate) async fn close(&self) {
        let (reply, response) = oneshot::channel();
        if self.tx.send(Command::Shutdown { reply }).await.is_ok() {
            let _ = response.await;
        }
    }

    /// Sends the command `make` builds around a fresh reply slot and
    /// awaits the answer; a stopped actor answers [`WorkspaceFileError::Closed`]
    /// from either side of the exchange.
    async fn request<T>(
        &self,
        make: impl FnOnce(oneshot::Sender<Result<T, WorkspaceFileError>>) -> Command,
    ) -> Result<T, WorkspaceFileError> {
        let (reply, response) = oneshot::channel();
        self.tx
            .send(make(reply))
            .await
            .map_err(|_| WorkspaceFileError::Closed)?;
        response.await.map_err(|_| WorkspaceFileError::Closed)?
    }

    /// Starts the actor over `conn`, the connection to the file at
    /// `path`, and returns its handle.
    fn spawn(conn: turso::Connection, path: &Path) -> Self {
        let (tx, rx) = mpsc::channel(COMMAND_QUEUE_DEPTH);
        let path: Arc<Path> = Arc::from(path);
        tokio::spawn(run_actor(rx, conn, Arc::clone(&path)));
        Self { tx, path }
    }
}

/// The ui-state map with every key present and no value: what a file
/// with no ui-state rows reads as, and what save-as writes.
pub(crate) fn empty_ui_state() -> BTreeMap<&'static str, Option<Value>> {
    UI_STATE_KEYS.into_iter().map(|key| (key, None)).collect()
}

/// The actor loop: one task, one connection, channel order is disk
/// order. Ends when the last sender drops or a `Shutdown` arrives; either
/// way the connection closes through [`close_database`], so the file is
/// left alone at `path` with no sidecar beside it.
async fn run_actor(mut rx: mpsc::Receiver<Command>, conn: turso::Connection, path: Arc<Path>) {
    while let Some(command) = rx.recv().await {
        match command {
            Command::Contents { reply } => {
                let _ = reply.send(read_contents(&conn, &path).await);
            }
            Command::AddGrant { row, reply } => {
                let _ = reply.send(add_grant(&conn, &row).await);
            }
            Command::RemoveGrant { path, reply } => {
                let _ = reply.send(remove_grant(&conn, &path).await);
            }
            Command::PutWindowState { state, reply } => {
                let _ = reply.send(put_kv(&conn, KV_WINDOW, &window_json(&state)).await);
            }
            Command::PutUiState {
                key,
                json_text,
                reply,
            } => {
                let _ = reply.send(put_kv(&conn, key, &json_text).await);
            }
            Command::Snapshot { destination, reply } => {
                let _ = reply.send(snapshot(&conn, &path, destination).await);
            }
            Command::Shutdown { reply } => {
                // Close the channel so no later command outlives the
                // connection, then close the file before answering.
                rx.close();
                close_database(conn, path).await;
                let _ = reply.send(());
                return;
            }
        }
    }
    close_database(conn, path).await;
}

/// Closes the only connection to the database at `path` and leaves
/// exactly the file behind: the WAL is checkpointed into the main file
/// and truncated, the connection dropped, and the emptied `-wal` sidecar
/// removed. A sidecar that still holds frames is never touched; the
/// database replays it on the next open. The sidecar check is filesystem
/// work and runs on the blocking pool, awaited, so the close is complete
/// when this returns.
async fn close_database(conn: turso::Connection, path: Arc<Path>) {
    if let Err(error) = checkpoint(&conn).await {
        tracing::warn!(%error, path = %path.display(), "workspace file checkpoint failed on close");
    }
    drop(conn);
    let sidecar = wal_sidecar_of(&path);
    if let Err(error) = blocking(move || {
        let Ok(metadata) = fs::metadata(&sidecar) else {
            return;
        };
        if metadata.len() > WAL_HEADER_SIZE {
            tracing::warn!(
                path = %sidecar.display(),
                "workspace file wal sidecar still holds frames after close; leaving it in place"
            );
            return;
        }
        if let Err(error) = fs::remove_file(&sidecar) {
            tracing::warn!(%error, path = %sidecar.display(), "workspace file wal sidecar not removed");
        }
    })
    .await
    {
        tracing::warn!(%error, path = %path.display(), "workspace file wal sidecar not checked");
    }
}

/// Folds every WAL frame into the main file and truncates the WAL, so
/// the main file alone is a complete copy of the database.
async fn checkpoint(conn: &turso::Connection) -> Result<(), WorkspaceFileError> {
    // The pragma answers with a status row (busy, log, checkpointed);
    // it must be read as a query and drained for the work to complete.
    let mut rows = conn.query("PRAGMA wal_checkpoint(TRUNCATE)", ()).await?;
    while rows.next().await?.is_some() {}
    Ok(())
}

/// Checkpoints the database at `path` and copies the main file to
/// `destination`. Running on the actor, between commands, this is the
/// one moment the main file is guaranteed complete and still: the
/// actor owns the only connection, so nothing writes or checkpoints
/// until the copy returns. The copy is synchronous filesystem work and
/// runs on the blocking pool, awaited here so the actor handles no other
/// command while it is in flight, the same discipline as
/// [`close_database`].
async fn snapshot(
    conn: &turso::Connection,
    path: &Arc<Path>,
    destination: Arc<Path>,
) -> Result<(), WorkspaceFileError> {
    checkpoint(conn).await?;
    let from = Arc::clone(path);
    match blocking(move || fs::copy(&from, &destination)).await {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(source)) | Err(source) => Err(io_failure(source)),
    }
}

/// Applies the v1 schema to a freshly created database, then writes
/// `contents` into it in one transaction. Grants land with the positions
/// they already have: create trusts its caller's order.
async fn initialize(
    conn: &turso::Connection,
    contents: &WorkspaceContents,
) -> Result<(), WorkspaceFileError> {
    const INSERT_META: &str = "INSERT INTO meta (key, value) VALUES (?1, ?2)";
    conn.execute_batch(SCHEMA_V1).await?;
    conn.execute("BEGIN", ()).await?;
    let result: Result<(), WorkspaceFileError> = async {
        conn.execute(INSERT_META, (META_FORMAT, FORMAT_NAME))
            .await?;
        conn.execute(INSERT_META, (META_VERSION, SUPPORTED_VERSION))
            .await?;
        conn.execute(INSERT_META, (META_NAME, contents.name.as_str()))
            .await?;
        conn.execute(INSERT_META, (META_CREATED_AT, now_rfc3339()))
            .await?;
        for grant in &contents.grants {
            insert_grant(conn, INSERT_GRANT, grant, grant.position).await?;
        }
        if let Some(window) = &contents.window_state {
            put_kv(conn, KV_WINDOW, &window_json(window)).await?;
        }
        for (key, value) in &contents.ui_state {
            if let Some(value) = value {
                put_kv(conn, key, &value.to_string()).await?;
            }
        }
        Ok(())
    }
    .await;
    if result.is_err() {
        // A failed rollback cannot say more than the write failure did.
        let _ = conn.execute("ROLLBACK", ()).await;
        return result;
    }
    conn.execute("COMMIT", ()).await?;
    Ok(())
}

/// Inserts or replaces `row` at one past the file's current maximum
/// position, so the grants table keeps insertion order across sessions.
/// The row's own `position` is not consulted: only the file knows its
/// maximum. Re-granting a path it already holds moves it to the end.
async fn add_grant(conn: &turso::Connection, row: &GrantRow) -> Result<(), WorkspaceFileError> {
    let mut rows = conn
        .query("SELECT COALESCE(MAX(position), -1) + 1 FROM grants", ())
        .await?;
    let position = match rows.next().await? {
        // The sum is never negative; a table past `u32::MAX` grants can
        // only saturate.
        Some(row) => u32::try_from(row.get::<i64>(0)?).unwrap_or(u32::MAX),
        None => 0,
    };
    insert_grant(conn, REPLACE_GRANT, row, position).await
}

/// Writes `row` at `position` with `statement`, one of [`INSERT_GRANT`]
/// and [`REPLACE_GRANT`].
async fn insert_grant(
    conn: &turso::Connection,
    statement: &str,
    row: &GrantRow,
    position: u32,
) -> Result<(), WorkspaceFileError> {
    let path = row.path.to_string_lossy();
    conn.execute(statement, (path.as_ref(), position, row.added_at.as_str()))
        .await?;
    Ok(())
}

/// Deletes the grant at `path`. The survivors keep their positions and
/// the next grant takes one past the maximum.
async fn remove_grant(conn: &turso::Connection, path: &Path) -> Result<(), WorkspaceFileError> {
    let path = path.to_string_lossy();
    conn.execute("DELETE FROM grants WHERE path = ?1", (path.as_ref(),))
        .await?;
    Ok(())
}

/// Inserts or replaces one `kv` row (`window` or an allow-listed ui-state key).
async fn put_kv(
    conn: &turso::Connection,
    key: &'static str,
    value: &str,
) -> Result<(), WorkspaceFileError> {
    conn.execute(
        "INSERT OR REPLACE INTO kv (key, value) VALUES (?1, ?2)",
        (key, value),
    )
    .await?;
    Ok(())
}

/// The kv text for a window state. A five-field struct of plain numbers
/// and a bool always serializes; the Result is a trait artifact.
fn window_json(state: &WindowState) -> String {
    serde_json::to_string(state).unwrap_or_default()
}

/// The path of the WAL sidecar the database keeps beside `path`.
fn wal_sidecar_of(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push("-wal");
    PathBuf::from(name)
}

/// Reads the display name, the grants in position order, the saved
/// window, and the ui-state values from an already validated connection
/// to the file at `path`. A file without a display name is refused as
/// not a workspace.
async fn read_contents(
    conn: &turso::Connection,
    path: &Path,
) -> Result<WorkspaceContents, WorkspaceFileError> {
    let name =
        read_meta(conn, META_NAME)
            .await?
            .ok_or_else(|| WorkspaceFileError::NotAWorkspace {
                path: path.to_path_buf(),
            })?;
    let mut grant_rows = conn
        .query(
            "SELECT path, position, added_at FROM grants ORDER BY position",
            (),
        )
        .await?;
    let mut grants = Vec::new();
    while let Some(row) = grant_rows.next().await? {
        let path: String = row.get(0)?;
        grants.push(GrantRow {
            path: PathBuf::from(path),
            position: row.get(1)?,
            added_at: row.get(2)?,
        });
    }
    let mut window_state = None;
    let mut ui_state = empty_ui_state();
    let mut kv_rows = conn.query("SELECT key, value FROM kv", ()).await?;
    while let Some(row) = kv_rows.next().await? {
        let key: String = row.get(0)?;
        let json: String = row.get(1)?;
        if key == KV_WINDOW {
            match serde_json::from_str(&json) {
                Ok(state) => window_state = Some(state),
                Err(error) => {
                    tracing::warn!(%error, "saved window state does not parse; using defaults");
                }
            }
        } else if let Some(allowed) = UI_STATE_KEYS.iter().copied().find(|&k| k == key) {
            match serde_json::from_str(&json) {
                Ok(value) => {
                    ui_state.insert(allowed, Some(value));
                }
                Err(error) => {
                    tracing::warn!(%error, key = allowed, "saved ui state does not parse; reading it as absent");
                }
            }
        }
    }
    Ok(WorkspaceContents {
        name,
        grants,
        window_state,
        ui_state,
    })
}

/// Reads one `meta` value; `None` when the key is absent.
async fn read_meta(
    conn: &turso::Connection,
    key: &str,
) -> Result<Option<String>, WorkspaceFileError> {
    let mut rows = conn
        .query("SELECT value FROM meta WHERE key = ?1", (key,))
        .await?;
    match rows.next().await? {
        Some(row) => Ok(Some(row.get(0)?)),
        None => Ok(None),
    }
}

/// Opens the database at `path`, creating the file when absent, and
/// returns one connection to it.
///
/// The connection is the caller's only handle on the database and keeps
/// it alive. The parent directory must already exist: this creates the
/// file, never a directory.
pub(crate) async fn open_database(path: &Path) -> Result<turso::Connection, WorkspaceFileError> {
    // turso addresses databases by string, so a path that is not UTF-8
    // cannot be opened at all; surface that as the I/O failure it is.
    let path = path.to_str().ok_or_else(|| WorkspaceFileError::Io {
        source: io::Error::new(
            io::ErrorKind::InvalidInput,
            "workspace file path must be utf-8",
        ),
    })?;
    let database = turso::Builder::new_local(path).build().await?;
    Ok(database.connect()?)
}

/// Creates a database at `path` that is not a workspace - one foreign
/// table and no stamp - and closes it, so tests in dependent crates can
/// exercise the refusal path without a database dependency of their own.
///
/// # Errors
/// Returns [`WorkspaceFileError`] when the file cannot be created or the
/// table cannot be written.
#[cfg(any(test, feature = "test-fixtures"))]
pub async fn create_alien_database_for_test(path: &Path) -> Result<(), WorkspaceFileError> {
    let conn = open_database(path).await?;
    conn.execute_batch("CREATE TABLE notes (body TEXT NOT NULL);")
        .await?;
    Ok(())
}

/// Reads the `user_version` pragma.
async fn read_user_version(conn: &turso::Connection) -> Result<i64, WorkspaceFileError> {
    let mut rows = conn.query("PRAGMA user_version", ()).await?;
    match rows.next().await? {
        Some(row) => Ok(row.get(0)?),
        None => Ok(0),
    }
}

/// An `AlreadyExists` I/O refusal holding `message`: the shape both
/// create and duplicate use to refuse a path that is already taken.
fn already_taken(message: &'static str) -> WorkspaceFileError {
    WorkspaceFileError::Io {
        source: io::Error::new(io::ErrorKind::AlreadyExists, message),
    }
}

/// An I/O failure as the file error that wraps it.
fn io_failure(source: io::Error) -> WorkspaceFileError {
    WorkspaceFileError::Io { source }
}

/// Whether a database failure says the file is not a database at all.
fn is_not_a_database(error: &WorkspaceFileError) -> bool {
    matches!(
        error,
        WorkspaceFileError::Database {
            source: turso::Error::NotAdb(_) | turso::Error::Corrupt(_)
        }
    )
}

/// Copies the tree under `from` to `to`, creating directories as needed.
fn copy_dir_recursive(from: &Path, to: &Path) -> io::Result<()> {
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir_recursive(&entry.path(), &target)?;
        } else {
            fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

/// The file stem of `path`, the display name a file falls back to.
pub(crate) fn stem_of(path: &Path) -> String {
    path.file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests;
