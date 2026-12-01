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
use runvil::harness::{IntoShared, Record, RunId, RunMeta, RunRecorder};
use runvil::ids::RoundId;
use runvil::{BoxFuture, Error, Harness, Host, RunControl, RunSetup};
use tokio::sync::{broadcast, watch};
use tokio::task;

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
    /// The table the conversation leaves when it ends.
    table: Weak<Table>,
}

/// Where the operator's messages go, as the run stands.
enum Input {
    /// The run has no Harness yet, or it ended before it took a message:
    /// a message is refused.
    Waiting,
    /// The run replays its journal: each message waits here, in order,
    /// for the run to take messages, since one delivered now would land
    /// among the recorded messages the replay delivers.
    Held(Vec<String>),
    /// The run takes the operator's messages and a stop through its
    /// control.
    Open(RunControl),
}

impl Input {
    /// Opens the run to the operator's messages through `control`, after
    /// it takes each held message in the order they were sent, or, with no
    /// `control`, drops the held messages and refuses each later one.
    fn open(&mut self, control: Option<RunControl>) {
        let held = match std::mem::replace(self, Input::Waiting) {
            Input::Held(held) => held,
            Input::Waiting | Input::Open(_) => Vec::new(),
        };
        if let Some(control) = control {
            for text in held {
                let _ = control.send(text);
            }
            *self = Input::Open(control);
        }
    }

    /// Refuses each later message when the run ended while its messages
    /// were held.
    fn drop_held(&mut self) {
        if matches!(self, Input::Held(_)) {
            *self = Input::Waiting;
        }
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
    pub(crate) fn new(id: ConversationId, agent: String, table: Weak<Table>) -> Self {
        let channels = Channels {
            events: broadcast::channel(EVENT_CAPACITY).0,
            deltas: broadcast::channel(DELTA_CAPACITY).0,
            errors: broadcast::channel(ERROR_CAPACITY).0,
        };
        Self {
            core: Arc::new(Core {
                id,
                agent,
                transcript: Transcript::new(),
                channels: Mutex::new(Some(channels)),
                state: watch::Sender::new(SessionState::Alive),
                run: Mutex::new(None),
                input: Mutex::new(Input::Waiting),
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
    /// false, dropping the text, before the run is handed its Harness and
    /// once the run has ended. While a resumed run replays its journal,
    /// the text waits, in order with the others sent then, until the run
    /// takes messages.
    ///
    /// The text goes to the run's main-chain inbox: it answers the agent
    /// waiting on its inbox, or steers the turn the agent is working on.
    /// True means the run accepted it, not that the agent read it.
    #[must_use]
    pub fn send_input(&self, text: String) -> bool {
        match &mut *lock(&self.core.input) {
            Input::Waiting => false,
            Input::Held(held) => {
                held.push(text);
                true
            }
            Input::Open(control) => control.send(text),
        }
    }

    /// Whether the run has taken the operator's messages, so a message it
    /// refuses now means it ended.
    #[must_use]
    pub fn input_opened(&self) -> bool {
        matches!(*lock(&self.core.input), Input::Open(_))
    }

    /// Stops the round in flight: the run drops every effect in flight
    /// and goes on. A message already sent stays queued for the agent's
    /// next read of its inbox. Nothing happens before the run takes the
    /// operator's messages.
    pub fn stop_round(&self) {
        if let Input::Open(control) = &*lock(&self.core.input) {
            control.stop_round();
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

    /// Resolves once a close has been requested.
    pub async fn closing(&self) {
        let mut state = self.core.state.subscribe();
        // The sender lives in the core this handle holds, so the watch
        // never closes while this waits.
        let _ = state.wait_for(|state| *state != SessionState::Alive).await;
    }

    /// The recorder the run writes through: every call goes on to
    /// `inner`, and each event `inner` accepted reaches this
    /// conversation. `inner` is taken in each form in which a run's
    /// setup takes a recorder: the recorder itself, an `Arc` of it, or
    /// an `Arc<dyn RunRecorder>`.
    #[must_use]
    pub fn recorder(&self, inner: impl IntoShared<dyn RunRecorder>) -> Arc<dyn RunRecorder> {
        Arc::new(ConversationRecorder {
            conversation: self.clone(),
            inner: inner.into_shared(),
        })
    }

    /// Parses the agent `name` on `host` on the blocking pool, then runs
    /// it with `setup`. A parse failure is reported as a run failure with
    /// its located message; no run is recorded.
    ///
    /// The run's Harness control is held while the run goes on, so the
    /// operator's messages and a stop reach the run. The
    /// conversation ends with its run, or with the parse failure.
    pub async fn run(&self, host: Arc<Host>, name: &str, setup: RunSetup) {
        let parse_host = Arc::clone(&host);
        let parse_name = name.to_owned();
        self.run_harness(async move {
            let prompt = match task::spawn_blocking(move || parse_host.parse(&parse_name)).await {
                Ok(parsed) => parsed.map_err(|error| error.located_message()),
                Err(join) => Err(format!("the agent could not be parsed: {join}")),
            }?;
            Ok((Harness::new(host, prompt, setup), std::future::ready(true)))
        })
        .await;
    }

    /// Makes the Harness `harness` resolves to and runs it, or reports
    /// the message of a Harness that could not be made as a run failure.
    /// The run takes the operator's messages once the future made beside
    /// the Harness resolves `true`. A close drops both the making and the
    /// run, and the conversation ends with no report.
    pub async fn run_harness<L: Future<Output = bool>>(
        &self,
        harness: impl Future<Output = Result<(Harness, L), String>>,
    ) {
        tokio::select! {
            biased;
            () = self.closing() => {}
            () = self.make_and_run(harness) => {}
        }
        self.end();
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
                    "agent failed to parse"
                );
                self.report(FailureKind::RunFailed, message);
                return;
            }
        };
        let control = harness.control();
        *lock(&self.core.input) = Input::Held(Vec::new());
        let mut run = std::pin::pin!(harness.run());
        let result = tokio::select! {
            result = &mut run => result,
            live = live => {
                lock(&self.core.input).open(live.then_some(control));
                run.await
            }
        };
        lock(&self.core.input).drop_held();
        let failure = match result {
            Ok(report) => {
                self.note_run(report.run_id);
                tracing::info!(
                    conversation = %self.core.id,
                    agent = %self.core.agent,
                    unread = report.unread.len(),
                    "the agent run ended; this many of the operator's messages went unread"
                );
                match report.result {
                    Ok(_) => None,
                    Err(error) if error.is_canceled() => {
                        self.report(FailureKind::Canceled, CANCELED.to_owned());
                        None
                    }
                    Err(error) => Some(error.located_message()),
                }
            }
            Err(error) => Some(error.to_string()),
        };
        if let Some(message) = failure {
            tracing::warn!(
                conversation = %self.core.id,
                agent = %self.core.agent,
                %message,
                "agent run failed"
            );
            self.report(FailureKind::RunFailed, message);
        }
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
        if let Some(channels) = lock(&self.core.channels).as_ref() {
            let _ = channels.errors.send(SessionFailure { kind, message });
        }
    }

    /// Ends the conversation once its run has: the state is `Closed`, the
    /// channels close, and the conversation leaves its table.
    fn end(&self) {
        self.core.state.send_modify(|state| *state = state.done());
        lock(&self.core.channels).take();
        if let Some(table) = self.core.table.upgrade() {
            table::lock(&table).remove(&self.core.id);
        }
    }
}

/// A [`RunRecorder`] over an inner recorder that feeds one conversation:
/// every call goes on to `inner`, and each event `inner` accepted also
/// reaches the conversation once stored, so the record, the live
/// broadcast, and the transcript agree event for event.
struct ConversationRecorder {
    conversation: Conversation,
    inner: Arc<dyn RunRecorder>,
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
            self.inner.append_event(run, record, event).await?;
            // The program survives a failed round or tool dispatch (the
            // built-in chat pcalls `models.loop` and returns to waiting), so
            // the run never fails and only the conversation can tell the
            // client.
            match event {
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
            self.conversation.core.transcript.push(event, |entry| {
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

    fn end_run(
        &self,
        run: RunId,
        result: Result<String, Error>,
    ) -> BoxFuture<'_, Result<(), Error>> {
        self.inner.end_run(run, result)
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
