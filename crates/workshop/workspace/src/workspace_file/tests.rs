//! Workspace file tests: database open and create, schema refusals, and half-written cleanup.

use std::fs;
use std::path::PathBuf;

use super::*;
use crate::test_support::{names_in, reopen_contents, seed_alien_database};

#[path = "tests-mutations.rs"]
mod mutations;
#[path = "tests-ui-state-kv.rs"]
mod ui_state_kv_tests;

impl WorkspaceFile {
    /// Whether `other` is a clone of this handle: both feed the same
    /// actor, so the same connection to the file.
    pub(crate) fn is_same_handle(&self, other: &Self) -> bool {
        self.tx.same_channel(&other.tx)
    }
}

#[test]
fn a_corrupt_database_error_says_the_file_is_not_a_database() {
    let error = WorkspaceFileError::from(turso::Error::Corrupt(
        "page 1 is not a b-tree page".to_owned(),
    ));
    assert!(is_not_a_database(&error));
}

#[tokio::test]
async fn turso_opens_a_tempdir_database_and_round_trips_user_version() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let path = dir.path().join("spike.rvwork");

    let conn = open_database(&path)
        .await
        .expect("a fresh database opens at a path that does not exist yet");
    conn.execute("PRAGMA user_version = 7", ())
        .await
        .expect("user_version is writable");
    drop(conn);

    // A second open through a fresh connection proves the write reached
    // the file rather than living in the first connection's state.
    let reopened = open_database(&path)
        .await
        .expect("the written database reopens");
    let mut rows = reopened
        .query("PRAGMA user_version", ())
        .await
        .expect("user_version is readable");
    let row = rows
        .next()
        .await
        .expect("the pragma row reads")
        .expect("the pragma yields exactly one row");
    let version: i64 = row.get(0).expect("user_version is an integer");
    assert_eq!(version, 7);

    assert!(
        path.is_file(),
        "the database is a regular file at the chosen path"
    );
}

#[tokio::test]
async fn open_database_refuses_a_path_whose_parent_is_missing() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let path = dir.path().join("missing").join("spike.rvwork");

    let error = open_database(&path)
        .await
        .expect_err("a database cannot be created under a directory that does not exist");
    // The path is UTF-8, so the only failure left is the database refusing
    // to create the file under a directory that is not there.
    assert!(
        matches!(error, WorkspaceFileError::Database { .. }),
        "a missing parent surfaces as a database failure, got {error:?}"
    );
    assert!(!path.exists(), "a refused open creates nothing");
}

/// A fully populated contents value: two grants in a deliberate order
/// and a saved window.
fn sample_contents() -> WorkspaceContents {
    WorkspaceContents {
        name: "Sample".to_string(),
        grants: vec![
            GrantRow {
                path: PathBuf::from("C:\\projects\\zebra"),
                position: 0,
                added_at: "2026-09-16T10:00:00Z".to_string(),
            },
            GrantRow {
                path: PathBuf::from("C:\\projects\\apple"),
                position: 1,
                added_at: "2026-09-16T10:00:01Z".to_string(),
            },
        ],
        window_state: Some(WindowState {
            width: 1280,
            height: 800,
            x: 40,
            y: 60,
            maximized: false,
        }),
        ui_state: empty_ui_state(),
    }
}

/// Builds a v1-schema database at `path` with the given meta rows and
/// optional `user_version`, so tests can shape the header and meta table.
async fn seed_schema_with_meta(path: &Path, meta: &[(&str, &str)], user_version: Option<i64>) {
    let conn = open_database(path).await.expect("seed database opens");
    conn.execute_batch(SCHEMA_V1)
        .await
        .expect("the v1 schema applies");
    if let Some(version) = user_version {
        conn.execute(&format!("PRAGMA user_version = {version}"), ())
            .await
            .expect("user_version updates");
    }
    for (key, value) in meta {
        conn.execute(
            "INSERT INTO meta (key, value) VALUES (?1, ?2)",
            (*key, *value),
        )
        .await
        .expect("meta row inserts");
    }
}

#[derive(Clone, Copy)]
enum BadFile {
    NoMeta,
    Noise,
    WrongFormat,
    NoVersion,
    MetaV2,
    UserV2,
}

/// `(label, fixture, expected_unsupported_version_or_not_a_workspace)`.
const OPEN_REFUSALS: &[(&str, BadFile, Option<&str>)] = &[
    ("no_meta_table", BadFile::NoMeta, None),
    ("random_bytes", BadFile::Noise, None),
    ("wrong_format_name", BadFile::WrongFormat, None),
    ("missing_version_row", BadFile::NoVersion, None),
    ("meta_version_two", BadFile::MetaV2, Some("2")),
    ("user_version_two", BadFile::UserV2, Some("2")),
];

#[tokio::test]
async fn create_then_open_round_trips_name_grants_and_window_state() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let path = dir.path().join("round-trip.rvwork");
    let expected = sample_contents();

    let created = WorkspaceFile::create(&path, &expected)
        .await
        .expect("a fresh workspace file creates");
    created.close().await;

    let contents = reopen_contents(&path).await;

    assert_eq!(contents.name, expected.name);
    assert_eq!(
        contents.grants, expected.grants,
        "grants keep their positions and order"
    );
    let window = contents.window_state.expect("the saved window comes back");
    let saved = expected.window_state.expect("the sample has a window");
    assert_eq!(
        (
            window.width,
            window.height,
            window.x,
            window.y,
            window.maximized
        ),
        (saved.width, saved.height, saved.x, saved.y, saved.maximized)
    );
}

#[tokio::test]
async fn open_refuses_invalid_workspace_files_without_modifying_them() {
    let dir = tempfile::TempDir::new().expect("tempdir");

    for &(label, fixture, unsupported) in OPEN_REFUSALS {
        let path = dir.path().join(format!("{label}.rvwork"));
        match fixture {
            BadFile::NoMeta => seed_alien_database(&path).await,
            BadFile::Noise => {
                let noise: Vec<u8> = (0..4096u32)
                    .map(|i| {
                        u8::try_from((i.wrapping_mul(2_654_435_761) >> 13) & 0xff).unwrap_or(0)
                    })
                    .collect();
                fs::write(&path, &noise).expect("noise writes");
            }
            BadFile::WrongFormat => {
                seed_schema_with_meta(
                    &path,
                    &[(META_FORMAT, "other"), (META_VERSION, SUPPORTED_VERSION)],
                    None,
                )
                .await;
            }
            BadFile::NoVersion => {
                seed_schema_with_meta(&path, &[(META_FORMAT, FORMAT_NAME)], None).await;
            }
            BadFile::MetaV2 => {
                seed_schema_with_meta(
                    &path,
                    &[(META_FORMAT, FORMAT_NAME), (META_VERSION, "2")],
                    None,
                )
                .await;
            }
            BadFile::UserV2 => {
                seed_schema_with_meta(
                    &path,
                    &[
                        (META_FORMAT, FORMAT_NAME),
                        (META_VERSION, SUPPORTED_VERSION),
                    ],
                    Some(2),
                )
                .await;
            }
        }
        let before = fs::read(&path).expect("fixture reads");
        let error = WorkspaceFile::open(&path).await.expect_err(label);

        match unsupported {
            None => assert!(
                matches!(&error, WorkspaceFileError::NotAWorkspace { path: refused } if refused == &path),
                "{label}: expected NotAWorkspace naming the path, got {error:?}"
            ),
            Some(expected_found) => assert!(
                matches!(
                    &error,
                    WorkspaceFileError::UnsupportedVersion { found, supported }
                        if found == expected_found && *supported == SUPPORTED_VERSION
                ),
                "{label}: expected UnsupportedVersion({expected_found}), got {error:?}"
            ),
        }
        assert_eq!(
            fs::read(&path).expect("fixture still reads"),
            before,
            "{label}: a refused open writes nothing to the file"
        );
    }
}

#[tokio::test]
async fn a_file_without_a_display_name_is_refused_when_its_contents_are_read() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let path = dir.path().join("nameless.rvwork");
    seed_schema_with_meta(
        &path,
        &[
            (META_FORMAT, FORMAT_NAME),
            (META_VERSION, SUPPORTED_VERSION),
        ],
        None,
    )
    .await;

    let file = WorkspaceFile::open(&path)
        .await
        .expect("the format and version rows validate");
    let error = file
        .contents()
        .await
        .expect_err("a file without a display name is not a workspace");
    file.close().await;

    assert!(
        matches!(&error, WorkspaceFileError::NotAWorkspace { path: refused } if refused == &path),
        "expected NotAWorkspace naming the path, got {error:?}"
    );
}

#[tokio::test]
async fn create_leaves_only_the_file_in_the_directory() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let path = dir.path().join("solo.rvwork");

    let created = WorkspaceFile::create(&path, &sample_contents())
        .await
        .expect("a fresh workspace file creates");
    created.close().await;

    // No directory ceremony: the workspace is the file. Close checkpoints
    // and removes the database's `-wal` sidecar, so nothing else remains.
    assert!(path.is_file(), "create wrote a regular file");
    assert_eq!(names_in(dir.path()), ["solo.rvwork"]);
}

#[tokio::test]
async fn a_failed_create_removes_the_half_written_file_so_a_retry_succeeds() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let path = dir.path().join("retry.rvwork");
    // Two grants under one canonical path collide on the grants primary
    // key, so the write fails after the file and schema already exist.
    let mut colliding = sample_contents();
    colliding.grants[1].path = colliding.grants[0].path.clone();

    let error = WorkspaceFile::create(&path, &colliding)
        .await
        .expect_err("a primary-key collision fails the create");

    assert!(
        matches!(error, WorkspaceFileError::Database { .. }),
        "expected the database failure, got {error:?}"
    );
    assert!(!path.exists(), "a failed create leaves no file behind");
    assert!(
        names_in(dir.path()).is_empty(),
        "a failed create leaves no sidecar behind"
    );

    let retried = WorkspaceFile::create(&path, &sample_contents())
        .await
        .expect("the same path is free again after the failure");
    retried.close().await;
}

#[tokio::test]
async fn create_refuses_an_existing_path() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let path = dir.path().join("taken.rvwork");
    fs::write(&path, b"already here").expect("placeholder writes");

    let error = WorkspaceFile::create(&path, &sample_contents())
        .await
        .expect_err("create never overwrites");

    assert!(
        matches!(&error, WorkspaceFileError::Io { source } if source.kind() == io::ErrorKind::AlreadyExists),
        "expected an AlreadyExists I/O failure, got {error:?}"
    );
    assert_eq!(fs::read(&path).expect("placeholder reads"), b"already here");
}
