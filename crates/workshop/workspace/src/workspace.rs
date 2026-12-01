//! Confined workspace filesystem access: directory trees, file reads, and
//! file writes jailed to roots the user explicitly granted (drag and drop,
//! the folder picker, or a reopened workspace file), plus the optional
//! workspace file backing and last-workspace pointer that persist grants,
//! window geometry, and opaque ui-state between sessions.
//!
//! A granted folder becomes a root; a granted file grants its parent
//! directory. The in-memory grant set is the confinement source of truth;
//! the optional workspace file mirrors it between sessions and is never
//! consulted on a request path. Every request path is checked lexically
//! (no `..`, and on Windows no NTFS alternate data stream names) and then
//! canonicalized and prefix-matched against the canonical grants before any
//! filesystem operation, so traversal, symlink escapes, and UNC aliases
//! cannot reach outside a grant.

use std::collections::BTreeMap;
use std::fs;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io;
#[cfg(windows)]
use std::os::windows::fs::FileTypeExt;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, PoisonError, RwLock};
use std::time::UNIX_EPOCH;

use serde::{Serialize, Serializer};
use serde_json::Value;
use workshop_support::{StateBucketValue, write_atomic};

use crate::blocking::{blocking, try_blocking};
use crate::error::WorkspaceError;
use crate::rfc3339::now_rfc3339;
use crate::workspace_file::{
    GrantRow, WindowState, WorkspaceContents, WorkspaceFile, WorkspaceFileError, empty_ui_state,
    stem_of,
};

#[cfg(feature = "test-fixtures")]
mod stall;

#[cfg(feature = "test-fixtures")]
pub use stall::WriteStallHandle;

/// The largest file the workspace reads or accepts for a write: the editor
/// targets source text, so one MiB is generous.
const MAX_FILE_BYTES: u64 = 1024 * 1024;

/// The display name of a workspace that has no file yet.
const EPHEMERAL_NAME: &str = "Untitled";

/// The pointer file's name inside the state directory.
const POINTER_FILE: &str = "last-workspace";

/// Whether a tree entry is a directory or a regular file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum EntryKind {
    /// A directory.
    Directory,
    /// A regular file.
    File,
}

/// One entry in a directory listing.
#[derive(Debug, Serialize)]
struct TreeEntry {
    /// The entry's file name (lossy for non-Unicode names).
    name: String,
    /// The entry's full path, ready to pass back to the API.
    path: PathBuf,
    /// Directory or file.
    kind: EntryKind,
    /// Byte length (0 for directories).
    size: u64,
    /// Modification time in milliseconds since the Unix epoch.
    modified_ms: u64,
    /// Whether the entry is currently on disk. Directory listings only
    /// enumerate what exists, so their entries are always `true`; a
    /// granted root deleted from disk lists as `false` so the panel can
    /// flag it for cleanup.
    exists: bool,
}

/// One level of a workspace directory tree.
#[derive(Debug, Serialize)]
pub(crate) struct TreeListing {
    /// The listed directory; `None` when the listing is the granted roots.
    path: Option<PathBuf>,
    /// Directories before files, each group ordered by name.
    entries: Vec<TreeEntry>,
}

/// A file's text plus the metadata a writer needs to detect conflicts.
#[derive(Debug, Serialize)]
pub(crate) struct FileContents {
    /// The canonical file path.
    path: PathBuf,
    /// Byte length.
    size: u64,
    /// The opaque conflict token a writer must echo back as
    /// `expected_token`; see [`file_token`] for its derivation.
    token: String,
    /// The file's UTF-8 text.
    text: String,
}

/// One granted root as the workspace reports it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct GrantEntry {
    /// The canonical granted root.
    pub(crate) path: PathBuf,
    /// Whether the root is on disk right now. A vanished root stays
    /// granted and listed so the user can see it and revoke it.
    exists: bool,
}

/// The workspace as a whole: its file, if any, and what it holds; built
/// by [`Workspace::current`]. It is the JSON body of
/// `GET /workspace/file/current` and of every successful switch.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct WorkspaceSummary {
    /// The backing file; `None` while the workspace is ephemeral.
    #[serde(serialize_with = "lossy_path")]
    pub(crate) path: Option<PathBuf>,
    /// The display name: the file's own, or `Untitled` while ephemeral.
    pub(crate) name: String,
    /// The granted roots in canonical order.
    pub(crate) grants: Vec<GrantEntry>,
    /// The saved window geometry; `None` while ephemeral or never saved.
    pub(crate) window_state: Option<WindowState>,
}

/// Serializes a path as its lossy UTF-8 text, so a path that is not
/// valid Unicode still reaches the wire instead of failing the body.
#[expect(
    clippy::ref_option,
    reason = "serde's serialize_with hands the field over by reference"
)]
fn lossy_path<S: Serializer>(path: &Option<PathBuf>, serializer: S) -> Result<S::Ok, S::Error> {
    path.as_deref()
        .map(Path::to_string_lossy)
        .serialize(serializer)
}

/// What memory keeps beside each granted root so the file holds the
/// workspace's true history: the grant's order among its peers and when
/// it was made. Confinement never reads it. Its two readers are the
/// grant mirror in [`Workspace::grant_and_persist`], which sends a new
/// grant's row to the open file, and [`Workspace::save_as_switched`],
/// which writes every grant into a new file.
#[derive(Debug, Clone, PartialEq, Eq)]
struct GrantMeta {
    /// Stable tree order: the file's `position` when the grant was loaded
    /// from one, one past the current maximum when granted in session.
    position: u32,
    /// RFC 3339 grant time.
    added_at: String,
}

/// The open file behind a file-backed workspace.
#[derive(Debug)]
struct Backing {
    /// The workspace-file actor (single writer, channel-fed).
    file: WorkspaceFile,
    /// The opaque ui-state values, read from the file at open and
    /// updated on every accepted put; what [`Workspace::ui_state`]
    /// reports.
    ui_state: BTreeMap<&'static str, Option<Value>>,
}

/// The workspace: the granted roots and the optional backing file.
///
/// Cloning shares the same state, so the router state and every handler
/// see grants registered through `POST /workspace/grant` immediately. The
/// grant set is the confinement source of truth; the backing file, when
/// present, is its persistent mirror and is swapped at runtime by open,
/// save-as, and duplicate, each recorded in the last-workspace pointer.
#[derive(Debug, Clone)]
pub struct Workspace {
    /// The granted roots, in canonical form, each with its grant order
    /// and time. Read-hot: its own lock.
    grants: Arc<RwLock<BTreeMap<PathBuf, GrantMeta>>>,
    /// The clock a new grant's `added_at` reads: the wall clock in
    /// production, a scripted one in tests that need distinct stamps
    /// without waiting a second between grants.
    now: fn() -> String,
    /// The backing workspace file; `None` while the workspace is
    /// ephemeral.
    backing: Arc<RwLock<Option<Backing>>>,
    /// Serializes ui-state puts so values reach the backing file's actor
    /// in the order they reached memory; see [`Workspace::put_ui_state`].
    ui_state_puts: Arc<tokio::sync::Mutex<()>>,
    /// Serializes the switch operations (open, save-as, duplicate, and
    /// the shutdown close), grants, and revokes. Each switch is two
    /// phases, open or create a handle and then swap it in, with awaits
    /// between them, and the same-file guard in [`Workspace::open_file`]
    /// reads state a concurrent switch would change. One guard held
    /// across the whole switch keeps two openers of one file from ever
    /// existing (turso shares one WAL handle per file process-wide, so the
    /// second swap's close would unlink the sidecar the survivor writes
    /// to) and keeps a reload of the current file from landing after the
    /// backing moved on.
    switches: Arc<tokio::sync::Mutex<()>>,
    /// Set once by [`Workspace::close_backing`] and never cleared: after
    /// the shutdown close no switch may install a backing nobody would
    /// close, so a switch that loses the race to quit is refused.
    closed: Arc<AtomicBool>,
    /// Path to `state_dir/last-workspace` where the last-used file is
    /// remembered between runs; `None` when built without a state
    /// directory (see [`Workspace::with_state_dir`]).
    pointer: Option<Arc<Path>>,
    #[cfg(feature = "test-fixtures")]
    stall: Arc<stall::WriteStall>,
}

impl Default for Workspace {
    fn default() -> Self {
        Self {
            grants: Arc::default(),
            now: now_rfc3339,
            backing: Arc::default(),
            ui_state_puts: Arc::default(),
            switches: Arc::default(),
            closed: Arc::default(),
            pointer: None,
            #[cfg(feature = "test-fixtures")]
            stall: Arc::new(stall::WriteStall::new()),
        }
    }
}

impl Workspace {
    /// Creates an ephemeral workspace with no grants and no file.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// An ephemeral workspace that remembers its last-used file in
    /// `state_dir`: every successful open, save-as, or duplicate records
    /// the new file there, and [`Workspace::reopen_last`] follows the
    /// record at boot. Nothing is read or written until then.
    #[must_use]
    pub fn with_state_dir(state_dir: &Path) -> Self {
        Self {
            pointer: Some(Arc::from(state_dir.join(POINTER_FILE))),
            ..Self::default()
        }
    }

    /// Registers `path` as a granted root in memory only: a directory
    /// grants itself, a file grants its parent directory. A new grant
    /// takes the position one past the current maximum and the current
    /// time; a path already granted keeps the order and time it has.
    /// Handlers use [`Workspace::grant_and_persist`], which also mirrors
    /// the grant into the backing file.
    ///
    /// # Errors
    /// Returns [`WorkspaceError::ForbiddenComponent`] when the path contains
    /// a `..` or stream name, [`WorkspaceError::ResolveGrant`] when it
    /// cannot be canonicalized, and [`WorkspaceError::NotFound`] when a
    /// file path has no parent directory.
    pub fn grant(&self, path: &Path) -> Result<PathBuf, WorkspaceError> {
        self.grant_with_meta(path).map(|(root, _)| root)
    }

    /// [`Workspace::grant`], also returning the order and time memory
    /// holds for the root afterwards: the meta just assigned to a new
    /// grant, or the one an already-granted path keeps. Read under the
    /// same write lock as the insert, so the caller sees the row memory
    /// holds rather than a later snapshot.
    fn grant_with_meta(&self, path: &Path) -> Result<(PathBuf, GrantMeta), WorkspaceError> {
        reject_forbidden(path)?;
        let canonical = canonicalize_simplified(path)
            .map_err(|source| WorkspaceError::ResolveGrant { source })?;
        let root = if canonical.is_dir() {
            canonical
        } else {
            canonical
                .parent()
                .map(Path::to_owned)
                .ok_or(WorkspaceError::NotFound)?
        };
        let mut grants = self.grants.write().unwrap_or_else(PoisonError::into_inner);
        if let Some(meta) = grants.get(&root) {
            return Ok((root, meta.clone()));
        }
        let position = grants
            .values()
            .map(|meta| meta.position)
            .max()
            .map_or(0, |max| max.saturating_add(1));
        let meta = GrantMeta {
            position,
            added_at: (self.now)(),
        };
        grants.insert(root.clone(), meta.clone());
        Ok((root, meta))
    }

    /// The grant key a revoke of `path` removes, changing nothing; the
    /// removal is [`Workspace::remove_root`], and handlers use
    /// [`Workspace::revoke_and_persist`]. A path that is itself a stored
    /// key names that grant with no filesystem call, so a root deleted
    /// from disk or replaced by a link stays revocable by the key the
    /// roots listing handed the client. Any other path resolves by exact
    /// canonical match, and one that no longer exists is its own key.
    ///
    /// # Errors
    /// Returns [`WorkspaceError::ForbiddenComponent`] when the path contains
    /// a `..` or stream name, and [`WorkspaceError::ResolveGrant`] when
    /// canonicalization fails for a reason other than absence.
    fn revoke_key(&self, path: &Path) -> Result<PathBuf, WorkspaceError> {
        reject_forbidden(path)?;
        let stored = self
            .grants
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get_key_value(path)
            .map(|(key, _)| key.clone());
        if let Some(key) = stored {
            return Ok(key);
        }
        match canonicalize_simplified(path) {
            Ok(canonical) => Ok(canonical),
            Err(source) if source.kind() == io::ErrorKind::NotFound => Ok(path.to_path_buf()),
            Err(source) => Err(WorkspaceError::ResolveGrant { source }),
        }
    }

    /// Removes the grant stored under `key`, as [`Workspace::revoke_key`]
    /// resolved it, from memory only. Nested grants are independent:
    /// revoking a parent leaves a separately granted child intact, and
    /// files under the child stay reachable while everything else under
    /// the parent loses access on its next operation.
    ///
    /// # Errors
    /// Returns [`WorkspaceError::NotGranted`] when `key` is not a granted
    /// root.
    fn remove_root(&self, key: &Path) -> Result<(), WorkspaceError> {
        let removed = self
            .grants
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(key)
            .is_some();
        if !removed {
            return Err(WorkspaceError::NotGranted);
        }
        Ok(())
    }

    /// The granted roots in canonical (path) order. Grant order is kept
    /// beside each root and reaches the file through save-as, not here.
    #[must_use]
    pub(crate) fn granted_roots(&self) -> Vec<PathBuf> {
        self.grants
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .keys()
            .cloned()
            .collect()
    }

    /// Lists one level of `path`, or the granted roots when `path` is
    /// `None` or empty. Directories sort before files, each group ordered
    /// by name.
    ///
    /// A link may be classified as a folder or a file from its own
    /// attributes (Windows) or from a type-only stat (Unix), but listing
    /// never opens it and never reports its target's size or time;
    /// opening a link still confines. Opening a Windows link target can
    /// stall on, or authenticate to, the remote server of a UNC link.
    ///
    /// # Errors
    /// Returns [`WorkspaceError`] when the path is forbidden, outside every
    /// grant, missing, not a directory, or cannot be listed.
    pub(crate) fn tree(&self, path: Option<&Path>) -> Result<TreeListing, WorkspaceError> {
        let Some(path) = path.filter(|path| !path.as_os_str().is_empty()) else {
            let entries = self
                .granted_roots()
                .into_iter()
                .map(|root| {
                    let metadata = fs::metadata(&root).ok();
                    // The folder's own name reads better than the full path in
                    // the tree; the path stays available as the row tooltip. A
                    // drive root (C:\) has no file name and shows the path.
                    let name = root.file_name().map_or_else(
                        || root.to_string_lossy().into_owned(),
                        |name| name.to_string_lossy().into_owned(),
                    );
                    TreeEntry {
                        name,
                        path: root,
                        kind: EntryKind::Directory,
                        size: 0,
                        modified_ms: metadata.as_ref().map_or(0, modified_ms),
                        exists: metadata.is_some(),
                    }
                })
                .collect();
            return Ok(TreeListing {
                path: None,
                entries,
            });
        };
        let canonical = self.confine_existing(path)?;
        let metadata =
            fs::metadata(&canonical).map_err(|source| WorkspaceError::InspectPath { source })?;
        if !metadata.is_dir() {
            return Err(WorkspaceError::NotADirectory);
        }
        let mut entries = Vec::new();
        for entry in
            fs::read_dir(&canonical).map_err(|source| WorkspaceError::ListDirectory { source })?
        {
            let entry = entry.map_err(|source| WorkspaceError::ListDirectory { source })?;
            let own = entry
                .metadata()
                .map_err(|source| WorkspaceError::InspectPath { source })?;
            let is_link = own.is_symlink();
            let is_dir = if is_link {
                #[cfg(windows)]
                {
                    own.file_type().is_symlink_dir()
                }
                #[cfg(unix)]
                {
                    fs::metadata(entry.path()).is_ok_and(|target| target.is_dir())
                }
            } else {
                own.is_dir()
            };
            entries.push(TreeEntry {
                name: entry.file_name().to_string_lossy().into_owned(),
                path: entry.path(),
                kind: if is_dir {
                    EntryKind::Directory
                } else {
                    EntryKind::File
                },
                size: if !is_link && own.is_file() {
                    own.len()
                } else {
                    0
                },
                modified_ms: modified_ms(&own),
                exists: true,
            });
        }
        entries.sort_by(|a, b| {
            (a.kind != EntryKind::Directory)
                .cmp(&(b.kind != EntryKind::Directory))
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
                .then_with(|| a.name.cmp(&b.name))
        });
        Ok(TreeListing {
            path: Some(canonical),
            entries,
        })
    }

    /// Reads a confined UTF-8 text file with its size and conflict
    /// token. Binary and oversized files are rejected.
    ///
    /// # Errors
    /// Returns [`WorkspaceError`] when the path is forbidden, outside every
    /// grant, missing, not a regular file, binary, not UTF-8, oversized, or
    /// cannot be read.
    pub(crate) fn read_file(&self, path: &Path) -> Result<FileContents, WorkspaceError> {
        let canonical = self.confine_existing(path)?;
        let metadata =
            fs::metadata(&canonical).map_err(|source| WorkspaceError::InspectPath { source })?;
        if !metadata.is_file() {
            return Err(WorkspaceError::NotAFile);
        }
        if metadata.len() > MAX_FILE_BYTES {
            return Err(WorkspaceError::FileTooLarge {
                limit: MAX_FILE_BYTES,
            });
        }
        let bytes = fs::read(&canonical).map_err(|source| WorkspaceError::ReadFile { source })?;
        if bytes.contains(&0) {
            return Err(WorkspaceError::BinaryFile);
        }
        let token = file_token(&metadata, &bytes);
        let text = String::from_utf8(bytes).map_err(|source| WorkspaceError::NotUtf8 { source })?;
        Ok(FileContents {
            path: canonical,
            size: metadata.len(),
            token,
            text,
        })
    }

    /// Writes `text` to a confined path, creating the file when it does not
    /// exist. When the file exists, `expected_token` must match its current
    /// conflict token or the write is refused as a conflict.
    ///
    /// # Errors
    /// Returns [`WorkspaceError::FileTooLarge`] when the text exceeds the
    /// size limit, [`WorkspaceError::ModifiedConflict`] when the token is
    /// stale, absent, or underivable for the existing file, and otherwise
    /// [`WorkspaceError`] when the path is forbidden, outside every grant,
    /// not a regular file, or cannot be written.
    pub(crate) fn write_file(
        &self,
        path: &Path,
        text: String,
        expected_token: Option<&str>,
    ) -> Result<FileContents, WorkspaceError> {
        if text.len() as u64 > MAX_FILE_BYTES {
            return Err(WorkspaceError::FileTooLarge {
                limit: MAX_FILE_BYTES,
            });
        }
        reject_forbidden(path)?;
        let canonical = match canonicalize_simplified(path) {
            Ok(canonical) => self.check_confined(canonical)?,
            Err(source) if source.kind() == io::ErrorKind::NotFound => {
                // A dangling symlink canonicalizes as NotFound, but fs::write
                // would follow it and create the target outside the grant.
                match fs::symlink_metadata(path) {
                    Ok(_) => return Err(WorkspaceError::OutsideGrants),
                    Err(source) if source.kind() == io::ErrorKind::NotFound => {}
                    Err(source) => return Err(WorkspaceError::InspectPath { source }),
                }
                let parent = path.parent().ok_or(WorkspaceError::NotFound)?;
                let canonical_parent = canonicalize_existing(parent)?;
                let name = path.file_name().ok_or(WorkspaceError::ForbiddenComponent)?;
                self.check_confined(canonical_parent.join(name))?
            }
            Err(source) => return Err(WorkspaceError::ResolvePath { source }),
        };
        match fs::metadata(&canonical) {
            Ok(metadata) => {
                if !metadata.is_file() {
                    return Err(WorkspaceError::NotAFile);
                }
                // Fail closed: only a derivable on-disk token that equals
                // the writer's token proves the file is unchanged.
                let current = mtime_token(&metadata).or_else(|| {
                    (metadata.len() <= MAX_FILE_BYTES)
                        .then(|| fs::read(&canonical).ok().map(|bytes| hash_token(&bytes)))
                        .flatten()
                });
                match (current, expected_token) {
                    (Some(current), Some(expected)) if current == expected => {}
                    _ => return Err(WorkspaceError::ModifiedConflict),
                }
            }
            Err(source) if source.kind() == io::ErrorKind::NotFound => {}
            Err(source) => return Err(WorkspaceError::InspectPath { source }),
        }
        #[cfg(feature = "test-fixtures")]
        let _done = self.stall_wait();
        write_atomic(&canonical, text.as_bytes())
            .map_err(|source| WorkspaceError::WriteFile { source })?;
        let metadata =
            fs::metadata(&canonical).map_err(|source| WorkspaceError::InspectPath { source })?;
        Ok(FileContents {
            path: canonical,
            size: metadata.len(),
            token: file_token(&metadata, text.as_bytes()),
            text,
        })
    }

    /// Canonicalizes an existing path and confines it to the grants.
    fn confine_existing(&self, path: &Path) -> Result<PathBuf, WorkspaceError> {
        reject_forbidden(path)?;
        self.check_confined(canonicalize_existing(path)?)
    }

    /// Admits a canonical path that starts with a granted root.
    fn check_confined(&self, canonical: PathBuf) -> Result<PathBuf, WorkspaceError> {
        let grants = self.grants.read().unwrap_or_else(PoisonError::into_inner);
        if grants.keys().any(|root| canonical.starts_with(root)) {
            Ok(canonical)
        } else {
            Err(WorkspaceError::OutsideGrants)
        }
    }

    /// Registers `path` as a granted root and mirrors the grant into the
    /// backing file when one is open. Memory is updated first and stands
    /// whatever the file does: a persist that fails is logged, and the
    /// grant still returns success. The row holds the order and time
    /// memory assigned; the file assigns its own stored position on
    /// insert, and the in-memory one is what a later save-as writes.
    ///
    /// The grant holds the switch guard from the insert through the
    /// mirror, so it lands whole in the workspace open when it completes:
    /// a switch between the two would wipe the root from memory and then
    /// mirror it into the file the switch installed. A grant after the
    /// shutdown close is refused before it resolves or changes anything.
    ///
    /// # Errors
    /// The same as [`Workspace::grant`], plus
    /// [`WorkspaceError::WorkspaceFileFailed`] when the workspace has been
    /// closed for shutdown; persistence never fails the call.
    pub async fn grant_and_persist(&self, path: &Path) -> Result<PathBuf, WorkspaceError> {
        let _switch = self.switches.lock().await;
        self.refuse_if_closed("grant")?;
        // The grant canonicalizes and stats the path: blocking-pool work.
        let workspace = self.clone();
        let requested = path.to_path_buf();
        let (root, meta) = try_blocking(
            move || workspace.grant_with_meta(&requested),
            |source| WorkspaceError::ResolveGrant { source },
        )
        .await?;
        if let Some(file) = self.backing_file() {
            let row = GrantRow {
                path: root.clone(),
                position: meta.position,
                added_at: meta.added_at,
            };
            if let Err(error) = file.add_grant(row).await {
                tracing::warn!(
                    %error,
                    root = %root.display(),
                    file = %file.path().display(),
                    "grant not persisted to the workspace file; the in-memory grant stands"
                );
            }
        }
        Ok(root)
    }

    /// Removes `path` from the granted roots and mirrors the removal into
    /// the backing file when one is open. Memory is updated first; a
    /// persist that fails is logged, and the revoke still returns
    /// success.
    ///
    /// The path resolves to its grant key before the switch guard is
    /// taken, so a slow canonicalize never holds up a switch and a revoke
    /// canceled while resolving changes nothing. The removal and its
    /// mirror hold the guard, so the revoke lands whole in the workspace
    /// open when it completes, and is refused after the shutdown close.
    ///
    /// # Errors
    /// Returns [`WorkspaceError::ForbiddenComponent`] when the path contains
    /// a `..` or stream name, [`WorkspaceError::ResolveGrant`] when
    /// canonicalization fails for a reason other than absence,
    /// [`WorkspaceError::WorkspaceFileFailed`] when the workspace has been
    /// closed for shutdown, and [`WorkspaceError::NotGranted`] when the
    /// resolved path is not a granted root; persistence never fails the
    /// call.
    pub async fn revoke_and_persist(&self, path: &Path) -> Result<PathBuf, WorkspaceError> {
        // Resolving may canonicalize the path: blocking-pool work.
        let workspace = self.clone();
        let requested = path.to_path_buf();
        let root = try_blocking(
            move || workspace.revoke_key(&requested),
            |source| WorkspaceError::ResolveGrant { source },
        )
        .await?;
        let _switch = self.switches.lock().await;
        self.refuse_if_closed("revoke")?;
        self.remove_root(&root)?;
        if let Some(file) = self.backing_file()
            && let Err(error) = file.remove_grant(&root).await
        {
            tracing::warn!(
                %error,
                root = %root.display(),
                file = %file.path().display(),
                "revoke not persisted to the workspace file; the in-memory revoke stands"
            );
        }
        Ok(root)
    }

    /// Opens the workspace file at `path` and makes it the backing: the
    /// file's grants replace every current grant wholesale, and the
    /// previous backing, if any, is closed. A file that fails validation
    /// changes nothing; the current grants and backing stay as they were.
    ///
    /// Opening the file that is already the backing reloads its grants
    /// and ui-state through the existing handle and leaves the backing
    /// as it is: no second handle is opened and nothing is closed.
    ///
    /// Switches run one at a time (see the `switches` field): a second
    /// open of a path the first just made current takes the reload
    /// branch, and an open that arrives after the shutdown close is
    /// refused.
    ///
    /// # Errors
    /// Returns [`WorkspaceError::NotFound`] when the path does not exist,
    /// [`WorkspaceError::WorkspaceFileRefused`] when it is not a workspace
    /// at a supported version, and [`WorkspaceError::WorkspaceFileFailed`]
    /// when it cannot be read or the workspace has been closed for
    /// shutdown.
    pub(crate) async fn open_file(&self, path: &Path) -> Result<(), WorkspaceError> {
        let _switch = self.switches.lock().await;
        self.refuse_if_closed("open")?;
        // A second opener of the current file must never exist. turso
        // 0.7.2 keys its process-wide `DATABASE_MANAGER` on OS file
        // identity and hands every connection to the same file one shared
        // WAL handle, so a fresh `WorkspaceFile::open` here would share the
        // live WAL, and `swap_backing` closing the first handle would
        // checkpoint, drop, and unlink the sidecar the survivor keeps
        // appending to: every write after that would be lost at quit.
        // Compare canonical forms so a respelling of the same path (a `.`
        // segment, a case difference on Windows) takes the same branch.
        if let Some(file) = self.backing_file() {
            let requested = path.to_path_buf();
            let current = file.path().to_path_buf();
            let same = blocking(move || {
                canonicalize_simplified(&requested).is_ok_and(|requested| {
                    canonicalize_simplified(&current).is_ok_and(|current| current == requested)
                })
            })
            .await
            .map_err(|source| WorkspaceError::ResolvePath { source })?;
            if same {
                let contents = file.contents().await?;
                self.replace_all(contents.grants);
                if let Some(backing) = self
                    .backing
                    .write()
                    .unwrap_or_else(PoisonError::into_inner)
                    .as_mut()
                {
                    backing.ui_state = contents.ui_state;
                }
                self.remember(path).await;
                return Ok(());
            }
        }
        let file = WorkspaceFile::open(path).await?;
        let contents = match file.contents().await {
            Ok(contents) => contents,
            Err(error) => {
                file.close().await;
                return Err(error.into());
            }
        };
        self.replace_all(contents.grants);
        self.swap_backing(file, path, contents.ui_state).await;
        Ok(())
    }

    /// Creates a new workspace file at `path` holding the current grants
    /// and the previous backing's window state, and makes it the backing.
    /// The previous file, if any, keeps its contents and is closed; its
    /// siblings stay where they are. Save-as moves preferences to a new
    /// name. The ui-state keys start empty, in the file and in memory:
    /// the SPA is their one writer and writes them after a save-as
    /// itself.
    ///
    /// # Errors
    /// Returns [`WorkspaceError::WorkspaceFileTaken`] when something
    /// already exists at `path`, and [`WorkspaceError::WorkspaceFileFailed`]
    /// when the file cannot be created or the workspace has been closed
    /// for shutdown.
    pub async fn save_as(&self, path: &Path) -> Result<(), WorkspaceError> {
        let _switch = self.switches.lock().await;
        self.refuse_if_closed("save as")?;
        self.save_as_switched(path).await
    }

    /// [`Workspace::save_as`] with the switch guard already held, so
    /// [`Workspace::duplicate`] can fall back to it without reacquiring.
    async fn save_as_switched(&self, path: &Path) -> Result<(), WorkspaceError> {
        let window_state = match self.backing_file() {
            Some(previous) => match previous.contents().await {
                Ok(contents) => contents.window_state,
                Err(error) => {
                    tracing::warn!(
                        %error,
                        file = %previous.path().display(),
                        "previous workspace file unreadable; saving as without its window state"
                    );
                    None
                }
            },
            None => None,
        };
        let mut grants: Vec<GrantRow> = self
            .grants
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .map(|(path, meta)| GrantRow {
                path: path.clone(),
                position: meta.position,
                added_at: meta.added_at.clone(),
            })
            .collect();
        grants.sort_by_key(|row| row.position);
        let contents = WorkspaceContents {
            name: stem_of(path),
            grants,
            window_state,
            ui_state: empty_ui_state(),
        };
        let file = WorkspaceFile::create(path, &contents).await?;
        self.swap_backing(file, path, contents.ui_state).await;
        Ok(())
    }

    /// Copies the backing file and its siblings to `path`, then makes the
    /// copy the backing; the original is closed and left as it was. The
    /// in-memory ui-state values transfer unchanged, as the grants do:
    /// the copy holds the same rows, and memory stays the source of
    /// truth. An ephemeral workspace has no file to copy, so its
    /// duplicate is a [`Workspace::save_as`]: the current grants land in
    /// a new file.
    ///
    /// # Errors
    /// Returns [`WorkspaceError::WorkspaceFileTaken`] when something
    /// already exists at `path` or a sibling of the copy is already in
    /// the destination folder, and [`WorkspaceError::WorkspaceFileFailed`]
    /// when the copy cannot be made or opened or the workspace has been
    /// closed for shutdown.
    pub(crate) async fn duplicate(&self, path: &Path) -> Result<(), WorkspaceError> {
        let _switch = self.switches.lock().await;
        self.refuse_if_closed("duplicate")?;
        let Some(previous) = self.backing_file() else {
            return self.save_as_switched(path).await;
        };
        let file = previous.duplicate_to(path).await?;
        let ui_state = self.ui_state();
        self.swap_backing(file, path, ui_state).await;
        Ok(())
    }

    /// Saves the window geometry into the backing file. Returns
    /// `Ok(false)` without writing when the workspace is ephemeral: an
    /// unsaved workspace has nowhere to keep it.
    ///
    /// # Errors
    /// Returns [`WorkspaceError::WorkspaceFileFailed`] when the write
    /// fails.
    pub(crate) async fn put_window_state(
        &self,
        state: WindowState,
    ) -> Result<bool, WorkspaceError> {
        let Some(file) = self.backing_file() else {
            return Ok(false);
        };
        file.put_window_state(state).await?;
        Ok(true)
    }

    /// The ui-state values as memory holds them: every allow-listed key,
    /// each `None` until put or read from the file at open. An ephemeral
    /// workspace has nowhere to keep them and reports every key as `None`.
    #[must_use]
    pub(crate) fn ui_state(&self) -> BTreeMap<&'static str, Option<Value>> {
        self.backing
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .map_or_else(empty_ui_state, |backing| backing.ui_state.clone())
    }

    /// Stores the validated `put` under its key, in memory first and
    /// then in the backing file. Returns `false` without keeping
    /// anything when the workspace is ephemeral: an unsaved workspace
    /// has nowhere to put it, and the SPA keeps its own copy. A persist
    /// that fails is logged, and the in-memory value stands.
    ///
    /// Puts are serialized: the memory insert and the send to the file's
    /// actor happen under one async lock, so two overlapping puts to the
    /// same key reach the file in the order they reached memory and the
    /// next open restores what memory last held. Without it the two
    /// inserts could order one way and the two sends the other.
    pub(crate) async fn put_ui_state(&self, put: StateBucketValue) -> bool {
        let _serial = self.ui_state_puts.lock().await;
        let key = put.key();
        let (file, json_text) = {
            let mut backing = self.backing.write().unwrap_or_else(PoisonError::into_inner);
            let Some(backing) = backing.as_mut() else {
                return false;
            };
            let json_text = put.text().to_owned();
            backing.ui_state.insert(key, Some(put.into_value()));
            (backing.file.clone(), json_text)
        };
        if let Err(error) = file.put_ui_state(key, json_text).await {
            tracing::warn!(
                %error,
                key,
                file = %file.path().display(),
                "ui state not persisted to the workspace file; the in-memory value stands"
            );
        }
        true
    }

    /// The workspace as a whole. The grants come from memory, the
    /// confinement source of truth; the name and window state come from
    /// the file. A file that cannot be read degrades to its stem and no
    /// window state rather than failing the call.
    pub(crate) async fn current(&self) -> WorkspaceSummary {
        // One blocking-pool trip stats every root; a worker that cannot
        // report degrades to no grants listed rather than failing the call.
        let roots = self.granted_roots();
        let grants = blocking(move || {
            roots
                .into_iter()
                .map(|path| GrantEntry {
                    exists: fs::metadata(&path).is_ok(),
                    path,
                })
                .collect::<Vec<_>>()
        })
        .await
        .unwrap_or_else(|error| {
            tracing::warn!(%error, "granted roots not inspected; reporting none");
            Vec::new()
        });
        let Some(file) = self.backing_file() else {
            return WorkspaceSummary {
                path: None,
                name: EPHEMERAL_NAME.to_string(),
                grants,
                window_state: None,
            };
        };
        let path = file.path().to_path_buf();
        let (name, window_state) = match file.contents().await {
            Ok(contents) => (contents.name, contents.window_state),
            Err(error) => {
                tracing::warn!(
                    %error,
                    file = %path.display(),
                    "workspace file unreadable; reporting its stem and no window state"
                );
                (stem_of(&path), None)
            }
        };
        WorkspaceSummary {
            path: Some(path),
            name,
            grants,
            window_state,
        }
    }

    /// Reopens the workspace file the pointer names, if any, and returns
    /// whether one was reopened. This never fails: a workspace built
    /// without a state directory, a missing or corrupt pointer, a target
    /// that has vanished, and a file that is refused all log and leave
    /// the workspace ephemeral, so boot goes on regardless.
    pub async fn reopen_last(&self) -> bool {
        let Some(pointer) = self.pointer.as_ref().map(Arc::clone) else {
            return false;
        };
        let path = match blocking(move || read_pointer(&pointer)).await {
            Ok(Some(path)) => path,
            Ok(None) => return false,
            Err(error) => {
                tracing::warn!(%error, "last-workspace pointer not read; starting ephemeral");
                return false;
            }
        };
        match self.open_file(&path).await {
            Ok(()) => {
                tracing::info!(file = %path.display(), "last-used workspace reopened");
                true
            }
            Err(error) => {
                tracing::warn!(
                    %error,
                    file = %path.display(),
                    "last-used workspace not reopened; starting ephemeral"
                );
                false
            }
        }
    }

    /// Replaces every grant with `grants`, the contents of a file being
    /// opened. Rows are stored as they come, position and time included:
    /// the file holds canonical paths, and a root that has vanished from
    /// disk still loads (it lists as `exists: false`) so the user can see
    /// it and revoke it.
    fn replace_all(&self, grants: Vec<GrantRow>) {
        let mut map = self.grants.write().unwrap_or_else(PoisonError::into_inner);
        map.clear();
        for row in grants {
            tracing::info!(root = %row.path.display(), "workspace grant restored from file");
            map.insert(
                row.path,
                GrantMeta {
                    position: row.position,
                    added_at: row.added_at,
                },
            );
        }
    }

    /// Closes the backing file and leaves the workspace ephemeral: the
    /// backing is taken out under the write lock, then its actor is
    /// stopped and awaited, so when the call returns the file on disk is
    /// complete and the `-wal` sidecar is gone. The in-memory grants
    /// stand; only their mirror is let go. Graceful shutdown runs this
    /// through the subsystem's registered task (see
    /// [`crate::register_tasks`]) so a quit leaves exactly one
    /// file to copy or back up. An ephemeral workspace has nothing to
    /// close and returns at once.
    ///
    /// The close is a switch: it waits for any open, save-as, or
    /// duplicate in flight, then marks the workspace closed so no later
    /// switch installs a backing nobody would close. A second call is a
    /// no-op.
    pub async fn close_backing(&self) {
        let _switch = self.switches.lock().await;
        self.closed.store(true, Ordering::Release);
        let previous = self
            .backing
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(previous) = previous {
            previous.file.close().await;
        }
    }

    /// Refuses a switch once [`Workspace::close_backing`] has run. Called
    /// with the switch guard held, so the flag cannot flip underneath.
    /// Expected during teardown, so it logs at debug.
    fn refuse_if_closed(&self, what: &str) -> Result<(), WorkspaceError> {
        if self.closed.load(Ordering::Acquire) {
            tracing::debug!(what, "workspace switch refused: closed for shutdown");
            return Err(WorkspaceFileError::Closed.into());
        }
        Ok(())
    }

    /// Stops the backing file's actor while leaving the backing in place,
    /// so every later persist fails with a closed file and the file
    /// itself can be reopened elsewhere. Exposes the logged-and-continue
    /// path to tests; unlike [`Workspace::close_backing`], the workspace
    /// still reports the file as its backing afterwards.
    #[cfg(any(test, feature = "test-fixtures"))]
    pub async fn close_backing_for_test(&self) {
        if let Some(file) = self.backing_file() {
            file.close().await;
        }
    }

    /// A handle to the backing file, if any. The lock is released before
    /// the caller awaits anything.
    fn backing_file(&self) -> Option<WorkspaceFile> {
        self.backing
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .map(|backing| backing.file.clone())
    }

    /// Installs `file` at `path` as the backing holding `ui_state` in
    /// memory, records it as the last-used workspace, and closes the
    /// previous backing, if any, waiting for its connection to go so the
    /// old file is left complete with no sidecar. Called only with the
    /// switch guard held.
    async fn swap_backing(
        &self,
        file: WorkspaceFile,
        path: &Path,
        ui_state: BTreeMap<&'static str, Option<Value>>,
    ) {
        let previous = self
            .backing
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .replace(Backing { file, ui_state });
        self.remember(path).await;
        if let Some(previous) = previous {
            previous.file.close().await;
        }
    }

    /// Records `path` as the last-used workspace file when a state
    /// directory is configured. The write runs on the blocking pool and
    /// is awaited, so the pointer is on disk when this returns. A write
    /// that fails is logged; the switch that just happened stands.
    async fn remember(&self, path: &Path) {
        let Some(pointer) = self.pointer.as_ref().map(Arc::clone) else {
            return;
        };
        let target = path.to_path_buf();
        let written = blocking(move || write_pointer(&pointer, &target)).await;
        if let Err(error) = written.unwrap_or_else(Err) {
            tracing::warn!(
                %error,
                file = %path.display(),
                "last-workspace pointer not written; the next launch starts ephemeral"
            );
        }
    }
}

/// Canonicalizes and strips Windows' `\\?\` verbatim prefix (a no-op on
/// other platforms). Every path the workspace stores, compares, or returns
/// goes through here, so grants and confinement checks stay in one form
/// and the UI never sees the prefix.
fn canonicalize_simplified(path: &Path) -> io::Result<PathBuf> {
    Ok(dunce::simplified(&path.canonicalize()?).to_path_buf())
}

/// Canonicalizes an existing path, mapping absence to
/// [`WorkspaceError::NotFound`] and any other I/O error to
/// [`WorkspaceError::ResolvePath`].
fn canonicalize_existing(path: &Path) -> Result<PathBuf, WorkspaceError> {
    canonicalize_simplified(path).map_err(|source| {
        if source.kind() == io::ErrorKind::NotFound {
            WorkspaceError::NotFound
        } else {
            WorkspaceError::ResolvePath { source }
        }
    })
}

/// Rejects the lexical tricks canonicalization would otherwise hide: `..`
/// traversal everywhere, and `:` alternate data stream names on Windows,
/// where a colon in a name addresses an NTFS stream. Elsewhere a colon is
/// an ordinary filename character and passes.
fn reject_forbidden(path: &Path) -> Result<(), WorkspaceError> {
    for component in path.components() {
        match component {
            Component::ParentDir => return Err(WorkspaceError::ForbiddenComponent),
            #[cfg(windows)]
            Component::Normal(name) if name.to_string_lossy().contains(':') => {
                return Err(WorkspaceError::ForbiddenComponent);
            }
            _ => {}
        }
    }
    Ok(())
}

/// A file's modification time as milliseconds since the Unix epoch.
fn modified_ms(metadata: &fs::Metadata) -> u64 {
    metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |duration| {
            u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
        })
}

/// The mtime half of the conflict token: full-precision modified time in
/// nanoseconds since the Unix epoch plus the byte length. `None` when the
/// filesystem reports no usable modified time, which callers cover with
/// [`hash_token`] - collapsing the error to a constant would make every
/// token on such a filesystem equal and no write would ever conflict.
fn mtime_token(metadata: &fs::Metadata) -> Option<String> {
    let duration = metadata.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
    Some(format!("{}-{}", duration.as_nanos(), metadata.len()))
}

/// The content-hash fallback token for filesystems without modified times.
/// `DefaultHasher` is stable within one process run, which is all a token
/// needs: a restart invalidates outstanding tokens toward conflict, never
/// toward a silent overwrite.
fn hash_token(contents: &[u8]) -> String {
    let mut hasher = DefaultHasher::new();
    contents.hash(&mut hasher);
    format!("h-{:016x}", hasher.finish())
}

/// A file's opaque conflict token from its metadata and already-read
/// contents: the mtime form when available, otherwise the hash form.
fn file_token(metadata: &fs::Metadata, contents: &[u8]) -> String {
    mtime_token(metadata).unwrap_or_else(|| hash_token(contents))
}

/// Records `workspace` as the last-used workspace file at `pointer`,
/// atomically, creating the state directory on a first run.
fn write_pointer(pointer: &Path, workspace: &Path) -> io::Result<()> {
    let text = workspace.to_str().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "workspace path is not UTF-8; a UTF-8 path is required to remember it",
        )
    })?;
    if let Some(parent) = pointer.parent() {
        fs::create_dir_all(parent)?;
    }
    write_atomic(pointer, text.as_bytes())
}

/// Reads the remembered workspace file from `pointer`, or `None` when
/// there is nothing usable to follow. A missing pointer is the ordinary
/// first launch and logs nothing; unreadable, non-UTF-8, or empty content
/// logs a warning. A trailing newline from a hand edit is tolerated.
fn read_pointer(pointer: &Path) -> Option<PathBuf> {
    let bytes = match fs::read(pointer) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return None,
        Err(error) => {
            tracing::warn!(
                %error,
                pointer = %pointer.display(),
                "last-workspace pointer unreadable; starting ephemeral"
            );
            return None;
        }
    };
    let Ok(text) = String::from_utf8(bytes) else {
        tracing::warn!(
            pointer = %pointer.display(),
            "last-workspace pointer is not UTF-8 text; starting ephemeral"
        );
        return None;
    };
    let trimmed = text.trim_end_matches(['\r', '\n']);
    if trimmed.is_empty() {
        tracing::warn!(
            pointer = %pointer.display(),
            "last-workspace pointer is empty; starting ephemeral"
        );
        return None;
    }
    Some(PathBuf::from(trimmed))
}

#[cfg(test)]
mod tests;
