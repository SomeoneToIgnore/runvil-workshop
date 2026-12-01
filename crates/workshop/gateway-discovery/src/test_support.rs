#![cfg(test)]
//! Shared test fixtures for `workshop-gateway-discovery` unit tests.

use std::io::{Read, Write as _};
use std::net::{SocketAddr, TcpListener};
use std::sync::mpsc;

use crate::GatewayDiscoveryFile;

/// The test process's own image name, so the pid and image checks
/// pass and the test reaches the probe under test.
pub(crate) fn own_image_name() -> String {
    std::env::current_exe()
        .expect("current exe")
        .file_name()
        .expect("the exe has a file name")
        .to_string_lossy()
        .into_owned()
}

/// A gateway discovery file pointing at the test process itself.
pub(crate) fn live_file(port: u16, api_key: &str) -> GatewayDiscoveryFile {
    GatewayDiscoveryFile {
        port,
        api_key: api_key.to_owned(),
        pid: std::process::id(),
        epoch: 1_757_000_000,
        version: "0.2.0".to_owned(),
        started_at: "2026-09-03T12:00:00Z".to_owned(),
    }
}

/// A pid guaranteed dead: a short-lived child, reaped and dropped so
/// no handle keeps the process object alive.
pub(crate) fn dead_pid() -> u32 {
    let mut child = std::process::Command::new(std::env::current_exe().expect("current exe"))
        .arg("--list")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn a short-lived child");
    let pid = child.id();
    child.wait().expect("the child exits");
    drop(child);
    pid
}

/// Binds a loopback listener on an ephemeral port and runs `serve` on a
/// background thread.
pub(crate) fn spawn_tcp_fixture(serve: impl FnOnce(TcpListener) + Send + 'static) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind fixture");
    let addr = listener.local_addr().expect("fixture address");
    std::thread::spawn(move || serve(listener));
    addr
}

/// A fixture gateway: answers `GET /health` with 200 and the key
/// probe with 200 only when the bearer matches `expected_key`.
pub(crate) fn fixture_gateway(expected_key: &'static str) -> u16 {
    spawn_tcp_fixture(move |listener| {
        while let Ok((mut stream, _)) = listener.accept() {
            for _ in 0..2 {
                let mut buffer = [0_u8; 1024];
                let Ok(read) = stream.read(&mut buffer) else {
                    break;
                };
                let request = String::from_utf8_lossy(&buffer[..read]);
                let accepted = request.starts_with("GET /health ")
                    || request.contains(&format!("Authorization: Bearer {expected_key}\r\n"));
                let response = if accepted {
                    &b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}"[..]
                } else {
                    &b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n"[..]
                };
                if stream.write_all(response).is_err() {
                    break;
                }
            }
        }
    })
    .port()
}

/// A fixture gateway recording each request and answering with `response`.
pub(crate) fn canned_gateway(response: &'static [u8]) -> (SocketAddr, mpsc::Receiver<String>) {
    let (requests, received) = mpsc::channel();
    let addr = spawn_tcp_fixture(move |listener| {
        while let Ok((mut stream, _)) = listener.accept() {
            let mut buffer = [0_u8; 1024];
            if let Ok(read) = stream.read(&mut buffer) {
                let _ = requests.send(String::from_utf8_lossy(&buffer[..read]).into_owned());
            }
            let _ = stream.write_all(response);
        }
    });
    (addr, received)
}
