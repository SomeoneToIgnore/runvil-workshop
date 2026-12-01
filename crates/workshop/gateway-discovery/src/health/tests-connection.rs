//! Unit tests for the one-connection health and bearer proof.

use super::*;
use crate::test_support::spawn_tcp_fixture;

#[test]
fn connection_proof_cannot_mix_health_and_bearer_across_endpoints() {
    let (accepted, received) = mpsc::channel();
    let address = spawn_tcp_fixture(move |listener| {
        let (mut health, _) = listener.accept().expect("accept health probe");
        let mut buffer = [0_u8; 1024];
        let read = health.read(&mut buffer).expect("read health probe");
        assert!(String::from_utf8_lossy(&buffer[..read]).starts_with("GET /health "));
        health
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}")
            .expect("answer health");
        drop(health);

        listener.set_nonblocking(true).expect("nonblocking");
        let deadline = Instant::now() + Duration::from_millis(500);
        let mut connection_count = 1;
        while Instant::now() < deadline {
            match listener.accept() {
                Ok((mut bearer, _)) => {
                    connection_count += 1;
                    let read = bearer.read(&mut buffer).expect("read bearer probe");
                    assert!(
                        String::from_utf8_lossy(&buffer[..read])
                            .contains("Authorization: Bearer accepted\r\n")
                    );
                    let _ = bearer.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}");
                    break;
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(error) => panic!("observe replacement connection: {error}"),
            }
        }
        accepted.send(connection_count).expect("report connections");
    })
    .to_string();

    assert_eq!(
        probe_connection(
            &address,
            "/v1/models",
            "accepted",
            Duration::from_millis(250)
        ),
        ConnectionProbe::HealthFailed
    );
    assert_eq!(
        received
            .recv_timeout(Duration::from_secs(2))
            .expect("count"),
        1
    );
}

#[test]
fn unhealthy_and_bounded_responses_fail_within_deadline() {
    #[derive(Clone, Copy)]
    enum Scenario {
        UnreachableRoute,
        SlowDripHead,
        SlowDripBody,
        OversizedDeclaredBody,
        OversizedHead,
        TruncatedBodyEof,
        Non2xxHealth,
    }
    const CASES: &[(&str, Scenario, u64)] = &[
        ("stalled connect", Scenario::UnreachableRoute, 500),
        ("slow-drip head", Scenario::SlowDripHead, 500),
        ("slow-drip body", Scenario::SlowDripBody, 500),
        (
            "oversized declared body",
            Scenario::OversizedDeclaredBody,
            250,
        ),
        ("oversized response head", Scenario::OversizedHead, 250),
        ("truncated declared body", Scenario::TruncatedBodyEof, 250),
        ("non-2xx health response", Scenario::Non2xxHealth, 250),
    ];

    for &(label, scenario, max_ms) in CASES {
        let address = match scenario {
            Scenario::UnreachableRoute => "192.0.2.1:9".to_owned(),
            _ => spawn_tcp_fixture(move |listener| {
                let (mut stream, _) = listener.accept().expect("accept probe");
                let mut request = [0_u8; 1024];
                let _ = stream.read(&mut request);
                match scenario {
                    Scenario::UnreachableRoute => unreachable!(),
                    Scenario::SlowDripHead => {
                        for byte in b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}" {
                            if stream.write_all(&[*byte]).is_err() {
                                return;
                            }
                            std::thread::sleep(Duration::from_millis(20));
                        }
                    }
                    Scenario::SlowDripBody => {
                        if stream
                            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 16\r\n\r\n")
                            .is_err()
                        {
                            return;
                        }
                        for byte in b"0123456789abcdef" {
                            if stream.write_all(&[*byte]).is_err() {
                                return;
                            }
                            std::thread::sleep(Duration::from_millis(20));
                        }
                    }
                    Scenario::OversizedDeclaredBody => {
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
                            RESPONSE_BODY_LIMIT + 1
                        );
                        let _ = stream.write_all(resp.as_bytes());
                        std::thread::sleep(Duration::from_secs(1));
                    }
                    Scenario::OversizedHead => {
                        let _ = stream.write_all(&vec![b'X'; RESPONSE_HEAD_LIMIT + 1]);
                        std::thread::sleep(Duration::from_secs(1));
                    }
                    Scenario::TruncatedBodyEof => {
                        let _ =
                            stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 16\r\n\r\nshort");
                    }
                    Scenario::Non2xxHealth => {
                        let _ = stream.write_all(
                            b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n",
                        );
                    }
                }
            })
            .to_string(),
        };

        let started = Instant::now();
        let result = probe_connection_once(
            &address,
            "/v1/models",
            "key",
            Instant::now() + CANCELLABLE_ATTEMPT_TIMEOUT,
        );
        assert_eq!(result, ConnectionAttempt::HealthFailed, "{label}");
        assert!(
            started.elapsed() < Duration::from_millis(max_ms),
            "{label}: elapsed {:?} exceeded {max_ms}ms",
            started.elapsed()
        );
    }
}

#[test]
fn cancellation_joins_a_real_slow_drip_probe_without_retrying() {
    let connections = Arc::new(AtomicUsize::new(0));
    let server_connections = Arc::clone(&connections);
    let (entered, blocked) = mpsc::channel();
    let address = spawn_tcp_fixture(move |listener| {
        let (mut stream, _) = listener.accept().expect("accept canceled-drip probe");
        server_connections.fetch_add(1, Ordering::SeqCst);
        let mut request = [0_u8; 1024];
        let _ = stream.read(&mut request);
        entered.send(()).expect("announce slow-drip probe");
        for byte in b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}" {
            if stream.write_all(&[*byte]).is_err() {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    })
    .to_string();
    let cancellation = CancellationToken::new();
    let worker_cancellation = cancellation.clone();
    let worker = std::thread::spawn(move || {
        probe_connection_cancellable(
            &address,
            "/v1/models",
            "key",
            Duration::from_secs(30),
            &worker_cancellation,
        )
    });
    blocked
        .recv_timeout(Duration::from_secs(1))
        .expect("probe started");

    let started = Instant::now();
    cancellation.cancel();
    assert_eq!(
        worker.join().expect("worker joins"),
        ConnectionProbe::Canceled
    );
    assert!(started.elapsed() < Duration::from_millis(500));
    assert_eq!(connections.load(Ordering::SeqCst), 1);
}

#[test]
fn cancellation_at_validation_probe_start_prevents_the_probe() {
    let cancellation = CancellationToken::new();
    let worker_cancellation = cancellation.clone();
    let probe_cancellation = worker_cancellation.clone();
    let probes = Arc::new(AtomicUsize::new(0));
    let worker_probes = Arc::clone(&probes);
    let (entered, blocked) = mpsc::channel();
    let worker = std::thread::spawn(move || {
        probe_connection_with_probe(
            "127.0.0.1:1",
            "/v1/models",
            "key",
            Instant::now() + Duration::from_secs(30),
            &worker_cancellation,
            CANCELLABLE_ATTEMPT_TIMEOUT,
            |_, _, _, _| {
                entered.send(()).expect("announce probe boundary");
                if probe_cancellation.wait_timeout(Duration::from_secs(30)) {
                    ConnectionAttempt::HealthFailed
                } else {
                    worker_probes.fetch_add(1, Ordering::SeqCst);
                    ConnectionAttempt::Accepted
                }
            },
        )
    });
    blocked
        .recv_timeout(Duration::from_secs(1))
        .expect("paused");

    cancellation.cancel();
    assert_eq!(
        worker.join().expect("worker joins"),
        ConnectionProbe::Canceled
    );
    assert_eq!(probes.load(Ordering::SeqCst), 0);
}
