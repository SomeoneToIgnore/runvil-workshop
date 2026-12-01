//! The gateway progress subscriber: a background task that reads the
//! gateway's `GET /admin/progress` snapshot stream and drives the status
//! bar's busy indicator through the registry's [`Push`] facade, so
//! gateway-side work (model downloads, profile switches) shows as a
//! barberpole plus the gateway's own text.
//!
//! The task follows the heartbeat's lifecycle posture: spawned with the
//! server, stopped through its [`Heartbeat`] handle inside the same
//! graceful-shutdown signal, and driven by the shared [`GatewayHealth`]
//! verdict rather than by probes of its own. It subscribes while the
//! gateway reads reachable and idles while it does not; a reconnect
//! resubscribes. Each snapshot passes through the anti-flicker
//! `Presenter`, which decides when the bar shows and when it rests.
//! When the subscription drops - a lost connection or an unreachable
//! verdict - the bar returns to rest, because progress from a gateway
//! the workshop can no longer hear is stale; a bar that only just
//! appeared still waits out its minimum visible time first, so a
//! dropped stream cannot flash it.

use std::future::{self, Future};
use std::time::Duration;

use futures_util::StreamExt;
use serde::Deserialize;
use tokio::sync::{oneshot, watch};
use tokio::time::{self, Instant};
use workshop_protocol::Activity;
use workshop_registry::Push;

use crate::binding::GatewayBinding;
use crate::heartbeat::{GatewayHealth, Heartbeat};

/// How long a resubscribe waits when the stream ended while the gateway
/// still reads reachable, so an endpoint that accepts and immediately
/// closes cannot spin the loop. A reachability flip restarts at once;
/// matched to the heartbeat's probe cadence.
const RESUBSCRIBE_DELAY: Duration = Duration::from_secs(5);

/// How long the gateway must stay busy before the barberpole appears;
/// work shorter than this never disturbs the status bar.
const SHOW_DELAY: Duration = Duration::from_secs(1);

/// How long the barberpole stays up once shown, so work that ends just
/// past [`SHOW_DELAY`] reads as a completed activity.
const MIN_VISIBLE: Duration = Duration::from_millis(500);

/// The tooltip on every gateway busy frame.
const DESCRIPTION: &str = "gateway activity";

/// One snapshot of the Gateway's live activity (`GET /admin/progress` and
/// the progress field in `GET /admin/status`).
///
/// Deserialization tolerates fields this type does not know, which is what
/// lets a newer Gateway add one without breaking an older Workshop. There
/// is no schema version. The text is user-visible, so a producer must never
/// place a bearer key, API key, or other credential in it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct Progress {
    /// Whether any activity is live. The UI shows an indeterminate
    /// barberpole while this is set.
    pub busy: bool,
    /// The newest live activity's text, e.g. `"Downloading qwen3-8b.gguf
    /// 45%"`; empty when idle.
    pub text: String,
}

/// The two anti-flicker durations, injectable so the subscriber tests
/// run against a live mock gateway without waiting out the production
/// values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Policy {
    /// Busy time before the barberpole appears.
    show_delay: Duration,
    /// Minimum time the barberpole stays up once shown.
    min_visible: Duration,
}

impl Policy {
    /// The production policy.
    const DEFAULT: Self = Self {
        show_delay: SHOW_DELAY,
        min_visible: MIN_VISIBLE,
    };
}

/// The gateway is busy: since when, and its newest text.
#[derive(Debug)]
struct Live {
    since: Instant,
    text: String,
}

/// The barberpole is up: since when, and the text last pushed.
#[derive(Debug)]
struct Shown {
    at: Instant,
    text: String,
}

/// The anti-flicker state machine over gateway snapshots.
#[derive(Debug)]
struct Presenter {
    policy: Policy,
    live: Option<Live>,
    shown: Option<Shown>,
}

impl Presenter {
    /// A presenter at rest: nothing live, nothing shown.
    fn new(policy: Policy) -> Self {
        Self {
            policy,
            live: None,
            shown: None,
        }
    }

    /// Records one decoded snapshot at `now` and pushes whatever
    /// transition it calls for. A busy snapshot starts the show delay
    /// (or replaces the live text); an idle snapshot ends the busy run
    /// and starts the minimum-visible hold if the bar is up.
    fn apply(&mut self, snapshot: Progress, now: Instant, push: &Push) {
        if snapshot.busy {
            match &mut self.live {
                Some(live) => live.text = snapshot.text,
                None => {
                    self.live = Some(Live {
                        since: now,
                        text: snapshot.text,
                    });
                }
            }
        } else {
            self.live = None;
        }
        self.settle(now, push);
    }

    /// Re-evaluates the deadlines at `now` without a new snapshot: the
    /// show delay lapsing pushes the bar up, the minimum-visible hold
    /// lapsing pushes it idle.
    fn tick(&mut self, now: Instant, push: &Push) {
        self.settle(now, push);
    }

    /// The next moment [`Presenter::tick`] can change state without a
    /// snapshot: the show deadline while the gateway warms up, or the
    /// earliest idle moment once the gateway went idle under a shown bar.
    fn next_wake(&self) -> Option<Instant> {
        match (&self.live, &self.shown) {
            (Some(live), None) => Some(live.since + self.policy.show_delay),
            (None, Some(shown)) => Some(shown.at + self.policy.min_visible),
            (Some(_), Some(_)) | (None, None) => None,
        }
    }

    /// The subscription is gone at `now`: progress from a gateway the
    /// workshop can no longer hear is stale, so this reads as an idle
    /// snapshot. Any pending show is forgotten, and a shown bar rests once
    /// its minimum-visible hold has lapsed, the same hold an idle snapshot
    /// gets; the subscriber keeps [`Presenter::next_wake`] armed between
    /// subscriptions so the hold lapses on time.
    fn detach(&mut self, now: Instant, push: &Push) {
        self.live = None;
        self.settle(now, push);
    }

    fn settle(&mut self, now: Instant, push: &Push) {
        let Some(live) = &self.live else {
            if let Some(shown) = &self.shown
                && now.duration_since(shown.at) >= self.policy.min_visible
            {
                self.shown = None;
                push.push_idle();
            }
            return;
        };
        match self.shown.as_mut() {
            None => {
                if now.duration_since(live.since) >= self.policy.show_delay {
                    push.push_busy(live.text.clone(), DESCRIPTION, Activity::General);
                    self.shown = Some(Shown {
                        at: now,
                        text: live.text.clone(),
                    });
                }
            }
            Some(shown) => {
                if shown.text != live.text {
                    push.push_busy(live.text.clone(), DESCRIPTION, Activity::General);
                    shown.text.clone_from(&live.text);
                }
            }
        }
    }
}

/// The subscriber's durations, injectable so tests can shorten them.
#[derive(Debug, Clone, Copy)]
struct Timing {
    /// Wait before resubscribing to a stream that ended while reachable.
    resubscribe_delay: Duration,
    /// The anti-flicker policy the presenter runs.
    policy: Policy,
}

impl Timing {
    /// The production timing.
    const DEFAULT: Self = Self {
        resubscribe_delay: RESUBSCRIBE_DELAY,
        policy: Policy::DEFAULT,
    };
}

/// Spawns the subscriber task against the gateway behind `gateway`,
/// pushing busy and idle frames through `push` while `health` reads
/// reachable.
#[must_use]
pub(crate) fn spawn(gateway: GatewayBinding, push: Push, health: GatewayHealth) -> Heartbeat {
    spawn_with_timing(gateway, push, health, Timing::DEFAULT)
}

/// [`spawn`] with every duration injected, so tests can shorten them.
fn spawn_with_timing(
    gateway: GatewayBinding,
    push: Push,
    health: GatewayHealth,
    timing: Timing,
) -> Heartbeat {
    let (stop, mut stopped) = oneshot::channel();
    let task = tokio::spawn(async move {
        run(&gateway, &push, &health, timing, &mut stopped).await;
    });
    Heartbeat {
        stop: Some(stop),
        task: Some(task),
    }
}

/// Why one wait ended early.
pub(crate) enum Ended {
    /// The stop signal fired, or a control channel closed: the task
    /// returns.
    Stop,
    /// The endpoint binding was replaced: start over against the new one.
    Rebind,
    /// The gateway's reachability changed, or the stream closed: fall
    /// back to the reconnect loop.
    Lost,
}

/// The control signals every wait in a loop listens to beside its own
/// future. The heartbeat writes reachability rather than following it,
/// so it leaves `reachable` empty.
pub(crate) struct Signals<'a> {
    pub(crate) stop: &'a mut oneshot::Receiver<()>,
    pub(crate) reachable: Option<&'a mut watch::Receiver<bool>>,
    pub(crate) gateway_changed: &'a mut watch::Receiver<u64>,
}

impl Signals<'_> {
    /// The current reachability verdict, marked seen so the next wait
    /// wakes only on a later change. Without a watch it reads reachable.
    fn reachable_now(&mut self) -> bool {
        self.reachable
            .as_deref_mut()
            .is_none_or(|reachable| *reachable.borrow_and_update())
    }
}

/// The subscription loop: idle while unreachable, subscribe, drive the
/// subscription, and recover from its end. Every wait goes through
/// [`until`] and [`ticking`], so the stop signal wins each select and the
/// presenter's deadlines keep ticking between subscriptions.
async fn run(
    gateway: &GatewayBinding,
    push: &Push,
    health: &GatewayHealth,
    timing: Timing,
    stop: &mut oneshot::Receiver<()>,
) {
    let mut reachable = health.subscribe();
    let mut gateway_changed = gateway.subscribe();
    let mut signals = Signals {
        stop,
        reachable: Some(&mut reachable),
        gateway_changed: &mut gateway_changed,
    };
    let mut presenter = Presenter::new(timing.policy);
    loop {
        while !signals.reachable_now() {
            match until(
                ticking(future::pending::<()>(), &mut presenter, push),
                &mut signals,
            )
            .await
            {
                Err(Ended::Stop) => return,
                Err(Ended::Lost | Ended::Rebind) | Ok(()) => {}
            }
        }
        let snapshot = gateway.snapshot();
        let stream = match until(
            ticking(snapshot.client().subscribe_progress(), &mut presenter, push),
            &mut signals,
        )
        .await
        {
            Err(Ended::Stop) => return,
            Err(Ended::Lost | Ended::Rebind) => continue,
            Ok(Ok(stream)) => stream,
            Ok(Err(error)) => {
                tracing::warn!(%error, "gateway progress subscription failed");
                match until(
                    ticking(time::sleep(timing.resubscribe_delay), &mut presenter, push),
                    &mut signals,
                )
                .await
                {
                    Err(Ended::Stop) => return,
                    Err(Ended::Lost | Ended::Rebind) | Ok(()) => continue,
                }
            }
        };
        let ended = {
            tokio::pin!(stream);
            loop {
                match until(ticking(stream.next(), &mut presenter, push), &mut signals).await {
                    Err(ended) => break ended,
                    Ok(Some(Ok(snapshot))) => presenter.apply(snapshot, Instant::now(), push),
                    // One malformed snapshot or a terminal read failure; the
                    // stream itself decides which by continuing or ending.
                    Ok(Some(Err(error))) => {
                        tracing::warn!(%error, "gateway progress snapshot skipped");
                    }
                    Ok(None) => break Ended::Lost,
                }
            }
        };
        match ended {
            Ended::Stop => return,
            Ended::Rebind => {
                presenter.detach(Instant::now(), push);
                continue;
            }
            Ended::Lost => presenter.detach(Instant::now(), push),
        }
        if signals.reachable_now() {
            match until(
                ticking(time::sleep(timing.resubscribe_delay), &mut presenter, push),
                &mut signals,
            )
            .await
            {
                Err(Ended::Stop) => return,
                Err(Ended::Lost | Ended::Rebind) | Ok(()) => {}
            }
        }
    }
}

/// Awaits `future` with the control signals armed beside it. A control
/// signal ends the wait early with its [`Ended`]. Both watch senders live
/// in the registry's [`GatewayHandles`](crate::GatewayHandles) for the
/// process lifetime, so a closed watch means shutdown.
pub(crate) async fn until<F: Future>(
    future: F,
    signals: &mut Signals<'_>,
) -> Result<F::Output, Ended> {
    tokio::select! {
        _ = &mut *signals.stop => Err(Ended::Stop),
        changed = reachability_changed(signals.reachable.as_deref_mut()) => {
            Err(if changed.is_err() { Ended::Stop } else { Ended::Lost })
        }
        changed = signals.gateway_changed.changed() => {
            Err(if changed.is_err() { Ended::Stop } else { Ended::Rebind })
        }
        output = future => Ok(output),
    }
}

/// Resolves on the next reachability change, or never without a watch.
async fn reachability_changed(
    reachable: Option<&mut watch::Receiver<bool>>,
) -> Result<(), watch::error::RecvError> {
    match reachable {
        Some(reachable) => reachable.changed().await,
        None => future::pending().await,
    }
}

/// Awaits `future` while ticking the presenter at each of its deadlines,
/// so a minimum-visible hold lapses on time even while the loop is
/// between subscriptions.
async fn ticking<F: Future>(future: F, presenter: &mut Presenter, push: &Push) -> F::Output {
    tokio::pin!(future);
    loop {
        tokio::select! {
            () = wake_at(presenter.next_wake()) => presenter.tick(Instant::now(), push),
            output = &mut future => return output,
        }
    }
}

/// Waits for `at`, or forever when there is no pending deadline.
async fn wake_at(at: Option<Instant>) {
    match at {
        Some(at) => time::sleep_until(at).await,
        None => future::pending().await,
    }
}

#[cfg(test)]
mod tests;
