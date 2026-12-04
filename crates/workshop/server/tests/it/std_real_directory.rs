//! The `std` file tools over a real directory, mounted with
//! `RealBackend::rooted`: the acceptance flow a coding agent follows. List
//! the directory, find a word with Grep, see an oversized full read refused,
//! and read a window around the line Grep found. Then the tools that change
//! files: Write makes a file under a directory that is absent, StrReplace
//! edits it, and Delete removes it, and the real directory holds each change.
//!
//! The tools come from the std Plugin's dynamic library, loaded from a
//! Plugin directory as the server loads it, so each call crosses the C
//! contract and each file request goes through the loader's file functions.
//! No Harness runs here, so the test answers each request itself, with one
//! operation on the real backend.

use std::future::Future;
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll, Waker};

use runvil::effect::{ToolCallOrigin, ToolCaller};
use runvil::harness::{HostResources, PluginReport, insert_plugin_dir};
use runvil::plugin::{Pack, PackRegistry, ToolContext, ToolFiles};
use runvil::vfs::{Access, Origin, RealBackend, VfsError, VfsOp, VfsOutcome, VfsRef};
use runvil::{BoxFuture, OutputTrust, ToolId, ToolOutput};
use serde_json::{Value, json};

use crate::common::plugin_dir;

/// The file the flow runs over.
const FILE: &str = "big.txt";

/// How many lines the file has.
const LINES: usize = 5000;

/// The line that holds the word Grep finds.
const NEEDLE_LINE: usize = 3000;

/// The word only that line holds.
const NEEDLE: &str = "needleword";

/// Counts the directories this process has made, so two tests never share
/// one.
static DIRECTORIES: AtomicUsize = AtomicUsize::new(0);

/// A directory named from the test, the process id, and a counter, holding
/// the file the flow reads.
// clippy.toml's allow-expect-in-tests covers #[test] functions only, not
// their helpers; failing the test by panicking with the invariant named
// is exactly what this is for.
#[expect(
    clippy::expect_used,
    reason = "test helpers fail by panicking with the invariant named"
)]
fn seeded_directory() -> tempfile::TempDir {
    let name = format!(
        "std-real-directory-{}-{}-",
        std::process::id(),
        DIRECTORIES.fetch_add(1, Ordering::Relaxed)
    );
    let directory = tempfile::Builder::new()
        .prefix(&name)
        .tempdir()
        .expect("a temporary directory is made");
    let mut text = String::new();
    for number in 1..=LINES {
        if number == NEEDLE_LINE {
            text.push_str(NEEDLE);
            text.push_str(&"x".repeat(40 - NEEDLE.len()));
        } else {
            text.push_str(&"x".repeat(40));
        }
        text.push('\n');
    }
    std::fs::write(directory.path().join(FILE), text).expect("the file is written");
    directory
}

/// One run's instance of the Pack `runvil/std`, made by the std Plugin's
/// library, loaded from the Plugin directory the tests share. The report
/// keeps the Plugin loaded, so it comes back with the Pack.
#[expect(
    clippy::expect_used,
    reason = "test helpers fail by panicking with the invariant named"
)]
fn std_pack() -> (Arc<dyn Pack>, PluginReport) {
    let mut packs = PackRegistry::new();
    // The file tools work on the run's files alone, so the Plugins of the
    // directory get empty resources.
    let report = insert_plugin_dir(&mut packs, &plugin_dir(), &HostResources::new());
    assert!(report.failures().is_empty(), "{:?}", report.failures());
    let (_info, id, factory) = packs
        .into_entries()
        .find(|(info, _, _)| info.fqn == "runvil/std")
        .expect("the std Plugin inserts its Pack");
    let pack = factory
        .expect("the Pack is usable")
        .new_pack(&id)
        .expect("the Pack instance is made");
    (pack, report)
}

/// Drives a future to its output, polling again after each `Pending`.
fn block_on<F: Future>(future: F) -> F::Output {
    let mut future = pin!(future);
    let mut cx = Context::from_waker(Waker::noop());
    loop {
        if let Poll::Ready(output) = future.as_mut().poll(&mut cx) {
            return output;
        }
    }
}

/// The files of a call that no Harness drives: each request is performed
/// on the access at the first poll of its future, which is ready then.
/// Under the Harness a request is an effect, and a later poll of the call
/// receives its answer.
struct AnsweredAtOnce<'a>(&'a Access);

impl ToolFiles for AnsweredAtOnce<'_> {
    fn request(&self, op: VfsOp) -> BoxFuture<'_, Result<VfsOutcome, VfsError>> {
        Box::pin(async move { self.0.perform(&op) })
    }
}

/// Calls the tool `segment` of `pack` with `args`, with each file request
/// of the call answered over `access`.
#[expect(
    clippy::expect_used,
    reason = "test helpers fail by panicking with the invariant named"
)]
fn call(pack: &dyn Pack, access: &Access, segment: &str, args: Value) -> ToolOutput {
    let tool = ToolId::parse(&format!("std/{segment}")).expect("a two-segment tool id parses");
    let origin = ToolCallOrigin::new("Test", ToolCaller::Script);
    let files = AnsweredAtOnce(access);
    let context = ToolContext::new(&tool, &origin, &files);
    block_on(pack.call(context, args)).expect("the call succeeds")
}

#[test]
fn list_find_read_a_window_and_read_the_next_one_by_the_trailer_offset() {
    let directory = seeded_directory();
    let backend = RealBackend::rooted(directory.path()).expect("the directory mounts");
    let vfs = VfsRef::builder().mount("/", backend).build();
    let access = vfs
        .acquire(Origin::new("std real directory"))
        .expect("the run acquires the filesystem");
    let (pack, _report) = std_pack();

    let listing = call(&*pack, &access, "dir", json!({ "target_directory": "/" }));
    assert_eq!(listing.trust(), OutputTrust::Trusted);
    assert_eq!(listing.text(), format!("/\n  - {FILE}"));

    let found = call(&*pack, &access, "grep", json!({ "pattern": NEEDLE }));
    assert_eq!(found.trust(), OutputTrust::Trusted);
    let expected_line = format!("  {NEEDLE_LINE}:{NEEDLE}{}", "x".repeat(40 - NEEDLE.len()));
    assert_eq!(found.text(), format!("/{FILE}\n{expected_line}"));

    let path = format!("/{FILE}");
    let full = call(&*pack, &access, "read", json!({ "path": path }));
    assert_eq!(full.trust(), OutputTrust::Trusted);
    assert!(
        full.text().starts_with(
            "Requested content exceeds maximum allowed characters (100000 characters)."
        ),
        "an oversized full read is refused: {}",
        full.text()
    );

    let offset = NEEDLE_LINE - 5;
    let slice = call(
        &*pack,
        &access,
        "read",
        json!({ "path": path, "offset": offset, "limit": 10 }),
    );
    assert_eq!(slice.trust(), OutputTrust::Trusted);
    assert!(
        slice
            .text()
            .starts_with(&format!("... {} lines not shown ...\n", offset - 1)),
        "the slice opens with the omitted-lines marker: {}",
        slice.text()
    );
    assert!(
        slice.text().contains(&format!("  {NEEDLE_LINE}|{NEEDLE}")),
        "the slice holds the line Grep found"
    );
    assert!(
        slice.text().ends_with(" lines not shown ..."),
        "the slice ends with the omitted-lines marker: {}",
        slice.text()
    );
}

/// The file the change flow makes, under a directory the seeded one lacks.
const NOTE: &str = "/notes/todo.md";

#[test]
fn write_makes_a_file_str_replace_edits_it_and_delete_removes_it() {
    let directory = seeded_directory();
    let backend = RealBackend::rooted(directory.path()).expect("the directory mounts");
    let vfs = VfsRef::builder().mount("/", backend).build();
    let access = vfs
        .acquire(Origin::new("std real directory"))
        .expect("the run acquires the filesystem");
    let (pack, _report) = std_pack();
    let note = directory.path().join("notes").join("todo.md");
    let on_disk = || std::fs::read_to_string(&note).expect("the real file is read");

    let written = call(
        &*pack,
        &access,
        "write",
        json!({ "path": NOTE, "contents": "alpha\nbeta\n" }),
    );
    assert_eq!(written.trust(), OutputTrust::Trusted);
    assert_eq!(written.text(), "Wrote 11 bytes.");
    assert_eq!(
        on_disk(),
        "alpha\nbeta\n",
        "Write makes the file and the directory on the way to it"
    );

    let edited = call(
        &*pack,
        &access,
        "replace",
        json!({ "path": NOTE, "old_string": "beta", "new_string": "BETA" }),
    );
    assert_eq!(edited.trust(), OutputTrust::Trusted);
    assert_eq!(edited.text(), "Made 1 replacement.");
    assert_eq!(
        on_disk(),
        "alpha\nBETA\n",
        "StrReplace changes the one text"
    );

    let read = call(&*pack, &access, "read", json!({ "path": NOTE }));
    assert_eq!(read.trust(), OutputTrust::Trusted);
    assert_eq!(read.text(), "alpha\nBETA\n");

    let deleted = call(&*pack, &access, "rm", json!({ "path": NOTE }));
    assert_eq!(deleted.trust(), OutputTrust::Trusted);
    assert_eq!(deleted.text(), "Deleted the file.");
    assert!(!note.exists(), "Delete removes the file");
    assert!(
        directory.path().join("notes").is_dir(),
        "the directory Write made stays"
    );
    assert!(
        directory.path().join(FILE).is_file(),
        "the seeded file is left alone"
    );
}
