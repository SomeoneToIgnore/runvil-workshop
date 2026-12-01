//! Jail edge cases: the path-spelling tricks that must never escape the
//! grants, how linked folders and files list and open, and the CI-aware
//! helper that turns a silent symlink skip into a CI failure.
//!
//! The confinement pipeline rejects `..` and Windows alternate-data-stream
//! colons lexically, canonicalizes the rest (resolving symlinks, junctions,
//! case, and verbatim `\\?\` prefixes), and prefix-matches the canonical
//! path against the canonical grants. These tests pin that behavior for
//! the spellings a request can arrive in.

use super::*;

/// Turns a silent skip into a failure under CI, and prints the reason
/// otherwise so the caller can `return`. The `ci` flag is read by the
/// caller through `std::env::var_os("CI").is_some()`, so no test ever calls
/// `std::env::set_var`, which is `unsafe` in Rust 2024 and forbidden here.
pub(super) fn symlink_unavailable(ci: bool, reason: &str) {
    assert!(!ci, "{reason}");
    eprintln!("skipping: {reason}");
}

/// Requires a link creation attempt to succeed; under `CI` it panics,
/// otherwise it prints the reason and returns `false` so the test returns.
pub(super) fn require_link(created: bool, reason: &str) -> bool {
    if !created {
        symlink_unavailable(std::env::var_os("CI").is_some(), reason);
    }
    created
}

#[test]
#[should_panic(expected = "symlink creation failed")]
fn the_ci_flag_turns_a_skip_into_a_failure() {
    symlink_unavailable(true, "symlink creation failed");
}

#[test]
fn without_ci_a_skip_prints_and_returns() {
    symlink_unavailable(false, "symlink creation failed");
}

/// Links `link` to the directory `target`: a symlink on Unix, a junction
/// on Windows, which needs no symlink privilege. Returns whether the link
/// was made.
pub(super) fn link_dir(target: &Path, link: &Path) -> bool {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link).is_ok()
    }
    #[cfg(windows)]
    {
        let outcome = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .output();
        matches!(&outcome, Ok(output) if output.status.success())
    }
}

/// Creates a directory symlink from `link` to `target`.
pub(super) fn link_dir_symlink(target: &Path, link: &Path) -> bool {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link).is_ok()
    }
    #[cfg(windows)]
    {
        std::os::windows::fs::symlink_dir(target, link).is_ok()
    }
}

/// Links `link` to the file `target`. A Windows file symlink needs the
/// symlink privilege or Developer Mode. Returns whether the link was made.
pub(super) fn link_file(target: &Path, link: &Path) -> bool {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link).is_ok()
    }
    #[cfg(windows)]
    {
        std::os::windows::fs::symlink_file(target, link).is_ok()
    }
}

/// Sets the directory `dir`'s modified time to `time`. A Unix directory
/// never opens for writing; a Windows directory opens only with
/// `FILE_FLAG_BACKUP_SEMANTICS`, and setting its time needs
/// `FILE_WRITE_ATTRIBUTES`.
fn age_dir(dir: &Path, time: std::time::SystemTime) -> std::io::Result<()> {
    #[cfg(unix)]
    let file = fs::File::open(dir)?;
    #[cfg(windows)]
    let file = {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_WRITE_ATTRIBUTES: u32 = 0x0100;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        fs::File::options()
            .access_mode(FILE_WRITE_ATTRIBUTES)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(dir)?
    };
    file.set_modified(time)
}

/// The entry named `name` in `listing`.
fn listed<'a>(listing: &'a TreeListing, name: &str) -> &'a TreeEntry {
    listing
        .entries
        .iter()
        .find(|entry| entry.name == name)
        .unwrap_or_else(|| panic!("{name} is not listed"))
}

#[test]
fn a_linked_folder_inside_a_grant_lists_as_a_directory_and_opens() {
    let (workspace, dir) = granted_dir();
    let target = dir.path().join("real");
    fs::create_dir(&target).expect("create the link target");
    fs::write(target.join("inside.txt"), "inside").expect("seed the link target");
    let link = dir.path().join("linked");
    if !require_link(link_dir(&target, &link), "directory link creation failed") {
        return;
    }
    let listing = workspace.tree(Some(dir.path())).expect("list the grant");
    let entry = listed(&listing, "linked");
    assert_eq!(entry.kind, EntryKind::Directory);
    assert_eq!(entry.size, 0);
    let opened = workspace
        .tree(Some(&link))
        .expect("a link to a granted folder opens");
    let names: Vec<&str> = opened
        .entries
        .iter()
        .map(|entry| entry.name.as_str())
        .collect();
    assert_eq!(names, ["inside.txt"]);
}

#[test]
fn a_linked_folder_pointing_outside_the_grant_lists_as_a_directory_but_never_opens() {
    let (workspace, dir) = granted_dir();
    let outside = tempfile::TempDir::new().expect("outside tempdir");
    age_dir(
        outside.path(),
        std::time::UNIX_EPOCH + std::time::Duration::from_hours(24),
    )
    .expect("age the link target");
    let link = dir.path().join("escape");
    if !require_link(
        link_dir(outside.path(), &link),
        "directory link creation failed",
    ) {
        return;
    }
    let listing = workspace.tree(Some(dir.path())).expect("list the grant");
    let entry = listed(&listing, "escape");
    assert_eq!(entry.kind, EntryKind::Directory);
    assert_eq!(entry.size, 0);
    let own = fs::symlink_metadata(&link).expect("inspect the link itself");
    assert_eq!(entry.modified_ms, modified_ms(&own));
    assert_ne!(entry.modified_ms, 86_400_000, "the target's mtime leaked");
    assert_rejected("escape_link_tree", workspace.tree(Some(&link)), |e| {
        matches!(e, WorkspaceError::OutsideGrants)
    });
}

#[test]
fn a_dangling_link_lists_as_its_own_entry() {
    let (workspace, dir) = granted_dir();
    let target = dir.path().join("gone");
    fs::create_dir(&target).expect("create the link target");
    let link = dir.path().join("dangling");
    if !require_link(link_dir(&target, &link), "directory link creation failed") {
        return;
    }
    fs::remove_dir(&target).expect("remove the link target");
    let listing = workspace
        .tree(Some(dir.path()))
        .expect("a dangling link must not fail the listing");
    assert_eq!(listing.entries.len(), 1);
    let entry = listed(&listing, "dangling");
    #[cfg(windows)]
    assert_eq!(entry.kind, EntryKind::Directory);
    #[cfg(unix)]
    assert_eq!(entry.kind, EntryKind::File);
    assert_eq!(entry.size, 0);
    assert!(
        entry.exists,
        "an enumerated entry is on disk by construction"
    );
}

#[test]
fn a_linked_file_pointing_outside_the_grant_lists_by_its_own_metadata() {
    let (workspace, dir) = granted_dir();
    let outside = tempfile::TempDir::new().expect("outside tempdir");
    let target = outside.path().join("secret.txt");
    fs::write(&target, "secret").expect("seed the link target");
    fs::File::options()
        .write(true)
        .open(&target)
        .and_then(|file| {
            file.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_hours(24))
        })
        .expect("age the link target");
    let link = dir.path().join("linked.txt");
    if !require_link(link_file(&target, &link), "file link creation failed") {
        return;
    }
    let listing = workspace.tree(Some(dir.path())).expect("list the grant");
    let entry = listed(&listing, "linked.txt");
    assert_eq!(entry.kind, EntryKind::File);
    assert_eq!(entry.size, 0, "a file link never reports its target's size");
    let own = fs::symlink_metadata(&link).expect("inspect the link itself");
    assert_eq!(entry.modified_ms, modified_ms(&own));
    assert_ne!(entry.modified_ms, 86_400_000, "the target's mtime leaked");
}

#[cfg(windows)]
fn verbatim(path: &Path) -> PathBuf {
    // `\\?\` is the Win32 verbatim (extended-length) prefix: the same file,
    // spelled a different way. Build it from the simplified DOS form so the
    // test always exercises the prefix; `canonicalize_simplified` strips it.
    PathBuf::from(format!("\\\\?\\{}", simplified(path).display()))
}

#[cfg(windows)]
fn admin_share(path: &Path) -> PathBuf {
    // `\\localhost\C$\...` is the administrative-share spelling of a local
    // path; it canonicalizes to a UNC form that never matches a local grant.
    // A path without a drive has no such spelling, and a mangled one would
    // pass the jail tests by failing to resolve, so it panics instead.
    use std::path::{Component, Prefix};
    let mut components = path.components();
    let drive = match components.next() {
        Some(Component::Prefix(prefix)) => match prefix.kind() {
            Prefix::Disk(drive) | Prefix::VerbatimDisk(drive) => Some(char::from(drive)),
            _ => None,
        },
        _ => None,
    };
    let Some(drive) = drive else {
        panic!("{} has no local drive to respell", path.display());
    };
    let mut respelled = PathBuf::from(format!(r"\\localhost\{drive}$"));
    respelled.extend(components);
    respelled
}

#[cfg(windows)]
#[test]
fn the_unc_respelling_takes_the_drive_from_the_path_prefix() {
    assert_eq!(
        admin_share(Path::new(r"C:\Temp\a.txt")),
        PathBuf::from(r"\\localhost\C$\Temp\a.txt")
    );
    assert_eq!(
        admin_share(Path::new(r"\\?\D:\Temp\a.txt")),
        PathBuf::from(r"\\localhost\D$\Temp\a.txt")
    );
}

#[cfg(windows)]
#[test]
#[should_panic(expected = "has no local drive")]
fn the_unc_respelling_refuses_a_path_without_a_local_drive() {
    admin_share(Path::new(r"\\server\share\a.txt"));
}

#[cfg(windows)]
fn upper(path: &Path) -> PathBuf {
    PathBuf::from(path.to_string_lossy().to_ascii_uppercase())
}

#[cfg(windows)]
fn verbatim_upper(path: &Path) -> PathBuf {
    upper(&verbatim(path))
}

#[cfg(windows)]
fn unc(path: &Path) -> PathBuf {
    admin_share(&simplified(path))
}

#[cfg(windows)]
struct SpellingCase(&'static str, bool, fn(&Path) -> PathBuf, Option<bool>);

#[cfg(windows)]
const WINDOWS_SPELLINGS: &[SpellingCase] = &[
    SpellingCase("verbatim_granted", true, verbatim, None),
    SpellingCase("case_only_granted", true, upper, None),
    SpellingCase("verbatim_upper_granted", true, verbatim_upper, None),
    SpellingCase("verbatim_ungranted", false, verbatim, Some(false)),
    SpellingCase("case_only_ungranted", false, upper, Some(false)),
    SpellingCase("unc_ungranted", false, unc, Some(true)),
    SpellingCase("unc_granted", true, unc, Some(true)),
];

#[cfg(windows)]
#[test]
fn windows_path_spellings_obey_grants() {
    let (workspace, granted) = granted_dir();
    let granted_file = granted.path().join("notes.txt");
    fs::write(&granted_file, "hello").expect("seed the granted file");
    let ungranted = tempfile::TempDir::new().expect("ungranted tempdir");
    let ungranted_file = ungranted.path().join("a.txt");
    fs::write(&ungranted_file, "a").expect("seed the ungranted file");

    for &SpellingCase(label, is_granted, respell, rejected_as_unc) in WINDOWS_SPELLINGS {
        let path = respell(if is_granted {
            &granted_file
        } else {
            &ungranted_file
        });
        match rejected_as_unc {
            None => {
                let read = workspace
                    .read_file(&path)
                    .unwrap_or_else(|err| panic!("{label}: expected read to succeed: {err:?}"));
                assert_eq!(read.text, "hello", "{label}");
            }
            Some(false) => assert_rejected(label, workspace.read_file(&path), |e| {
                matches!(e, WorkspaceError::OutsideGrants)
            }),
            // A UNC spelling either canonicalizes to a UNC form that never
            // prefix-matches a local grant (OutsideGrants) or fails to resolve
            // without the administrative share (NotFound or ResolvePath).
            Some(true) => assert_rejected(label, workspace.read_file(&path), |e| {
                matches!(
                    e,
                    WorkspaceError::OutsideGrants
                        | WorkspaceError::NotFound
                        | WorkspaceError::ResolvePath { .. }
                )
            }),
        }
    }
}

#[cfg(windows)]
#[test]
fn a_junction_inside_a_grant_pointing_outside_is_rejected() {
    let (workspace, dir) = granted_dir();
    let outside = tempfile::TempDir::new().expect("outside tempdir");
    fs::write(outside.path().join("secret.txt"), "secret").expect("seed the secret");
    let junction = dir.path().join("junction");
    if !require_link(
        link_dir(outside.path(), &junction),
        "junction creation failed",
    ) {
        return;
    }
    assert_rejected(
        "junction_escape",
        workspace.read_file(&junction.join("secret.txt")),
        |e| matches!(e, WorkspaceError::OutsideGrants),
    );
}
