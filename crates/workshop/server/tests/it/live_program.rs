//! The Workshop program started beside a running Gateway: it finds that
//! Gateway through the Gateway's discovery file, reports its address,
//! refuses a request without its token, and a chat with the built-in agent
//! gets a reply.
//!
//! The one test here opens the program's window through `tauri-driver`, as
//! `live_window` does, on a display of its own and a message bus of its
//! own, so that no window opens on the person's screen and the program
//! cannot hand over to a Workshop the person has open. It reads the
//! server's token from the window's address. It needs `setsid`,
//! `xvfb-run`, `dbus-run-session`, `tauri-driver` and `WebKitWebDriver`,
//! so it runs on Linux only. It is ignored unless asked for:
//!
//! ```text
//! RUNVIL_E2E_GATEWAY=http://127.0.0.1:8189/v1 \
//! RUNVIL_E2E_GATEWAY_HOME=<home folder of the running Gateway> \
//! RUNVIL_E2E_WORKSHOP_BIN=<path to runvil-workshop> \
//!     cargo nextest run -p workshop-server -E 'test(live_program::)' --run-ignored ignored-only
//! ```
//!
//! `RUNVIL_E2E_GATEWAY_HOME` is the home folder the running Gateway was
//! started with. The program is started with the same one, since that is
//! where it looks for the Gateway's discovery file.

// clippy.toml's allow-expect-in-tests covers #[test] functions only, not
// the helpers they share; failing a test by panicking with the invariant
// named is exactly what these are for.
#![expect(
    clippy::expect_used,
    reason = "test helpers fail by panicking with the invariant named"
)]

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use serde_json::{Value, json};
use workshop_server::TOKEN_QUERY;

use crate::common::{JsonSocket, plugin_dir};
use crate::live::STEP;
use crate::live_window::Window;

/// A program this suite started, in a session of its own with every
/// process it starts. All of them are killed when the value is dropped.
pub(crate) struct OwnSession(Child);

impl OwnSession {
    /// The id of the session the program leads, which is its process id.
    fn session(&self) -> String {
        self.0.id().to_string()
    }

    /// The ids of the processes in the program's session.
    fn processes(&self) -> Vec<String> {
        let listed = Command::new("pgrep")
            .args(["-s", &self.session()])
            .output()
            .expect("pgrep runs");
        String::from_utf8_lossy(&listed.stdout)
            .split_whitespace()
            .map(str::to_owned)
            .collect()
    }
}

impl Drop for OwnSession {
    fn drop(&mut self) {
        // The program runs under three wrappers, and its message bus
        // starts helpers of its own, so the whole session goes.
        let _ = Command::new("pkill")
            .args(["-KILL", "-s", &self.session()])
            .status();
        let _ = self.0.wait();
        // A killed process takes a moment to go. Waiting here means the
        // test leaves nothing running behind it.
        for _ in 0..50 {
            if self.processes().is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

/// Starts `command` in `folder`, with the home folder `home`, in a
/// session of its own, on a display and a message bus of its own.
pub(crate) fn own_session(folder: &Path, home: &str, command: &[&str]) -> OwnSession {
    let log = |name: &str| {
        Stdio::from(std::fs::File::create(folder.join(name)).expect("the log file creates"))
    };
    // `setsid` makes the child the leader of a new session, so the
    // session's id is the child's process id.
    let child = Command::new("setsid")
        .args(["dbus-run-session", "--", "xvfb-run", "-a"])
        .args(command)
        .env("HOME", home)
        // With these two, a window can only be drawn on the display that
        // `xvfb-run` makes, never on the person's own session.
        .env_remove("WAYLAND_DISPLAY")
        .env("GDK_BACKEND", "x11")
        .current_dir(folder)
        .stdin(Stdio::null())
        .stdout(log("stdout.log"))
        .stderr(log("stderr.log"))
        .spawn()
        .expect("the program starts");
    OwnSession(child)
}

/// A new folder for the Workshop program to start in. The program reads
/// the first `workshop.toml` it finds, beside itself and then in the
/// folder it starts in, and keeps its state beside that file.
/// [`workshop_program`] refuses a program with a file beside it, so the
/// program reads this one. The file must name a Gateway; this one names
/// an address nothing listens on, so a Gateway the program uses can only
/// be one it found through a discovery file or started itself.
pub(crate) fn settings_folder() -> tempfile::TempDir {
    let folder = tempfile::TempDir::new().expect("tempdir");
    std::fs::write(
        folder.path().join("workshop.toml"),
        format!(
            "[gateway]\nbase_url = \"http://127.0.0.1:1\"\napi_key = \"unused\"\n\n\
             [agents]\nplugins = {:?}\n",
            plugin_dir().display().to_string()
        ),
    )
    .expect("the settings file writes");
    folder
}

/// The Workshop program the environment names. A `workshop.toml` beside
/// the program would win over the one in [`settings_folder`], and the
/// tests would then run on that file's settings and keep their state
/// beside it. So a program with such a file is refused.
pub(crate) fn workshop_program() -> String {
    let program = std::env::var("RUNVIL_E2E_WORKSHOP_BIN")
        .expect("RUNVIL_E2E_WORKSHOP_BIN is the Workshop program to start");
    // Workshop looks beside the file a link leads to, so the link is
    // followed here too.
    let real = std::fs::canonicalize(&program).unwrap_or_else(|_| PathBuf::from(&program));
    let beside = real.with_file_name("workshop.toml");
    assert!(
        !beside.exists(),
        "RUNVIL_E2E_WORKSHOP_BIN names a program with {} beside it, which Workshop reads before \
         the test's own settings; name a copy of the program in a folder of its own",
        beside.display()
    );
    program
}

#[tokio::test]
#[ignore = "drives the Workshop window; needs a running Gateway, tauri-driver and WebKitWebDriver; set RUNVIL_E2E_GATEWAY, RUNVIL_E2E_GATEWAY_HOME and RUNVIL_E2E_WORKSHOP_BIN"]
async fn the_workshop_program_reports_the_running_gateways_address_and_its_chat_replies() {
    let root = std::env::var("RUNVIL_E2E_GATEWAY").expect("RUNVIL_E2E_GATEWAY is the API root");
    let gateway = root
        .trim_end_matches('/')
        .trim_end_matches("/v1")
        .to_owned();
    let home = std::env::var("RUNVIL_E2E_GATEWAY_HOME")
        .expect("RUNVIL_E2E_GATEWAY_HOME is the running Gateway's home folder");
    let client = reqwest::Client::new();
    assert!(
        client
            .get(format!("{gateway}/health"))
            .send()
            .await
            .is_ok_and(|health| health.status().is_success()),
        "a Gateway must be running at {gateway} before this test starts"
    );

    let window = Window::open(&home).await;
    let token = window
        .when(&format!(
            "return new URLSearchParams(location.search).get({TOKEN_QUERY:?});"
        ))
        .await;
    let token = token
        .as_str()
        .expect("the window's address carries the token");
    let workshop = window.script("return location.host;").await;
    let workshop = workshop.as_str().expect("the window's page has a host");
    let tokenless = client
        .get(format!("http://{workshop}/gateway/origin"))
        .send()
        .await
        .expect("Workshop answers a request without the token");
    assert_eq!(tokenless.status(), reqwest::StatusCode::UNAUTHORIZED);

    let reported = tokio::time::timeout(STEP, async {
        loop {
            let origin = client
                .get(format!(
                    "http://{workshop}/gateway/origin?{TOKEN_QUERY}={token}"
                ))
                .send()
                .await;
            if let Ok(origin) = origin
                && let Ok(body) = origin.json::<Value>().await
                && body["origin"] == gateway.as_str()
            {
                return body;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    })
    .await
    .expect("Workshop reports the running Gateway's address within the deadline");
    assert_eq!(reported["origin"], gateway.as_str());

    let mut socket =
        JsonSocket::connect(&format!("ws://{workshop}/agents/ws?{TOKEN_QUERY}={token}")).await;
    assert_eq!(socket.recv_json().await["type"], "agents");
    socket
        .send_json(&json!({ "type": "launch", "agent": "chat" }))
        .await;
    let event = |kind: &'static str| {
        move |frame: &Value| {
            assert_ne!(
                frame["type"], "error",
                "no error frame may come before `{kind}`: {frame}"
            );
            frame["type"] == "agent_event" && frame["event"]["kind"] == kind
        }
    };
    socket.recv_until(STEP, event("awaiting_input")).await;
    socket
        .send_json(&json!({ "type": "input_response", "text": "Reply with one short greeting." }))
        .await;
    let reply = socket.recv_until(STEP, event("agent_message")).await;
    assert!(
        reply["event"]["content"]
            .as_str()
            .is_some_and(|text| !text.trim().is_empty()),
        "the chat's run gets a reply through the Gateway the program found: {reply}"
    );
    socket.close().await;
}
