//! Gateway test fixture: the named local gateway process shared by
//! capability and supervision tests.

use std::env;
use std::fs;
use std::io::{ErrorKind, Read};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use tempfile::TempDir;

use crate::discovery::{GatewayDiscoveryFile, ValidatedConnection};

#[path = "test_gateway-process.rs"]
mod process;

#[cfg(windows)]
const GATEWAY_EXE_NAME: &str = "runvil-gateway.exe";
#[cfg(not(windows))]
const GATEWAY_EXE_NAME: &str = "runvil-gateway";

const CONTROL_ADDRESS_ENV: &str = "RUNVIL_TEST_GATEWAY_CONTROL_ADDRESS";
const EXPECTED_KEY_ENV: &str = "RUNVIL_TEST_GATEWAY_EXPECTED_KEY";
const INSTANCE_LEASE_RUN_DIR_ENV: &str = "RUNVIL_TEST_GATEWAY_INSTANCE_LEASE_RUN_DIR";

/// A named child gateway that passes production process-image validation.
#[derive(Debug)]
pub struct ValidatedGateway {
    child: Child,
    port: u16,
    control: TcpStream,
    _directory: TempDir,
}

impl ValidatedGateway {
    /// Starts the fixture in the current test binary through `fixture_test`.
    ///
    /// The named ignored test must call
    /// [`run_validated_gateway_fixture_process`].
    ///
    /// # Panics
    /// Panics when the fixture listener, copied test image, child process, or
    /// readiness handshake cannot be created.
    #[must_use]
    pub fn spawn_in(expected_key: &str, fixture_test: &str) -> Self {
        Self::spawn_in_with_lease(expected_key, fixture_test, None)
    }

    #[expect(
        clippy::expect_used,
        reason = "test fixture setup fails immediately with the failed invariant"
    )]
    fn spawn_in_with_lease(
        expected_key: &str,
        fixture_test: &str,
        lease_run_dir: Option<&Path>,
    ) -> Self {
        let control = TcpListener::bind("127.0.0.1:0").expect("bind fixture control");
        control
            .set_nonblocking(true)
            .expect("make fixture control nonblocking");
        let directory = TempDir::new().expect("create fixture executable directory");
        let executable = directory.path().join(GATEWAY_EXE_NAME);
        fs::copy(
            env::current_exe().expect("locate test executable"),
            &executable,
        )
        .expect("copy test executable under the Gateway image name");
        let mut command = Command::new(&executable);
        command
            .args(["--exact", fixture_test, "--ignored"])
            .env(
                CONTROL_ADDRESS_ENV,
                control
                    .local_addr()
                    .expect("read fixture control address")
                    .to_string(),
            )
            .env(EXPECTED_KEY_ENV, expected_key)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if let Some(run_dir) = lease_run_dir {
            command.env(INSTANCE_LEASE_RUN_DIR_ENV, run_dir);
        }
        let mut child = command
            .spawn()
            .expect("start the named Gateway fixture process");
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut stream = loop {
            match control.accept() {
                Ok((stream, _)) => break stream,
                Err(error) if error.kind() == ErrorKind::WouldBlock => {
                    assert!(
                        child.try_wait().expect("observe fixture process").is_none(),
                        "the named Gateway fixture exited before becoming ready"
                    );
                    assert!(
                        Instant::now() < deadline,
                        "the named Gateway fixture did not become ready"
                    );
                    thread::sleep(Duration::from_millis(10));
                }
                Err(error) => panic!("accept fixture control connection: {error}"),
            }
        };
        stream
            .set_nonblocking(false)
            .expect("make accepted fixture control blocking");
        let mut port = [0_u8; 2];
        stream
            .read_exact(&mut port)
            .expect("read fixture Gateway port");
        Self {
            child,
            port: u16::from_be_bytes(port),
            control: stream,
            _directory: directory,
        }
    }

    /// Returns the fixture's loopback port.
    #[must_use]
    pub const fn port(&self) -> u16 {
        self.port
    }

    /// Produces a production-validated capability for this child.
    ///
    /// # Panics
    /// Panics when the supplied bearer or boot identity does not validate
    /// against the running fixture.
    #[must_use]
    #[expect(
        clippy::expect_used,
        reason = "test fixture validation fails immediately with the failed invariant"
    )]
    pub fn validate(&self, api_key: &str, epoch: u64, started_at: &str) -> ValidatedConnection {
        ValidatedConnection::validate(self.gateway_discovery_file(api_key, epoch, started_at))
            .expect("the named local Gateway validates")
    }

    /// Builds a gateway discovery file naming this child and the supplied boot data.
    #[must_use]
    pub fn gateway_discovery_file(
        &self,
        api_key: &str,
        epoch: u64,
        started_at: &str,
    ) -> GatewayDiscoveryFile {
        GatewayDiscoveryFile {
            port: self.port,
            api_key: api_key.to_owned(),
            pid: self.child.id(),
            epoch,
            version: "test".to_owned(),
            started_at: started_at.to_owned(),
        }
    }

    /// Waits up to `timeout` for an authenticated shutdown request.
    ///
    /// # Panics
    /// Panics when the control socket cannot be configured or read, or when
    /// the child sends an invalid control marker.
    #[expect(
        clippy::expect_used,
        reason = "test fixture observation fails immediately with the failed invariant"
    )]
    pub fn received_shutdown(&mut self, timeout: Duration) -> bool {
        self.control
            .set_read_timeout(Some(timeout))
            .expect("set fixture control timeout");
        let mut marker = [0_u8; 1];
        match self.control.read_exact(&mut marker) {
            Ok(()) => {
                assert_eq!(marker, [1], "the fixture reports only shutdown requests");
                true
            }
            Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                false
            }
            Err(error) => panic!("read fixture shutdown marker: {error}"),
        }
    }
}

impl Drop for ValidatedGateway {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while self.child.try_wait().ok().flatten().is_none() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
    }
}

/// Runs the child half of [`ValidatedGateway`] inside an ignored test.
///
/// This function never returns during a successful fixture run.
///
/// # Panics
/// Panics when required fixture environment, listener, control connection,
/// request acceptance, or shutdown reporting cannot be established.
pub fn run_validated_gateway_fixture_process() {
    process::run();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::discovery::{GatewayInstanceLease, request_shutdown};

    impl ValidatedGateway {
        pub(crate) fn spawn(expected_key: &str) -> Self {
            Self::spawn_in_with_lease(
                expected_key,
                "test_gateway::tests::validated_gateway_fixture_process",
                None,
            )
        }

        fn spawn_with_instance_lease(expected_key: &str, run_dir: &Path) -> Self {
            Self::spawn_in_with_lease(
                expected_key,
                "test_gateway::tests::validated_gateway_fixture_process",
                Some(run_dir),
            )
        }

        fn terminate_within(&mut self, timeout: Duration) {
            if self
                .child
                .try_wait()
                .expect("observe named Gateway fixture")
                .is_none()
            {
                let _ = self.child.kill();
            }
            let deadline = Instant::now() + timeout;
            loop {
                if self
                    .child
                    .try_wait()
                    .expect("observe named Gateway fixture")
                    .is_some()
                {
                    return;
                }
                assert!(
                    Instant::now() < deadline,
                    "the named Gateway fixture did not stop within {timeout:?}"
                );
                thread::sleep(Duration::from_millis(10));
            }
        }
    }

    #[test]
    #[ignore = "runs only as a named child process"]
    fn validated_gateway_fixture_process() {
        run_validated_gateway_fixture_process();
    }

    #[test]
    fn received_shutdown_waits_for_a_delayed_marker() {
        let mut gateway = ValidatedGateway::spawn("fixture-key");
        let validated = gateway.validate("fixture-key", 1_778_000_001, "2026-09-07T18:00:01Z");
        let delay = Duration::from_millis(100);
        let started = Instant::now();

        thread::scope(|scope| {
            scope.spawn(move || {
                thread::sleep(delay);
                request_shutdown(&validated)
                    .expect("the delayed authenticated shutdown is accepted");
            });
            assert!(
                gateway.received_shutdown(Duration::from_secs(2)),
                "the control stream waits for the delayed shutdown marker"
            );
        });

        assert!(
            started.elapsed() >= delay,
            "the delayed marker cannot be reported before it is sent"
        );
    }

    #[test]
    fn a_named_fixture_releases_its_process_lease_when_terminated() {
        let run_dir = TempDir::new().expect("create lease run directory");
        let mut gateway =
            ValidatedGateway::spawn_with_instance_lease("fixture-key", run_dir.path());
        assert!(
            GatewayInstanceLease::try_acquire(run_dir.path())
                .expect("contend for the named fixture lease")
                .is_none(),
            "the live fixture owns the process lease"
        );

        gateway.terminate_within(Duration::from_secs(5));
        assert!(
            GatewayInstanceLease::try_acquire(run_dir.path())
                .expect("recover the named fixture lease")
                .is_some(),
            "the operating system releases the lease when the named fixture dies"
        );
    }
}
