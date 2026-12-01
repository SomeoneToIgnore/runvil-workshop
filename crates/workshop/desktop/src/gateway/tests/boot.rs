//! Boot planning and one-shot launch coverage.

use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use workshop_server_api::discovery::GatewayDiscoveryFile;

use super::{
    GATEWAY_EXE_NAME, dead_pid, exe_dir, fixture_gateway, installed_in, live_file, owned_candidate,
    probe_own_image, probe_read_failure,
};
#[cfg(windows)]
use crate::gateway::spawn_detached_windows_with;
use crate::gateway::{
    GatewayPlan, RECOVERY_POLL_INTERVAL, SidecarIdentity, no_gateway_error,
    placeholder_gateway_error, plan_gateway, reconcile_publication, sibling_is_placeholder,
    spawn_detached,
};
use crate::test_support::{validated_gateway, workshop_server};

#[path = "boot-launch-wait.rs"]
mod launch_wait;

const FIXTURE_PHASE_TIMEOUT: Duration = Duration::from_secs(10);

/// The stub `tools/fetch-gateway-sidecar.mjs --stub` writes, which CI stages
/// so compile-only jobs need no Gateway release.
const STUB_TEXT: &str = "This is a placeholder staged by tools/fetch-gateway-sidecar.mjs --stub.\n\
     It stands in for the Gateway sidecar so compile-only jobs need no release.\n";

#[cfg(windows)]
type SpawnCase = (
    &'static str,
    &'static [Result<u32, i32>],
    Result<u32, i32>,
    &'static [u32],
);

#[cfg(windows)]
const WINDOWS_SPAWN_CASES: &[SpawnCase] = &[
    ("first succeeds", &[Ok(41)], Ok(41), &[0x0100_0208]),
    (
        "access denied retries",
        &[Err(5), Ok(42)],
        Ok(42),
        &[0x0100_0208, 0x0000_0208],
    ),
    (
        "retry access denied",
        &[Err(5), Err(5)],
        Err(5),
        &[0x0100_0208, 0x0000_0208],
    ),
    (
        "retry other error",
        &[Err(5), Err(2)],
        Err(2),
        &[0x0100_0208, 0x0000_0208],
    ),
    (
        "non-permission fails",
        &[Err(123)],
        Err(123),
        &[0x0100_0208],
    ),
];

#[cfg(windows)]
#[test]
fn windows_detached_spawn_flags_and_retry_cases() {
    for &(label, responses, expected, expected_attempts) in WINDOWS_SPAWN_CASES {
        let mut attempts = Vec::new();
        let outcome = spawn_detached_windows_with(|flags| {
            let index = attempts.len();
            attempts.push(flags);
            responses[index].map_err(std::io::Error::from_raw_os_error)
        });
        assert_eq!(attempts, expected_attempts, "{label}");
        match (outcome, expected) {
            (Ok(pid), Ok(want)) => assert_eq!(pid, want, "{label}"),
            (Err(err), Err(code)) => assert_eq!(err.raw_os_error(), Some(code), "{label}"),
            (actual, want) => panic!("{label}: expected {want:?}, got {actual:?}"),
        }
    }
}

fn self_exiting_program() -> PathBuf {
    if cfg!(windows) {
        std::env::var_os("ComSpec").map_or_else(|| PathBuf::from("cmd.exe"), PathBuf::from)
    } else {
        PathBuf::from("/bin/sh")
    }
}

#[test]
fn the_reaper_records_the_exit_status_of_a_detached_child() {
    let exit = Arc::new(OnceLock::new());
    spawn_detached(&self_exiting_program(), Arc::clone(&exit))
        .expect("spawn a child that exits by itself");

    let deadline = Instant::now() + FIXTURE_PHASE_TIMEOUT;
    while exit.get().is_none() {
        assert!(
            Instant::now() < deadline,
            "the reaper records the child's exit within {FIXTURE_PHASE_TIMEOUT:?}"
        );
        std::thread::sleep(RECOVERY_POLL_INTERVAL);
    }
}

#[derive(Clone, Copy)]
enum Seed {
    Absent,
    Live,
    Stale,
    Unreadable,
}

#[derive(Clone, Copy)]
enum Expect {
    Attach,
    Launch,
    ConfigOnly,
    Fail,
}

const PLAN_CASES: &[(&str, Seed, bool, bool, Expect)] = {
    use Expect::{Attach, ConfigOnly, Fail, Launch};
    use Seed::{Absent, Live, Stale, Unreadable};
    &[
        ("live only", Live, false, false, Attach),
        ("live beats sibling/config", Live, true, true, Attach),
        ("absent + sibling", Absent, true, false, Launch),
        ("absent + config", Absent, false, true, ConfigOnly),
        ("absent + none", Absent, false, false, Fail),
        ("stale + sibling", Stale, true, false, Launch),
        ("stale + config", Stale, false, true, ConfigOnly),
        ("stale + none", Stale, false, false, Fail),
        ("unreadable + sibling", Unreadable, true, false, Launch),
        ("unreadable + config", Unreadable, false, true, ConfigOnly),
        ("unreadable + none", Unreadable, false, false, Fail),
    ]
};

#[test]
fn gateway_planning_cases() {
    let live_port = fixture_gateway("key");
    let stale_pid = dead_pid();

    for &(label, seed, has_sibling, has_config, expected) in PLAN_CASES {
        let run = tempfile::TempDir::new().expect("tempdir");
        let (_exe, dir) = exe_dir(has_sibling);
        let seeded_live = match seed {
            Seed::Live => {
                let file = live_file(live_port, "key");
                file.write_to(run.path()).expect("write live file");
                Some(file)
            }
            Seed::Stale => {
                GatewayDiscoveryFile {
                    pid: stale_pid,
                    ..live_file(1, "k")
                }
                .write_to(run.path())
                .expect("write stale file");
                None
            }
            Seed::Absent | Seed::Unreadable => None,
        };
        let resolve = match seed {
            Seed::Unreadable => probe_read_failure,
            Seed::Absent | Seed::Live | Seed::Stale => probe_own_image,
        };
        let plan = plan_gateway(run.path(), installed_in(&dir), has_config, resolve);
        let want = match expected {
            Expect::Attach => GatewayPlan::Attach(seeded_live.expect("live file")),
            Expect::Launch => GatewayPlan::Launch(dir.join(GATEWAY_EXE_NAME)),
            Expect::ConfigOnly => GatewayPlan::ConfigOnly,
            Expect::Fail => GatewayPlan::Fail,
        };
        assert_eq!(plan, want, "{label}");
        if matches!(seed, Seed::Stale) {
            assert!(
                !workshop_server_api::discovery::gateway_discovery_file_path(run.path()).exists(),
                "{label}: stale discovery file was cleaned"
            );
        }
    }
}

#[test]
fn the_installed_lookup_finds_only_the_gateway_exe_beside_the_desktop_app() {
    let (_dir, with) = exe_dir(true);
    assert_eq!(installed_in(&with), Some(with.join(GATEWAY_EXE_NAME)));
    let (_dir, without) = exe_dir(false);
    assert_eq!(installed_in(&without), None);
}

#[test]
fn the_no_gateway_error_names_both_remedies() {
    let message = no_gateway_error().to_string();
    assert!(message.contains("runvil-gateway"), "{message}");
    assert!(message.contains("workshop.toml"), "{message}");
}

const PLACEHOLDER_CASES: &[(&str, Option<&[u8]>, bool)] = &[
    ("stub", Some(STUB_TEXT.as_bytes()), true),
    ("windows PE", Some(b"MZ\x90\x00\x03\x00\x00\x00"), false),
    ("linux ELF", Some(b"\x7fELF\x02\x01\x01\x00"), false),
    (
        "macos Mach-O",
        Some(b"\xcf\xfa\xed\xfe\x07\x00\x00\x01"),
        false,
    ),
    ("other text", Some(b"This is a different file.\n"), false),
    ("empty", Some(b""), false),
    ("missing", None, false),
];

#[test]
fn sibling_placeholder_detection_cases() {
    for &(label, content, expected) in PLACEHOLDER_CASES {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let exe = dir.path().join(GATEWAY_EXE_NAME);
        if let Some(bytes) = content {
            std::fs::write(&exe, bytes).expect("write sibling");
        }
        assert_eq!(sibling_is_placeholder(&exe), expected, "{label}");
    }
}

#[test]
fn the_placeholder_error_names_the_file_and_the_fetch_command() {
    let message = placeholder_gateway_error(&PathBuf::from("/install/runvil-gateway")).to_string();
    assert!(message.contains("runvil-gateway"), "{message}");
    assert!(
        message.contains("node tools/fetch-gateway-sidecar.mjs"),
        "{message}"
    );
}

#[test]
fn matching_boot_publication_survives_closure_and_server_teardown() {
    let mut launched = validated_gateway("launched-key");
    let identity = launched.validate("launched-key", 1_778_000_001, "2026-09-08T18:00:01Z");
    let sidecar = Some(SidecarIdentity::Candidate(owned_candidate(
        identity.clone(),
    )));
    let (_state_dir, server) = workshop_server(launched.port(), "launched-key");

    let sidecar = reconcile_publication(sidecar, Some(&identity));
    server.gateway_updater().close_publication();
    drop(sidecar);
    let outcome = server.shutdown().expect("server teardown continues");

    assert_eq!(outcome, workshop_server_api::Termination::Graceful);
    assert!(
        !launched.received_shutdown(Duration::from_millis(100)),
        "closure cannot clean up the exact child already published at boot"
    );
}

#[test]
fn closed_boot_publication_cleans_unpublished_owner_then_continues_teardown() {
    let mut launched = validated_gateway("launched-key");
    let published = validated_gateway("published-key");
    let launched_identity =
        launched.validate("launched-key", 1_778_000_001, "2026-09-08T18:00:01Z");
    let published_identity =
        published.validate("published-key", 1_778_000_002, "2026-09-08T18:00:02Z");
    let sidecar = Some(SidecarIdentity::Candidate(owned_candidate(
        launched_identity,
    )));
    let (_state_dir, server) = workshop_server(published.port(), "published-key");

    server.gateway_updater().close_publication();
    let sidecar = reconcile_publication(sidecar, Some(&published_identity));
    drop(sidecar);
    assert!(
        launched.received_shutdown(FIXTURE_PHASE_TIMEOUT),
        "a closed boot cleans only its unpublished authenticated child"
    );
    assert_eq!(
        server.shutdown().expect("server teardown continues"),
        workshop_server_api::Termination::Graceful
    );
}
