//! The `POST /shutdown` request: how a reader asks the gateway to exit.
//!
//! The workshop shell's quit-everything menu item is the caller: it posts
//! the current validated connection's bearer key to the gateway's shutdown
//! route, which answers `202 Accepted` and drains. Raw HTTP/1.0 over
//! `TcpStream` like the health probe, matching the crate's dependency diet -
//! no HTTP client.

use std::time::Instant;

use crate::health::{self, ProbeError};
use crate::{GatewayDiscoveryFile, ValidatedConnection};

/// The shutdown route's path on the gateway.
const SHUTDOWN_PATH: &str = "/shutdown";

/// A failure of [`request_shutdown`].
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ShutdownError {
    /// The request could not be delivered or the answer read.
    #[error("{operation}")]
    Io {
        /// The failed operation.
        operation: &'static str,
        /// The underlying I/O error.
        #[source]
        source: std::io::Error,
    },

    /// The gateway answered with a non-2xx status: the key was rejected
    /// or the route is gone.
    #[error("unexpected shutdown response: {status_line}")]
    Rejected {
        /// The response's first line.
        status_line: String,
    },
}

impl From<ProbeError> for ShutdownError {
    fn from(error: ProbeError) -> Self {
        match error {
            ProbeError::Io { operation, source } => Self::Io { operation, source },
            ProbeError::UnexpectedStatus { status_line } => Self::Rejected { status_line },
        }
    }
}

/// Posts `POST /shutdown` to the validated local Gateway, presenting its
/// bearer key. A 2xx answer means the Gateway accepted and is draining;
/// the caller exits without waiting for the process to die.
///
/// # Errors
/// Returns [`ShutdownError::Io`] when the gateway cannot be connected or
/// its answer cannot be read, and [`ShutdownError::Rejected`] when the
/// answer's status is not 2xx.
pub fn request_shutdown(connection: &ValidatedConnection) -> Result<(), ShutdownError> {
    request_shutdown_file(connection.gateway_discovery_file())
}

/// Posts authenticated shutdown without allowing network I/O to outlive the
/// caller's absolute deadline.
///
/// # Errors
/// Returns the same delivery and rejection errors as [`request_shutdown`].
pub fn request_shutdown_before(
    connection: &ValidatedConnection,
    deadline: Instant,
) -> Result<(), ShutdownError> {
    request_shutdown_file_before(connection.gateway_discovery_file(), deadline)
}

fn request_shutdown_file(file: &GatewayDiscoveryFile) -> Result<(), ShutdownError> {
    let address = format!("127.0.0.1:{}", file.port);
    let head = health::request_head(&address, "POST", SHUTDOWN_PATH, Some(&file.api_key))?;
    accepted(&head)
}

fn request_shutdown_file_before(
    file: &GatewayDiscoveryFile,
    deadline: Instant,
) -> Result<(), ShutdownError> {
    let address = format!("127.0.0.1:{}", file.port);
    let head = health::request_head_until(
        &address,
        "POST",
        SHUTDOWN_PATH,
        Some(&file.api_key),
        deadline,
    )?;
    accepted(&head)
}

fn accepted(head: &str) -> Result<(), ShutdownError> {
    let status = health::response_status(head);
    if status.is_some_and(|code| (200..300).contains(&code)) {
        return Ok(());
    }
    Err(ShutdownError::Rejected {
        status_line: status.map_or_else(|| "<malformed>".to_owned(), |code| code.to_string()),
    })
}

#[cfg(test)]
mod tests {
    use std::io::Read;
    use std::time::Duration;

    use super::*;
    use crate::test_support::{canned_gateway, live_file, spawn_tcp_fixture};

    #[test]
    fn an_accepted_shutdown_posts_the_route_with_the_files_key() {
        let (addr, received) =
            canned_gateway(b"HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\n\r\n");
        let port = addr.port();
        request_shutdown_file(&live_file(port, "key")).expect("the gateway accepted");
        let request = received
            .recv_timeout(Duration::from_secs(5))
            .expect("the request arrived");
        assert!(
            request.starts_with("POST /shutdown HTTP/1.0\r\n"),
            "the request is a POST to the shutdown route: {request:?}"
        );
        assert!(
            request.contains("Authorization: Bearer key\r\n"),
            "the file's key is the bearer token: {request:?}"
        );
        assert!(
            request.contains(&format!("Host: 127.0.0.1:{port}\r\n")),
            "the Host header is the bound address, not localhost: {request:?}"
        );
    }

    #[test]
    fn rejected_and_malformed_shutdown_answers_redact_the_bearer() {
        const SECRET: &str = "capability-secret";
        const CASES: &[(&str, &[u8], &str)] = &[
            (
                "401 unauthorized",
                b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n",
                "401",
            ),
            (
                "500 server error",
                b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\n\r\n",
                "500",
            ),
            (
                "401 reflecting bearer",
                b"HTTP/1.1 401 rejected-capability-secret\r\nContent-Length: 0\r\n\r\n",
                "401",
            ),
            (
                "malformed status line reflecting bearer",
                b"HTTP/1.1 capability-secret\r\nContent-Length: 0\r\n\r\n",
                "<malformed>",
            ),
        ];

        for &(label, response, expected_status) in CASES {
            let (addr, _received) = canned_gateway(response);
            let error = request_shutdown_file(&live_file(addr.port(), SECRET))
                .expect_err("non-2xx or malformed response is refused");
            let ShutdownError::Rejected { status_line } = &error else {
                panic!("{label}: expected Rejected, got {error:?}");
            };
            assert_eq!(status_line, expected_status, "{label}");
            assert!(
                !format!("{error:?} {error}").contains(SECRET),
                "{label}: bearer values never enter error diagnostics"
            );
        }
    }

    #[test]
    fn a_dead_gateway_is_an_io_error() {
        // Port 1 is never listening, so the connect fails fast.
        let error = request_shutdown_file(&live_file(1, "key")).expect_err("a dead port fails");
        assert!(
            matches!(error, ShutdownError::Io { .. }),
            "an undelivered request is an I/O error: {error}"
        );
    }

    #[test]
    fn an_absolute_deadline_bounds_an_unresponsive_shutdown_target() {
        let port = spawn_tcp_fixture(|listener| {
            let (mut stream, _) = listener.accept().expect("accept shutdown");
            let mut request = [0_u8; 1024];
            let _ = stream.read(&mut request);
            std::thread::sleep(Duration::from_secs(1));
        })
        .port();
        let started = Instant::now();

        let error = request_shutdown_file_before(
            &live_file(port, "key"),
            started + Duration::from_millis(100),
        )
        .expect_err("an unresponsive child exceeds the cleanup deadline");

        assert!(matches!(error, ShutdownError::Io { .. }));
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "late-child shutdown uses one absolute network deadline"
        );
    }
}
