//! The `runvil-workshop` binary: the Runvil Workshop desktop app.
//!
//! Runs the workshop server in-process on a loopback listener with an
//! OS-assigned port and opens a Tauri window pointed at the in-process
//! listener's URL. Boot first connects the gateway: attach to a running
//! gateway through its gateway discovery file, or launch the sibling
//! `runvil-gateway` detached when none is running - a Workshop-only
//! install falls back to the explicit `workshop.toml` `[gateway]` config,
//! and with neither boot fails loud naming both remedies. The in-process
//! server then resolves the same endpoint itself. Closing the window
//! stops the in-process server only: the gateway is a separate process
//! and keeps running; the window menu's quit item is the one gesture
//! that also stops a local gateway.
//!
//! ## Invariants
//!
//! - The webview loads only the in-process server's exact origin; every
//!   other http(s) target opens in the system browser.
//! - The `main` window's Tauri capability is granted to that exact bound
//!   origin, built at setup, and never to a wildcard port.

// Release builds are a GUI app: no console window when launched from the
// installer. Debug builds keep the console so the eprintln diagnostics show.
// The tradeoff: in release those diagnostics have nowhere to print, so a
// boot failure also shows its error chain in a dialog (`boot_and_open`).
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

// The only unsafe module in the crate: the WebView2 COM surface that
// reads real OS paths out of dropped File objects and grants the
// microphone has no safe wrapper.
#[cfg(target_os = "windows")]
#[expect(unsafe_code, reason = "raw WebView2 COM has no safe wrapper")]
mod bridge;
mod config;
mod drops;
mod gateway;
#[cfg(target_os = "linux")]
mod linux_media;
mod navigation;
mod quit;
#[cfg(test)]
mod test_support;
mod window_state;

use std::env;
use std::error::Error;
use std::ffi::OsStr;
use std::process::{self, ExitCode};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use anyhow::Context as _;
use rand::Rng as _;
#[cfg(target_os = "macos")]
use tauri::TitleBarStyle;
use tauri::ipc::CapabilityBuilder;
use tauri::{App, AppHandle, Manager as _, RunEvent, WebviewUrl, WebviewWindowBuilder};
#[cfg(not(target_os = "windows"))]
use tauri::{DragDropEvent, WindowEvent};
use tauri_plugin_dialog::{DialogExt as _, MessageDialogKind};
use tauri_plugin_opener::OpenerExt as _;
use url::Url;
use workshop_server_api::{ServerConfig, ServerHandle, TOKEN_QUERY, Termination};

use crate::gateway::{GatewaySupervisor, SupervisorShutdown};
use crate::navigation::Navigation;

/// How long the app waits for the in-process server's health endpoint
/// before giving up.
const HEALTH_TIMEOUT: Duration = Duration::from_secs(15);

/// The managed slot holding the server until the `RunEvent::Exit` handler
/// shuts it down. `shutdown` consumes the handle, so the slot hands it over
/// exactly once.
type ServerSlot = Mutex<Option<ServerHandle>>;

/// The managed local-sidecar supervisor, absent for an explicit LAN Gateway.
type GatewaySupervisorSlot = Mutex<Option<GatewaySupervisor>>;

/// The permission set the workshop page holds. The grant itself is built
/// in setup with the exact bound port: the OS assigns the port at boot, so
/// no capability file can name the origin.
const WINDOW_PERMISSIONS: &[&str] = &[
    "core:default",
    "core:window:default",
    "core:window:allow-minimize",
    "core:window:allow-close",
    "core:window:allow-start-dragging",
    "core:window:allow-toggle-maximize",
    "core:webview:allow-set-webview-zoom",
    "core:event:default",
    "dialog:allow-open",
    "dialog:allow-save",
    "updater:default",
    "process:allow-restart",
    "allow-desktop-update-supported",
    "allow-quit",
];

fn main() -> ExitCode {
    // `runvil-workshop --version`: print the version and exit, without
    // booting the server or opening a window. The release workflows smoke-test
    // the installed package with it. The release build is GUI-subsystem on
    // Windows, but a piped or inherited stdout still receives the line.
    if env::args_os().any(|arg| arg == "--version") {
        println!("runvil-workshop {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }
    // `runvil-workshop --plugins`: print each library Plugin this
    // installation loads, as its name and its version, and exit, without
    // booting the server or opening a window. A library that does not load
    // goes to stderr with the reason. Workshop keeps no log, so this is how
    // a person sees why an agent has no file tools, no shell, or no web
    // tools, and the release workflows check the installed Plugins with it.
    if env::args_os().any(|arg| arg == "--plugins") {
        let directory = match config::load() {
            Ok(config) => config.agents.plugins,
            Err(error) => {
                eprintln!("{error:?}");
                return ExitCode::FAILURE;
            }
        };
        let Some(directory) = directory else {
            eprintln!("this installation names no Plugin directory");
            return ExitCode::FAILURE;
        };
        return match workshop_server_api::list_plugin_dir(&directory) {
            Ok(listing) => {
                for line in &listing.loaded {
                    println!("{line}");
                }
                for line in &listing.failed {
                    eprintln!("{line}");
                }
                ExitCode::SUCCESS
            }
            Err(error) => {
                eprintln!(
                    "cannot read the Plugin directory {}: {error}",
                    directory.display()
                );
                ExitCode::FAILURE
            }
        };
    }

    let builder = tauri::Builder::default()
        // Registered first so a second launch exits inside `build`, before
        // its own setup could spawn a second in-process server and race
        // the first instance's gateway attach.
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            if let Some(window) = app.get_webview_window("main") {
                let _ = window.unminimize();
                let _ = window.set_focus();
            }
        }))
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_process::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .invoke_handler(tauri::generate_handler![
            desktop_update_supported,
            quit::quit
        ])
        .on_menu_event(quit::handle_menu_event)
        .setup(boot_and_open);
    // Off Windows, OS file drops arrive as Tauri's own drag-drop event and
    // are dispatched into the same runvil:file-drop grant flow. On
    // Windows the drag-drop handler is disabled (see boot_and_open) and drops
    // arrive over the WebView2 web-message bridge instead.
    #[cfg(not(target_os = "windows"))]
    let builder = builder.on_window_event(|window, event| {
        if let WindowEvent::DragDrop(DragDropEvent::Drop { paths, .. }) = event
            && let Some(webview) = window.get_webview_window(window.label())
        {
            drops::dispatch_file_drop(&webview, paths);
        }
    });
    let app = match builder
        .build(tauri::generate_context!())
        .context("build the desktop application")
    {
        Ok(app) => app,
        Err(error) => {
            eprintln!("{error:?}");
            return ExitCode::FAILURE;
        }
    };
    app.run(|handle, event| {
        if let RunEvent::Exit = event {
            stop_supervisor(handle);
            if let Some(server) = handle
                .try_state::<ServerSlot>()
                .and_then(|slot| slot.lock().unwrap_or_else(PoisonError::into_inner).take())
            {
                match server.shutdown() {
                    Ok(Termination::Graceful) => {}
                    Ok(termination) => {
                        eprintln!(
                            "the workshop server was forced down past its drain window: {termination:?}"
                        );
                    }
                    Err(error) => {
                        eprintln!("could not shut the workshop server down cleanly: {error:?}");
                    }
                }
            }
        }
    });
    ExitCode::SUCCESS
}

fn update_supported(os: &str, appimage: Option<&OsStr>) -> bool {
    os != "linux" || appimage.is_some_and(|value| !value.is_empty())
}

#[tauri::command]
fn desktop_update_supported() -> bool {
    update_supported(env::consts::OS, env::var_os("APPIMAGE").as_deref())
}

/// Takes any managed local-sidecar supervisor, shuts it down within its
/// budget, and reports any non-clean join.
pub(crate) fn stop_supervisor(app: &AppHandle) {
    let supervisor = app
        .try_state::<GatewaySupervisorSlot>()
        .and_then(|slot| slot.lock().unwrap_or_else(PoisonError::into_inner).take());
    report_supervisor_shutdown(supervisor.map(GatewaySupervisor::shutdown));
}

/// Reports a supervisor shutdown that did not join cleanly. `None` means
/// there was no supervisor, or quit already stopped it.
fn report_supervisor_shutdown(supervisor: Option<SupervisorShutdown>) {
    match supervisor {
        Some(SupervisorShutdown::Joined) | None => {}
        Some(SupervisorShutdown::Panicked) => {
            eprintln!("the gateway supervisor panicked during shutdown");
        }
        Some(SupervisorShutdown::Detached) => {
            eprintln!("the gateway supervisor exceeded its shutdown budget and was detached");
        }
    }
}

/// The setup hook: connects the gateway (attach or launch), boots the
/// in-process server, installs the window's exact-port capability and the
/// menu, and opens the window on the server's URL. A failure after the
/// server spawns shuts the server down before reporting. A boot failure
/// prints its full error chain, shows it in an error dialog, and exits the
/// process directly once the dialog closes: a release build on Windows has
/// no console, and returning `Err` would surface as Tauri's "Failed to
/// setup app" panic, losing the chain and the failure exit code. The hook
/// returns while the dialog is up, because some platforms run dialogs on
/// the event loop.
fn boot_and_open(app: &mut App) -> Result<(), Box<dyn Error>> {
    let booted = (|| -> anyhow::Result<_> {
        let mut config = config::load().context("load the workshop configuration")?;
        let token = require_token(&mut config.server);
        let sidecar = gateway::ensure_gateway(&config).context("connect to the gateway")?;
        let server =
            workshop_server_api::spawn(config).context("start the in-process workshop server")?;
        let sidecar = gateway::reconcile_publication(sidecar, server.initial_gateway_identity());
        let ready = (|| -> anyhow::Result<_> {
            workshop_server_api::discovery::wait_for_health(server.url(), HEALTH_TIMEOUT)
                .context("wait for the in-process workshop server")?;
            let url = Url::parse(server.url()).context("parse the workshop URL")?;
            let supervisor = gateway::supervise(sidecar.as_ref(), server.gateway_updater())
                .context("supervise the local gateway")?;
            Ok((url, supervisor))
        })();
        match ready {
            Ok((url, supervisor)) => Ok((server, url, token, sidecar, supervisor)),
            Err(error) => {
                if let Err(shutdown_error) = server.shutdown() {
                    eprintln!("{shutdown_error:?}");
                }
                Err(error)
            }
        }
    })();

    let (server, url, token, sidecar, supervisor) = match booted {
        Ok(booted) => booted,
        Err(error) => {
            eprintln!("{error:?}");
            #[expect(
                clippy::exit,
                reason = "an Err from the setup hook becomes Tauri's \"Failed to setup app\" panic, \
                          which loses the error chain and the failure exit code"
            )]
            app.dialog()
                .message(format!("{error:?}"))
                .title("Runvil could not start")
                .kind(MessageDialogKind::Error)
                .show(|_| process::exit(1));
            return Ok(());
        }
    };

    // The capability must exist before the window does: the
    // authority resolves a window's grants at creation.
    app.add_capability(window_capability(&url))?;
    app.manage(GatewaySupervisorSlot::new(supervisor));
    app.manage(ServerSlot::new(Some(server)));
    quit::install_menu(app, sidecar.is_some())?;

    // Creates the workshop window on `url`: hidden while built so the
    // window-state restore never flashes, undecorated on Windows where the
    // custom HTML title bar replaces the native frame, overlay-titled on
    // macOS where the native traffic lights float over the custom bar's left
    // edge (the bar hides its Windows-style control cluster there), decorated
    // on Linux, restored to the open workspace file's saved geometry, then
    // shown. The saver that writes geometry back into the file is installed
    // before the show, so the first layout pass is saved.
    let server_origin = url.origin();
    let opener = app.handle().clone();
    let builder = WebviewWindowBuilder::new(app, "main", WebviewUrl::External(entry(&url, &token)))
        .title("Runvil")
        .inner_size(1024.0, 768.0)
        .visible(false)
        .on_navigation(move |target| {
            match navigation::classify_navigation(&server_origin, target.as_str()) {
                Navigation::Allow => true,
                Navigation::OpenExternally => {
                    if let Err(error) = opener.opener().open_url(target.as_str(), None::<&str>) {
                        eprintln!("could not open {target} in the system browser: {error}");
                    }
                    false
                }
            }
        });
    // Tauri's drag-drop handler suppresses HTML5 drag events on Windows
    // (https://github.com/tauri-apps/tauri/issues/15138), so Windows keeps
    // the handler off and takes Explorer drops over the WebView2
    // web-message bridge instead (bridge.rs).
    #[cfg(target_os = "windows")]
    let builder = builder.disable_drag_drop_handler();
    // macOS gets VS Code's overlay treatment: the native traffic lights
    // float over the webview's top-left with no native title bar, and the
    // custom HTML bar hides its Windows-style control cluster
    // (window-chrome.ts) and insets its left region clear of the lights.
    #[cfg(target_os = "macos")]
    let builder = builder
        .title_bar_style(TitleBarStyle::Overlay)
        .hidden_title(true);
    let window = builder.build()?;
    // An attach failure only degrades Explorer drops and the mic grant,
    // never the app.
    #[cfg(target_os = "windows")]
    if let Err(error) = bridge::attach(&window) {
        eprintln!(
            "could not attach the WebView2 bridge; Explorer drops and the microphone grant are unavailable: {error}"
        );
    }
    #[cfg(target_os = "linux")]
    if let Err(error) = linux_media::grant_media_permissions(&window) {
        eprintln!(
            "could not enable WebKitGTK media capture; the microphone is unavailable: {error}"
        );
    }
    // Decorations come off after construction, not at build time: the
    // Groupy-compatible title bar pattern proven by other Tauri apps.
    #[cfg(target_os = "windows")]
    window.set_decorations(false)?;
    // Geometry comes from the workspace file through the server. The
    // server is healthy by now (boot waited on it), so the fetch is a
    // loopback round trip; a failure leaves the default geometry and is
    // reported, never fatal.
    window_state::attach(&window, &url, &token);
    window.show()?;
    Ok(())
}

/// The `main` window's capability: the permission set granted to the
/// exact loopback origin the in-process server bound. Building it in
/// setup is what lets the bind stay an OS-assigned port - a capability
/// file could name only a wildcard port, which would hand the window's
/// Tauri API surface to any other loopback server on the machine.
fn window_capability(url: &Url) -> CapabilityBuilder {
    let builder = CapabilityBuilder::new("workshop-main")
        .local(false)
        .remote(url.origin().ascii_serialization())
        .window("main");
    WINDOW_PERMISSIONS
        .iter()
        .copied()
        .fold(builder, CapabilityBuilder::permission)
}

fn require_token(server: &mut ServerConfig) -> String {
    let mut rng = rand::rng();
    let token = format!("{:016x}{:016x}", rng.random::<u64>(), rng.random::<u64>());
    server.token = Some(token.clone());
    token
}

fn entry(url: &Url, token: &str) -> Url {
    let mut entry = url.clone();
    entry.query_pairs_mut().append_pair(TOKEN_QUERY, token);
    entry
}
#[cfg(test)]
mod tests {
    use tauri::ipc::RuntimeCapability as _;
    use tauri::utils::acl::capability::CapabilityFile;

    use super::*;

    #[test]
    fn a_fresh_token_goes_to_the_server_config_and_the_window_enters_with_it() {
        let url = url::Url::parse("http://127.0.0.1:49152/").expect("the URL parses");
        let mut server = ServerConfig::default();
        let token = require_token(&mut server);

        assert_eq!(
            (
                u128::from_str_radix(&token, 16).map(|value| format!("{value:032x}")),
                server.token.as_deref(),
                entry(&url, &token).to_string(),
            ),
            (
                Ok(token.clone()),
                Some(token.as_str()),
                format!("http://127.0.0.1:49152/?tkn={token}"),
            )
        );
        assert_ne!(require_token(&mut ServerConfig::default()), token);
    }

    #[test]
    fn crate_is_named_workshop() {
        assert_eq!(env!("CARGO_PKG_NAME"), "workshop");
    }

    const UPDATE_SUPPORT_CASES: &[(&str, &str, Option<&str>, bool)] = &[
        ("linux no env", "linux", None, false),
        ("linux empty env", "linux", Some(""), false),
        (
            "linux appimage",
            "linux",
            Some("/tmp/Runvil.AppImage"),
            true,
        ),
        ("windows", "windows", None, true),
        ("macos", "macos", None, true),
    ];

    #[test]
    fn linux_updates_require_an_appimage_runtime() {
        for &(label, os, appimage, expected) in UPDATE_SUPPORT_CASES {
            assert_eq!(
                update_supported(os, appimage.map(OsStr::new)),
                expected,
                "{label}"
            );
        }
    }

    #[test]
    fn the_window_capability_names_the_exact_bound_origin() {
        let url = Url::parse("http://127.0.0.1:49152/").expect("the URL parses");
        let CapabilityFile::Capability(capability) = window_capability(&url).build() else {
            panic!("the builder produces a single capability");
        };
        assert!(
            !capability.local,
            "the window loads no local content; the grant is remote-only"
        );
        let remote = capability.remote.expect("the remote origins are set");
        assert_eq!(
            remote.urls,
            vec!["http://127.0.0.1:49152".to_string()],
            "the grant names the exact bound origin - a wildcard port would hand \
             the Tauri API surface to any loopback server"
        );
        assert_eq!(capability.windows, vec!["main".to_string()]);
        let permissions = format!("{:?}", capability.permissions);
        for permission in WINDOW_PERMISSIONS {
            assert!(
                permissions.contains(permission),
                "the capability includes {permission}"
            );
        }
    }

    #[test]
    fn the_window_grants_both_native_pickers() {
        // Open Workspace from File... uses the open picker; Save Workspace
        // As... and Duplicate Workspace... use the save picker. A missing
        // grant fails silently in the webview as a canceled dialog.
        for permission in ["dialog:allow-open", "dialog:allow-save"] {
            assert!(
                WINDOW_PERMISSIONS.contains(&permission),
                "the page needs {permission} for its File menu pickers"
            );
        }
    }

    #[test]
    fn every_supervisor_outcome_reports_without_stopping_teardown() {
        for outcome in [
            SupervisorShutdown::Joined,
            SupervisorShutdown::Panicked,
            SupervisorShutdown::Detached,
        ] {
            report_supervisor_shutdown(Some(outcome));
        }
    }
}
