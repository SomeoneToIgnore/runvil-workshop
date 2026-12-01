//! Unit tests for stale detection and stale-file cleanup.

use std::io::{Read, Write as _};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use super::*;
use crate::paths::gateway_discovery_file_path;
use crate::test_support::{
    dead_pid, fixture_gateway, live_file, own_image_name, spawn_tcp_fixture,
};

enum Fixture {
    DeadPid,
    ForeignImage,
    SilentHealth,
    RejectedKey,
    ZeroEpoch,
    BlankStartedAt,
    Raw(&'static [u8]),
}

const ZERO_PORT_JSON: &[u8] =
    br#"{"port":0,"api_key":"k","pid":1,"epoch":1,"version":"0.2.0","started_at":"2026-09-03T12:00:00Z"}"#;
const EMPTY_KEY_JSON: &[u8] =
    br#"{"port":8081,"api_key":"","pid":1,"epoch":1,"version":"0.2.0","started_at":"2026-09-03T12:00:00Z"}"#;

#[test]
fn stale_and_invalid_files_are_classified_and_deleted() {
    use Fixture as F;
    use StaleReason as S;

    const CASES: &[(&str, Fixture, bool, StaleReason)] = &[
        ("dead pid", F::DeadPid, false, S::ProcessDead),
        ("foreign image", F::ForeignImage, false, S::ImageMismatch),
        ("silent health", F::SilentHealth, true, S::HealthFailed),
        ("rejected key", F::RejectedKey, true, S::KeyRejected),
        ("zero epoch", F::ZeroEpoch, true, S::BootIdentityInvalid),
        (
            "blank started_at",
            F::BlankStartedAt,
            true,
            S::BootIdentityInvalid,
        ),
        ("corrupt json", F::Raw(b"not json"), true, S::Invalid),
        ("zero port json", F::Raw(ZERO_PORT_JSON), true, S::Invalid),
        ("empty key json", F::Raw(EMPTY_KEY_JSON), true, S::Invalid),
    ];

    let image = own_image_name();
    let absent_dir = tempfile::TempDir::new().expect("tempdir");
    assert_eq!(
        resolve_named(absent_dir.path(), &image).expect("resolve absent"),
        Resolution::Absent,
        "absent discovery file"
    );

    for &(label, ref fixture, use_own_image, expected) in CASES {
        let dir = tempfile::TempDir::new().expect("tempdir");
        match fixture {
            F::DeadPid => GatewayDiscoveryFile {
                pid: dead_pid(),
                ..live_file(1, "key")
            }
            .write_to(dir.path())
            .expect("write"),
            F::ForeignImage | F::SilentHealth => {
                live_file(1, "key").write_to(dir.path()).expect("write");
            }
            F::RejectedKey => {
                live_file(fixture_gateway("right"), "wrong")
                    .write_to(dir.path())
                    .expect("write");
            }
            F::ZeroEpoch => GatewayDiscoveryFile {
                epoch: 0,
                ..live_file(1, "key")
            }
            .write_to(dir.path())
            .expect("write"),
            F::BlankStartedAt => GatewayDiscoveryFile {
                started_at: "   ".to_owned(),
                ..live_file(1, "key")
            }
            .write_to(dir.path())
            .expect("write"),
            F::Raw(bytes) => {
                fs::write(gateway_discovery_file_path(dir.path()), bytes).expect("write raw");
            }
        }

        let resolution = if use_own_image {
            resolve_named(dir.path(), &image)
        } else {
            resolve(dir.path())
        }
        .unwrap_or_else(|error| panic!("{label}: resolve failed: {error}"));

        assert_eq!(resolution, Resolution::Stale(expected), "{label}");
        assert!(
            !gateway_discovery_file_path(dir.path()).exists(),
            "{label}: stale file was deleted"
        );
    }
}

#[test]
fn a_transiently_silent_health_endpoint_is_not_stale() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let port = spawn_tcp_fixture(|listener| {
        let mut first = true;
        while let Ok((mut stream, _)) = listener.accept() {
            if std::mem::take(&mut first) {
                drop(stream);
                continue;
            }
            for _ in 0..2 {
                let mut buffer = [0_u8; 1024];
                if stream.read(&mut buffer).is_err()
                    || stream
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}")
                        .is_err()
                {
                    break;
                }
            }
        }
    })
    .port();
    let file = live_file(port, "key");
    file.write_to(dir.path()).expect("write");

    assert_eq!(
        resolve_named(dir.path(), &own_image_name()).expect("resolve"),
        Resolution::Attach(file)
    );
    assert!(gateway_discovery_file_path(dir.path()).exists());
}

#[test]
fn a_fully_live_file_attaches() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let file = live_file(fixture_gateway("right"), "right");
    file.write_to(dir.path()).expect("write");

    assert_eq!(
        resolve_named(dir.path(), &own_image_name()).expect("resolve"),
        Resolution::Attach(file)
    );
    assert!(gateway_discovery_file_path(dir.path()).exists());
}

#[test]
fn cancellation_during_resolve_leaves_the_gateway_discovery_file_untouched() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    live_file(1, "key").write_to(dir.path()).expect("write");
    let cancellation = crate::CancellationToken::new();
    let worker_cancellation = cancellation.clone();
    let run_dir = dir.path().to_owned();
    let image_name = own_image_name();
    let (entered, blocked) = mpsc::channel();
    let worker = std::thread::spawn(move || {
        resolve_named_cancellable_with(
            &run_dir,
            &image_name,
            &worker_cancellation,
            |_, _, cancellation| {
                entered.send(()).expect("announce blocked resolve");
                let _ = cancellation.wait_timeout(Duration::from_secs(30));
                Err(crate::ValidationError::Canceled)
            },
        )
    });
    blocked
        .recv_timeout(Duration::from_secs(1))
        .expect("blocked");

    let started = Instant::now();
    cancellation.cancel();
    let result = worker.join().expect("worker joins");

    assert!(started.elapsed() < Duration::from_millis(250));
    assert!(matches!(result, Err(SidecarError::Canceled)));
    assert!(gateway_discovery_file_path(dir.path()).exists());
}

#[test]
fn cancellation_immediately_before_removal_preserves_the_file() {
    const CASES: &[(&str, Option<StaleReason>)] = &[
        ("invalid json", None),
        ("failed validation health", Some(StaleReason::HealthFailed)),
        ("failed validation key", Some(StaleReason::KeyRejected)),
    ];

    for &(label, stale_reason) in CASES {
        let dir = tempfile::TempDir::new().expect("tempdir");
        if stale_reason.is_none() {
            fs::write(gateway_discovery_file_path(dir.path()), b"not json").expect("write raw");
        } else {
            live_file(1, "key").write_to(dir.path()).expect("write");
        }
        let cancellation = crate::CancellationToken::new();
        let worker_cancellation = cancellation.clone();
        let run_dir = dir.path().to_owned();
        let (entered, blocked) = mpsc::channel();
        let (release, released) = mpsc::channel();
        let removals = Arc::new(AtomicUsize::new(0));
        let worker_removals = Arc::clone(&removals);
        let worker = std::thread::spawn(move || {
            resolve_named_cancellable_with_effects(
                &run_dir,
                "unused",
                &worker_cancellation,
                |_, _, _| match stale_reason {
                    Some(reason) => Err(ValidationError::Stale(reason)),
                    None => panic!("{label}: invalid file never reaches validation"),
                },
                || {
                    entered.send(()).expect("announce removal boundary");
                    released.recv().expect("release removal boundary");
                },
                |run_dir| {
                    worker_removals.fetch_add(1, Ordering::SeqCst);
                    remove_stale(run_dir)
                },
            )
        });
        blocked
            .recv_timeout(Duration::from_secs(1))
            .unwrap_or_else(|error| panic!("{label}: did not pause before removal: {error}"));

        cancellation.cancel();
        release.send(()).expect("release removal boundary");
        let result = worker.join().expect("resolve worker joins");

        assert!(matches!(result, Err(SidecarError::Canceled)), "{label}");
        assert_eq!(removals.load(Ordering::SeqCst), 0, "{label}");
        assert!(gateway_discovery_file_path(dir.path()).exists(), "{label}");
    }
}

#[test]
fn is_running_classifies_files_without_deleting_them() {
    enum Case {
        Absent,
        Corrupt,
        DeadPid,
        WrongKey,
        Live,
    }
    const CASES: &[(&str, Case, bool, bool)] = &[
        ("absent", Case::Absent, false, false),
        ("corrupt json", Case::Corrupt, false, true),
        ("dead pid", Case::DeadPid, false, true),
        ("wrong key", Case::WrongKey, false, true),
        ("live gateway", Case::Live, true, true),
    ];

    let image = own_image_name();
    for &(label, ref kind, expected_running, expect_file_exists) in CASES {
        let dir = tempfile::TempDir::new().expect("tempdir");
        match kind {
            Case::Absent => {}
            Case::Corrupt => {
                fs::write(gateway_discovery_file_path(dir.path()), b"not json").expect("write");
            }
            Case::DeadPid => GatewayDiscoveryFile {
                pid: dead_pid(),
                ..live_file(1, "key")
            }
            .write_to(dir.path())
            .expect("write"),
            Case::WrongKey => {
                live_file(fixture_gateway("right"), "wrong")
                    .write_to(dir.path())
                    .expect("write");
            }
            Case::Live => {
                live_file(fixture_gateway("right"), "right")
                    .write_to(dir.path())
                    .expect("write");
            }
        }

        assert_eq!(
            is_running_named(dir.path(), &image),
            expected_running,
            "{label}"
        );
        assert_eq!(
            gateway_discovery_file_path(dir.path()).exists(),
            expect_file_exists,
            "{label}: is_running never deletes files"
        );
    }
}
