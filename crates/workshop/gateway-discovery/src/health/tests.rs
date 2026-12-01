//! Unit tests for the health wait and the bearer probe.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};

use super::*;
use crate::test_support::{canned_gateway, spawn_tcp_fixture};

#[path = "tests-connection.rs"]
mod connection;

/// The outcome of one bearer-key probe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeyProbe {
    /// A 2xx answer: the key is accepted.
    Accepted,
    /// A non-2xx answer: the key is rejected (or the route is gone).
    Rejected,
    /// The server could not be queried at all.
    Unreachable,
}

/// Issues one `GET {path}` presenting `api_key` as the bearer token and
/// classifies the answer.
fn probe_bearer(address: &str, path: &str, api_key: &str) -> KeyProbe {
    match request_head(address, "GET", path, Some(api_key)) {
        Ok(head) => {
            if response_status(&head).is_some_and(|code| (200..300).contains(&code)) {
                KeyProbe::Accepted
            } else {
                KeyProbe::Rejected
            }
        }
        Err(_) => KeyProbe::Unreachable,
    }
}

/// Proves that one address is healthy and accepts the presented bearer.
/// Both requests use one TCP connection, so authority cannot come from a
/// listener that replaced the endpoint after the health response.
fn probe_connection(
    address: &str,
    bearer_path: &str,
    bearer: &str,
    health_budget: Duration,
) -> ConnectionProbe {
    probe_connection_until(address, bearer_path, bearer, Instant::now() + health_budget)
}

#[test]
fn a_200_answer_satisfies_the_probe_and_sends_bound_address_as_host() {
    let (address, received) = canned_gateway(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}");
    wait_for_health(&format!("http://{address}"), Duration::from_secs(5))
        .expect("the stub answers 200");
    let request = received
        .recv_timeout(Duration::from_secs(5))
        .expect("the probe's request arrived");
    assert!(
        request.contains(&format!("Host: {address}\r\n")),
        "the Host header is the bound address, not localhost: {request:?}"
    );
}

#[test]
fn wait_for_health_rejects_bad_schemes_and_times_out_unhealthy_endpoints() {
    enum Target {
        Canned(&'static [u8]),
        Url(&'static str),
    }
    enum Expected {
        Timeout,
        NotHttp,
    }
    const CASES: &[(&str, Target, Expected, &str)] = &[
        (
            "503 response times out",
            Target::Canned(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n"),
            Expected::Timeout,
            "did not answer",
        ),
        (
            "dead port times out",
            Target::Url("http://127.0.0.1:1"),
            Expected::Timeout,
            "did not answer",
        ),
        (
            "ftp scheme rejected",
            Target::Url("ftp://127.0.0.1:7910"),
            Expected::NotHttp,
            "http://",
        ),
        (
            "https scheme rejected",
            Target::Url("https://127.0.0.1:7910"),
            Expected::NotHttp,
            "http://",
        ),
        (
            "bare host without scheme rejected",
            Target::Url("127.0.0.1:7910"),
            Expected::NotHttp,
            "http://",
        ),
    ];

    for &(label, ref target, ref expected, expected_substring) in CASES {
        let url = match target {
            Target::Canned(response) => format!("http://{}", canned_gateway(response).0),
            Target::Url(url) => (*url).to_owned(),
        };
        let budget = match expected {
            Expected::Timeout => Duration::from_millis(150),
            Expected::NotHttp => Duration::from_millis(10),
        };
        let error =
            wait_for_health(&url, budget).expect_err("unhealthy or invalid health URL must fail");
        match expected {
            Expected::Timeout => assert!(
                matches!(error, HealthError::Timeout { .. }),
                "{label}: expected Timeout, got {error:?}"
            ),
            Expected::NotHttp => assert!(
                matches!(error, HealthError::NotHttp { .. }),
                "{label}: expected NotHttp, got {error:?}"
            ),
        }
        assert!(
            error.to_string().contains(expected_substring),
            "{label}: error message `{error}` missing `{expected_substring}`"
        );
    }
}

#[test]
fn a_bearer_probe_accepts_a_2xx_and_rejects_non_2xx() {
    let address = spawn_tcp_fixture(|listener| {
        while let Ok((mut stream, _)) = listener.accept() {
            let mut buffer = [0_u8; 1024];
            let Ok(read) = stream.read(&mut buffer) else {
                continue;
            };
            let request = String::from_utf8_lossy(&buffer[..read]);
            let response = if request.contains("Authorization: Bearer right\r\n") {
                &b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}"[..]
            } else if request.contains("Authorization: Bearer error\r\n") {
                &b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\n\r\n"[..]
            } else {
                &b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n"[..]
            };
            let _ = stream.write_all(response);
        }
    })
    .to_string();

    for (label, target, key, expected) in [
        (
            "accepted bearer",
            address.as_str(),
            "right",
            KeyProbe::Accepted,
        ),
        (
            "401 rejected bearer",
            address.as_str(),
            "wrong",
            KeyProbe::Rejected,
        ),
        (
            "500 server error",
            address.as_str(),
            "error",
            KeyProbe::Rejected,
        ),
        (
            "dead port unreachable",
            "127.0.0.1:1",
            "right",
            KeyProbe::Unreachable,
        ),
    ] {
        assert_eq!(probe_bearer(target, "/v1/models", key), expected, "{label}");
    }
}

#[test]
fn cancellation_at_health_probe_start_prevents_the_probe() {
    let cancellation = CancellationToken::new();
    let worker_cancellation = cancellation.clone();
    let probes = Arc::new(AtomicUsize::new(0));
    let worker_probes = Arc::clone(&probes);
    let (entered, blocked) = mpsc::channel();
    let (release, released) = mpsc::channel();
    let worker = std::thread::spawn(move || {
        wait_for_health_cancellable_with_start(
            "http://127.0.0.1:1",
            Duration::from_secs(30),
            &worker_cancellation,
            CANCELLABLE_ATTEMPT_TIMEOUT,
            || {
                entered.send(()).expect("announce health probe boundary");
                released.recv().expect("release health probe boundary");
            },
            |_, _| {
                worker_probes.fetch_add(1, Ordering::SeqCst);
                Ok(())
            },
        )
    });
    blocked
        .recv_timeout(Duration::from_secs(1))
        .expect("health wait pauses immediately before probe admission");

    cancellation.cancel();
    release.send(()).expect("release health probe boundary");
    let result = worker.join().expect("health worker joins");

    assert!(matches!(result, Err(HealthError::Canceled)));
    assert_eq!(
        probes.load(Ordering::SeqCst),
        0,
        "no health probe starts after cancellation returns"
    );
}

#[test]
fn cancellation_joins_a_blocked_health_wait_without_another_probe() {
    let cancellation = CancellationToken::new();
    let worker_cancellation = cancellation.clone();
    let probes = Arc::new(AtomicUsize::new(0));
    let worker_probes = Arc::clone(&probes);
    let (entered, blocked) = mpsc::channel();
    let worker = std::thread::spawn(move || {
        wait_for_health_cancellable_with(
            "http://127.0.0.1:1",
            Duration::from_secs(30),
            &worker_cancellation,
            CANCELLABLE_ATTEMPT_TIMEOUT,
            |_, _| {
                worker_probes.fetch_add(1, Ordering::SeqCst);
                entered.send(()).expect("announce blocked health probe");
                let _ = worker_cancellation.wait_timeout(Duration::from_secs(30));
                Err(ProbeError::UnexpectedStatus {
                    status_line: "blocked".to_owned(),
                })
            },
        )
    });
    blocked
        .recv_timeout(Duration::from_secs(1))
        .expect("the health phase blocks deterministically");

    let started = Instant::now();
    cancellation.cancel();
    let result = worker.join().expect("the health worker joins");

    assert!(
        started.elapsed() < Duration::from_millis(250),
        "cancellation bounds the blocked health wait"
    );
    assert!(matches!(result, Err(HealthError::Canceled)));
    assert_eq!(
        probes.load(Ordering::SeqCst),
        1,
        "no probe starts after cancellation"
    );
}
