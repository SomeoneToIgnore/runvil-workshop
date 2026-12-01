//! The window menu and quit-everything gesture, shared by the native menu's
//! quit item and the SPA's File > Exit row (the `quit` command): one
//! stop-then-shutdown-then-exit path so the two cannot diverge. The path
//! first stops the local-sidecar supervisor, so nothing relaunches the
//! gateway this gesture is about to stop. When boot attached to or
//! launched a local sidecar gateway, the path then posts the gateway's
//! `/shutdown` through the server's current validated Gateway snapshot, so
//! one gesture stops the window, the in-process server, and the Gateway.
//! Attached to a LAN Gateway through explicit config, there is no
//! supervisor and the snapshot grants no shutdown authority, so the gesture
//! stops the desktop app only.

use std::sync::PoisonError;

use tauri::menu::{MenuBuilder, MenuEvent, MenuItemBuilder, SubmenuBuilder};
use tauri::{App, AppHandle, Manager as _, Wry};
use workshop_server_api::{GatewayUpdater, ServerHandle};

use crate::ServerSlot;

/// The quit item's menu id, matched by the event handler.
const QUIT_MENU_ID: &str = "quit-runvil";

/// The quit item's accelerator. macOS keeps `CmdOrCtrl+Q`, the platform's
/// quit gesture. Windows and Linux have none: Ctrl+Q opens View in the SPA
/// (the Open View... row), so quitting there goes through the SPA's File >
/// Exit row and the `quit` command.
fn quit_accelerator(macos: bool) -> Option<&'static str> {
    macos.then_some("CmdOrCtrl+Q")
}

/// Builds and installs the app menu. A local sidecar makes the quit item
/// stop both products; a configured LAN Gateway makes it stop only the desktop app.
///
/// # Errors
/// Returns an error when the menu cannot be built or installed.
pub(crate) fn install_menu(app: &App, has_sidecar: bool) -> tauri::Result<()> {
    let label = if has_sidecar {
        "Quit Runvil and Gateway"
    } else {
        "Quit Runvil"
    };
    let mut quit = MenuItemBuilder::with_id(QUIT_MENU_ID, label);
    if let Some(accelerator) = quit_accelerator(cfg!(target_os = "macos")) {
        quit = quit.accelerator(accelerator);
    }
    let quit = quit.build(app)?;
    // Setting a menu replaces the stock one wholesale, so macOS
    // re-declares the default layout (app, File, Edit, View, Window) with
    // the stock Quit swapped for the quit-everything item. Windows and
    // Linux get the single File submenu; the Windows window is
    // undecorated, so the menu bar is hidden there, and with no
    // accelerator (Ctrl+Q opens View there) the SPA's File > Exit row is
    // the gesture.
    #[cfg(target_os = "macos")]
    let menu = {
        let app_menu = SubmenuBuilder::new(app, "Runvil")
            .about(None)
            .separator()
            .services()
            .separator()
            .hide()
            .hide_others()
            .show_all()
            .separator()
            .item(&quit)
            .build()?;
        let file = SubmenuBuilder::new(app, "File").close_window().build()?;
        let edit = SubmenuBuilder::new(app, "Edit")
            .undo()
            .redo()
            .separator()
            .cut()
            .copy()
            .paste()
            .select_all()
            .build()?;
        let view = SubmenuBuilder::new(app, "View").fullscreen().build()?;
        let window = SubmenuBuilder::new(app, "Window")
            .minimize()
            .maximize()
            .separator()
            .close_window()
            .build()?;
        MenuBuilder::new(app)
            .items(&[&app_menu, &file, &edit, &view, &window])
            .build()?
    };
    #[cfg(not(target_os = "macos"))]
    let menu = {
        let file = SubmenuBuilder::new(app, "File").item(&quit).build()?;
        MenuBuilder::new(app).item(&file).build()?
    };
    let _previous = app.set_menu(menu)?;
    Ok(())
}

/// Handles the quit item by running the shared stop-then-shutdown-then-exit
/// path (`quit_everything`), the same path the SPA's File > Exit row
/// invokes through the `quit` command.
pub(crate) fn handle_menu_event(app: &AppHandle<Wry>, event: MenuEvent) {
    let MenuEvent { id } = event;
    if id != QUIT_MENU_ID {
        return;
    }
    quit_everything(app);
}

/// The shutdown-request half: asks the server's current validated local
/// Gateway snapshot to post `/shutdown`. A configured LAN Gateway grants
/// no shutdown authority, so its snapshot sends nothing. A refused or
/// undeliverable request is reported and quit proceeds anyway - quit
/// always works, even when the Gateway is wedged.
fn request_gateway_shutdown(gateway: Option<GatewayUpdater>) {
    if let Some(gateway) = gateway
        && let Err(error) = gateway.request_shutdown()
    {
        eprintln!(
            "the gateway did not accept the shutdown request; quitting the desktop app anyway: {error}"
        );
    }
}

/// The shared stop-then-shutdown-then-exit path: stop the supervisor first so
/// nothing relaunches the gateway this gesture is about to stop, request the
/// local Gateway's shutdown, then exit the desktop app (the `RunEvent::Exit`
/// handler stops the in-process server and finds the supervisor slot empty).
fn quit_everything(app: &AppHandle<Wry>) {
    crate::stop_supervisor(app);

    let gateway = app.try_state::<ServerSlot>().and_then(|slot| {
        slot.lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .map(ServerHandle::gateway_updater)
    });
    request_gateway_shutdown(gateway);
    app.exit(0);
}

/// The `quit` command behind the SPA's File > Exit row. It runs the same
/// stop-then-shutdown-then-exit path as the native menu's quit item so the
/// two gestures cannot diverge; a plain `process.exit` from the webview
/// would strand the sidecar gateway.
#[tauri::command]
#[expect(
    clippy::needless_pass_by_value,
    reason = "a Tauri command handler receives the app handle by value"
)]
pub(crate) fn quit(app: AppHandle<Wry>) {
    quit_everything(&app);
}

#[cfg(test)]
#[path = "quit-tests.rs"]
mod tests;
