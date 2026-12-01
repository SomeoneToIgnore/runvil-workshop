//! Readiness and key probes: raw loopback HTTP/1.x over
//! `std::net::TcpStream`, enough to read a status line, with no HTTP
//! client dependency.
//!
//! The `Host` header is the bound loopback address, matching the gateway's
//! loopback `Host` allowlist.

use std::io::{self, Read, Write as _};
use std::net::{SocketAddr, TcpStream};
use std::time::{Duration, Instant};

use crate::CancellationToken;

/// Delay between probes while the server comes up.
const RETRY_INTERVAL: Duration = Duration::from_millis(25);

/// Per-attempt connect and read timeout, so one hung attempt cannot eat
/// the whole budget.
const ATTEMPT_TIMEOUT: Duration = Duration::from_secs(2);

/// Per-attempt I/O budget while a supervisor may be canceled.
const CANCELLABLE_ATTEMPT_TIMEOUT: Duration = Duration::from_millis(100);
/// Maximum accepted response head for the two-request validation proof.
const RESPONSE_HEAD_LIMIT: usize = 16 * 1024;
/// Maximum body drained between the health and bearer responses.
const RESPONSE_BODY_LIMIT: usize = 64 * 1024;

/// A failure of [`wait_for_health`].
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum HealthError {
    /// The caller canceled the health wait.
    #[error("the health wait was canceled")]
    Canceled,

    /// The URL is not an `http://` URL.
    #[error("health probe needs an http:// URL, got {url}")]
    NotHttp {
        /// The offending URL.
        url: String,
    },

    /// No 200 answer arrived within the budget.
    #[error("the server did not answer {url}/health within {timeout:?}")]
    Timeout {
        /// The probed base URL.
        url: String,
        /// The budget that elapsed.
        timeout: Duration,
        /// The last attempt's failure.
        #[source]
        source: ProbeError,
    },
}

/// One probe attempt failed.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ProbeError {
    /// The connect, write, or read failed.
    #[error("{operation}")]
    Io {
        /// The failed operation.
        operation: &'static str,
        /// The underlying I/O error.
        #[source]
        source: io::Error,
    },

    /// The status line was not a 200.
    #[error("unexpected health response: {status_line}")]
    UnexpectedStatus {
        /// The response's first line.
        status_line: String,
    },
}

/// The combined readiness and authority proof for one connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConnectionProbe {
    /// Health answered and the bearer was accepted.
    Accepted,
    /// The caller canceled validation.
    Canceled,
    /// Health failed, including a bearer probe that became unreachable.
    HealthFailed,
    /// Health answered but the bearer was rejected.
    KeyRejected,
}

/// One coherent proof attempt over one TCP connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConnectionAttempt {
    Accepted,
    HealthFailed,
    KeyRejected,
    ProofIncomplete,
}

/// Connects within the one absolute attempt deadline.
fn connect_until(address: &SocketAddr, deadline: Instant) -> Result<TcpStream, ProbeError> {
    let timeout = remaining(deadline)?;
    TcpStream::connect_timeout(address, timeout).map_err(|source| ProbeError::Io {
        operation: "connect",
        source,
    })
}

/// Applies the remaining absolute attempt budget to reads and writes.
fn configure_stream(stream: &TcpStream, deadline: Instant) -> Result<(), ProbeError> {
    let timeout = remaining(deadline)?;
    stream
        .set_read_timeout(Some(timeout))
        .map_err(|source| ProbeError::Io {
            operation: "configure the read timeout",
            source,
        })?;
    stream
        .set_write_timeout(Some(timeout))
        .map_err(|source| ProbeError::Io {
            operation: "configure the write timeout",
            source,
        })
}

fn remaining(deadline: Instant) -> Result<Duration, ProbeError> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|remaining| !remaining.is_zero())
        .ok_or_else(|| ProbeError::Io {
            operation: "validation deadline elapsed",
            source: io::Error::from(io::ErrorKind::TimedOut),
        })
}

/// Polls `GET {base_url}/health` until it answers 200 or `timeout`
/// elapses.
///
/// # Errors
/// Returns [`HealthError::NotHttp`] when `base_url` is not an
/// `http://host:port` URL, and [`HealthError::Timeout`] when the endpoint
/// does not answer 200 within `timeout`.
pub fn wait_for_health(base_url: &str, timeout: Duration) -> Result<(), HealthError> {
    wait_for_health_cancellable_with(
        base_url,
        timeout,
        &CancellationToken::new(),
        ATTEMPT_TIMEOUT,
        probe_health_until,
    )
}

/// Polls `GET {base_url}/health` until it answers 200, the timeout elapses,
/// or the caller cancels the wait.
///
/// # Errors
/// Returns [`HealthError::Canceled`] when `cancellation` is signalled, plus
/// the URL and timeout failures documented by [`wait_for_health`].
pub fn wait_for_health_cancellable(
    base_url: &str,
    timeout: Duration,
    cancellation: &CancellationToken,
) -> Result<(), HealthError> {
    wait_for_health_cancellable_with(
        base_url,
        timeout,
        cancellation,
        CANCELLABLE_ATTEMPT_TIMEOUT,
        probe_health_until,
    )
}

fn wait_for_health_cancellable_with(
    base_url: &str,
    timeout: Duration,
    cancellation: &CancellationToken,
    attempt_timeout: Duration,
    mut probe: impl FnMut(&str, Instant) -> Result<(), ProbeError>,
) -> Result<(), HealthError> {
    wait_for_health_cancellable_with_start(
        base_url,
        timeout,
        cancellation,
        attempt_timeout,
        || {},
        |address, deadline| probe(address, deadline),
    )
}

fn wait_for_health_cancellable_with_start(
    base_url: &str,
    timeout: Duration,
    cancellation: &CancellationToken,
    attempt_timeout: Duration,
    mut before_probe: impl FnMut(),
    mut probe: impl FnMut(&str, Instant) -> Result<(), ProbeError>,
) -> Result<(), HealthError> {
    let address = base_url
        .strip_prefix("http://")
        .ok_or_else(|| HealthError::NotHttp {
            url: base_url.to_owned(),
        })?;
    let deadline = Instant::now() + timeout;
    loop {
        let attempt_deadline = (Instant::now() + attempt_timeout).min(deadline);
        before_probe();
        let Some(attempt) = cancellation.run_if_active(|| probe(address, attempt_deadline)) else {
            return Err(HealthError::Canceled);
        };
        match attempt {
            Ok(()) => return Ok(()),
            Err(error) => {
                if cancellation.is_canceled() {
                    return Err(HealthError::Canceled);
                }
                if Instant::now() >= deadline {
                    return Err(HealthError::Timeout {
                        url: base_url.to_owned(),
                        timeout,
                        source: error,
                    });
                }
                if cancellation.wait_timeout(RETRY_INTERVAL) {
                    return Err(HealthError::Canceled);
                }
            }
        }
    }
}

fn probe_health_until(address: &str, deadline: Instant) -> Result<(), ProbeError> {
    let head = request_head_until(address, "GET", "/health", None, deadline)?;
    if response_status(&head) == Some(200) {
        return Ok(());
    }
    Err(ProbeError::UnexpectedStatus {
        status_line: head.lines().next().unwrap_or("<empty>").to_owned(),
    })
}

/// One HTTP/1.0 request returning the response head. The `Host` header
/// is set to the bound address, never `localhost`: the gateway's loopback
/// `Host` allowlist refuses anything else.
pub(crate) fn request_head(
    address: &str,
    method: &str,
    path: &str,
    bearer: Option<&str>,
) -> Result<String, ProbeError> {
    request_head_until(
        address,
        method,
        path,
        bearer,
        Instant::now() + ATTEMPT_TIMEOUT,
    )
}

pub(crate) fn request_head_until(
    address: &str,
    method: &str,
    path: &str,
    bearer: Option<&str>,
    deadline: Instant,
) -> Result<String, ProbeError> {
    let socket = address
        .parse::<SocketAddr>()
        .map_err(|source| ProbeError::Io {
            operation: "parse the loopback address",
            source: io::Error::new(io::ErrorKind::InvalidInput, source),
        })?;
    let mut stream = connect_until(&socket, deadline)?;
    write_http_request(
        &mut stream,
        format!("{method} {path} HTTP/1.0\r\nHost: {address}\r\n"),
        bearer,
        "write the request",
        deadline,
    )?;
    let mut buffer = [0u8; 256];
    configure_stream(&stream, deadline)?;
    let read = stream.read(&mut buffer).map_err(|source| ProbeError::Io {
        operation: "read the status line",
        source,
    })?;
    Ok(String::from_utf8_lossy(&buffer[..read]).into_owned())
}

/// Proves one connection within the caller's absolute deadline.
pub(crate) fn probe_connection_until(
    address: &str,
    bearer_path: &str,
    bearer: &str,
    deadline: Instant,
) -> ConnectionProbe {
    probe_connection_with_probe(
        address,
        bearer_path,
        bearer,
        deadline,
        &CancellationToken::new(),
        ATTEMPT_TIMEOUT,
        probe_connection_once,
    )
}

/// Proves one connection while observing supervisor cancellation.
pub(crate) fn probe_connection_cancellable(
    address: &str,
    bearer_path: &str,
    bearer: &str,
    health_budget: Duration,
    cancellation: &CancellationToken,
) -> ConnectionProbe {
    probe_connection_with_probe(
        address,
        bearer_path,
        bearer,
        Instant::now() + health_budget,
        cancellation,
        CANCELLABLE_ATTEMPT_TIMEOUT,
        probe_connection_once,
    )
}

fn probe_connection_with_probe(
    address: &str,
    bearer_path: &str,
    bearer: &str,
    deadline: Instant,
    cancellation: &CancellationToken,
    attempt_timeout: Duration,
    mut probe: impl FnMut(&str, &str, &str, Instant) -> ConnectionAttempt,
) -> ConnectionProbe {
    loop {
        let attempt_deadline = (Instant::now() + attempt_timeout).min(deadline);
        let Some(attempt) =
            cancellation.run_if_active(|| probe(address, bearer_path, bearer, attempt_deadline))
        else {
            return ConnectionProbe::Canceled;
        };
        match attempt {
            ConnectionAttempt::Accepted => return ConnectionProbe::Accepted,
            ConnectionAttempt::KeyRejected => return ConnectionProbe::KeyRejected,
            ConnectionAttempt::ProofIncomplete => return ConnectionProbe::HealthFailed,
            ConnectionAttempt::HealthFailed if Instant::now() >= deadline => {
                return ConnectionProbe::HealthFailed;
            }
            ConnectionAttempt::HealthFailed if cancellation.wait_timeout(RETRY_INTERVAL) => {
                return ConnectionProbe::Canceled;
            }
            ConnectionAttempt::HealthFailed => {}
        }
    }
}

/// Checks health and bearer acceptance over one socket. Once health has
/// succeeded, any socket loss fails the proof instead of reconnecting to a
/// potentially different endpoint.
fn probe_connection_once(
    address: &str,
    bearer_path: &str,
    bearer: &str,
    deadline: Instant,
) -> ConnectionAttempt {
    let Ok(socket) = address.parse::<SocketAddr>() else {
        return ConnectionAttempt::HealthFailed;
    };
    let Ok(mut stream) = connect_until(&socket, deadline) else {
        return ConnectionAttempt::HealthFailed;
    };
    if write_request(&mut stream, address, "/health", None, false, deadline).is_err() {
        return ConnectionAttempt::HealthFailed;
    }
    let Some(health_head) = read_framed_response_head(&mut stream, deadline) else {
        return ConnectionAttempt::HealthFailed;
    };
    if response_status(&health_head) != Some(200) {
        return ConnectionAttempt::HealthFailed;
    }
    if write_request(
        &mut stream,
        address,
        bearer_path,
        Some(bearer),
        true,
        deadline,
    )
    .is_err()
    {
        return ConnectionAttempt::ProofIncomplete;
    }
    let Some(bearer_head) = read_framed_response_head(&mut stream, deadline) else {
        return ConnectionAttempt::ProofIncomplete;
    };
    if response_status(&bearer_head).is_some_and(|code| (200..300).contains(&code)) {
        ConnectionAttempt::Accepted
    } else {
        ConnectionAttempt::KeyRejected
    }
}

/// Writes one GET request, retaining or closing the connection as directed.
fn write_request(
    stream: &mut TcpStream,
    address: &str,
    path: &str,
    bearer: Option<&str>,
    close: bool,
    deadline: Instant,
) -> Result<(), ProbeError> {
    let connection = if close { "close" } else { "keep-alive" };
    write_http_request(
        stream,
        format!("GET {path} HTTP/1.1\r\nHost: {address}\r\nConnection: {connection}\r\n"),
        bearer,
        "write the validation request",
        deadline,
    )
}

/// Appends optional bearer authorization and the terminating blank line,
/// then writes the request within `deadline`.
fn write_http_request(
    stream: &mut TcpStream,
    mut request: String,
    bearer: Option<&str>,
    operation: &'static str,
    deadline: Instant,
) -> Result<(), ProbeError> {
    if let Some(key) = bearer {
        request.push_str("Authorization: Bearer ");
        request.push_str(key);
        request.push_str("\r\n");
    }
    request.push_str("\r\n");
    configure_stream(stream, deadline)?;
    stream
        .write_all(request.as_bytes())
        .map_err(|source| ProbeError::Io { operation, source })
}

/// Reads one response head and drains its fixed-length body so the next
/// response starts at a framing boundary on the same socket.
fn read_framed_response_head(stream: &mut TcpStream, deadline: Instant) -> Option<String> {
    let mut response = Vec::with_capacity(512);
    let header_end = loop {
        if let Some(end) = response.windows(4).position(|bytes| bytes == b"\r\n\r\n") {
            break end + 4;
        }
        if response.len() >= RESPONSE_HEAD_LIMIT {
            return None;
        }
        let mut buffer = [0_u8; 512];
        let available = RESPONSE_HEAD_LIMIT - response.len();
        let chunk = available.min(buffer.len());
        configure_stream(stream, deadline).ok()?;
        let read = stream.read(&mut buffer[..chunk]).ok()?;
        if read == 0 {
            return None;
        }
        response.extend_from_slice(&buffer[..read]);
    };
    let head = String::from_utf8_lossy(&response[..header_end]);
    let content_length: usize = head.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.eq_ignore_ascii_case("content-length")
            .then(|| value.trim().parse().ok())
            .flatten()
    })?;
    if content_length > RESPONSE_BODY_LIMIT {
        return None;
    }
    let body_already_read = response.len() - header_end;
    if body_already_read > content_length {
        return None;
    }
    if body_already_read < content_length {
        let mut remaining = content_length - body_already_read;
        let mut buffer = [0_u8; 512];
        while remaining > 0 {
            let chunk_len = remaining.min(buffer.len());
            configure_stream(stream, deadline).ok()?;
            let read = stream.read(&mut buffer[..chunk_len]).ok()?;
            if read == 0 {
                return None;
            }
            remaining -= read;
        }
    }
    Some(head.into_owned())
}

/// Parses the three-digit response status.
pub(crate) fn response_status(head: &str) -> Option<u16> {
    head.split_whitespace()
        .nth(1)
        .and_then(|code| code.parse::<u16>().ok())
}

#[cfg(test)]
mod tests;
