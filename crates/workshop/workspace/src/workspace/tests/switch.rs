//! The switch operations (open, save-as, duplicate, and the shutdown
//! close) run one at a time. Each is two phases, open or create a handle
//! and then swap it in, with awaits between them; left unserialized, two
//! overlapping switches can open two handles to one file (and the second
//! swap's close unlinks the WAL the survivor writes to), cross-apply
//! another file's grants after the backing moved on, or install a
//! backing after the shutdown close took the previous one. A grant takes
//! the same guard, so it cannot straddle a switch; a revoke resolves its
//! path first and then takes the guard for its removal and mirror.

use std::pin::{Pin, pin};
use std::task::Poll;
use std::time::Duration;

use super::*;
use crate::test_support::{file_grants, wal_of};

/// Polls `future` exactly once from the calling task.
async fn poll_once<F: Future>(mut future: Pin<&mut F>) -> Poll<F::Output> {
    std::future::poll_fn(|cx| Poll::Ready(future.as_mut().poll(cx))).await
}

/// A workspace file at `path` holding exactly the grants in `roots`,
/// written through its own workspace and closed, so the file is complete
/// on disk with no opener left behind.
async fn file_with_grants(path: &Path, roots: &[&Path]) {
    let writer = Workspace::new();
    writer.save_as(path).await.expect("save as creates");
    for root in roots {
        writer
            .grant_and_persist(root)
            .await
            .expect("the grant lands");
    }
    writer.close_backing().await;
}

#[tokio::test]
async fn concurrent_opens_of_one_new_file_share_one_handle_and_keep_the_wal() {
    let home = tempfile::TempDir::new().expect("tempdir");
    let a = home.path().join("a.rvwork");
    let b = home.path().join("b.rvwork");
    let dir = tempfile::TempDir::new().expect("tempdir");
    file_with_grants(&b, &[]).await;
    let workspace = Workspace::new();
    workspace.save_as(&a).await.expect("save as creates");

    // Both pass the same-file guard before either swaps: without one
    // switch at a time, two handles to `b` exist and the second swap's
    // close of the first unlinks the WAL the second keeps writing to.
    let (first, second) = tokio::join!(workspace.open_file(&b), workspace.open_file(&b));
    first.expect("the first open succeeds");
    second.expect("the second open succeeds");
    assert_eq!(
        workspace.current().await.path.as_deref(),
        Some(b.as_path()),
        "the backing is b"
    );

    let root = workspace
        .grant_and_persist(dir.path())
        .await
        .expect("the grant lands after the opens");
    let live = workspace.backing_file().expect("the backing is installed");
    drop(workspace);
    assert!(
        wal_of(&b).is_file(),
        "the wal sidecar was unlinked from under the live backing"
    );
    live.close().await;
    assert_eq!(
        file_grants(&b).await,
        vec![root],
        "the grant made after the concurrent opens survives on disk"
    );
}

#[tokio::test]
async fn reloading_the_current_file_cannot_outlive_a_switch_to_another() {
    let home = tempfile::TempDir::new().expect("tempdir");
    let a = home.path().join("a.rvwork");
    let b = home.path().join("b.rvwork");
    let in_a = tempfile::TempDir::new().expect("tempdir");
    let in_b = tempfile::TempDir::new().expect("tempdir");
    file_with_grants(&a, &[in_a.path()]).await;
    file_with_grants(&b, &[in_b.path()]).await;
    let mut expected_a = file_grants(&a).await;
    expected_a.sort();
    let mut expected_b = file_grants(&b).await;
    expected_b.sort();

    // The interleaving depends on where each open first yields, so run
    // both orders several times; the invariant must hold after each.
    for round in 0..8 {
        let workspace = Workspace::new();
        workspace.open_file(&a).await.expect("a opens");
        let (reload, switch) = if round % 2 == 0 {
            tokio::join!(workspace.open_file(&a), workspace.open_file(&b))
        } else {
            let (switch, reload) = tokio::join!(workspace.open_file(&b), workspace.open_file(&a));
            (reload, switch)
        };
        reload.expect("reopening the current file succeeds");
        switch.expect("opening the other file succeeds");

        let current = workspace
            .current()
            .await
            .path
            .expect("a backing is installed");
        let expected = if current == a {
            &expected_a
        } else {
            assert_eq!(current, b, "the backing is one of the two files");
            &expected_b
        };
        let mut roots = workspace.granted_roots();
        roots.sort();
        assert_eq!(
            &roots, expected,
            "round {round}: memory holds the grants of the file that is the backing"
        );
        workspace.close_backing().await;
    }
}

#[tokio::test]
async fn a_grant_racing_a_workspace_open_never_answers_success_and_then_loses_the_grant() {
    let home = tempfile::TempDir::new().expect("tempdir");
    let a = home.path().join("a.rvwork");
    let b = home.path().join("b.rvwork");
    let dir = tempfile::TempDir::new().expect("tempdir");
    file_with_grants(&b, &[]).await;
    let workspace = Workspace::new();
    workspace.save_as(&a).await.expect("save as creates");

    // Start the grant and wait for its root to reach memory, then run the
    // open as far as the switch guard allows before the grant resumes: to
    // completion when nothing holds the guard, not at all when the grant
    // does. A grant that straddles the open has its root wiped from memory
    // by the open and then mirrored into the file the open installed.
    let mut grant = pin!(workspace.grant_and_persist(dir.path()));
    let mut open = pin!(workspace.open_file(&b));
    assert!(
        poll_once(grant.as_mut()).await.is_pending(),
        "the grant resolves its path on the blocking pool"
    );
    // A grant that fails on the blocking pool never inserts; polling it
    // once at the deadline surfaces its error instead of spinning.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while workspace.granted_roots().is_empty() {
        if tokio::time::Instant::now() >= deadline {
            let outcome = poll_once(grant.as_mut()).await;
            panic!("the grant never reached memory: {outcome:?}");
        }
        tokio::task::yield_now().await;
    }
    let open_ran_first = workspace.switches.try_lock().is_ok();
    let granted = if open_ran_first {
        open.as_mut().await.expect("b opens");
        grant.await
    } else {
        let granted = grant.await;
        open.await.expect("b opens");
        granted
    };
    let root = granted.expect("the grant succeeds");

    let in_memory = workspace.granted_roots().contains(&root);
    workspace.close_backing().await;
    let in_a = file_grants(&a).await.contains(&root);
    let in_b = file_grants(&b).await.contains(&root);
    if open_ran_first {
        assert!(
            in_memory && in_b,
            "the grant answered success after b opened, but b holds it in memory: {in_memory}, on disk: {in_b}"
        );
    } else {
        assert!(
            in_a,
            "the grant answered success while a was open, but a's file does not hold it"
        );
    }
    assert_eq!(
        in_memory, in_b,
        "memory and b's file disagree about the grant"
    );
}

#[tokio::test]
async fn a_revoke_racing_a_workspace_open_leaves_memory_and_the_open_file_agreeing() {
    let home = tempfile::TempDir::new().expect("tempdir");
    let a = home.path().join("a.rvwork");
    let b = home.path().join("b.rvwork");
    let dir = tempfile::TempDir::new().expect("tempdir");
    file_with_grants(&b, &[dir.path()]).await;
    let workspace = Workspace::new();
    workspace.save_as(&a).await.expect("save as creates");
    let root = workspace
        .grant_and_persist(dir.path())
        .await
        .expect("the grant lands");

    // Drive the revoke until its root leaves memory, then run the open as
    // far as the switch guard allows before the revoke resumes: to
    // completion when nothing holds the guard, not at all when the revoke
    // does. A revoke that straddles the open has its removal undone by
    // the grants the open loads and then mirrored into the file the open
    // installed. The mirror waits on the file actor, a task on this
    // runtime, so the revoke cannot finish inside one poll.
    let mut revoke = pin!(workspace.revoke_and_persist(&root));
    let mut open = pin!(workspace.open_file(&b));
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while workspace.granted_roots().contains(&root) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the revoke never removed its root from memory"
        );
        if let Poll::Ready(outcome) = poll_once(revoke.as_mut()).await {
            panic!("the revoke answered before mirroring its removal: {outcome:?}");
        }
        tokio::task::yield_now().await;
    }
    let open_ran_first = workspace.switches.try_lock().is_ok();
    if open_ran_first {
        open.as_mut().await.expect("b opens");
        revoke.await.expect("the revoke succeeds");
    } else {
        revoke.await.expect("the revoke succeeds");
        open.await.expect("b opens");
    }

    let in_memory = workspace.granted_roots().contains(&root);
    workspace.close_backing().await;
    let in_a = file_grants(&a).await.contains(&root);
    let in_b = file_grants(&b).await.contains(&root);
    if open_ran_first {
        assert!(
            !in_memory && !in_b,
            "the revoke answered success after b opened, but b still holds the root in memory: {in_memory}, on disk: {in_b}"
        );
    } else {
        assert!(
            !in_a,
            "the revoke answered success while a was open, but a's file still holds the root"
        );
    }
    assert_eq!(
        in_memory, in_b,
        "memory and b's file disagree about the root"
    );
}

#[derive(Clone, Copy)]
enum PostCloseOp {
    Grant,
    Revoke,
    Open,
    SaveAs,
    Duplicate,
}

const POST_CLOSE_OPS: &[(&str, PostCloseOp)] = &[
    ("grant", PostCloseOp::Grant),
    ("revoke", PostCloseOp::Revoke),
    ("open", PostCloseOp::Open),
    ("save_as", PostCloseOp::SaveAs),
    ("duplicate", PostCloseOp::Duplicate),
];

#[tokio::test]
async fn operations_after_close_backing_are_refused_and_leave_memory_and_disk_unchanged() {
    let home = tempfile::TempDir::new().expect("tempdir");
    let a = home.path().join("a.rvwork");
    let b = home.path().join("b.rvwork");
    let c = home.path().join("c.rvwork");
    let d = home.path().join("d.rvwork");
    let kept = tempfile::TempDir::new().expect("tempdir");
    let extra = tempfile::TempDir::new().expect("tempdir");
    file_with_grants(&b, &[]).await;

    let workspace = Workspace::new();
    workspace.save_as(&a).await.expect("save as creates");
    let kept_root = workspace
        .grant_and_persist(kept.path())
        .await
        .expect("the grant lands");
    workspace.close_backing().await;

    for &(label, op) in POST_CLOSE_OPS {
        let outcome = match op {
            PostCloseOp::Grant => workspace.grant_and_persist(extra.path()).await.map(|_| ()),
            PostCloseOp::Revoke => workspace.revoke_and_persist(&kept_root).await.map(|_| ()),
            PostCloseOp::Open => workspace.open_file(&b).await,
            PostCloseOp::SaveAs => workspace.save_as(&c).await,
            PostCloseOp::Duplicate => workspace.duplicate(&d).await,
        };
        assert!(
            matches!(outcome, Err(WorkspaceError::WorkspaceFileFailed { .. })),
            "{label}: expected WorkspaceFileFailed after close_backing, got {outcome:?}"
        );
        assert_eq!(
            workspace.granted_roots(),
            vec![kept_root.clone()],
            "{label}: in-memory grants stand"
        );
        assert_eq!(
            workspace.current().await.path,
            None,
            "{label}: no backing installed after close"
        );
        assert_eq!(
            file_grants(&a).await,
            vec![kept_root.clone()],
            "{label}: closed file on disk stands"
        );
        assert!(!c.exists(), "{label}: save_as created no file");
        assert!(!d.exists(), "{label}: duplicate created no file");
        assert!(!wal_of(&b).exists(), "{label}: open left no wal beside b");
    }
}

#[tokio::test]
async fn a_revoke_by_the_stored_key_lands_after_the_folder_becomes_a_link_elsewhere() {
    let home = tempfile::TempDir::new().expect("tempdir");
    let folder = home.path().join("granted");
    let elsewhere = home.path().join("elsewhere");
    fs::create_dir(&folder).expect("create the granted folder");
    fs::create_dir(&elsewhere).expect("create the link target");
    let workspace = Workspace::new();
    let root = workspace.grant(&folder).expect("grant the folder");

    fs::remove_dir(&folder).expect("remove the granted folder");
    if !jail::require_link(
        jail::link_dir(&elsewhere, &folder),
        "directory link creation failed",
    ) {
        return;
    }

    // The stored key now canonicalizes to the link's target, which is not
    // granted; only the literal key names the grant the listing shows.
    let revoked = workspace
        .revoke_and_persist(&root)
        .await
        .expect("the stored key revokes its grant");
    assert_eq!(revoked, root);
    assert_eq!(workspace.granted_roots(), Vec::<PathBuf>::new());
}

#[tokio::test]
async fn close_backing_waits_for_an_in_flight_open() {
    let home = tempfile::TempDir::new().expect("tempdir");
    let a = home.path().join("a.rvwork");
    let b = home.path().join("b.rvwork");
    file_with_grants(&a, &[]).await;
    file_with_grants(&b, &[]).await;

    // Queue the open and then the close behind a held guard, so the open
    // is provably in flight when the close is issued; releasing hands
    // the guard over in arrival order. The open must complete first and
    // the close must then take `b`, leaving the workspace ephemeral with
    // no sidecar beside either file. A close that did not wait would
    // take `a`, and the open would then install `b` for nobody to close.
    let workspace = Workspace::new();
    workspace.open_file(&a).await.expect("a opens");
    let held = workspace.switches.lock().await;
    let opener = workspace.clone();
    let target = b.clone();
    let open = tokio::spawn(async move { opener.open_file(&target).await });
    tokio::task::yield_now().await;
    let closer = workspace.clone();
    let close = tokio::spawn(async move { closer.close_backing().await });
    tokio::task::yield_now().await;
    drop(held);

    open.await
        .expect("the open task completes")
        .expect("the open queued ahead of the close completes");
    close.await.expect("the close task completes");

    assert_eq!(
        workspace.current().await.path,
        None,
        "a backing outlived the shutdown close"
    );
    assert!(
        !wal_of(&b).exists(),
        "b's wal sidecar remains after the shutdown close"
    );
    assert!(!wal_of(&a).exists(), "a's wal sidecar remains");
}
