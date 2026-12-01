//! The last-workspace pointer: written after every successful switch
//! (save-as, open, duplicate), read once at boot by `reopen_last`, and
//! degraded to an ephemeral start - never a failure - when it is
//! missing, corrupt, or names a file that is gone or refused.

use super::*;
use crate::test_support::{names_in, seed_alien_database};

/// The pointer file's bytes, or `None` when it does not exist.
fn pointer_bytes(state_dir: &Path) -> Option<Vec<u8>> {
    fs::read(state_dir.join(POINTER_FILE)).ok()
}

/// Authors a workspace file at `path` holding one grant of `root`, then
/// lets go of it so another workspace can open it.
async fn author_file(path: &Path, root: &Path) -> PathBuf {
    let author = Workspace::new();
    let granted = author.grant(root).expect("grant the root");
    author.save_as(path).await.expect("save as creates");
    author.close_backing_for_test().await;
    granted
}

#[derive(Clone, Copy)]
enum UnusablePointerCase {
    Missing,
    CorruptBytes,
    EmptyWhitespace,
    VanishedTarget,
    AlienTarget,
}

const UNUSABLE_POINTER_CASES: &[(&str, UnusablePointerCase)] = &[
    ("missing_pointer", UnusablePointerCase::Missing),
    ("corrupt_pointer_bytes", UnusablePointerCase::CorruptBytes),
    (
        "empty_whitespace_pointer",
        UnusablePointerCase::EmptyWhitespace,
    ),
    ("vanished_target", UnusablePointerCase::VanishedTarget),
    ("alien_target", UnusablePointerCase::AlienTarget),
];

#[tokio::test]
async fn save_as_open_and_duplicate_each_write_the_pointer() {
    let state_dir = tempfile::TempDir::new().expect("tempdir");
    let home = tempfile::TempDir::new().expect("tempdir");
    let first = home.path().join("first.rvwork");
    let theirs = home.path().join("theirs.rvwork");
    let copy = home.path().join("copy.rvwork");
    let root = tempfile::TempDir::new().expect("tempdir");
    author_file(&theirs, root.path()).await;
    let workspace = Workspace::with_state_dir(state_dir.path());
    assert_eq!(
        pointer_bytes(state_dir.path()),
        None,
        "an ephemeral workspace has written no pointer"
    );

    workspace.save_as(&first).await.expect("save as creates");
    assert_eq!(
        pointer_bytes(state_dir.path()),
        Some(first.to_string_lossy().into_owned().into_bytes()),
        "save as points at the new file"
    );

    workspace.open_file(&theirs).await.expect("theirs opens");
    assert_eq!(
        pointer_bytes(state_dir.path()),
        Some(theirs.to_string_lossy().into_owned().into_bytes()),
        "open points at the opened file"
    );

    workspace.duplicate(&copy).await.expect("duplicate opens");
    assert_eq!(
        pointer_bytes(state_dir.path()),
        Some(copy.to_string_lossy().into_owned().into_bytes()),
        "duplicate points at the copy"
    );
    workspace.close_backing_for_test().await;
}

#[tokio::test]
async fn a_refused_open_leaves_the_pointer_where_it_was() {
    let state_dir = tempfile::TempDir::new().expect("tempdir");
    let home = tempfile::TempDir::new().expect("tempdir");
    let mine = home.path().join("mine.rvwork");
    let alien = home.path().join("alien.rvwork");
    seed_alien_database(&alien).await;
    let workspace = Workspace::with_state_dir(state_dir.path());
    workspace.save_as(&mine).await.expect("save as creates");

    workspace
        .open_file(&alien)
        .await
        .expect_err("the alien file is refused");

    assert_eq!(
        pointer_bytes(state_dir.path()),
        Some(mine.to_string_lossy().into_owned().into_bytes()),
        "only a successful switch moves the pointer"
    );
    workspace.close_backing_for_test().await;
}

#[tokio::test]
async fn a_workspace_without_a_state_dir_writes_no_pointer_and_reopens_nothing() {
    let home = tempfile::TempDir::new().expect("tempdir");
    let path = home.path().join("loose.rvwork");
    let workspace = Workspace::new();
    workspace.save_as(&path).await.expect("save as creates");
    workspace.close_backing_for_test().await;

    assert_eq!(
        names_in(home.path()),
        ["loose.rvwork"],
        "no pointer lands beside the file or anywhere else"
    );
    let fresh = Workspace::new();
    assert!(
        !fresh.reopen_last().await,
        "with nowhere to read a pointer from, nothing reopens"
    );
    assert_eq!(fresh.current().await.path, None);
}

#[tokio::test]
async fn reopen_last_restores_the_pointed_workspace() {
    let state_dir = tempfile::TempDir::new().expect("tempdir");
    let home = tempfile::TempDir::new().expect("tempdir");
    let path = home.path().join("mine.rvwork");
    let root = tempfile::TempDir::new().expect("tempdir");
    let granted = author_file(&path, root.path()).await;
    write_pointer(&state_dir.path().join(POINTER_FILE), &path).expect("the pointer writes");

    let workspace = Workspace::with_state_dir(state_dir.path());
    assert!(workspace.reopen_last().await, "the pointed file reopens");

    assert_eq!(workspace.granted_roots(), vec![granted]);
    let current = workspace.current().await;
    assert_eq!(current.path.as_deref(), Some(path.as_path()));
    assert_eq!(current.name, "mine");
    workspace.close_backing_for_test().await;
}

#[tokio::test]
async fn reopen_last_stays_ephemeral_when_pointer_or_target_is_unusable() {
    for &(label, case) in UNUSABLE_POINTER_CASES {
        let state_dir = tempfile::TempDir::new().expect("tempdir");
        let home = tempfile::TempDir::new().expect("tempdir");
        let pointer = state_dir.path().join(POINTER_FILE);

        match case {
            UnusablePointerCase::Missing => {}
            UnusablePointerCase::CorruptBytes => {
                fs::write(&pointer, [0xff, 0xfe, 0x00, 0xc3]).expect("corrupt pointer writes");
                assert_eq!(
                    read_pointer(&pointer),
                    None,
                    "{label}: corrupt pointer reads None"
                );
            }
            UnusablePointerCase::EmptyWhitespace => {
                fs::write(&pointer, "\r\n").expect("empty pointer writes");
                assert_eq!(
                    read_pointer(&pointer),
                    None,
                    "{label}: whitespace pointer reads None"
                );
            }
            UnusablePointerCase::VanishedTarget => {
                let gone = home.path().join("gone.rvwork");
                write_pointer(&pointer, &gone).expect("pointer writes");
            }
            UnusablePointerCase::AlienTarget => {
                let alien = home.path().join("alien.rvwork");
                seed_alien_database(&alien).await;
                write_pointer(&pointer, &alien).expect("pointer writes");
            }
        }

        let workspace = Workspace::with_state_dir(state_dir.path());
        assert!(
            !workspace.reopen_last().await,
            "{label}: must stay ephemeral"
        );
        assert_eq!(workspace.current().await.path, None, "{label}: no backing");
        assert_eq!(
            workspace.granted_roots(),
            Vec::<PathBuf>::new(),
            "{label}: no grants"
        );
        if matches!(case, UnusablePointerCase::Missing) {
            assert!(
                names_in(state_dir.path()).is_empty(),
                "{label}: reading a missing pointer creates nothing"
            );
        }
        if matches!(case, UnusablePointerCase::VanishedTarget) {
            assert!(
                names_in(home.path()).is_empty(),
                "{label}: reopen never creates the missing target"
            );
        }
    }
}

#[test]
fn the_pointer_round_trips_a_path_and_tolerates_a_trailing_newline() {
    let state_dir = tempfile::TempDir::new().expect("tempdir");
    let pointer = state_dir.path().join(POINTER_FILE);
    let target = state_dir.path().join("somewhere").join("mine.rvwork");

    write_pointer(&pointer, &target).expect("the pointer writes");
    assert_eq!(read_pointer(&pointer), Some(target.clone()));

    // A hand-edited pointer with an editor's trailing newline still
    // names the same file.
    fs::write(&pointer, format!("{}\n", target.display())).expect("the edited pointer writes");
    assert_eq!(read_pointer(&pointer), Some(target));
    assert_eq!(
        names_in(state_dir.path()),
        [POINTER_FILE],
        "the atomic write leaves no temp file behind"
    );
}

#[test]
fn the_pointer_write_creates_a_missing_state_dir() {
    let parent = tempfile::TempDir::new().expect("tempdir");
    let state_dir = parent.path().join("state");
    let pointer = state_dir.join(POINTER_FILE);
    let target = parent.path().join("mine.rvwork");

    write_pointer(&pointer, &target).expect("a first-run state directory is created on demand");

    assert_eq!(read_pointer(&pointer), Some(target));
}
