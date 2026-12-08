//! Agent-session frames: the `/agents/ws` socket's frame family, typed
//! beside the socket that is their only producer.
//!
//! On connect the server pushes [`AgentsFrame`], the discovered agent
//! list and the conversations a journal holds unfinished. The client opens
//! a session with `{"type":"launch","agent":"..."}`, reattaches with
//! `{"type":"attach","session":"..."}`, or resumes a listed conversation
//! with `{"type":"resume","session":"..."}`; each is answered with
//! [`AgentSessionFrame`] naming the session id. A running
//! session streams [`AgentEventFrame`]s - the durable event log, each
//! frame holding its log index, replayed from the top on attach - and
//! [`AgentDeltaFrame`]s, the ephemeral live chunks, each stamped with the
//! `reply` id of its round. The event log says when the agent waits on
//! its empty inbox for the operator
//! (`awaiting_input`), holds each message the operator sent
//! (`user_message`), and closes with `run_ended` once the run ends, after
//! which the run takes no more messages; when the run ends with no end in
//! its journal, the socket instead sends
//! `{"type":"session_ended","session":"...","message":"..."}` after the
//! transcript and lets the conversation go. `{"type":"cancel"}` fires the
//! session's turn-cancel: cancellation is a stop reason, never an error -
//! no error frame follows, and the agent's chat loop returns to its
//! inbox, where it goes on with a message already queued and otherwise
//! waits. `{"type":"close"}` releases the socket's hold on the attached
//! conversation, as closing its tab does, and the conversation ends in
//! this process once no socket holds it: its run stays open in its
//! journal, so the conversation is listed and resumes later.
//! Frames already in flight from the canceled round may still arrive
//! after the cancel: a defined grace window, never a protocol violation.
//! The canceled round never settles, so the SPA drops its pending chunks
//! once a later round settles.
//!
//! A session-level failure is pushed as an id-less
//! [`ErrorFrame`](workshop_protocol::ErrorFrame): a model round that
//! failed while the program survived it (the built-in chat `pcall`s
//! `models.loop` and returns to waiting), or a run that ended in error.
//! Delivery on this socket: ephemeral - the reports are sent on a bounded
//! broadcast beside the deltas and may drop under lag; the durable
//! transcript already shows the failed turn as one without a reply, and
//! terminal failures also land on the status bus.
//!
//! The TypeScript half of this contract is
//! `crates/workshop/ui/src/services/protocol.ts`; the two files
//! cross-cite each other so a shape change touches both or neither.
//! Every shape is pinned by this module's tests and by the shared fixture
//! `tests/fixtures/agent-frames.json`, asserted as the same JSON by the
//! SPA suite's `crates/workshop/ui/test/agent-wire-fixtures.mjs`, so drift
//! on either side fails that side's tests.

use std::borrow::Cow;

use runvil::event::Event;
use runvil::ids::{ChainId, TaskId};
use runvil::metrics::{CallMetrics, ToolCallEvent};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// A session request the client sends: `launch`, `attach`, `resume`,
/// `cancel`, `close`, `discard`, or `list`.
/// Fields beyond the ones a variant names are ignored.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(super) enum SessionRequest {
    /// `{"type":"launch","agent":"..."}` starts a session running `agent`.
    Launch {
        /// The discovered agent to run.
        agent: String,
    },
    /// `{"type":"attach","session":"..."}` reattaches to a running
    /// session.
    Attach {
        /// The id an earlier [`AgentSessionFrame`] named.
        session: String,
    },
    /// `{"type":"resume","session":"..."}` reopens a conversation the
    /// agent list names from its journal, or attaches to it when it runs.
    Resume {
        /// The id a [`ResumableConversation`] named.
        session: String,
    },
    /// `{"type":"cancel"}` fires the attached session's turn-cancel.
    Cancel,
    /// `{"type":"close"}` releases the socket's hold on the attached
    /// conversation, which ends in this process once no socket holds it;
    /// its run stays open in its journal.
    Close,
    /// `{"type":"discard","session":"..."}` deletes a conversation that no
    /// other socket holds.
    Discard {
        /// The id an [`AgentSessionFrame`] or a [`ResumableConversation`]
        /// named.
        session: String,
    },
    /// `{"type":"list"}` asks for the agents frame again.
    List,
}

/// Why an inbound frame is not a [`SessionRequest`]. Each variant renders
/// as the socket's refusal text, so serde's own error text never reaches
/// the client.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub(super) enum RequestRefusal {
    /// A `launch` frame whose `agent` is absent or not a string.
    #[error("launch frame without an agent name")]
    LaunchWithoutAgent,
    /// An `attach` frame whose `session` is absent or not a string.
    #[error("attach frame without a session id")]
    AttachWithoutSession,
    /// A `resume` frame whose `session` is absent or not a string.
    #[error("resume frame without a session id")]
    ResumeWithoutSession,
    /// A `discard` frame whose `session` is absent or not a string.
    #[error("discard frame without a session id")]
    DiscardWithoutSession,
    /// A frame whose `type` names no request. The socket routes
    /// `input_response` before parsing, so the text lists it too.
    #[error(
        "unknown frame type; expected \"launch\", \"attach\", \"resume\", \
         \"input_response\", \"cancel\", \"close\", \"discard\", or \"list\""
    )]
    UnknownType,
}

impl SessionRequest {
    /// Parses one inbound frame. Only a JSON object carries a `type`, so
    /// anything else is an unknown type.
    ///
    /// # Errors
    /// Returns the [`RequestRefusal`] naming what the frame lacks.
    pub(super) fn parse(frame: &Value) -> Result<Self, RequestRefusal> {
        let refusal = match frame.get("type").and_then(Value::as_str) {
            Some("launch") => RequestRefusal::LaunchWithoutAgent,
            Some("attach") => RequestRefusal::AttachWithoutSession,
            Some("resume") => RequestRefusal::ResumeWithoutSession,
            Some("discard") => RequestRefusal::DiscardWithoutSession,
            Some("cancel" | "close" | "list") => RequestRefusal::UnknownType,
            _ => return Err(RequestRefusal::UnknownType),
        };
        Self::deserialize(frame).map_err(|_| refusal)
    }
}

/// The agent list, pushed when an `/agents/ws` socket connects, to every
/// agent socket after each delete, when a conversation takes its first
/// message since it was launched or reopened, and when one ends, and sent
/// in answer to a `list` request:
/// `{"type":"agents","agents":["chat","research"],"resumable":[...]}`, each
/// resumable conversation with its `session`, `agent`, and `title`, the
/// operator's first message, newest first.
///
/// Delivery: ephemeral - every push is the complete discovered list;
/// there is no incremental form to lose.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(super) struct AgentsFrame {
    #[serde(rename = "type")]
    kind: &'static str,
    /// The launchable agent names, in discovery order.
    agents: Vec<String>,
    /// The conversations a journal holds unfinished, newest first.
    resumable: Vec<ResumableConversation>,
}

impl AgentsFrame {
    /// Builds the list frame over the discovered agent names and the
    /// resumable conversations.
    #[must_use]
    pub(super) fn new(agents: Vec<String>, resumable: Vec<ResumableConversation>) -> Self {
        Self {
            kind: "agents",
            agents,
            resumable,
        }
    }
}

/// One conversation of [`AgentsFrame`]'s resumable list:
/// `{"session":"...","agent":"...","title":"..."}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(super) struct ResumableConversation {
    /// The conversation's id, which a `resume` frame names.
    session: String,
    /// The agent the conversation runs.
    agent: String,
    /// The first message the operator sent, cut to a bounded length.
    title: String,
}

impl ResumableConversation {
    /// Builds the entry for the conversation `session` running `agent`.
    #[must_use]
    pub(super) fn new(session: String, agent: String, title: String) -> Self {
        Self {
            session,
            agent,
            title,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(super) struct DiscardedFrame {
    #[serde(rename = "type")]
    kind: &'static str,
    session: String,
}

impl DiscardedFrame {
    #[must_use]
    pub(super) fn new(session: String) -> Self {
        Self {
            kind: "discarded",
            session,
        }
    }
}

/// The answer to a refused `discard`:
/// `{"type":"discard_refused","session":"...","message":"...","released":false}`;
/// `released` is true when the discard stopped the socket's own
/// conversation before it was refused, so the socket no longer serves it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(super) struct DiscardRefusedFrame {
    #[serde(rename = "type")]
    kind: &'static str,
    session: String,
    message: String,
    released: bool,
}

impl DiscardRefusedFrame {
    #[must_use]
    pub(super) fn new(session: String, message: String, released: bool) -> Self {
        Self {
            kind: "discard_refused",
            session,
            message,
            released,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(super) struct SessionEndedFrame {
    #[serde(rename = "type")]
    kind: &'static str,
    session: String,
    message: String,
}

impl SessionEndedFrame {
    #[must_use]
    pub(super) fn new(session: String, message: String) -> Self {
        Self {
            kind: "session_ended",
            session,
            message,
        }
    }
}

/// The direct reply to a `launch` or `attach` frame:
/// `{"type":"agent_session","session":"...","agent":"..."}`. The client
/// keeps the session id to reattach after a disconnect - sessions
/// outlive sockets.
///
/// Delivery: durable - a direct per-request reply sent by the loop that
/// owns the socket, the contract's no-cursor case.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(super) struct AgentSessionFrame<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    /// The session's unguessable id.
    session: &'a str,
    /// The launched agent's name.
    agent: &'a str,
}

impl<'a> AgentSessionFrame<'a> {
    /// Builds the acknowledgment for `session` running `agent`.
    #[must_use]
    pub(super) fn new(session: &'a str, agent: &'a str) -> Self {
        Self {
            kind: "agent_session",
            session,
            agent,
        }
    }
}

/// The kind of one agent event, named as the Agent Client Protocol's
/// `sessionUpdate` kinds are, so the SPA's transcript stays
/// ACP-conversant:
///
/// | Variant | Label |
/// |---|---|
/// | [`AssistantReply`](Self::AssistantReply) | `agent_message` |
/// | [`AssistantToolCalls`](Self::AssistantToolCalls) | `tool_call` |
/// | [`ToolResult`](Self::ToolResult) | `tool_call_update` |
/// | [`Thinking`](Self::Thinking) | `agent_thought` |
/// | [`UserInput`](Self::UserInput) | `user_message` |
/// | [`AwaitingInput`](Self::AwaitingInput) | `awaiting_input` |
/// | [`RunEnded`](Self::RunEnded) | `run_ended` |
///
/// Exactly the Engine's content [`Event`] variants a transcript renders,
/// the main chain's inbox events, and its run's end: every other
/// lifecycle event, task and debug events, and a task's inbox events
/// never frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[non_exhaustive]
enum AgentEventKind {
    /// A completed assistant reply.
    #[serde(rename = "agent_message")]
    AssistantReply,
    /// A batch of tool calls the model requested.
    #[serde(rename = "tool_call")]
    AssistantToolCalls,
    /// The result of one dispatched tool call.
    #[serde(rename = "tool_call_update")]
    ToolResult,
    /// A completed block of model thinking.
    #[serde(rename = "agent_thought")]
    Thinking,
    /// Text the user supplied.
    #[serde(rename = "user_message")]
    UserInput,
    /// The agent waits on its empty inbox for the operator's next message.
    #[serde(rename = "awaiting_input")]
    AwaitingInput,
    /// The agent's run ended, succeeded or failed, from the run's
    /// `RunSucceeded` or `RunFailed` event: it takes no more messages.
    #[serde(rename = "run_ended")]
    RunEnded,
}

/// One content [`Event`] in the shape the `/agents/ws` wire uses: the
/// ACP-labelled `kind`, the reporting `section`, the model-turn counter,
/// the kind-specific `content` string (a tool-call batch renders as the
/// JSON array of its calls), and the model, tool-call id, finish reason,
/// and metrics where the kind includes them. `content` and every other
/// free-text field is untrusted model-, tool-, or user-authored data.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[non_exhaustive]
struct AgentEvent<'a> {
    /// What kind of thing happened.
    kind: AgentEventKind,
    /// The reporting scope: the agent's name.
    section: &'a str,
    /// The model-turn counter the event was reported under.
    turn: u32,
    /// The kind-specific untrusted payload.
    content: Cow<'a, str>,
    /// The model that produced the event, for model-attributed kinds.
    #[serde(skip_serializing_if = "Option::is_none")]
    model: Option<&'a str>,
    /// The provider-issued tool-call id the event answers to, for tool
    /// results.
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_call_id: Option<&'a str>,
    /// The provider's finish reason, when it sent one.
    #[serde(skip_serializing_if = "Option::is_none")]
    finish_reason: Option<&'a str>,
    /// Everything measured about the model call that produced the event.
    #[serde(skip_serializing_if = "Option::is_none")]
    metrics: Option<&'a CallMetrics>,
}

/// Whether `event` was reported under the main chain, task `0`, whose
/// inbox the operator's messages fill.
fn on_main_chain(event: &Event) -> bool {
    event.provenance().task == TaskId::from(ChainId::root())
}

impl<'a> AgentEvent<'a> {
    /// Projects one Engine event onto the wire shape, or `None` for a
    /// variant the transcript does not render (every lifecycle event but
    /// the run's end, task and debug events, and a task's inbox events). A
    /// message that entered the main chain's inbox frames as the
    /// operator's `user_message`, since only the operator fills that
    /// inbox, the main chain parking on its empty inbox frames as
    /// `awaiting_input`, and the run's end under the main chain frames as
    /// `run_ended` with empty content.
    #[must_use]
    fn from_event(event: &'a Event) -> Option<Self> {
        let base = |kind: AgentEventKind, turn: u32, content: Cow<'a, str>| AgentEvent {
            kind,
            section: event.section(),
            turn,
            content,
            model: None,
            tool_call_id: None,
            finish_reason: None,
            metrics: None,
        };
        Some(match event {
            Event::Thinking {
                turn, model, text, ..
            } => AgentEvent {
                model: Some(model.as_str()),
                ..base(
                    AgentEventKind::Thinking,
                    *turn,
                    Cow::Borrowed(text.as_str()),
                )
            },
            Event::AssistantReply {
                turn,
                text,
                finish_reason,
                model,
                metrics,
                ..
            } => AgentEvent {
                model: Some(model.as_str()),
                finish_reason: finish_reason.as_deref(),
                metrics: metrics.as_ref(),
                ..base(
                    AgentEventKind::AssistantReply,
                    *turn,
                    Cow::Borrowed(text.as_str()),
                )
            },
            Event::AssistantToolCalls {
                turn, model, calls, ..
            } => AgentEvent {
                model: Some(model.as_str()),
                ..base(
                    AgentEventKind::AssistantToolCalls,
                    *turn,
                    Cow::Owned(render_tool_calls(calls)),
                )
            },
            Event::InboxMessage { text, .. } if on_main_chain(event) => {
                base(AgentEventKind::UserInput, 0, Cow::Borrowed(text.as_str()))
            }
            Event::InboxWaiting { .. } if on_main_chain(event) => {
                base(AgentEventKind::AwaitingInput, 0, Cow::Borrowed(""))
            }
            Event::RunSucceeded { .. } | Event::RunFailed { .. } if on_main_chain(event) => {
                base(AgentEventKind::RunEnded, 0, Cow::Borrowed(""))
            }
            Event::ToolResult {
                turn,
                tool_call_id,
                content,
                ..
            } => AgentEvent {
                tool_call_id: Some(tool_call_id.as_str()),
                ..base(
                    AgentEventKind::ToolResult,
                    *turn,
                    Cow::Borrowed(content.as_str()),
                )
            },
            _ => return None,
        })
    }
}

/// Renders a tool-call batch as the JSON array of its calls, so a reader
/// parses the ids, names, and arguments back out of one string field.
/// The calls hold only strings and JSON values, so serialization cannot
/// fail; the fallback keeps the projection total.
fn render_tool_calls(calls: &[ToolCallEvent]) -> String {
    serde_json::to_string(calls).unwrap_or_else(|_| "[]".to_owned())
}

/// One durable entry of an agent session's event log:
/// `{"type":"agent_event","index":N,"event":{...}}` plus, on the
/// model-round content kinds (`agent_thought`, `agent_message`,
/// `tool_call`), the `reply` id that coalesces the round's ephemeral
/// deltas away (see [`AgentDeltaFrame`]).
///
/// Delivery: durable - `index` is the entry's position in the session's
/// event log, and the per-client cursor recovers everything past it on
/// reconnect.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub(super) struct AgentEventFrame<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    /// The entry's log index.
    index: u64,
    /// The reply id this event settles, present on the model-round
    /// content kinds and omitted elsewhere.
    #[serde(skip_serializing_if = "Option::is_none")]
    reply: Option<u64>,
    /// The logged entry, in its wire shape.
    event: AgentEvent<'a>,
}

impl<'a> AgentEventFrame<'a> {
    /// Builds the frame for the entry at `index`, or `None` when `event`
    /// is a variant the transcript does not render.
    #[must_use]
    pub(super) fn new(index: u64, reply: Option<u64>, event: &'a Event) -> Option<Self> {
        Some(Self {
            kind: "agent_event",
            index,
            reply,
            event: AgentEvent::from_event(event)?,
        })
    }
}

/// Which streaming side channel one agent delta belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub(super) enum AgentDeltaKind {
    /// Answer content, superseded by the round's `agent_message` event.
    Text,
    /// Reasoning content, superseded by the round's `agent_thought`
    /// event.
    Reasoning,
}

/// One live streaming chunk of an agent's model round:
/// `{"type":"agent_delta","kind":"text","content":"...","reply":N}`.
///
/// Every delta is stamped with the `reply` id of its round, the id the
/// round's durable event carries, so the SPA coalesces chunks by that id
/// and replaces them when the event arrives (the ACP messageId
/// chunk-vs-upsert rule). A withdrawn round ends with no superseding
/// event: a message that lands while a round streams withdraws it, and
/// the reissued round streams under a new id, so the SPA drops the
/// withdrawn round's chunks at that `user_message`.
///
/// Delivery: ephemeral - deltas are sent on a bounded broadcast and may drop
/// under lag; the completed-reply event is the repair path, which is why
/// agent deltas never enter the event log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(super) struct AgentDeltaFrame {
    #[serde(rename = "type")]
    kind: &'static str,
    /// Which side channel the chunk belongs to.
    #[serde(rename = "kind")]
    channel: AgentDeltaKind,
    /// The chunk's text.
    content: String,
    /// The id of the delta's round.
    reply: u64,
}

impl AgentDeltaFrame {
    /// Builds a delta frame holding `content` on `channel`, stamped with
    /// its round's `reply` id.
    #[must_use]
    pub(super) fn new(channel: AgentDeltaKind, content: String, reply: u64) -> Self {
        Self {
            kind: "agent_delta",
            channel,
            content,
            reply,
        }
    }
}

#[cfg(test)]
#[path = "wire-tests.rs"]
mod tests;
