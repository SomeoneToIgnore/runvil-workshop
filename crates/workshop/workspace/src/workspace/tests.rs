//! Workspace tests: grants, confinement, tokens, tree listings, and revocation.

use super::*;
use crate::test_support::{granted_dir, names_in, simplified};

mod backing;
mod close;
mod grants;
mod jail;
mod pointer;
mod reopen;
mod switch;
mod ui_state_memory;
#[cfg(feature = "test-fixtures")]
mod write_stall;

/// A memory-only revoke of `path`: the key it resolves to, then that
/// key's removal.
fn revoke(workspace: &Workspace, path: &Path) -> Result<PathBuf, WorkspaceError> {
    let key = workspace.revoke_key(path)?;
    workspace.remove_root(&key)?;
    Ok(key)
}

#[test]
fn a_folder_grant_grants_the_folder_itself() {
    let workspace = Workspace::new();
    let dir = tempfile::TempDir::new().expect("tempdir");
    let granted = workspace.grant(dir.path()).expect("grant succeeds");
    assert_eq!(granted, simplified(dir.path()));
    assert_eq!(workspace.granted_roots(), vec![granted]);
}

#[test]
fn a_file_grant_grants_the_parent_directory() {
    let workspace = Workspace::new();
    let dir = tempfile::TempDir::new().expect("tempdir");
    let file = dir.path().join("dropped.txt");
    fs::write(&file, "x").expect("seed the dropped file");
    let granted = workspace.grant(&file).expect("grant succeeds");
    assert_eq!(granted, simplified(dir.path()));
    assert_eq!(workspace.granted_roots(), vec![granted]);
}

#[test]
fn files_read_and_write_inside_a_grant() {
    let (workspace, dir) = granted_dir();
    let file = dir.path().join("notes.txt");
    let written = workspace
        .write_file(&file, "hello".to_owned(), None)
        .expect("write inside the grant");
    assert_eq!(written.text, "hello");
    assert_eq!(written.size, 5);
    let read = workspace.read_file(&file).expect("read inside the grant");
    assert_eq!(read.text, "hello");
    assert_eq!(read.size, 5);
    assert_eq!(read.token, written.token);
}

#[test]
fn writes_leave_no_temp_file_behind() {
    let (workspace, dir) = granted_dir();
    let file = dir.path().join("notes.txt");
    let written = workspace
        .write_file(&file, "one".to_owned(), None)
        .expect("the create write succeeds");
    workspace
        .write_file(&file, "two".to_owned(), Some(&written.token))
        .expect("the overwrite succeeds");
    assert_eq!(
        names_in(dir.path()),
        ["notes.txt"],
        "the atomic write's temp file must not survive the write"
    );
}

type ErrCheck = fn(&WorkspaceError) -> bool;

fn assert_rejected<T>(label: &str, result: Result<T, WorkspaceError>, check: ErrCheck) {
    let error = result
        .err()
        .unwrap_or_else(|| panic!("{label}: expected rejection"));
    assert!(check(&error), "{label}: unexpected error {error:?}");
}

#[test]
fn confinement_and_boundary_rejections() {
    let (workspace, dir) = granted_dir();
    let outside = tempfile::TempDir::new().expect("outside tempdir");
    let outside_file = outside.path().join("a.txt");
    let outside_new = outside.path().join("new.txt");
    fs::write(&outside_file, "a").expect("seed outside the grants");

    let nested = dir.path().join("nested");
    fs::create_dir(&nested).expect("create the nested directory");
    let inside_file = dir.path().join("a.txt");
    fs::write(&inside_file, "a").expect("seed inside file");
    let binary_file = dir.path().join("bin.dat");
    fs::write(&binary_file, [0x66, 0x00, 0x66]).expect("seed a binary file");
    let non_utf8_file = dir.path().join("bad.txt");
    fs::write(&non_utf8_file, [0xff, 0xfe]).expect("seed a non-utf8 file");
    let over_limit = usize::try_from(MAX_FILE_BYTES).expect("the limit fits") + 1;
    let oversized_file = dir.path().join("big.txt");
    fs::write(&oversized_file, vec![b'x'; over_limit]).expect("seed an oversized file");

    let rd = |p: &Path| workspace.read_file(p).map(|_| ());
    let wr = |p: &Path, text: String| workspace.write_file(p, text, None).map(|_| ());
    let tr = |p: &Path| workspace.tree(Some(p)).map(|_| ());
    let outside_err: ErrCheck = |e| matches!(e, WorkspaceError::OutsideGrants);
    let forbidden: ErrCheck = |e| matches!(e, WorkspaceError::ForbiddenComponent);
    let too_large: ErrCheck = |e| matches!(e, WorkspaceError::FileTooLarge { .. });
    let not_file: ErrCheck = |e| matches!(e, WorkspaceError::NotAFile);
    let binary: ErrCheck = |e| matches!(e, WorkspaceError::BinaryFile);
    let not_utf8: ErrCheck = |e| matches!(e, WorkspaceError::NotUtf8 { .. });
    let not_dir: ErrCheck = |e| matches!(e, WorkspaceError::NotADirectory);
    let parent_file = dir.path().join("..").join("a.txt");
    let parent_dir = dir.path().join("..");
    let nested_escape = nested.join("..").join("..").join("a.txt");
    let big_write = dir.path().join("big-w.txt");

    let cases: [(&str, Result<(), WorkspaceError>, ErrCheck); _] = [
        ("outside_read", rd(&outside_file), outside_err),
        ("outside_write", wr(&outside_new, "x".into()), outside_err),
        ("outside_tree", tr(outside.path()), outside_err),
        ("parent_read", rd(&parent_file), forbidden),
        ("parent_write", wr(&parent_file, "x".into()), forbidden),
        ("parent_tree", tr(&parent_dir), forbidden),
        ("nested_traversal_read", rd(&nested_escape), forbidden),
        ("binary_read", rd(&binary_file), binary),
        ("non_utf8_read", rd(&non_utf8_file), not_utf8),
        ("oversized_read", rd(&oversized_file), too_large),
        (
            "oversized_write",
            wr(&big_write, "x".repeat(over_limit)),
            too_large,
        ),
        ("directory_read", rd(&nested), not_file),
        ("directory_write", wr(&nested, "text".into()), not_file),
        ("file_tree", tr(&inside_file), not_dir),
    ];
    for (label, result, check) in cases {
        assert_rejected(label, result, check);
    }

    #[cfg(windows)]
    {
        let ads_file = dir.path().join("notes.txt:secret");
        let ads_dir = dir.path().join("nested:stream");
        for (label, result) in [
            ("ads_write", wr(&ads_file, "hidden".into())),
            ("ads_read", rd(&ads_file)),
            ("ads_tree", tr(&ads_dir)),
        ] {
            assert_rejected(label, result, forbidden);
        }
    }

    assert!(
        nested.is_dir(),
        "refused directory write leaves the directory"
    );
    assert!(
        !outside_new.exists(),
        "refused outside write creates nothing"
    );
}

#[test]
fn a_symlink_escape_is_rejected() {
    let (workspace, dir) = granted_dir();
    let outside = tempfile::TempDir::new().expect("outside tempdir");
    fs::write(outside.path().join("secret.txt"), "secret").expect("seed the secret");
    let link = dir.path().join("link");
    if !jail::require_link(
        jail::link_dir_symlink(outside.path(), &link),
        "symlink creation failed",
    ) {
        return;
    }
    assert_rejected(
        "symlink_escape",
        workspace.read_file(&link.join("secret.txt")),
        |e| matches!(e, WorkspaceError::OutsideGrants),
    );
}

#[test]
fn a_dangling_symlink_write_is_rejected() {
    let (workspace, dir) = granted_dir();
    let outside = tempfile::TempDir::new().expect("outside tempdir");
    let target = outside.path().join("new.txt");
    let link = dir.path().join("link.txt");
    if !jail::require_link(jail::link_file(&target, &link), "symlink creation failed") {
        return;
    }
    assert_rejected(
        "dangling_symlink_write",
        workspace.write_file(&link, "payload".to_owned(), None),
        |e| matches!(e, WorkspaceError::OutsideGrants),
    );
    assert!(!target.exists(), "nothing may be written outside the grant");
}

#[test]
fn stale_or_missing_write_tokens_conflict_until_fresh_token_writes() {
    let (workspace, dir) = granted_dir();
    let file = dir.path().join("a.txt");
    let written = workspace
        .write_file(&file, "one".to_owned(), None)
        .expect("initial write");
    let stale = format!("{}-stale", written.token);

    for (label, token) in [
        ("tokenless_overwrite", None),
        ("stale_token", Some(stale.as_str())),
    ] {
        assert_rejected(
            label,
            workspace.write_file(&file, "two".to_owned(), token),
            |e| matches!(e, WorkspaceError::ModifiedConflict),
        );
    }

    let rewritten = workspace
        .write_file(&file, "two".to_owned(), Some(&written.token))
        .expect("the fresh token writes");
    assert_eq!(rewritten.text, "two");
}

#[test]
fn the_token_tracks_mtime_and_length_not_write_count() {
    let (workspace, dir) = granted_dir();
    let file = dir.path().join("t.txt");
    let written = workspace
        .write_file(&file, "one".to_owned(), None)
        .expect("write");
    let metadata = fs::metadata(&file).expect("metadata");
    // The token is a pure function of full-precision mtime plus length:
    // a same-content rewrite changes it exactly when the filesystem
    // reports a new mtime or length, and never otherwise.
    assert_eq!(Some(written.token.clone()), mtime_token(&metadata));
    let rewritten = workspace
        .write_file(&file, "one".to_owned(), Some(&written.token))
        .expect("same-content rewrite");
    let metadata = fs::metadata(&file).expect("metadata after rewrite");
    assert_eq!(Some(rewritten.token), mtime_token(&metadata));
    // Reading without a write in between re-derives the same token.
    let reread = workspace.read_file(&file).expect("read");
    let again = workspace.read_file(&file).expect("second read");
    assert_eq!(reread.token, again.token);
}

#[test]
fn the_hash_fallback_token_round_trips() {
    let token = hash_token(b"same contents");
    assert_eq!(
        token,
        hash_token(b"same contents"),
        "the fallback token must be stable for identical contents"
    );
    assert!(token.starts_with("h-"), "got {token}");
    assert_ne!(token, hash_token(b"different contents"));
}

#[cfg(unix)]
#[test]
fn colon_named_files_read_and_write_on_unix() {
    let (workspace, dir) = granted_dir();
    let file = dir.path().join("backup-12:30.log");
    let written = workspace
        .write_file(&file, "ok".to_owned(), None)
        .expect("a colon-named file writes on unix");
    let read = workspace
        .read_file(&file)
        .expect("a colon-named file reads on unix");
    assert_eq!(read.text, "ok");
    assert_eq!(read.token, written.token);
}

#[test]
fn tree_lists_directories_before_files_with_stable_ordering() {
    let (workspace, dir) = granted_dir();
    fs::create_dir(dir.path().join("zeta")).expect("dir");
    fs::create_dir(dir.path().join("alpha")).expect("dir");
    fs::write(dir.path().join("b.txt"), "b").expect("file");
    fs::write(dir.path().join("a.txt"), "a").expect("file");
    let listing = workspace.tree(Some(dir.path())).expect("tree");
    let names: Vec<&str> = listing
        .entries
        .iter()
        .map(|entry| entry.name.as_str())
        .collect();
    assert_eq!(names, ["alpha", "zeta", "a.txt", "b.txt"]);
    assert_eq!(listing.entries[0].kind, EntryKind::Directory);
    assert_eq!(listing.entries[3].kind, EntryKind::File);
    assert!(
        listing.entries.iter().all(|entry| entry.exists),
        "an enumerated directory entry is on disk by construction"
    );
}

#[test]
fn a_tree_without_a_path_lists_the_granted_roots() {
    let (workspace, dir) = granted_dir();
    let listing = workspace.tree(None).expect("roots listing");
    assert_eq!(listing.path, None);
    assert_eq!(listing.entries.len(), 1);
    let root = simplified(dir.path());
    assert_eq!(listing.entries[0].path, root);
    // A root row shows the folder's own name, not the whole path.
    assert_eq!(
        listing.entries[0].name,
        root.file_name().expect("leaf").to_string_lossy()
    );
    assert_eq!(listing.entries[0].kind, EntryKind::Directory);
    assert!(listing.entries[0].exists, "a live root lists as existing");
}

#[test]
fn the_roots_listing_flags_a_deleted_root_as_missing() {
    let workspace = Workspace::new();
    let kept = tempfile::TempDir::new().expect("tempdir");
    let doomed = tempfile::TempDir::new().expect("tempdir");
    let kept_root = workspace.grant(kept.path()).expect("grant the kept root");
    let doomed_root = workspace
        .grant(doomed.path())
        .expect("grant the doomed root");
    doomed.close().expect("delete the doomed directory");
    let listing = workspace.tree(None).expect("roots listing");
    assert_eq!(listing.entries.len(), 2);
    for entry in &listing.entries {
        if entry.path == doomed_root {
            assert!(!entry.exists, "the deleted root must list as missing");
        } else {
            assert_eq!(entry.path, kept_root);
            assert!(entry.exists, "the live root must list as existing");
        }
    }
}

#[test]
fn a_revoke_removes_the_granted_root() {
    let (workspace, dir) = granted_dir();
    let revoked = revoke(&workspace, dir.path()).expect("revoke the grant");
    assert_eq!(revoked, simplified(dir.path()));
    assert_eq!(workspace.granted_roots(), Vec::<PathBuf>::new());
}

#[test]
fn revoking_an_unknown_root_errors() {
    let workspace = Workspace::new();
    let dir = tempfile::TempDir::new().expect("tempdir");
    assert_rejected("unknown_root_revoke", revoke(&workspace, dir.path()), |e| {
        matches!(e, WorkspaceError::NotGranted)
    });
}

#[test]
fn a_deleted_root_can_still_be_revoked() {
    let (workspace, dir) = granted_dir();
    let root = simplified(dir.path());
    dir.close().expect("delete the granted directory");
    let revoked = revoke(&workspace, &root).expect("revoke the deleted root");
    assert_eq!(revoked, root);
    assert_eq!(workspace.granted_roots(), Vec::<PathBuf>::new());
}

#[test]
fn a_spelling_variant_revokes_the_same_root() {
    let (workspace, dir) = granted_dir();
    let variant = PathBuf::from(format!(
        "{}{}",
        dir.path().display(),
        std::path::MAIN_SEPARATOR
    ));
    let revoked = revoke(&workspace, &variant).expect("a trailing separator names the same root");
    assert_eq!(revoked, simplified(dir.path()));
    assert_eq!(workspace.granted_roots(), Vec::<PathBuf>::new());
}

#[test]
fn reads_and_writes_under_a_revoked_root_are_rejected() {
    let (workspace, dir) = granted_dir();
    let file = dir.path().join("notes.txt");
    let written = workspace
        .write_file(&file, "hello".to_owned(), None)
        .expect("write before the revoke");
    revoke(&workspace, dir.path()).expect("revoke the grant");
    assert_rejected("revoked_read", workspace.read_file(&file), |e| {
        matches!(e, WorkspaceError::OutsideGrants)
    });
    assert_rejected(
        "revoked_write",
        workspace.write_file(&file, "later".to_owned(), Some(&written.token)),
        |e| matches!(e, WorkspaceError::OutsideGrants),
    );
}

#[test]
fn a_nested_grant_survives_its_parents_revoke() {
    let workspace = Workspace::new();
    let parent = tempfile::TempDir::new().expect("tempdir");
    let child = parent.path().join("child");
    fs::create_dir(&child).expect("create the nested directory");
    fs::write(parent.path().join("outer.txt"), "outer").expect("seed the parent");
    fs::write(child.join("inner.txt"), "inner").expect("seed the child");
    workspace.grant(parent.path()).expect("grant the parent");
    workspace.grant(&child).expect("grant the child");
    revoke(&workspace, parent.path()).expect("revoke the parent");
    assert_eq!(workspace.granted_roots(), vec![simplified(&child)]);
    let read = workspace
        .read_file(&child.join("inner.txt"))
        .expect("the nested grant stays usable");
    assert_eq!(read.text, "inner");
    assert_rejected(
        "revoked_parent_file",
        workspace.read_file(&parent.path().join("outer.txt")),
        |e| matches!(e, WorkspaceError::OutsideGrants),
    );
}
