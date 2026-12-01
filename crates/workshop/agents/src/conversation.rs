//! One conversation: the handle a socket holds, and the state that
//! outlives any socket connection.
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

#[path = "conversation-run.rs"]
mod run;

use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

use runvil::RunControl;
use runvil::event::Event;
use runvil::harness::RunId;
use tokio::sync::{broadcast, watch};

use crate::protocol::{ConversationId, Delta, SessionEvent};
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
#[derive(Clone)]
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
        self.channels()
            .map_or_else(closed, |channels| channels.events.subscribe())
    }

    /// Subscribes to the conversation's live deltas from this call on.
    #[must_use]
    pub fn subscribe_deltas(&self) -> broadcast::Receiver<Delta> {
        self.channels()
            .map_or_else(closed, |channels| channels.deltas.subscribe())
    }

    /// Subscribes to the conversation's failure reports from this call
    /// on. Ephemeral like the deltas.
    #[must_use]
    pub fn subscribe_errors(&self) -> broadcast::Receiver<SessionFailure> {
        self.channels()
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

    /// The live senders, or `None` once the conversation has ended.
    fn channels(&self) -> Option<Channels> {
        lock(&self.core.channels).clone()
    }

    /// Notes the run the recorder began.
    pub(crate) fn note_run(&self, run: RunId) {
        *lock(&self.core.run) = Some(run);
    }

    /// Reports one operator-facing failure of `kind` with its display
    /// `message`. No receiver means no client is attached; reports are
    /// ephemeral by design.
    fn report(&self, kind: FailureKind, message: String) {
        if let Some(channels) = self.channels() {
            let _ = channels.errors.send(SessionFailure { kind, message });
        }
    }

    /// Applies one recorded event: a failed model round or tool dispatch
    /// is reported first, then the event is appended to the transcript
    /// under the next index and that same entry is broadcast.
    pub(crate) fn observe(&self, event: &Event) {
        // The program survives a failed round or tool dispatch (the
        // built-in chat pcalls `models.loop` and returns to waiting), so
        // the run never fails and only the conversation can tell the
        // client.
        match event {
            Event::ModelTurnFailed { section, .. } => self.report(
                FailureKind::ModelTurnFailed,
                format!("Model turn failed in agent `{section}`"),
            ),
            Event::ToolCallFailed { section, .. } => self.report(
                FailureKind::ToolCallFailed,
                format!("Tool call failed in agent `{section}`"),
            ),
            _ => {}
        }
        let entry = self.core.transcript.push(event);
        if let Some(channels) = self.channels() {
            // No receiver means no client is attached; the transcript
            // already holds the entry, so a late client reads it there.
            let _ = channels.events.send(entry);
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

/// Locks one of the core's slots. Every write is one store, so a poisoned
/// lock still holds a usable value.
fn lock<T>(slot: &Mutex<T>) -> MutexGuard<'_, T> {
    slot.lock().unwrap_or_else(PoisonError::into_inner)
}
