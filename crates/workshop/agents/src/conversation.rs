//! One conversation: the handle a socket holds, the state that outlives
//! any socket connection, the drive that parses and runs the agent, and
//! the recorder tee the run writes through.
//!
//! A conversation owns one agent's one run. Its transcript is every event
//! the run has reported, numbered from zero and held in memory. A live
//! subscriber receives each event as the conversation observes it, and a
//! reconnecting client reads [`Conversation::transcript`] past its last
//! seen index. Deltas go out on their own broadcast, stamped with their
//! round's id, and never enter the transcript. The operator's messages go
//! to the run's main chain through its Harness control; while a resumed
//! run replays its journal, they wait until the run takes messages. Its
//! channels close when the run ends.

use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

use runvil::event::Event;
use runvil::harness::{IntoShared, Record, RunId, RunMeta, RunRecorder, StopAt};
use runvil::ids::RoundId;
use runvil::{BoxFuture, Error, Harness, RunControl, RunReport};
use tokio::sync::{broadcast, watch};

use crate::protocol::{ConversationId, Delta, DeltaKind, SessionEvent};
use crate::state::{FailureKind, SessionFailure, SessionState};
use crate::table::{self, Table};
use crate::transcript::Transcript;

/// Capacity of a conversation's event broadcast. The broadcast is the
/// wakeup; a receiver that lags repairs by reading the transcript past
/// its cursor.
const EVENT_CAPACITY: usize = 256;

/// Capacity of a conversation's delta broadcast. Deltas are ephemeral: a
/// receiver that lags loses chunks, and the completed-reply event is the
/// repair path.
const DELTA_CAPACITY: usize = 256;

/// Capacity of a conversation's failure broadcast. Failures are rare
/// one-off reports, and a receiver that lags misses only what the durable
/// transcript already shows as a turn without a reply.
const ERROR_CAPACITY: usize = 8;

/// The report of a run a close or an uncaught stop cut short.
const CANCELED: &str = "the agent run was canceled";

/// A running agent conversation: the handle a socket launches, sends the
/// operator's messages through, stops, closes, and subscribes through.
/// Cheap to clone; every clone names the same conversation.
#[derive(Clone)]
pub struct Conversation {
    core: Arc<Core>,
}

impl fmt::Debug for Conversation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Conversation")
            .field("id", &self.core.id)
            .field("agent", &self.core.agent)
            .field("state", &self.state())
            .finish_non_exhaustive()
    }
}

/// The state behind every handle of one conversation.
struct Core {
    /// The Workshop-minted id, the run's name.
    id: ConversationId,
    /// The agent the conversation runs, as the agent menu lists it.
    agent: String,
    /// Every event the run has reported, stamped as the live stream
    /// stamps it.
    transcript: Transcript,
    /// The live senders, until the conversation ends and drops them.
    channels: Mutex<Option<Channels>>,
    /// Where the run stands.
    state: watch::Sender<SessionState>,
    /// The run the recorder began for this conversation.
    run: Mutex<Option<RunId>>,
    /// Where the operator's messages and a stop go.
    input: Mutex<Input>,
    unrecorded: Mutex<Option<String>>,
    /// The table the conversation leaves when it ends.
    table: Weak<Table>,
}

/// Where the operator's messages go, as the run stands.
enum Input {
    /// A fresh launch before its run has its Harness, and a run whose
    /// replay failed or that ended: a message is refused.
    Waiting,
    /// A reopened conversation from its start, and every run from the
    /// time it has its Harness, until the run takes messages: each
    /// message waits here, in order, and so does a stop, since one
    /// delivered during the replay would land among the recorded
    /// messages the replay delivers.
    Held {
        messages: Vec<String>,
        stopped: bool,
    },
    /// The run takes the operator's messages and a stop through its
    /// control.
    Open(RunControl),
    Closed,
}

impl Input {
    fn hold(&mut self) {
        if matches!(self, Input::Waiting) {
            *self = Input::Held {
                messages: Vec::new(),
                stopped: false,
            };
        }
    }

    /// Opens the run to the operator's messages through `control`, after
    /// it takes a held stop and then each held message in the order they
    /// were sent, or, with no `control`, drops the held messages and
    /// refuses each later one. Returns how many held messages it dropped.
    fn open(&mut self, control: Option<RunControl>) -> usize {
        let (held, stopped) = match std::mem::replace(self, Input::Closed) {
            Input::Held { messages, stopped } => (messages, stopped),
            Input::Waiting | Input::Open(_) | Input::Closed => (Vec::new(), false),
        };
        let Some(control) = control else {
            return held.len();
        };
        if stopped {
            control.stop_round();
        }
        let mut dropped = 0;
        for text in held {
            if !control.send(text) {
                dropped += 1;
            }
        }
        *self = Input::Open(control);
        dropped
    }

    /// Refuses each later message when the run ended while its messages
    /// were held. Returns how many held messages it dropped.
    fn drop_held(&mut self) -> usize {
        let Input::Held { messages, .. } = &*self else {
            return 0;
        };
        let dropped = messages.len();
        *self = Input::Closed;
        dropped
    }
}

/// A conversation's live senders.
struct Channels {
    events: broadcast::Sender<SessionEvent>,
    deltas: broadcast::Sender<Delta>,
    errors: broadcast::Sender<SessionFailure>,
}

/// A receiver whose sender is already gone, for a subscription made
/// after the conversation ended.
fn closed<T: Clone>() -> broadcast::Receiver<T> {
    broadcast::channel(1).1
}

impl Conversation {
    /// A conversation with nothing reported yet, which leaves `table`
    /// when it ends.
    pub(crate) fn new(id: ConversationId, agent: String, table: Weak<Table>, held: bool) -> Self {
        let channels = Channels {
            events: broadcast::channel(EVENT_CAPACITY).0,
            deltas: broadcast::channel(DELTA_CAPACITY).0,
            errors: broadcast::channel(ERROR_CAPACITY).0,
        };
        let mut input = Input::Waiting;
        if held {
            input.hold();
        }
        Self {
            core: Arc::new(Core {
                id,
                agent,
                transcript: Transcript::new(),
                channels: Mutex::new(Some(channels)),
                state: watch::Sender::new(SessionState::Alive),
                run: Mutex::new(None),
                input: Mutex::new(input),
                unrecorded: Mutex::new(None),
                table,
            }),
        }
    }

    /// The conversation's id.
    #[must_use]
    pub fn id(&self) -> &ConversationId {
        &self.core.id
    }

    /// The agent the conversation runs.
    #[must_use]
    pub fn agent(&self) -> &str {
        &self.core.agent
    }

    /// Where the run stands: [`SessionState::Alive`] until a close,
    /// [`SessionState::Closing`] while a close drops the run, and
    /// [`SessionState::Closed`] once the run has ended or been dropped.
    #[must_use]
    pub fn state(&self) -> SessionState {
        *self.core.state.borrow()
    }

    /// The run the recorder began for this conversation, once it has.
    #[must_use]
    pub fn run_id(&self) -> Option<RunId> {
        *lock(&self.core.run)
    }

    /// The terminal unrecorded failure message, once reported.
    #[must_use]
    pub fn unrecorded_failure(&self) -> Option<String> {
        lock(&self.core.unrecorded).clone()
    }

    /// Subscribes to the conversation's events from this call on.
    /// Subscribe first, then read [`Conversation::transcript`] past the
    /// last seen index, and skip live events below the cursor: nothing is
    /// lost between the two.
    #[must_use]
    pub fn subscribe_events(&self) -> broadcast::Receiver<SessionEvent> {
        lock(&self.core.channels)
            .as_ref()
            .map_or_else(closed, |channels| channels.events.subscribe())
    }

    /// Subscribes to the conversation's live deltas from this call on.
    #[must_use]
    pub fn subscribe_deltas(&self) -> broadcast::Receiver<Delta> {
        lock(&self.core.channels)
            .as_ref()
            .map_or_else(closed, |channels| channels.deltas.subscribe())
    }

    /// Subscribes to the conversation's failure reports from this call
    /// on. Ephemeral like the deltas.
    #[must_use]
    pub fn subscribe_errors(&self) -> broadcast::Receiver<SessionFailure> {
        lock(&self.core.channels)
            .as_ref()
            .map_or_else(closed, |channels| channels.errors.subscribe())
    }

    /// The transcript from index `from` on, read from memory. Each entry
    /// carries the index and reply stamp the live
    /// [`Conversation::subscribe_events`] stream gave the same event.
    #[must_use]
    pub fn transcript(&self, from: u64) -> Vec<SessionEvent> {
        self.core.transcript.since(from)
    }

    /// Sends the operator's `text` to the run and returns true, or returns
    /// false, dropping the text, before a fresh launch's run is handed its
    /// Harness, after a failed replay, and once the run has ended. A
    /// reopened conversation holds the text from its start, in order with
    /// the others sent then, until the run takes messages, and drops what
    /// it holds when the replay fails or the conversation ends first.
    ///
    /// The text goes to the run's main-chain inbox: it answers the agent
    /// waiting on its inbox, or steers the turn the agent is working on.
    /// True means the run accepted it, not that the agent read it.
    #[must_use]
    pub fn send_input(&self, text: String) -> bool {
        match &mut *lock(&self.core.input) {
            Input::Waiting | Input::Closed => false,
            Input::Held { messages, .. } => {
                messages.push(text);
                true
            }
            Input::Open(control) => control.send(text),
        }
    }

    /// Whether the run has taken the operator's messages, so a message it
    /// refuses now means it ended.
    #[must_use]
    pub fn input_opened(&self) -> bool {
        matches!(*lock(&self.core.input), Input::Open(_) | Input::Closed)
    }

    /// Stops the round in flight: the run drops every effect in flight
    /// and goes on. A message already sent stays queued for the agent's
    /// next read of its inbox. While a replay holds the run's input, the
    /// stop waits and goes out before the messages held with it. A stop
    /// before a fresh launch's run is handed its Harness, after a failed
    /// replay, or after the run ended, is dropped.
    pub fn stop_round(&self) {
        match &mut *lock(&self.core.input) {
            Input::Open(control) => control.stop_round(),
            Input::Held { stopped, .. } => *stopped = true,
            Input::Waiting | Input::Closed => {}
        }
    }

    /// Drops the run in this process and records no end of it: the state
    /// is `Closing` at once and `Closed` once the run is dropped.
    /// Idempotent.
    pub fn close(&self) {
        self.core
            .state
            .send_modify(|state| *state = state.canceled());
    }

    /// Resolves once the conversation has ended and left its table.
    pub async fn ended(&self) {
        reached(&self.core.state, |state| state == SessionState::Closed).await;
    }

    /// The recorder the run writes through: every call goes on to
    /// `inner`, and each event `inner` accepted reaches this
    /// conversation. `inner` is taken in each form in which a run's
    /// setup takes a recorder: the recorder itself, an `Arc` of it, or
    /// an `Arc<dyn RunRecorder>`.
    #[must_use]
    pub fn recorder(
        &self,
        inner: impl IntoShared<dyn RunRecorder>,
        replaying: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Arc<dyn RunRecorder> {
        Arc::new(ConversationRecorder {
            conversation: self.clone(),
            inner: inner.into_shared(),
            replaying: Arc::new(replaying),
        })
    }

    /// Makes the Harness `harness` resolves to and runs it, or reports
    /// the message of a Harness that could not be made as a run with no
    /// recorded end (`FailureKind::Unrecorded`). The run takes the
    /// operator's messages once the future made beside the Harness
    /// resolves `true`, and each message sent before that waits for it,
    /// but a fresh launch refuses each one sent before its Harness is
    /// made; `false` drops them and refuses each later one. A close drops
    /// both the making and the run, and the conversation ends with no
    /// report.
    pub async fn run_harness<L: Future<Output = bool>>(
        &self,
        harness: impl Future<Output = Result<(Harness, L), String>>,
    ) {
        let _ending = Ending(self);
        tokio::select! {
            biased;
            // The sender lives in the core this handle holds, so the watch
            // never closes while this waits.
            () = reached(&self.core.state, |state| state != SessionState::Alive) => {}
            () = self.make_and_run(harness) => {}
        }
    }

    async fn make_and_run<L: Future<Output = bool>>(
        &self,
        harness: impl Future<Output = Result<(Harness, L), String>>,
    ) {
        let (harness, live) = match harness.await {
            Ok(made) => made,
            Err(message) => {
                tracing::warn!(
                    conversation = %self.core.id,
                    agent = %self.core.agent,
                    %message,
                    "the agent's run could not be made"
                );
                if let Some(undelivered) = undelivered(lock(&self.core.input).drop_held()) {
                    self.report(FailureKind::RunFailed, undelivered);
                }
                self.report(FailureKind::Unrecorded, message);
                return;
            }
        };
        let control = harness.control();
        lock(&self.core.input).hold();
        let mut run = std::pin::pin!(harness.run());
        let result = tokio::select! {
            biased;
            live = live => {
                let dropped = lock(&self.core.input).open(live.then_some(control));
                if let Some(message) = undelivered(dropped) {
                    self.report(FailureKind::RunFailed, message);
                }
                run.await
            }
            result = &mut run => result,
        };
        if let Some(message) = undelivered(lock(&self.core.input).drop_held()) {
            self.report(FailureKind::RunFailed, message);
        }
        self.take_report(result);
    }

    fn take_report(&self, result: Result<RunReport, Error>) {
        let (kind, message) = match result {
            Ok(report) => {
                self.note_run(report.run_id);
                tracing::info!(
                    conversation = %self.core.id,
                    agent = %self.core.agent,
                    unread = report.unread.len(),
                    "the agent run ended; this many of the operator's messages went unread"
                );
                match report.result {
                    Ok(_) => return,
                    Err(error) if error.is_canceled() => {
                        self.report(FailureKind::Canceled, CANCELED.to_owned());
                        return;
                    }
                    Err(error) => (FailureKind::RunFailed, error.located_message()),
                }
            }
            Err(error) => (FailureKind::Unrecorded, error.to_string()),
        };
        tracing::warn!(
            conversation = %self.core.id,
            agent = %self.core.agent,
            %message,
            "agent run failed"
        );
        self.report(kind, message);
    }

    /// Broadcasts one live piece of the run's round `round` as a
    /// [`Delta`] of `kind`, stamped with the round's id, the id the
    /// round's reply event carries. No client listening is not a failure:
    /// the completed reply travels in the round's answer.
    pub fn publish_delta(&self, round: RoundId, kind: DeltaKind, content: String) {
        if let Some(channels) = lock(&self.core.channels).as_ref() {
            // No receiver means no client is attached; deltas are
            // ephemeral and the completed-reply event is the repair.
            let _ = channels.deltas.send(Delta {
                kind,
                content,
                reply: round.get(),
            });
        }
    }

    /// Notes the run the recorder began.
    fn note_run(&self, run: RunId) {
        *lock(&self.core.run) = Some(run);
    }

    /// Reports one operator-facing failure of `kind` with its display
    /// `message`. No receiver means no client is attached; reports are
    /// ephemeral by design.
    fn report(&self, kind: FailureKind, message: String) {
        if kind == FailureKind::Unrecorded {
            *lock(&self.core.unrecorded) = Some(message.clone());
        }
        if let Some(channels) = lock(&self.core.channels).as_ref() {
            let _ = channels.errors.send(SessionFailure { kind, message });
        }
    }

    /// Ends the conversation once its run has: the state is `Closed`, the
    /// channels close, and the conversation leaves its table.
    fn end(&self) {
        if let Some(table) = self.core.table.upgrade() {
            let mut table = table::lock(&table);
            if table.get(&self.core.id) == Some(self) {
                table.remove(&self.core.id);
            }
        }
        lock(&self.core.channels).take();
        let mut input = lock(&self.core.input);
        *input = Input::Closed;
        self.core.state.send_modify(|state| *state = state.done());
    }
}

/// A [`RunRecorder`] over an inner recorder that feeds one conversation:
/// every call goes on to `inner`, and each event `inner` accepted also
/// reaches the conversation once stored, so the record, the live
/// broadcast, and the transcript agree event for event.
struct ConversationRecorder {
    conversation: Conversation,
    inner: Arc<dyn RunRecorder>,
    replaying: Arc<dyn Fn() -> bool + Send + Sync>,
}

impl RunRecorder for ConversationRecorder {
    fn begin_run(&self, meta: RunMeta) -> BoxFuture<'_, Result<RunId, Error>> {
        Box::pin(async move {
            let run = self.inner.begin_run(meta).await?;
            self.conversation.note_run(run);
            Ok(run)
        })
    }

    fn append(&self, run: RunId, record: Record) -> BoxFuture<'_, Result<(), Error>> {
        self.inner.append(run, record)
    }

    fn append_event<'a>(
        &'a self,
        run: RunId,
        record: Record,
        event: &'a Event,
    ) -> BoxFuture<'a, Result<(), Error>> {
        Box::pin(async move {
            let replaying = (self.replaying)();
            self.inner.append_event(run, record, event).await?;
            // The program survives a failed round or tool dispatch (the
            // built-in chat pcalls `models.loop` and returns to waiting), so
            // the run never fails and only the conversation can tell the
            // client.
            match event {
                _ if replaying => {}
                Event::ModelTurnFailed { section, .. } => self.conversation.report(
                    FailureKind::ModelTurnFailed,
                    format!("Model turn failed in agent `{section}`"),
                ),
                Event::ToolCallFailed { section, .. } => self.conversation.report(
                    FailureKind::ToolCallFailed,
                    format!("Tool call failed in agent `{section}`"),
                ),
                _ => {}
            }
            self.conversation
                .core
                .transcript
                .push(event, replaying, |entry| {
                    if let Some(channels) = lock(&self.conversation.core.channels).as_ref()
                        && channels.events.receiver_count() > 0
                    {
                        // No receiver means no client is attached; the transcript
                        // already holds the entry, so a late client reads it there.
                        let _ = channels.events.send(entry.clone());
                    }
                });
            Ok(())
        })
    }

    fn record_stop(&self, run: RunId, stop: StopAt) -> BoxFuture<'_, Result<(), Error>> {
        self.inner.record_stop(run, stop)
    }

    fn end_run(
        &self,
        run: RunId,
        result: Result<String, Error>,
    ) -> BoxFuture<'_, Result<(), Error>> {
        self.inner.end_run(run, result)
    }
}

impl PartialEq for Conversation {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.core, &other.core)
    }
}

impl Eq for Conversation {}

async fn reached(state: &watch::Sender<SessionState>, goal: impl Fn(SessionState) -> bool) {
    let mut state = state.subscribe();
    let _ = state.wait_for(|state| goal(*state)).await;
}

struct Ending<'a>(&'a Conversation);

impl Drop for Ending<'_> {
    fn drop(&mut self) {
        self.0.end();
    }
}

fn undelivered(dropped: usize) -> Option<String> {
    match dropped {
        0 => None,
        1 => Some("1 message sent while the conversation resumed was not delivered".to_owned()),
        _ => Some(format!(
            "{dropped} messages sent while the conversation resumed were not delivered"
        )),
    }
}
/// Locks one of the core's slots. Every write is one store, so a poisoned
/// lock still holds a usable value.
fn lock<T>(slot: &Mutex<T>) -> MutexGuard<'_, T> {
    slot.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
#[path = "tee-tests.rs"]
mod tests;
