//! Unit tests for building a validated Gateway connection.

use std::io::Read;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};

use super::*;
use crate::GatewayDiscoveryFile;
use crate::test_support::{
    dead_pid, fixture_gateway, live_file, own_image_name, spawn_tcp_fixture,
};

#[derive(Clone, Copy)]
enum Rejection {
    WrongImage,
    DeadPid,
    ZeroEpoch,
    EmptyStartedAt,
    BlankStartedAt,
    ZeroPort,
    EmptyApiKey,
    NewlineApiKey,
    ZeroPid,
    SilentHealth,
    RejectedBearer,
}

#[test]
fn invalid_and_stale_inputs_cannot_create_a_capability() {
    use Rejection as R;
    use StaleReason as S;

    const CASES: &[(&str, Rejection, StaleReason)] = &[
        ("wrong image", R::WrongImage, S::ImageMismatch),
        ("dead pid", R::DeadPid, S::ProcessDead),
        ("zero epoch", R::ZeroEpoch, S::BootIdentityInvalid),
        (
            "empty started_at",
            R::EmptyStartedAt,
            S::BootIdentityInvalid,
        ),
        (
            "blank started_at",
            R::BlankStartedAt,
            S::BootIdentityInvalid,
        ),
        ("zero port", R::ZeroPort, S::Invalid),
        ("empty api_key", R::EmptyApiKey, S::Invalid),
        ("newline api_key", R::NewlineApiKey, S::Invalid),
        ("zero pid", R::ZeroPid, S::Invalid),
        ("silent health", R::SilentHealth, S::HealthFailed),
        ("rejected bearer", R::RejectedBearer, S::KeyRejected),
    ];

    let own_image = own_image_name();
    for &(label, fixture, expected) in CASES {
        let mut file = live_file(1, "key");
        let mut image = own_image.as_str();
        match fixture {
            R::WrongImage => image = "not-the-test-binary",
            R::DeadPid => file.pid = dead_pid(),
            R::ZeroEpoch => file.epoch = 0,
            R::EmptyStartedAt => file.started_at.clear(),
            R::BlankStartedAt => file.started_at = " \t ".to_owned(),
            R::ZeroPort => file.port = 0,
            R::EmptyApiKey => file.api_key.clear(),
            R::NewlineApiKey => file.api_key = "bad\nkey".to_owned(),
            R::ZeroPid => file.pid = 0,
            R::SilentHealth => {}
            R::RejectedBearer => {
                file.port = fixture_gateway("accepted");
                file.api_key = "rejected".to_owned();
            }
        }
        assert_eq!(
            ValidatedConnection::validate_named(file, image),
            Err(expected),
            "{label}"
        );
    }
}

#[test]
fn an_absolute_validation_deadline_bounds_a_slow_owner() {
    let port = spawn_tcp_fixture(|listener| {
        let (mut stream, _) = listener.accept().expect("accept validation");
        let mut request = [0_u8; 1024];
        let _ = stream.read(&mut request);
        std::thread::sleep(Duration::from_secs(1));
    })
    .port();
    let started = Instant::now();

    let result = ValidatedConnection::validate_named_before(
        live_file(port, "key"),
        &own_image_name(),
        started + Duration::from_millis(100),
    );
    assert_eq!(result, Err(StaleReason::HealthFailed));
    assert!(started.elapsed() < Duration::from_millis(500));
}

#[test]
fn a_new_boot_with_the_same_port_and_key_creates_a_distinct_capability() {
    let port = fixture_gateway("stable-key");
    let original =
        ValidatedConnection::validate_named(live_file(port, "stable-key"), &own_image_name())
            .expect("original validates");
    let replacement = ValidatedConnection::validate_named(
        GatewayDiscoveryFile {
            epoch: original.epoch() + 1,
            started_at: "2026-05-05T12:00:01Z".to_owned(),
            ..live_file(port, "stable-key")
        },
        &own_image_name(),
    )
    .expect("replacement validates");

    assert_eq!(replacement.port(), original.port());
    assert_eq!(replacement.api_key(), original.api_key());
    assert!(!replacement.same_boot(&original));
}

#[test]
fn debug_output_never_contains_the_bearer() {
    let secret = "capability-secret";
    let port = fixture_gateway(secret);
    let mut raw = live_file(port, secret);
    raw.version = format!("version-{secret}\r\n");
    raw.started_at = format!("started-{secret}\t");
    let validated = ValidatedConnection::validate_named(raw, &own_image_name()).expect("validates");

    let debug = format!("{validated:?}");
    assert!(!debug.contains(secret));
    assert!(!debug.contains(['\r', '\n', '\t']));
    assert!(debug.contains(&port.to_string()));
}

#[test]
fn a_process_boot_change_during_the_network_proof_is_rejected() {
    let image = PathBuf::from(own_image_name());
    let mut observations = [
        Some(ProcessIdentity::new(image.clone(), 41)),
        Some(ProcessIdentity::new(image, 42)),
    ]
    .into_iter();

    assert_eq!(
        validate_with(
            live_file(8081, "key"),
            &own_image_name(),
            |_| observations.next().flatten(),
            |_, _, _| ConnectionProbe::Accepted,
        ),
        Err(StaleReason::ProcessChanged),
        "a reused pid cannot complete a mixed proof"
    );
}

#[test]
fn cancellation_bounds_and_halts_validation_phases() {
    #[derive(Clone, Copy)]
    enum Phase {
        BeforeStart,
        FirstIdentityProbe,
        NetworkProbe,
    }
    const CASES: &[(&str, Phase, usize)] = &[
        ("pre-canceled token", Phase::BeforeStart, 0),
        ("inside first identity probe", Phase::FirstIdentityProbe, 0),
        ("during network probe", Phase::NetworkProbe, 1),
    ];

    for &(label, phase, expected_observations) in CASES {
        let cancellation = crate::CancellationToken::new();
        let worker_cancellation = cancellation.clone();
        let image_name = own_image_name();
        let identity = ProcessIdentity::new(PathBuf::from(&image_name), 41);
        let observations = Arc::new(AtomicUsize::new(0));
        let worker_observations = Arc::clone(&observations);
        let (entered, blocked) = mpsc::channel();
        if matches!(phase, Phase::BeforeStart) {
            cancellation.cancel();
        }

        let worker = std::thread::spawn(move || {
            validate_cancellable_with(
                live_file(8081, "key"),
                &image_name,
                &worker_cancellation,
                |_| match phase {
                    Phase::FirstIdentityProbe => {
                        entered.send(()).expect("announce identity probe");
                        if !worker_cancellation.wait_timeout(Duration::from_secs(30)) {
                            worker_observations.fetch_add(1, Ordering::SeqCst);
                        }
                        Some(identity.clone())
                    }
                    Phase::BeforeStart | Phase::NetworkProbe => {
                        worker_observations.fetch_add(1, Ordering::SeqCst);
                        Some(identity.clone())
                    }
                },
                |_, _, _, cancellation| {
                    if matches!(phase, Phase::NetworkProbe) {
                        entered.send(()).expect("announce network probe");
                        let _ = cancellation.wait_timeout(Duration::from_secs(30));
                    }
                    ConnectionProbe::Accepted
                },
            )
        });

        let started = if matches!(phase, Phase::BeforeStart) {
            Instant::now()
        } else {
            blocked
                .recv_timeout(Duration::from_secs(1))
                .unwrap_or_else(|error| panic!("{label}: did not block: {error}"));
            let started = Instant::now();
            cancellation.cancel();
            started
        };
        let result = worker.join().expect("worker joins");

        assert!(started.elapsed() < Duration::from_millis(250), "{label}");
        assert!(matches!(result, Err(ValidationError::Canceled)), "{label}");
        assert_eq!(
            observations.load(Ordering::SeqCst),
            expected_observations,
            "{label}"
        );
    }
}

#[test]
fn forged_file_identity_cannot_alias_a_reused_process() {
    let raw = live_file(8081, "key");
    let image = PathBuf::from(own_image_name());
    let first_id = ProcessIdentity::new(image.clone(), 41);
    let second_id = ProcessIdentity::new(image, 42);
    let first = validate_with(
        raw.clone(),
        &own_image_name(),
        |_| Some(first_id.clone()),
        |_, _, _| ConnectionProbe::Accepted,
    )
    .expect("first proof validates");
    let second = validate_with(
        raw,
        &own_image_name(),
        |_| Some(second_id.clone()),
        |_, _, _| ConnectionProbe::Accepted,
    )
    .expect("replacement proof validates");

    assert!(!first.same_boot(&second));
}

#[test]
fn validation_errors_never_contain_the_bearer_or_metadata() {
    let secret = "capability-secret";
    let mut raw = live_file(8081, secret);
    raw.version = format!("version-{secret}\r\n");
    raw.started_at = format!("started-{secret}\t");
    let identity = ProcessIdentity::new(PathBuf::from(own_image_name()), 41);
    let error = validate_with(
        raw,
        &own_image_name(),
        |_| Some(identity.clone()),
        |_, _, _| ConnectionProbe::KeyRejected,
    )
    .expect_err("the bearer is rejected");

    for rendered in [format!("{error:?}"), format!("{error}")] {
        assert!(!rendered.contains(secret));
        assert!(!rendered.contains(['\r', '\n', '\t']));
    }
}
