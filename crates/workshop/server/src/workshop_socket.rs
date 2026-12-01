//! The `/ws` WebSocket endpoint: one persistent socket for the
//! workshop's downstream JSON - unsolicited status updates from the
//! status bus, model catalog pushes, and workbench snapshots - plus the
//! inbound Model-menu events.
//!
//! A client upgrades `GET /ws` once. The Model-menu events arrive on
//! that socket. `{"type":"select_model","model":"..."}` selects the
//! chat model: the menu validates the id against the retained catalog and
//! publishes the fresh workbench snapshot, handled inline because a map
//! lookup and a broadcast send cost microseconds; an unknown model is
//! refused with an `error` frame. `{"type":"switch_profile","name":...}`
//! selects a gateway profile (`null` selects no profile): `begin_switch`
//! publishes the pending snapshot (`switching` set, `chat_ready` false)
//! before the frame handler returns, and the selection itself runs on
//! its own task - it persists the selection on the gateway, restarts a
//! supervised sidecar when the gateway must reload, reports each step as
//! determinate status-bar progress, refetches the profile state and model
//! catalog, and settles the menu. A second switch while one runs is
//! refused with an `error` frame. Both events echo an `id` on their
//! refusals when the frame included one. A frame that is not a
//! well-formed menu event is answered with an `error` frame and the
//! session continues. Chat itself is on the `/agents/ws` socket, served
//! by the sessions subsystem.
//!
//! One task owns the socket: a single `select!` loop reads inbound frames
//! and writes every outbound frame itself - no outbox channel, no writer
//! task. Status updates from the status subsystem, catalog pushes and
//! workbench snapshots from the menu subsystem flow as they publish. On
//! connect the session first sends the retained status, catalog, and
//! workbench snapshots, honoring the delivery contract's resend promise
//! (see `workshop-protocol`) - the UI boots from this socket alone, with
//! zero HTTP state fetches; after that the buses forward as they publish,
//! and a session too slow to drain them skips ahead to the newest
//! snapshot rather than slowing the producers.
//!
//! The status channel is reached through the subsystem registry
//! ([`SocketState::registry`]), not named directly: an unregistered
//! slot degrades the session to no status frames rather than failing it.

use std::ops::Deref;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use axum::Router;
use axum::extract::State;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use serde::Deserialize as _;
use serde_json::Value;
use workshop_gateway::{
    GatewayClient, GatewaySnapshot, SwitchResponse, refresh_catalog, refresh_profiles,
};
use workshop_menu::{CatalogBus, MenuBus, MenuHandles, SwitchOutcome};
use workshop_protocol::{Activity, SelectModelFrame, SwitchProfileFrame};
use workshop_registry::{Push, Registration, Registry, RouteRegistrarAdapter, StatusChannel};
use workshop_support::recv_or_pending;

use crate::error::AppError;
use crate::websocket::{SocketState, encode_frame, forward_broadcast, send_error, send_frame};

/// How long a profile switch waits for a relaunched sidecar gateway to
/// publish a replacement generation serving the selection before the
/// switch fails. Model downloads never run inside this window (the boot
/// load publishes its listener first), so it covers process exit, the
/// supervisor's relaunch, and the bind.
const DEFAULT_RESTART_BOUND: Duration = Duration::from_secs(90);

/// The status-bar text while a selection runs; the bar stays busy under
/// it until the switch settles with its own terminal frame.
const SWITCHING_LABEL: &str = "Switching profile...";

/// How often the sequence re-reads the published gateway generation while
/// waiting for the relaunched sidecar.
const REPLACEMENT_POLL: Duration = Duration::from_millis(250);

/// The `/ws` route state: the socket state every socket route shares
/// (registry, origin policy, and the gateway and push accessors, reached
/// through `Deref`), plus the catalog and menu buses the session forwards
/// and the bound a profile switch waits for a relaunched sidecar.
#[derive(Debug, Clone)]
pub(crate) struct WorkshopSocketState {
    socket: SocketState,
    restart_bound: Duration,
}

impl WorkshopSocketState {
    /// Builds the route state over the subsystem registry and the
    /// server's origin policy, with the default restart bound.
    #[must_use]
    pub(crate) fn new(registry: Registry, origin_allowed: fn(&HeaderMap) -> bool) -> Self {
        Self {
            socket: SocketState::new(registry, origin_allowed),
            restart_bound: DEFAULT_RESTART_BOUND,
        }
    }

    /// Replaces the bound a profile switch waits for a relaunched sidecar
    /// (see [`DEFAULT_RESTART_BOUND`]); an embedding binary with a slower
    /// supervisor, or a test that must trip the bound, sets it here.
    #[must_use]
    pub(crate) fn with_restart_bound(mut self, bound: Duration) -> Self {
        self.restart_bound = bound;
        self
    }

    /// The catalog bus every `/ws` session forwards from, or `None`
    /// while the menu subsystem has not registered.
    fn catalog(&self) -> Option<CatalogBus> {
        self.registry()
            .state::<MenuHandles>()
            .map(|handles| handles.catalog().clone())
    }

    /// The menu bus every `/ws` session forwards and drives, or `None`
    /// while the menu subsystem has not registered.
    fn menu(&self) -> Option<MenuBus> {
        self.registry()
            .state::<MenuHandles>()
            .map(|handles| handles.menu().clone())
    }
}

impl Deref for WorkshopSocketState {
    type Target = SocketState;

    fn deref(&self) -> &SocketState {
        &self.socket
    }
}

/// Registers the `/ws` route into the registry, merged into the server's
/// API router. The upgrade answers immediately and then outlives any
/// deadline, so none applies. The returned guard keeps the registration
/// alive; the composition root holds it for the process lifetime.
pub(crate) fn register(registry: &Registry, state: &WorkshopSocketState) -> Registration {
    registry.register_routes(Arc::new(RouteRegistrarAdapter::new({
        let state = state.clone();
        move || {
            Router::new()
                .route("/ws", get(upgrade))
                .with_state(state.clone())
        }
    })))
}

/// Connection ids for log correlation, handed out in connection order.
static NEXT_CONNECTION: AtomicU64 = AtomicU64::new(1);

/// Logs the connection close when the connection task ends, however it
/// ends, so the connection loop's exit paths need no cleanup calls.
struct ConnectionLog {
    connection: u64,
}

impl Drop for ConnectionLog {
    fn drop(&mut self) {
        tracing::info!(connection = self.connection, "workshop socket closed");
    }
}

/// Upgrades a `GET /ws` request to a WebSocket connection. A foreign
/// `Origin` is refused with 403: WS upgrades bypass Sec-Fetch in older
/// browsers, so the server's loopback origin policy guards the upgrade
/// itself.
async fn upgrade(
    State(state): State<WorkshopSocketState>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    if !state.origin_allowed(&headers) {
        return AppError::CrossSite.into_response();
    }
    ws.on_upgrade(move |socket| run_connection(socket, state))
}

/// Runs one connection until the socket closes or fails: a single
/// `select!` loop owning the socket for both reading and writing.
async fn run_connection(mut socket: WebSocket, state: WorkshopSocketState) {
    let connection = NEXT_CONNECTION.fetch_add(1, Ordering::Relaxed);
    tracing::info!(connection, "workshop socket opened");
    let _closed = ConnectionLog { connection };

    // Subscribe before snapshotting, so an update emitted between the two
    // arrives at least once; the possible duplicate is harmless because
    // status and catalog frames are complete snapshots. Every bus comes
    // from the registry's state collection: unregistered is a graceful
    // no-op, so the branch below pends forever instead of failing.
    let status = state.registry().state::<dyn StatusChannel>();
    let catalog = state.catalog();
    let menu = state.menu();
    let mut status_rx = status.as_ref().map(|channel| channel.subscribe());
    let mut catalog_rx = catalog.as_ref().map(CatalogBus::subscribe);
    let mut menu_rx = menu.as_ref().map(MenuBus::subscribe);
    // The delivery contract resends the current status, catalog, and
    // workbench snapshots on reconnect; the buses retain the newest copy
    // for exactly this send, so the UI boots with zero HTTP state fetches.
    // The status line is the one exception: a retained heartbeat transition
    // ("Connected to gateway") describes a past moment, so the join line is
    // recomputed from the current probe instead of replayed stale.
    let retained = status.as_ref().and_then(|channel| channel.latest());
    let join = match state.health() {
        Some(health) => workshop_gateway::join_status(retained, &health),
        None => retained,
    };
    if let Some(update) = join
        && !send_frame(&mut socket, &update.frame()).await
    {
        return;
    }
    if let Some(catalog) = catalog.as_ref().and_then(CatalogBus::latest)
        && !send_frame(&mut socket, &catalog.frame()).await
    {
        return;
    }
    if let Some(snapshot) = menu.as_ref().and_then(MenuBus::latest)
        && !send_frame(&mut socket, &snapshot.frame()).await
    {
        return;
    }

    // The buses close only when the server state tears down; a closed bus
    // drops its receiver, which leaves its branch pending rather than
    // spinning the loop on `Closed`. An unregistered bus has no receiver
    // from the start, so its branch never runs.
    loop {
        let open = tokio::select! {
            // Biased, buses first: draining them ahead of inbound bounds
            // their staleness at one frame, and the client sends at human
            // pace, so inbound can never starve.
            biased;
            // The ephemeral path: bounded broadcasts. A lagged receiver
            // skips ahead to the retained window, which is a resync
            // because every status and catalog frame is a complete
            // snapshot.
            received = recv_or_pending(&mut status_rx) => {
                forward_broadcast(received, &mut status_rx, &mut socket, "status", |u| {
                    encode_frame(&u.frame())
                })
                .await
            }
            received = recv_or_pending(&mut catalog_rx) => {
                forward_broadcast(received, &mut catalog_rx, &mut socket, "catalog", |c| {
                    encode_frame(&c.frame())
                })
                .await
            }
            received = recv_or_pending(&mut menu_rx) => {
                forward_broadcast(received, &mut menu_rx, &mut socket, "menu", |s| {
                    encode_frame(&s.frame())
                })
                .await
            }
            inbound = socket.recv() => match inbound {
                Some(Ok(Message::Text(text))) => {
                    handle_frame(&state, &text, &mut socket).await;
                    true
                }
                // Binary frames are ignored here; pings and pongs are answered by
                // axum itself.
                Some(Ok(Message::Ping(_) | Message::Pong(_) | Message::Binary(_))) => true,
                Some(Ok(Message::Close(_))) | None => false,
                Some(Err(error)) => {
                    tracing::warn!(connection, %error, "workshop socket failed");
                    false
                }
            },
        };
        if !open {
            break;
        }
    }
}

/// Handles one inbound text frame: `select_model` and `switch_profile`
/// drive the Model menu, and anything else is answered with an `error`
/// frame. Refusals echo the frame's `id` when it included one.
async fn handle_frame(state: &WorkshopSocketState, text: &str, socket: &mut WebSocket) {
    let frame: Value = match serde_json::from_str(text) {
        Ok(frame) => frame,
        Err(error) => {
            send_error(socket, None, format!("invalid JSON frame: {error}")).await;
            return;
        }
    };
    // The event id, echoed on the refusal so the client can correlate it.
    // Absent and null both mean untagged.
    let id = frame.get("id").filter(|id| !id.is_null());
    match frame.get("type").and_then(Value::as_str) {
        Some("select_model") => {
            let Ok(request) = SelectModelFrame::deserialize(&frame) else {
                send_error(socket, id, "select_model needs a \"model\" string").await;
                return;
            };
            let Some(menu) = state.menu() else {
                send_error(socket, id, "the model menu is unavailable").await;
                return;
            };
            if let Err(refusal) = menu.set_selected(&request.model) {
                send_error(socket, id, refusal.to_string()).await;
            }
        }
        Some("switch_profile") => {
            let Ok(request) = SwitchProfileFrame::deserialize(&frame) else {
                send_error(
                    socket,
                    id,
                    "switch_profile needs a \"name\" string, or null for no profile",
                )
                .await;
                return;
            };
            let Some(menu) = state.menu() else {
                send_error(socket, id, "the model menu is unavailable").await;
                return;
            };
            let Some(snapshot) = state.gateway_snapshot() else {
                send_error(socket, id, "the gateway is unavailable").await;
                return;
            };
            if let Err(refusal) = menu.begin_switch(request.name.as_deref()) {
                send_error(socket, id, refusal.to_string()).await;
                return;
            }
            // Deliberately not client-scoped - a stated exception to the crate's
            // drop-guard cancellation rule: a profile selection is global server
            // state, not work held on behalf of one client, so it runs to
            // completion (and settles the menu) even if the clicking client
            // disconnects mid-switch.
            let push = state.push();
            let state = state.clone();
            tokio::spawn(async move {
                run_switch(&state, snapshot, &push, &menu, request.name.as_deref()).await;
            });
        }
        _ => {
            send_error(
                socket,
                id,
                "unknown frame type; expected \"select_model\" or \"switch_profile\"",
            )
            .await;
        }
    }
}

/// Runs one profile selection to its end and settles the menu: the
/// selection persisted and served (through a sidecar restart when the
/// gateway asks for one) refetches the profile state and model catalog
/// through the serving gateway and completes; a selection a LAN gateway
/// must be restarted by hand to load settles deferred, the running
/// profile unchanged; a failure restores the truthful pre-switch state
/// and reports itself.
///
/// The status bar goes busy once, here at the start; every settled arm
/// ends with a non-busy frame (idle, the deferred notice, or the
/// failure), so no separate idle push is needed.
async fn run_switch(
    state: &WorkshopSocketState,
    snapshot: Arc<GatewaySnapshot>,
    push: &Push,
    menu: &MenuBus,
    name: Option<&str>,
) {
    let detail = match name {
        Some(name) => format!("switching to {name:?}"),
        None => "switching to no profile".to_owned(),
    };
    push.push_busy(SWITCHING_LABEL, detail, Activity::General);

    // `Ok(Some(client))` = serving immediately or after sidecar restart;
    // `Ok(None)` = persisted on a non-sidecar gateway, operator must restart;
    // `Err((message, gateway_serves))` = failed, with whether the published
    // gateway generation still serves and should be refetched.
    let result: Result<Option<GatewayClient>, (String, bool)> = async {
        let outcome = match snapshot.client().switch_profile(name).await {
            Ok(SwitchResponse::Selected(outcome)) => outcome,
            Ok(SwitchResponse::Buffered(refusal)) => {
                let message = serde_json::from_slice::<Value>(&refusal.body)
                    .ok()
                    .and_then(|body| {
                        body.get("error")?
                            .get("message")?
                            .as_str()
                            .map(str::to_owned)
                    })
                    .unwrap_or_else(|| {
                        format!("gateway declined the switch with status {}", refusal.status)
                    });
                return Err((message, true));
            }
            // A variant this build does not know: the gateway may grow
            // response shapes, and a lost selection never degrades the server.
            Ok(_) => return Err(("unrecognized gateway answer".to_owned(), true)),
            Err(error) => return Err((error.to_string(), true)),
        };
        if !outcome.restart_required {
            return Ok(Some(snapshot.client().clone()));
        }
        if !snapshot.is_sidecar() {
            return Ok(None);
        }
        let generation = snapshot.generation();
        // The shutdown request is blocking I/O against the sidecar; the
        // supervisor relaunches the sibling once the process exits.
        let shutdown = Arc::clone(&snapshot);
        match tokio::task::spawn_blocking(move || shutdown.request_shutdown()).await {
            Ok(Ok(_)) => {}
            Ok(Err(error)) => {
                return Err((
                    format!("the gateway did not accept its shutdown request: {error}"),
                    false,
                ));
            }
            Err(join) => {
                return Err((
                    format!("the gateway did not accept its shutdown request: {join}"),
                    false,
                ));
            }
        }
        // The captured pre-restart client is never used past this point: the
        // relaunched sidecar binds a fresh port and key, published as a new
        // generation by the supervisor.
        let converged = async {
            loop {
                if let Some(candidate) = state.gateway_snapshot()
                    && candidate.generation() > generation
                {
                    let matches = match candidate.client().profile_status().await {
                        Ok(response) if response.status.is_success() => {
                            serde_json::from_slice::<Value>(&response.body)
                                .ok()
                                .and_then(|body| match body.get("profile")? {
                                    Value::Null => Some(name.is_none()),
                                    Value::String(served) => Some(name == Some(served.as_str())),
                                    _ => None,
                                })
                                .unwrap_or(false)
                        }
                        _ => false,
                    };
                    if matches {
                        return candidate;
                    }
                }
                tokio::time::sleep(REPLACEMENT_POLL).await;
            }
        };
        let replacement = tokio::time::timeout(state.restart_bound, converged)
            .await
            .map_err(|_| ("gateway did not return after restart".to_owned(), false))?;
        Ok(Some(replacement.client().clone()))
    }
    .await;

    match result {
        Ok(Some(client)) => {
            // The settled snapshot reads a fresh catalog and profile list
            // from the gateway that now serves the selection.
            tokio::join!(
                refresh_profiles(&client, push),
                refresh_catalog(&client, push)
            );
            menu.finish_switch(SwitchOutcome::Completed);
            push.push_idle();
        }
        Ok(None) => {
            let notice = name.map_or_else(
                || {
                    "no profile selected; restart the gateway to unload the running profile"
                        .to_owned()
                },
                |name| format!("profile {name:?} selected; restart the gateway to load it"),
            );
            menu.finish_switch(SwitchOutcome::Deferred);
            push.push_status_update("Profile selected", notice, Activity::General);
        }
        Err((message, gateway_serves)) => {
            // A gateway that refused or dropped the selection still
            // serves, and its state may have changed, so the menu
            // refetches before it settles. A sidecar that was shut down
            // and never came back has nothing truthful to fetch: the
            // heartbeat reports the outage and repopulates the menu when
            // a generation does appear.
            if gateway_serves && let Some(current) = state.gateway_snapshot() {
                tokio::join!(
                    refresh_profiles(current.client(), push),
                    refresh_catalog(current.client(), push)
                );
            }
            menu.finish_switch(SwitchOutcome::Failed);
            push.push_failure("Profile switch failed", message, Activity::General);
        }
    }
}
