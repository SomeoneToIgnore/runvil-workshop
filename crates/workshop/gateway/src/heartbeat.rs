//! The gateway heartbeat: a background task polling the gateway's
//! `GET /health` endpoint and publishing reachability to the rest of the
//! server.
//!
//! One task is spawned with the server ([`spawn`]): while the gateway
//! answers, it probes through [`GatewayClient::health`](crate::client::GatewayClient::health) on the fixed
//! [`HEARTBEAT_INTERVAL`] and publishes the outcome to the shared
//! [`GatewayHealth`] flag the gateway-dependent routes read; while the
//! gateway is unreachable, the next probe instead waits out a delay
//! drawn from the shared [`ReconnectBackoff`] - jittered, escalating,
//! and reset only by useful work elsewhere (a delivered token or a
//! successful completion), never by a probe that merely connects, so a
//! gateway that flaps without delivering keeps escalating. When the
//! backoff's total-delay budget exhausts, the loop reports the give-up
//! on the status bus and stops probing for the life of the process.
//! Status subscribers hear about transitions only - the first probe reports
//! the initial state ("Connected to gateway" or "Gateway unreachable"),
//! and after that a status update fires when the answer changes, so a
//! steady state never spams the status bar. Every transition also feeds
//! the Model menu's reachability (so `chat_ready` flips with the
//! gateway), and a transition to reachable (boot's first probe included)
//! refreshes the gateway's profile state and model catalog into their
//! buses. If simultaneous startup leaves either source empty, later healthy
//! ticks retry each source independently until the profile and a selectable
//! model are both ready, then restore the selection exactly once.
//!
//! The task stops through its [`Heartbeat`] handle: the signal wins the
//! loop's selects, so shutdown never waits out a tick or an in-flight
//! probe. The server runs the shutdown inside its graceful-shutdown future.

use std::time::Duration;

use tokio::sync::{oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time;
use workshop_protocol::{Activity, Severity, StatusBarUpdate};
use workshop_registry::Push;
use workshop_support::ReconnectBackoff;

use crate::binding::GatewayBinding;
use crate::progress::{Ended, Signals, until};
use crate::refresh::{refresh_catalog, refresh_profiles};

/// The status line announcing that the gateway answers its health probe.
const CONNECTED_LABEL: &str = "Connected to gateway";
/// The status line announcing that the gateway does not answer.
const UNREACHABLE_LABEL: &str = "Gateway unreachable";
/// The description sent with the unreachable announcement.
const UNREACHABLE_DESCRIPTION: &str = "the gateway does not answer its health probe";

/// The status frame a joining session hears first: the bus's retained
/// frame, unless that frame is one of the heartbeat's transition
/// announcements. A transition describes a past moment, not the current
/// state - the boot-time "Connected to gateway" outlives itself within
/// seconds - so the line is recomputed from the current probe. A retained
/// frame that reports real work (a download's progress, a chat's activity)
/// replays as-is.
#[must_use]
pub fn join_status(
    retained: Option<StatusBarUpdate>,
    health: &GatewayHealth,
) -> Option<StatusBarUpdate> {
    let update = retained?;
    if update.label != CONNECTED_LABEL && update.label != UNREACHABLE_LABEL {
        return Some(update);
    }
    let (label, description) = if health.is_reachable() {
        ("Ready", "idle")
    } else {
        (UNREACHABLE_LABEL, UNREACHABLE_DESCRIPTION)
    };
    Some(StatusBarUpdate {
        label: label.to_owned(),
        description: description.to_owned(),
        busy: false,
        severity: Severity::Info,
        activity: Activity::General,
    })
}

/// How often the heartbeat probes a reachable gateway. Probes of an
/// unreachable gateway follow the [`ReconnectBackoff`] instead.
pub(crate) const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(5);

/// Shared gateway reachability, written by the heartbeat and read by the
/// gateway-dependent routes.
///
/// The flag starts optimistic (`true`): until the first probe lands, a
/// request flows to the gateway and fails or succeeds on its own merits,
/// which keeps a server running without a heartbeat (every router-only
/// test) behaving as it did before the heartbeat existed.
#[derive(Debug, Clone)]
pub struct GatewayHealth {
    reachable: watch::Sender<bool>,
}

impl GatewayHealth {
    /// Starts the flag optimistic; see the type docs for why.
    #[must_use]
    pub fn new() -> Self {
        Self {
            reachable: watch::channel(true).0,
        }
    }

    /// Whether the gateway is currently believed reachable.
    #[must_use]
    pub fn is_reachable(&self) -> bool {
        *self.reachable.borrow()
    }

    /// Subscribes to reachability changes. The current value is visible
    /// immediately through the receiver; each later publish that flips the
    /// flag notifies. The progress subscriber waits on this to hold its
    /// subscription only while the gateway answers.
    #[must_use]
    pub fn subscribe(&self) -> watch::Receiver<bool> {
        self.reachable.subscribe()
    }

    /// Publishes one probe outcome. The heartbeat is the only production
    /// writer; tests publish directly to pin the degraded paths.
    pub fn publish(&self, reachable: bool) {
        self.reachable.send_if_modified(|current| {
            let changed = *current != reachable;
            *current = reachable;
            changed
        });
    }
}

impl Default for GatewayHealth {
    fn default() -> Self {
        Self::new()
    }
}

/// A running background gateway task handle (heartbeat or progress subscriber).
///
/// [`Heartbeat::shutdown`] signals the loop to stop and awaits the task.
/// Dropping the handle without shutting down still stops the task at its
/// next select point, because the closed channel resolves the stop branch.
#[derive(Debug)]
pub struct Heartbeat {
    pub(crate) stop: Option<oneshot::Sender<()>>,
    pub(crate) task: Option<JoinHandle<()>>,
}

impl Heartbeat {
    /// Signals the heartbeat to stop and waits for its task to finish.
    pub async fn shutdown(mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }
}

/// Spawns the heartbeat loop against `gateway`, reporting transitions
/// through `push` and publishing reachability to `health` and to the
/// menu behind `push`, which recomputes `chat_ready` from it. A
/// transition to reachable - boot's first probe included - refreshes the
/// gateway's profile state and model catalog through the same handle,
/// then restores a model selection when none is applied. Healthy ticks
/// repeat each incomplete refresh independently, covering a gateway whose
/// health endpoint becomes ready before its catalog or profile state. The first
/// probe runs immediately; later probes follow `interval` while the
/// gateway answers and draw from `backoff` while it does not, ending the
/// loop when the backoff's budget exhausts.
#[must_use]
pub fn spawn(
    gateway: GatewayBinding,
    push: Push,
    health: GatewayHealth,
    interval: Duration,
    backoff: ReconnectBackoff,
) -> Heartbeat {
    let (stop, mut stopped) = oneshot::channel();
    let task = tokio::spawn(async move {
        run(&gateway, &push, &health, interval, &backoff, &mut stopped).await;
    });
    Heartbeat {
        stop: Some(stop),
        task: Some(task),
    }
}

/// The probe loop: waits out the probe interval, probes health, announces
/// transitions, refreshes incomplete menu sources, and restores selection
/// until the stop signal or an exhausted backoff budget ends it. Every wait
/// goes through [`until`], so the stop signal and a replaced binding end
/// the pass early; a replaced binding restarts with fresh state.
async fn run(
    gateway: &GatewayBinding,
    push: &Push,
    health: &GatewayHealth,
    interval: Duration,
    backoff: &ReconnectBackoff,
    stop: &mut oneshot::Receiver<()>,
) {
    let mut gateway_changed = gateway.subscribe();
    let mut signals = Signals {
        stop,
        reachable: None,
        gateway_changed: &mut gateway_changed,
    };
    'rebind: loop {
        let mut last: Option<bool> = None;
        let mut profiles_ready = false;
        let mut catalog_ready = false;
        let mut selection_restored = false;
        loop {
            if let Some(was_reachable) = last {
                let wait = if was_reachable {
                    interval
                } else if let Some(delay) = backoff.next_delay() {
                    delay
                } else {
                    push.push_failure(
                        "Gateway reconnect stopped",
                        "the reconnect budget is exhausted; restart the workshop to retry",
                        Activity::General,
                    );
                    return;
                };
                match until(time::sleep(wait), &mut signals).await {
                    Ok(()) => {}
                    Err(Ended::Stop) => return,
                    Err(Ended::Rebind | Ended::Lost) => continue 'rebind,
                }
            }
            let snapshot = gateway.snapshot();
            let generation = snapshot.generation();
            let reachable = match until(snapshot.client().health(), &mut signals).await {
                Ok(reachable) => reachable,
                Err(Ended::Stop) => return,
                Err(Ended::Rebind | Ended::Lost) => continue 'rebind,
            };
            if gateway.generation() != generation {
                continue 'rebind;
            }
            health.publish(reachable);
            if last.replace(reachable) != Some(reachable) {
                // The menu recomputes chat_ready from reachability, so the
                // verdict feeds it before any slower refresh work below.
                push.menu().set_gateway_reachable(reachable);
                if reachable {
                    push.push_status_update(
                        CONNECTED_LABEL,
                        "the gateway answers its health probe",
                        Activity::General,
                    );
                } else {
                    push.push_status_update(
                        UNREACHABLE_LABEL,
                        UNREACHABLE_DESCRIPTION,
                        Activity::General,
                    );
                }
            }
            if !reachable {
                profiles_ready = false;
                catalog_ready = false;
                selection_restored = false;
                continue;
            }
            if !profiles_ready || !catalog_ready {
                // All menu state is server-owned and reaches the UI via socket
                // pushes - the UI fetches nothing on boot - so every transition
                // into reachable (re)populates the profile state and the model
                // catalog, retrying either incomplete source on healthy ticks.
                let refresh = async {
                    match (profiles_ready, catalog_ready) {
                        (false, false) => {
                            (profiles_ready, catalog_ready) = tokio::join!(
                                refresh_profiles(snapshot.client(), push),
                                refresh_catalog(snapshot.client(), push)
                            );
                        }
                        (false, true) => {
                            profiles_ready = refresh_profiles(snapshot.client(), push).await;
                        }
                        (true, false) => {
                            catalog_ready = refresh_catalog(snapshot.client(), push).await;
                        }
                        (true, true) => {}
                    }
                };
                match until(refresh, &mut signals).await {
                    Ok(()) => {}
                    Err(Ended::Stop) => return,
                    Err(Ended::Rebind | Ended::Lost) => continue 'rebind,
                }
            }
            if profiles_ready && catalog_ready && !selection_restored {
                // A fresh boot has no selection, so restore the remembered
                // model for the now-known active profile (else the first
                // catalog model); a reconnect whose selection survived the
                // outage is a no-op. This branch runs exactly once per
                // reachable convergence because both readiness facts remain
                // true.
                push.menu().restore_selection();
                selection_restored = true;
            }
        }
    }
}

#[cfg(test)]
#[path = "heartbeat-tests.rs"]
mod tests;
