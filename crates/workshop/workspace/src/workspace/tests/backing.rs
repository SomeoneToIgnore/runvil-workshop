//! The optional workspace-file backing: what an ephemeral workspace
//! persists (nothing), what a file-backed one persists (every grant
//! mutation and the window state), how open replaces the grant set, how
//! save-as and duplicate switch files, and the path where a failed
//! persist leaves memory standing.

use super::*;
use crate::test_support::{file_grants, names_in, seed_alien_database};
use crate::workspace_file::WindowState;

/// A window geometry distinguished by `width`.
fn window(width: u32) -> WindowState {
    WindowState {
        width,
        height: 700,
        x: 5,
        y: 6,
        maximized: false,
    }
}

#[tokio::test]
async fn grant_then_revoke_on_a_file_backed_workspace_persist_and_reopen_reflects_both() {
    let home = tempfile::TempDir::new().expect("tempdir");
    let file_path = home.path().join("mine.rvwork");
    let kept = tempfile::TempDir::new().expect("tempdir");
    let dropped = tempfile::TempDir::new().expect("tempdir");
    let workspace = Workspace::new();
    workspace
        .save_as(&file_path)
        .await
        .expect("save as creates");

    let kept_root = workspace
        .grant_and_persist(kept.path())
        .await
        .expect("the kept grant lands");
    workspace
        .grant_and_persist(dropped.path())
        .await
        .expect("the dropped grant lands");
    workspace
        .revoke_and_persist(dropped.path())
        .await
        .expect("the revoke lands");
    workspace.close_backing_for_test().await;

    // A fresh workspace knows nothing but what the file says.
    let reopened = Workspace::new();
    reopened
        .open_file(&file_path)
        .await
        .expect("the saved file opens");
    assert_eq!(
        reopened.granted_roots(),
        vec![kept_root.clone()],
        "the grant persisted and the revoke persisted"
    );
    let current = reopened.current().await;
    assert_eq!(current.path.as_deref(), Some(file_path.as_path()));
    assert_eq!(current.name, "mine");
    assert_eq!(
        current.grants,
        vec![GrantEntry {
            path: kept_root,
            exists: true,
        }]
    );
}

#[tokio::test]
async fn grants_on_an_ephemeral_workspace_leave_no_file() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let workspace = Workspace::new();

    let root = workspace
        .grant_and_persist(dir.path())
        .await
        .expect("an ephemeral grant lands in memory");
    let saved = workspace
        .put_window_state(window(800))
        .await
        .expect("an ephemeral window save is a no-op, not a failure");

    assert_eq!(workspace.granted_roots(), vec![root.clone()]);
    assert!(!saved, "nothing was written, and the caller is told so");
    assert_eq!(
        names_in(dir.path()),
        Vec::<String>::new(),
        "an ephemeral workspace writes nothing anywhere"
    );
    let current = workspace.current().await;
    assert_eq!(current.path, None, "an ephemeral workspace has no file");
    assert_eq!(current.name, EPHEMERAL_NAME);
    assert!(current.window_state.is_none());
    assert_eq!(
        current.grants,
        vec![GrantEntry {
            path: root,
            exists: true
        }]
    );
}

#[tokio::test]
async fn open_replaces_every_prior_grant_with_the_files() {
    let home = tempfile::TempDir::new().expect("tempdir");
    let file_path = home.path().join("theirs.rvwork");
    let theirs = tempfile::TempDir::new().expect("tempdir");
    let mine = tempfile::TempDir::new().expect("tempdir");
    // Author a file holding one grant, then let go of it.
    let author = Workspace::new();
    author.grant(theirs.path()).expect("grant their root");
    author.save_as(&file_path).await.expect("save as creates");
    author.close_backing_for_test().await;

    let workspace = Workspace::new();
    workspace.grant(mine.path()).expect("grant my root");
    workspace
        .open_file(&file_path)
        .await
        .expect("the authored file opens");

    assert_eq!(
        workspace.granted_roots(),
        vec![simplified(theirs.path())],
        "open is wholesale: the prior grant is gone and the file's grant is in"
    );
    let current = workspace.current().await;
    assert_eq!(current.path.as_deref(), Some(file_path.as_path()));
    assert_eq!(current.name, "theirs");
}

#[tokio::test]
async fn a_vanished_root_stays_granted_and_lists_as_missing() {
    let home = tempfile::TempDir::new().expect("tempdir");
    let file_path = home.path().join("vanished.rvwork");
    let doomed = tempfile::TempDir::new().expect("tempdir");
    let workspace = Workspace::new();
    let doomed_root = workspace
        .grant(doomed.path())
        .expect("grant the doomed root");
    workspace
        .save_as(&file_path)
        .await
        .expect("save as creates");
    doomed.close().expect("delete the doomed directory");

    let current = workspace.current().await;
    assert_eq!(
        current.grants,
        vec![GrantEntry {
            path: doomed_root.clone(),
            exists: false,
        }],
        "a live workspace flags the vanished root"
    );

    workspace.close_backing_for_test().await;
    let reopened = Workspace::new();
    reopened
        .open_file(&file_path)
        .await
        .expect("a file naming a vanished root still opens");
    assert_eq!(
        reopened.granted_roots(),
        vec![doomed_root.clone()],
        "the vanished root loads rather than being dropped on open"
    );
    assert_eq!(
        reopened.current().await.grants,
        vec![GrantEntry {
            path: doomed_root,
            exists: false,
        }]
    );
}

#[tokio::test]
async fn a_persist_failure_keeps_the_in_memory_grant_and_returns_success() {
    let home = tempfile::TempDir::new().expect("tempdir");
    let file_path = home.path().join("closed.rvwork");
    let dir = tempfile::TempDir::new().expect("tempdir");
    let workspace = Workspace::new();
    workspace
        .save_as(&file_path)
        .await
        .expect("save as creates");
    // The actor behind the backing stops; the backing stays installed,
    // so every persist from here on fails with a closed file.
    workspace.close_backing_for_test().await;

    let root = workspace
        .grant_and_persist(dir.path())
        .await
        .expect("a grant whose persist fails still succeeds");
    assert_eq!(
        workspace.granted_roots(),
        vec![root.clone()],
        "the in-memory grant stands"
    );
    assert!(
        file_grants(&file_path).await.is_empty(),
        "the closed file never received the grant"
    );

    workspace
        .revoke_and_persist(dir.path())
        .await
        .expect("a revoke whose persist fails still succeeds");
    assert_eq!(workspace.granted_roots(), Vec::<PathBuf>::new());

    let current = workspace.current().await;
    assert_eq!(
        current.path.as_deref(),
        Some(file_path.as_path()),
        "the backing is still reported"
    );
    assert_eq!(
        current.name, "closed",
        "an unreadable file degrades to its stem"
    );
    assert!(current.window_state.is_none());
}

#[tokio::test]
async fn save_as_copies_the_current_grants_and_the_previous_window_state() {
    let home = tempfile::TempDir::new().expect("tempdir");
    let first_path = home.path().join("first.rvwork");
    let second_path = home.path().join("second.rvwork");
    let a = tempfile::TempDir::new().expect("tempdir");
    let b = tempfile::TempDir::new().expect("tempdir");
    let workspace = Workspace::new();
    let a_root = workspace.grant(a.path()).expect("grant a");
    workspace
        .save_as(&first_path)
        .await
        .expect("the first save as creates");
    let saved = workspace
        .put_window_state(window(1111))
        .await
        .expect("a file-backed window save lands");
    assert!(saved, "the caller is told the write happened");
    let b_root = workspace
        .grant_and_persist(b.path())
        .await
        .expect("grant b persists");

    workspace
        .save_as(&second_path)
        .await
        .expect("the second save as creates");

    let current = workspace.current().await;
    assert_eq!(current.path.as_deref(), Some(second_path.as_path()));
    assert_eq!(current.name, "second");
    assert_eq!(
        current.window_state.map(|state| state.width),
        Some(1111),
        "the window state travels to the new file"
    );
    workspace.close_backing_for_test().await;
    let mut expected = vec![a_root, b_root];
    expected.sort();
    let mut in_second = file_grants(&second_path).await;
    in_second.sort();
    assert_eq!(
        in_second, expected,
        "the new file holds every current grant"
    );
    let mut in_first = file_grants(&first_path).await;
    in_first.sort();
    assert_eq!(
        in_first, expected,
        "the first file keeps what was persisted into it while it was the backing"
    );
    assert_eq!(
        names_in(home.path()),
        ["first.rvwork", "second.rvwork"],
        "save as creates exactly one more file and closes the first cleanly"
    );
}

#[tokio::test]
async fn duplicate_switches_to_the_copy_and_leaves_the_original_independent() {
    let home = tempfile::TempDir::new().expect("tempdir");
    let original_path = home.path().join("original.rvwork");
    let copy_path = home.path().join("copy.rvwork");
    let a = tempfile::TempDir::new().expect("tempdir");
    let b = tempfile::TempDir::new().expect("tempdir");
    let workspace = Workspace::new();
    let a_root = workspace.grant(a.path()).expect("grant a");
    workspace
        .save_as(&original_path)
        .await
        .expect("save as creates");

    workspace
        .duplicate(&copy_path)
        .await
        .expect("the duplicate opens");
    let current = workspace.current().await;
    assert_eq!(
        current.path.as_deref(),
        Some(copy_path.as_path()),
        "duplicate switches to the copy"
    );
    assert_eq!(
        current.name, "original",
        "the copy keeps the original's display name"
    );
    assert_eq!(workspace.granted_roots(), vec![a_root.clone()]);

    let b_root = workspace
        .grant_and_persist(b.path())
        .await
        .expect("grant b persists into the copy");
    workspace.close_backing_for_test().await;

    let mut expected = vec![a_root.clone(), b_root];
    expected.sort();
    let mut copied = file_grants(&copy_path).await;
    copied.sort();
    assert_eq!(copied, expected, "the copy took the later grant");
    assert_eq!(
        file_grants(&original_path).await,
        vec![a_root],
        "the original never saw it"
    );
}

#[tokio::test]
async fn an_ephemeral_duplicate_is_a_save_as() {
    let home = tempfile::TempDir::new().expect("tempdir");
    let path = home.path().join("from-nothing.rvwork");
    let dir = tempfile::TempDir::new().expect("tempdir");
    let workspace = Workspace::new();
    let root = workspace.grant(dir.path()).expect("grant");

    workspace
        .duplicate(&path)
        .await
        .expect("an ephemeral workspace duplicates into a fresh file");

    let current = workspace.current().await;
    assert_eq!(current.path.as_deref(), Some(path.as_path()));
    workspace.close_backing_for_test().await;
    assert_eq!(file_grants(&path).await, vec![root]);
}

#[derive(Clone, Copy)]
enum BackingRefusalOp {
    OpenAlien,
    OpenMissing,
    SaveAsTaken,
    DuplicateTaken,
}

#[tokio::test]
async fn refused_file_operations_leave_workspace_and_disk_unchanged() {
    let home = tempfile::TempDir::new().expect("tempdir");
    let file_path = home.path().join("mine.rvwork");
    let alien_path = home.path().join("alien.rvwork");
    let missing_path = home.path().join("nowhere.rvwork");
    let taken_path = home.path().join("taken.rvwork");
    seed_alien_database(&alien_path).await;
    fs::write(&taken_path, b"already here").expect("placeholder writes");

    let mine = tempfile::TempDir::new().expect("tempdir");
    let backed = Workspace::new();
    let root = backed.grant(mine.path()).expect("grant mine");
    backed.save_as(&file_path).await.expect("save as creates");
    let ephemeral = Workspace::new();

    for (mode, workspace, expected_path, expected_grants) in [
        (
            "file_backed",
            &backed,
            Some(file_path.as_path()),
            vec![root.clone()],
        ),
        ("ephemeral", &ephemeral, None, Vec::new()),
    ] {
        for (label, op) in [
            ("open_alien", BackingRefusalOp::OpenAlien),
            ("open_missing", BackingRefusalOp::OpenMissing),
            ("save_as_taken", BackingRefusalOp::SaveAsTaken),
            ("duplicate_taken", BackingRefusalOp::DuplicateTaken),
        ] {
            let row = format!("{mode}/{label}");
            let error = match op {
                BackingRefusalOp::OpenAlien => workspace.open_file(&alien_path).await,
                BackingRefusalOp::OpenMissing => workspace.open_file(&missing_path).await,
                BackingRefusalOp::SaveAsTaken => workspace.save_as(&taken_path).await,
                BackingRefusalOp::DuplicateTaken => workspace.duplicate(&taken_path).await,
            }
            .expect_err(&row);

            let matched = match op {
                BackingRefusalOp::OpenAlien => {
                    matches!(error, WorkspaceError::WorkspaceFileRefused { .. })
                }
                BackingRefusalOp::OpenMissing => matches!(error, WorkspaceError::NotFound),
                BackingRefusalOp::SaveAsTaken | BackingRefusalOp::DuplicateTaken => {
                    matches!(error, WorkspaceError::WorkspaceFileTaken)
                }
            };
            assert!(matched, "{row}: unexpected error {error:?}");
            assert_eq!(
                workspace.granted_roots(),
                expected_grants,
                "{row}: grants stand"
            );
            assert_eq!(
                workspace.current().await.path.as_deref(),
                expected_path,
                "{row}: backing stands"
            );
            assert_eq!(
                fs::read(&taken_path).expect("placeholder reads"),
                b"already here",
                "{row}: taken placeholder untouched"
            );
            assert!(!missing_path.exists(), "{row}: missing path stays absent");
        }
    }
}
