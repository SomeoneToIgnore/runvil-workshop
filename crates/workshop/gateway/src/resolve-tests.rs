//! Gateway resolution tests: discovery file versus explicit config, stale files, and probe failures.

use super::*;
use crate::discovery::GatewayDiscoveryFile;
use crate::test_support::StatusRecorder;

fn explicit_config() -> GatewayConfig {
    GatewayConfig {
        base_url: "http://gateway.lan:9999".to_owned(),
        api_key: "config-key".to_owned(),
    }
}

fn empty_config() -> GatewayConfig {
    GatewayConfig {
        base_url: String::new(),
        api_key: String::new(),
    }
}

fn probe_read_failure(run_dir: &Path) -> Result<Resolution, SidecarError> {
    std::fs::create_dir(run_dir.join("gateway.json")).expect("plant unreadable directory");
    crate::discovery::resolve(run_dir)
}

#[test]
fn a_live_gateway_discovery_file_wins_over_explicit_config() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let gateway = crate::test_gateway::ValidatedGateway::spawn("file-key");
    let port = gateway.port();
    gateway
        .gateway_discovery_file("file-key", 1_757_000_000, "2026-09-03T12:00:00Z")
        .write_to(dir.path())
        .expect("write");

    let resolved = resolve_with(
        Some(dir.path()),
        &explicit_config(),
        crate::discovery::resolve,
    )
    .expect("a live file resolves");
    assert_eq!(resolved.source, GatewaySource::GatewayDiscoveryFile);
    assert_eq!(resolved.base_url(), format!("http://127.0.0.1:{port}"));
    assert_eq!(resolved.api_key(), "file-key");
    assert_eq!(
        resolved.identity().map(ValidatedConnection::port),
        Some(port)
    );
    assert_eq!(resolved.stale(), None);
}

#[test]
fn a_real_stale_file_is_cleaned_and_explicit_config_wins() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    GatewayDiscoveryFile {
        port: 1,
        api_key: "k".to_owned(),
        pid: std::process::id(),
        epoch: 1_757_000_000,
        version: "0.2.0".to_owned(),
        started_at: "2026-09-03T12:00:00Z".to_owned(),
    }
    .write_to(dir.path())
    .expect("write");

    let resolved = resolve_with(
        Some(dir.path()),
        &explicit_config(),
        crate::discovery::resolve,
    )
    .expect("explicit config is the fallback");
    assert_eq!(resolved.source, GatewaySource::Config);
    assert_eq!(resolved.base_url(), "http://gateway.lan:9999");
    assert_eq!(resolved.api_key(), "config-key");
    assert_eq!(resolved.stale(), Some(StaleReason::ImageMismatch));
    assert!(!crate::discovery::gateway_discovery_file_path(dir.path()).exists());
}

#[test]
fn fallback_and_error_resolution_cover_all_stale_absent_io_and_no_run_dir_cases() {
    use StaleReason as S;

    type ProbeFn = fn(&Path) -> Result<Resolution, SidecarError>;
    type Case = (
        &'static str,
        bool,
        ProbeFn,
        Option<StaleReason>,
        Option<&'static str>,
    );
    const CASES: &[Case] = &[
        ("absent file", true, |_| Ok(Resolution::Absent), None, None),
        ("no run_dir", false, crate::discovery::resolve, None, None),
        ("probe I/O error", true, probe_read_failure, None, None),
        (
            "stale invalid",
            true,
            |_| Ok(Resolution::Stale(S::Invalid)),
            Some(S::Invalid),
            Some("not valid"),
        ),
        (
            "stale dead pid",
            true,
            |_| Ok(Resolution::Stale(S::ProcessDead)),
            Some(S::ProcessDead),
            Some("process is dead"),
        ),
        (
            "stale image",
            true,
            |_| Ok(Resolution::Stale(S::ImageMismatch)),
            Some(S::ImageMismatch),
            Some("another program"),
        ),
        (
            "stale health",
            true,
            |_| Ok(Resolution::Stale(S::HealthFailed)),
            Some(S::HealthFailed),
            Some("does not answer"),
        ),
        (
            "stale key",
            true,
            |_| Ok(Resolution::Stale(S::KeyRejected)),
            Some(S::KeyRejected),
            Some("key was rejected"),
        ),
    ];

    for &(label, with_run_dir, probe, expected_stale, expected_clause) in CASES {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let resolved = resolve_with(
            with_run_dir.then_some(dir.path()),
            &explicit_config(),
            probe,
        )
        .unwrap_or_else(|error| panic!("{label}: config fallback failed: {error}"));
        assert_eq!(resolved.source, GatewaySource::Config, "{label}");
        assert_eq!(resolved.base_url(), "http://gateway.lan:9999", "{label}");
        assert_eq!(resolved.api_key(), "config-key", "{label}");
        assert_eq!(resolved.stale(), expected_stale, "{label}");

        let dir = tempfile::TempDir::new().expect("tempdir");
        let error = resolve_with(with_run_dir.then_some(dir.path()), &empty_config(), probe)
            .expect_err("no explicit config remains");
        assert_eq!(error.stale(), expected_stale, "{label}");
        let message = error.to_string();
        assert!(
            message.contains("no gateway configured or running"),
            "{label}: {message}"
        );
        if let Some(clause) = expected_clause {
            assert!(
                message.contains(clause),
                "{label}: missing `{clause}` in `{message}`"
            );
        }
    }

    let dir = tempfile::TempDir::new().expect("tempdir");
    let default_cfg = GatewayConfig {
        base_url: "http://127.0.0.1:8081".to_owned(),
        api_key: "config-key".to_owned(),
    };
    let resolved = resolve_with(Some(dir.path()), &default_cfg, |_| Ok(Resolution::Absent))
        .expect("explicitly configured default URL resolves");
    assert_eq!(resolved.source, GatewaySource::Config);
    assert_eq!(resolved.base_url(), "http://127.0.0.1:8081");
    assert_eq!(resolved.api_key(), "config-key");
}

#[test]
fn report_announces_source_and_optional_stale_reason() {
    let mut recorder = StatusRecorder::new();

    let with_stale = ResolvedGateway {
        base_url: "http://127.0.0.1:4000".to_owned(),
        api_key: "k".to_owned(),
        identity: None,
        source: GatewaySource::Config,
        stale: Some(StaleReason::KeyRejected),
    };
    report(&with_stale, &recorder.push);

    let stale_frame = recorder.try_recv().expect("stale note reported");
    assert_eq!(stale_frame.label, "Stale gateway discovery file");
    assert!(stale_frame.description.contains("key was rejected"));
    let connecting = recorder.try_recv().expect("winning source reported");
    assert_eq!(connecting.label, "Connecting to gateway");
    assert!(
        connecting.description.contains("http://127.0.0.1:4000")
            && connecting.description.contains("workshop.toml")
    );

    let discovery_win = ResolvedGateway {
        base_url: "http://127.0.0.1:4001".to_owned(),
        api_key: "k".to_owned(),
        identity: None,
        source: GatewaySource::GatewayDiscoveryFile,
        stale: None,
    };
    report(&discovery_win, &recorder.push);

    let connecting = recorder.try_recv().expect("connecting frame reported");
    assert_eq!(connecting.label, "Connecting to gateway");
    assert!(
        connecting.description.contains("http://127.0.0.1:4001")
            && connecting.description.contains("gateway discovery file")
    );
    assert!(recorder.try_recv().is_err(), "no stale frame emitted");
}

#[test]
fn debug_redacts_the_api_key() {
    let resolved = ResolvedGateway {
        base_url: "http://127.0.0.1:4000".to_owned(),
        api_key: "secret-key".to_owned(),
        identity: None,
        source: GatewaySource::Config,
        stale: None,
    };
    assert!(!format!("{resolved:?}").contains("secret-key"));
}
