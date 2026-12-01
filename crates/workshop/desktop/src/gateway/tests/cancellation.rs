//! Exit cancellation of a supervisor blocked inside each recovery phase.

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use workshop_server_api::discovery::{CancellationToken, HealthError, LaunchDecision, Resolution};

use super::{TestIdentity, live_file, test_identity};
use crate::gateway::{
    GatewaySupervisor, SupervisionProbe, SupervisorShutdown, SystemClock, WaitClock,
    launch_and_attach_cancellable_with, run_supervision, wait_for_launched_file_cancellable_with,
};

const BLOCK_TIMEOUT: Duration = Duration::from_secs(30);
const ENTER_TIMEOUT: Duration = Duration::from_secs(1);

type PhaseRun = fn(&'static str, CancellationToken, mpsc::Sender<()>, Arc<AtomicUsize>);

struct BlockingClock {
    label: &'static str,
    entered: mpsc::Sender<()>,
}

impl WaitClock for BlockingClock {
    fn now(&self) -> Instant {
        Instant::now()
    }

    fn pause(&self, _delay: Duration, cancellation: &CancellationToken) -> bool {
        signal_and_wait(self.label, &self.entered, cancellation)
    }
}

fn signal_and_wait(
    label: &str,
    entered: &mpsc::Sender<()>,
    cancellation: &CancellationToken,
) -> bool {
    entered
        .send(())
        .unwrap_or_else(|e| panic!("{label}: announce blocked phase: {e}"));
    cancellation.wait_timeout(BLOCK_TIMEOUT)
}

fn stable_identity() -> TestIdentity {
    test_identity(live_file(54_375, "stable-key"))
}

fn assert_canceled_phase(label: &'static str, expected_count: usize, run: PhaseRun) {
    let (entered, blocked) = mpsc::channel();
    let count = Arc::new(AtomicUsize::new(0));
    let worker_count = Arc::clone(&count);
    let finished = Arc::new(AtomicBool::new(false));
    let worker_finished = Arc::clone(&finished);
    let supervisor = GatewaySupervisor::spawn(move |cancellation| {
        run(label, cancellation, entered, worker_count);
        worker_finished.store(true, Ordering::SeqCst);
    })
    .unwrap_or_else(|e| panic!("{label}: spawn supervisor: {e}"));
    blocked
        .recv_timeout(ENTER_TIMEOUT)
        .unwrap_or_else(|e| panic!("{label}: phase did not block in time: {e}"));

    assert_eq!(supervisor.shutdown(), SupervisorShutdown::Joined, "{label}");
    assert!(finished.load(Ordering::SeqCst), "{label}: worker exited");
    assert_eq!(count.load(Ordering::SeqCst), expected_count, "{label}");
}

const CANCELLATION_CASES: &[(&str, usize, PhaseRun)] = &[
    (
        "resolve before recovery",
        0,
        |label, cancel, entered, count| {
            run_supervision(
                stable_identity(),
                |_, c| {
                    signal_and_wait(label, &entered, c);
                    SupervisionProbe::Missing
                },
                |_| -> anyhow::Result<TestIdentity> {
                    count.fetch_add(1, Ordering::SeqCst);
                    anyhow::bail!("{label}: recovery started after cancel")
                },
                |_, _| Ok::<(), anyhow::Error>(()),
                |d, c| c.wait_timeout(d),
                &cancel,
            );
        },
    ),
    (
        "validation before publication",
        0,
        |label, cancel, entered, count| {
            run_supervision(
                stable_identity(),
                |cur, c| {
                    signal_and_wait(label, &entered, c);
                    SupervisionProbe::Replacement(cur.clone())
                },
                |_| -> anyhow::Result<TestIdentity> { panic!("{label}: unexpected recovery") },
                |_, _| {
                    count.fetch_add(1, Ordering::SeqCst);
                    Ok::<(), anyhow::Error>(())
                },
                |d, c| c.wait_timeout(d),
                &cancel,
            );
        },
    ),
    (
        "supervision wait before next probe",
        1,
        |label, cancel, entered, count| {
            run_supervision(
                stable_identity(),
                |cur, _| {
                    count.fetch_add(1, Ordering::SeqCst);
                    SupervisionProbe::Replacement(cur.clone())
                },
                |_| -> anyhow::Result<TestIdentity> {
                    panic!("{label}: healthy gateway recovered")
                },
                |_, _| Ok::<(), anyhow::Error>(()),
                |d, c| {
                    entered.send(()).unwrap_or_else(|e| panic!("{label}: {e}"));
                    c.wait_timeout(d)
                },
                &cancel,
            );
        },
    ),
    (
        "backoff wait after failed recovery",
        1,
        |label, cancel, entered, count| {
            run_supervision(
                stable_identity(),
                |_, _| SupervisionProbe::Missing,
                |_| -> anyhow::Result<TestIdentity> {
                    count.fetch_add(1, Ordering::SeqCst);
                    anyhow::bail!("injected failure")
                },
                |_, _| Ok::<(), anyhow::Error>(()),
                |d, c| {
                    entered.send(()).unwrap_or_else(|e| panic!("{label}: {e}"));
                    c.wait_timeout(d)
                },
                &cancel,
            );
        },
    ),
    (
        "health wait before resolve",
        0,
        |label, cancel, entered, count| {
            let run = tempfile::TempDir::new().expect("tempdir");
            live_file(54_375, "stable-key")
                .write_to(run.path())
                .expect("write");
            let res = wait_for_launched_file_cancellable_with(
                run.path(),
                BLOCK_TIMEOUT,
                &cancel,
                &SystemClock,
                |_, _, c| {
                    signal_and_wait(label, &entered, c);
                    Err(HealthError::Canceled)
                },
                |_, _| {
                    count.fetch_add(1, Ordering::SeqCst);
                    Ok(Resolution::Absent)
                },
                || None,
            );
            assert!(res.is_err(), "{label}: canceled wait rejected");
        },
    ),
    (
        "launch wait pause before next poll",
        0,
        |label, cancel, entered, count| {
            let run = tempfile::TempDir::new().expect("tempdir");
            let clock = BlockingClock { label, entered };
            let res = wait_for_launched_file_cancellable_with(
                run.path(),
                BLOCK_TIMEOUT,
                &cancel,
                &clock,
                |_, _, _| {
                    count.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                },
                |_, _| Ok(Resolution::Absent),
                || None,
            );
            assert!(res.is_err(), "{label}: canceled pause rejected");
        },
    ),
    (
        "launch race before spawn",
        0,
        |label, cancel, entered, count| {
            let run = tempfile::TempDir::new().expect("tempdir");
            let mut decision = Some(
                workshop_server_api::discovery::launch_or_attach(run.path(), ENTER_TIMEOUT)
                    .expect("launch decision"),
            );
            let res = launch_and_attach_cancellable_with(
                run.path(),
                Path::new("unused-gateway"),
                &cancel,
                |_, _, c| {
                    signal_and_wait(label, &entered, c);
                    Ok(decision.take().expect("decision"))
                },
                |_, _| {
                    count.fetch_add(1, Ordering::SeqCst);
                    Ok(42)
                },
                |_, _, _| anyhow::bail!("{label}: unexpected health wait"),
            );
            assert!(res.is_err(), "{label}: canceled launch race rejected");
        },
    ),
    (
        "launch race attach before return",
        0,
        |label, cancel, entered, count| {
            let run = tempfile::TempDir::new().expect("tempdir");
            let res = launch_and_attach_cancellable_with(
                run.path(),
                Path::new("unused-gateway"),
                &cancel,
                |_, _, c| {
                    signal_and_wait(label, &entered, c);
                    Ok(LaunchDecision::Attach(live_file(54_375, "stable-key")))
                },
                |_, _| {
                    count.fetch_add(1, Ordering::SeqCst);
                    Ok(42)
                },
                |_, _, _| anyhow::bail!("{label}: unexpected health wait"),
            );
            assert!(res.is_err(), "{label}: canceled attach rejected");
        },
    ),
    (
        "process launch effect gate",
        0,
        |label, cancel, entered, count| {
            let run = tempfile::TempDir::new().expect("tempdir");
            let mut decision = Some(
                workshop_server_api::discovery::launch_or_attach(run.path(), ENTER_TIMEOUT)
                    .expect("launch decision"),
            );
            let res = launch_and_attach_cancellable_with(
                run.path(),
                Path::new("unused-gateway"),
                &cancel,
                |_, _, _| Ok(decision.take().expect("decision")),
                |_, c| {
                    if signal_and_wait(label, &entered, c) {
                        return Err(std::io::Error::from(std::io::ErrorKind::Interrupted));
                    }
                    count.fetch_add(1, Ordering::SeqCst);
                    Ok(42)
                },
                |_, _, _| anyhow::bail!("{label}: unexpected health wait"),
            );
            assert!(res.is_err(), "{label}: canceled launch rejected");
        },
    ),
    (
        "publication effect gate",
        0,
        |label, cancel, entered, count| {
            let res = cancel
                .run_if_active(|| {
                    if signal_and_wait(label, &entered, &cancel) {
                        anyhow::bail!("publication canceled");
                    }
                    count.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                })
                .ok_or_else(|| anyhow::anyhow!("publication canceled"))
                .and_then(|outcome| outcome);
            assert!(res.is_err(), "{label}: canceled publication rejected");
        },
    ),
];

#[test]
fn exit_joins_a_supervisor_blocked_in_any_recovery_phase() {
    for &(label, expected_count, run) in CANCELLATION_CASES {
        assert_canceled_phase(label, expected_count, run);
    }
}
