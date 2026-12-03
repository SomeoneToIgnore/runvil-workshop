//! The `/agents/ws` WebSocket endpoint: one socket serving one agent
//! conversation at a time.
//!
//! On connect the server pushes the discovered agent list and the
//! conversations a journal holds unfinished. The client then sends
//! `{"type":"launch","agent":"..."}` to start a conversation,
//! `{"type":"attach","session":"..."}` to reattach to a running one, or
//! `{"type":"resume","session":"..."}` to reopen a listed one from its
//! journal - conversations outlive sockets, so a reconnect replays the
//! conversation's transcript from index zero, the agent's waits on its
//! inbox (`awaiting_input`) included. While attached, the loop streams
//! three families: durable `agent_event` frames drained from the
//! conversation's transcript by a per-client cursor (the event broadcast
//! is only the wakeup, so a lagged receiver loses nothing), ephemeral
//! `agent_delta` frames from the conversation's delta channel (drops
//! repair via the superseding event), and ephemeral `error` frames
//! reporting a failed model round or tool dispatch the program survived
//! or a run that ended in error with its end recorded; a run with no
//! recorded end goes out as
//! `{"type":"session_ended","session":"...","message":"..."}` after the
//! transcript, and the socket lets the conversation go.
//! `{"type":"input_response","text":"..."}` sends the
//! operator's message to the run whenever the operator sends it: an
//! accepted message dispatches the turn (the Thinking status push), and a
//! refused one is answered with an error frame saying whether the run has
//! ended or not started yet; a message sent while a resumed run replays
//! its journal is accepted and waits until the run takes messages;
//! `{"type":"cancel"}` stops the round in
//! flight - a stop reason, never an error: a message already sent stays
//! queued for the agent, and the frames that follow are the same run's
//! own. `{"type":"close"}` releases this socket's hold on the attached
//! conversation, which ends in this process once no other socket holds
//! it, and its run stays open in its journal.
//! `{"type":"discard","session":"..."}` deletes a conversation that no
//! other socket holds, and every agent socket then gets the list again;
//! a refused one is answered with
//! `{"type":"discard_refused","session":"...","message":"...","released":false}`,
//! `released` true when the discard stopped this socket's own
//! conversation before it was refused, so the socket no longer serves
//! it. `{"type":"list"}` asks for the list again.
//!
//! One task owns the socket: a single `select!` loop reads and writes
//! the same handle, per the server's socket rule; the conversation table
//! behind it is the launcher's, [`super`]'s documented carve-out.

use axum::extract::State;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::http::HeaderMap;
use axum::response::Response;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::{broadcast, watch};

use workshop_agents::{
    Conversation, Delta, FailureKind, SessionEvent, SessionFailure, SessionState,
};
use workshop_protocol::{Activity, ErrorFrame, InputResponse};
use workshop_support::recv_or_pending;

use super::socket_frames::{delta_frame, drain_events, frame_entry};
use super::state::SessionsState;
use super::{Attachment, LaunchRefusal};
use crate::agents::wire::{
    AgentSessionFrame, AgentsFrame, DiscardRefusedFrame, RequestRefusal, SessionEndedFrame,
    SessionRequest,
};
use crate::websocket::{cross_site_refusal, send_error, send_frame};

/// Upgrades a `GET /agents/ws` request to an agent-session socket. A
/// foreign `Origin` is refused with 403, as the workshop socket's
/// upgrade is.
pub(super) async fn upgrade(
    State(state): State<SessionsState>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    if !state.origin_allowed(&headers) {
        return cross_site_refusal();
    }
    ws.on_upgrade(move |socket| run_socket(socket, state))
}

/// The attachment state of one socket: the conversation it serves and the
/// per-client cursors deriving durable-frame indices.
pub(super) struct Attached {
    /// The conversation this socket serves.
    pub(super) conversation: Conversation,
    /// The next transcript index to consider; everything below it has
    /// been read (framed or skipped) for this client already.
    pub(super) cursor: u64,
    /// The wire index the next framed entry takes: the count of
    /// transcript entries with a wire shape sent so far, so the durable
    /// frames number the transcript the client renders, gap-free.
    pub(super) framed: u64,
    /// This socket's hold on the conversation, let go of when the socket
    /// goes away and released by a `close`.
    pub(super) hold: Attachment,
}

/// Runs one agent-session socket until it closes or fails.
async fn run_socket(mut socket: WebSocket, state: SessionsState) {
    let mut lists = state.agents().map(|agents| agents.subscribe_lists());
    // The list is discovered per connect: the frame is a complete
    // snapshot, so a directory edited between connects is picked up by
    // the next window and each later list push through `subscribe_lists`.
    // An unregistered sessions handle degrades the discovery to the empty
    // list.
    if !send_agents(&state, &mut socket).await {
        return;
    }
    let mut attached: Option<Attached> = None;
    // The subscriptions are stored beside the attachment (not inside it)
    // so the select! arms below can borrow them while the inbound arm
    // borrows `attached`; attach() and the arms keep them all in step.
    let mut events_rx: Option<broadcast::Receiver<SessionEvent>> = None;
    let mut deltas_rx: Option<broadcast::Receiver<Delta>> = None;
    let mut errors_rx: Option<broadcast::Receiver<SessionFailure>> = None;

    loop {
        let open = tokio::select! {
            // Biased, in this order: error reports first - one-off and
            // causally ahead of the wait that follows a failed round, so
            // the error frame precedes the next `awaiting_input` on the
            // wire; inbound next keeps the socket read at all times, so a
            // cancel lands while a stream runs hot, except while a discard
            // or a resume waits for a closing run, at most 5 s; deltas
            // before the event drain, so when a whole round sits queued
            // the chunks flush before the durable event that supersedes
            // them; the event drain last loses nothing, because the cursor
            // delivers everything past it whenever it runs.
            biased;
            received = recv_or_pending(&mut errors_rx) => match (received, attached.as_mut()) {
                (Ok(failure), Some(held)) if failure.kind == FailureKind::Unrecorded => {
                    let open = end_session(held, failure.message, &mut socket).await;
                    let_go(&mut attached, (&mut events_rx, &mut deltas_rx, &mut errors_rx));
                    open
                }
                (received, _) => forward_error(received, &mut errors_rx, &mut socket).await,
            },
            inbound = socket.recv() => {
                let subscriptions = (&mut events_rx, &mut deltas_rx, &mut errors_rx);
                on_inbound(&state, inbound, &mut attached, subscriptions, &mut socket).await
            }
            received = recv_or_pending(&mut deltas_rx) => {
                forward_delta(received, &mut deltas_rx, &mut socket).await
            }
            received = recv_or_pending(&mut events_rx) => {
                forward_event(received, &mut events_rx, attached.as_mut(), &mut socket).await
            }
            changed = changed_or_pending(&mut lists) => {
                if changed {
                    send_agents(&state, &mut socket).await
                } else {
                    lists = None;
                    true
                }
            }
        };
        if !open {
            break;
        }
    }
    // The socket detaches; the conversation lives on. Reconnecting
    // replays the transcript.
}

async fn changed_or_pending(lists: &mut Option<watch::Receiver<()>>) -> bool {
    match lists {
        Some(lists) => lists.changed().await.is_ok(),
        None => std::future::pending().await,
    }
}

async fn send_agents(state: &SessionsState, socket: &mut WebSocket) -> bool {
    let (discovered, resumable) = match state.agents() {
        Some(agents) => (agents.discover(), agents.resumable().await),
        None => (Vec::new(), Vec::new()),
    };
    send_frame(socket, &AgentsFrame::new(discovered, resumable)).await
}

async fn end_session(attached: &mut Attached, message: String, socket: &mut WebSocket) -> bool {
    if !drain_events(attached, socket).await {
        return false;
    }
    let session = attached.conversation.id().as_str().to_owned();
    send_frame(socket, &SessionEndedFrame::new(session, message)).await
}

/// Forwards one session error report. Errors are ephemeral: a lagged
/// receiver misses only what the durable transcript shows as a turn with
/// no reply. A `false` return means the client is gone.
async fn forward_error(
    received: Result<SessionFailure, RecvError>,
    errors_rx: &mut Option<broadcast::Receiver<SessionFailure>>,
    socket: &mut WebSocket,
) -> bool {
    match received {
        Ok(failure) => send_frame(socket, &ErrorFrame::new(failure.message, None)).await,
        Err(RecvError::Lagged(skipped)) => {
            tracing::debug!(skipped, "agent error receiver lagged; reports dropped");
            true
        }
        Err(RecvError::Closed) => {
            *errors_rx = None;
            true
        }
    }
}

/// Handles one inbound socket read. A `false` return means the socket
/// closed or failed, or the client is gone.
async fn on_inbound(
    state: &SessionsState,
    inbound: Option<Result<Message, axum::Error>>,
    attached: &mut Option<Attached>,
    subscriptions: Subscriptions<'_>,
    socket: &mut WebSocket,
) -> bool {
    match inbound {
        Some(Ok(Message::Text(text))) => {
            handle_frame(state, &text, attached, subscriptions, socket).await
        }
        Some(Ok(Message::Ping(_) | Message::Pong(_) | Message::Binary(_))) => true,
        Some(Ok(Message::Close(_))) | None => false,
        Some(Err(error)) => {
            tracing::warn!(%error, "agent session socket failed");
            false
        }
    }
}

/// Forwards one delta. Deltas are ephemeral: a lagged client skips chunks
/// and the superseding durable event repairs the transcript. A `false`
/// return means the client is gone.
async fn forward_delta(
    received: Result<Delta, RecvError>,
    deltas_rx: &mut Option<broadcast::Receiver<Delta>>,
    socket: &mut WebSocket,
) -> bool {
    match received {
        Ok(delta) => match delta_frame(delta) {
            Some(frame) => send_frame(socket, &frame).await,
            None => true,
        },
        Err(RecvError::Lagged(skipped)) => {
            tracing::debug!(skipped, "agent delta receiver lagged; chunks dropped");
            true
        }
        Err(RecvError::Closed) => {
            *deltas_rx = None;
            true
        }
    }
}

/// Handles one event wakeup. The broadcast is only the wakeup: a live
/// entry at the cursor frames directly, and anything else (a gap, a lag,
/// even a closed receiver) drains the transcript from the cursor, so no
/// entry is ever lost. A `false` return means the client is gone.
async fn forward_event(
    received: Result<SessionEvent, RecvError>,
    events_rx: &mut Option<broadcast::Receiver<SessionEvent>>,
    attached: Option<&mut Attached>,
    socket: &mut WebSocket,
) -> bool {
    match (received, attached) {
        (Err(RecvError::Closed), _) => {
            *events_rx = None;
            true
        }
        (received, Some(attached)) => on_event_wake(attached, received.ok(), socket).await,
        (_, None) => true,
    }
}

/// A conversation's three live channels, subscribed together, so the
/// socket that attaches with them misses nothing sent from that point
/// on. A receiver still yields what was queued after its channel
/// closes, so a run that fails and ends before the socket attaches
/// still reaches it.
pub(super) struct Receivers {
    events: broadcast::Receiver<SessionEvent>,
    deltas: broadcast::Receiver<Delta>,
    errors: broadcast::Receiver<SessionFailure>,
}

impl Receivers {
    /// Subscribes to every live channel of `conversation`.
    pub(super) fn subscribe(conversation: &Conversation) -> Receivers {
        Receivers {
            events: conversation.subscribe_events(),
            deltas: conversation.subscribe_deltas(),
            errors: conversation.subscribe_errors(),
        }
    }
}

/// The three channel subscriptions an attachment holds, passed as one
/// bundle so [`handle_frame`] can replace them atomically on attach.
type Subscriptions<'a> = (
    &'a mut Option<broadcast::Receiver<SessionEvent>>,
    &'a mut Option<broadcast::Receiver<Delta>>,
    &'a mut Option<broadcast::Receiver<SessionFailure>>,
);

/// Handles one inbound text frame. A `false` return means the client is
/// gone and the socket loop should end.
async fn handle_frame(
    state: &SessionsState,
    text: &str,
    attached: &mut Option<Attached>,
    subscriptions: Subscriptions<'_>,
    socket: &mut WebSocket,
) -> bool {
    let frame: serde_json::Value = match serde_json::from_str(text) {
        Ok(frame) => frame,
        Err(error) => {
            send_error(socket, None, format!("invalid JSON frame: {error}")).await;
            return true;
        }
    };
    let request = match frame.get("type").and_then(serde_json::Value::as_str) {
        Some("input_response") => {
            answer_input(state, frame, attached.as_ref(), socket).await;
            return true;
        }
        _ => SessionRequest::parse(&frame),
    };
    let open = match request {
        Ok(SessionRequest::Cancel) => {
            if let Some(attached) = attached.as_ref() {
                // A stop is a stop reason: no reply frame of any kind. The
                // round in flight is dropped, and a message already sent
                // stays queued for the agent.
                attached.conversation.stop_round();
            } else {
                send_error(socket, None, "cancel before a session is attached").await;
            }
            return true;
        }
        Ok(SessionRequest::Close) => {
            if !let_go(attached, subscriptions) {
                send_error(socket, None, "close before a session is attached").await;
            }
            return true;
        }
        Ok(SessionRequest::Discard { session }) => {
            let Some(agents) = state.agents() else {
                send_error(socket, None, "agent sessions are unavailable").await;
                return true;
            };
            let conversation = attached
                .as_ref()
                .map(|attached| attached.conversation.clone());
            let own = conversation
                .as_ref()
                .is_some_and(|conversation| conversation.id().as_str() == session);
            match agents.discard(&session, conversation.as_ref()).await {
                Ok(()) => {
                    if own {
                        let_go(attached, subscriptions);
                    }
                }
                Err((refusal, stopped)) => {
                    let released = stopped && own && let_go(attached, subscriptions);
                    let refused = DiscardRefusedFrame::new(session, refusal.to_string(), released);
                    return send_frame(socket, &refused).await;
                }
            }
            return true;
        }
        Ok(SessionRequest::List) => return send_agents(state, socket).await,
        Ok(SessionRequest::Launch { agent }) => Ok(OpenRequest::Launch { agent }),
        Ok(SessionRequest::Attach { session }) => Ok(OpenRequest::Attach { session }),
        Ok(SessionRequest::Resume { session }) => Ok(OpenRequest::Resume { session }),
        Err(refusal @ (RequestRefusal::UnknownType | RequestRefusal::DiscardWithoutSession)) => {
            send_error(socket, None, refusal.to_string()).await;
            return true;
        }
        Err(
            refusal @ (RequestRefusal::LaunchWithoutAgent
            | RequestRefusal::AttachWithoutSession
            | RequestRefusal::ResumeWithoutSession),
        ) => Err(refusal),
    };
    handle_open(state, open, attached, subscriptions, socket).await
}

fn let_go(attached: &mut Option<Attached>, subscriptions: Subscriptions<'_>) -> bool {
    let Some(released) = attached.take() else {
        return false;
    };
    let (events_rx, deltas_rx, errors_rx) = subscriptions;
    *events_rx = None;
    *deltas_rx = None;
    *errors_rx = None;
    let _ = released.hold.release();
    true
}

/// A [`SessionRequest`] that opens a conversation.
enum OpenRequest {
    /// Start a conversation running `agent`.
    Launch { agent: String },
    /// Reattach to the running conversation `session`.
    Attach { session: String },
    /// Reopen the conversation `session` from its journal, or attach to it
    /// when it runs.
    Resume { session: String },
}

/// Handles an `input_response` frame: sends the operator's message to the
/// attached conversation's run and, when the run accepts it, reports the
/// dispatched turn; a message the run refuses is answered with an error
/// frame.
async fn answer_input(
    state: &SessionsState,
    frame: serde_json::Value,
    attached: Option<&Attached>,
    socket: &mut WebSocket,
) {
    let Some(attached) = attached else {
        send_error(socket, None, "input_response before a session is attached").await;
        return;
    };
    let response: InputResponse = match serde_json::from_value(frame) {
        Ok(response) => response,
        Err(error) => {
            send_error(socket, None, format!("invalid input_response: {error}")).await;
            return;
        }
    };
    let conversation = &attached.conversation;
    if conversation.send_input(response.text) {
        // The run took the message: the turn is dispatched.
        state.push().push_status_update(
            "Running agent turn",
            format!("agent `{}` is thinking", conversation.agent()),
            Activity::Thinking,
        );
    } else {
        send_error(socket, None, refused_input_text(conversation)).await;
    }
}

/// The text of the error frame answering a message the run refused: the
/// run either is not opened to messages yet or has ended. A run opened to
/// messages takes every message until it ends, so a refusal after that
/// means it ended, even before the conversation is `Closed`.
fn refused_input_text(conversation: &Conversation) -> &'static str {
    if conversation.input_opened() || conversation.state() != SessionState::Alive {
        "The agent's run has ended, so your message was not sent."
    } else {
        "The agent is not taking messages yet, so your message was not sent."
    }
}

/// Handles a `launch`, `attach`, or `resume` request, or the refusal of a
/// malformed one: resolves the conversation it names and attaches the
/// socket to it. One socket serves one conversation - agent windows are
/// modal - so a second open on an attached socket is refused, before the
/// frame's own shape is. A `false` return means the client is gone.
async fn handle_open(
    state: &SessionsState,
    open: Result<OpenRequest, RequestRefusal>,
    attached: &mut Option<Attached>,
    subscriptions: Subscriptions<'_>,
    socket: &mut WebSocket,
) -> bool {
    if attached.is_some() {
        send_error(
            socket,
            None,
            "this socket already serves a session; agent windows are modal",
        )
        .await;
        return true;
    }
    let Some(agents) = state.agents() else {
        send_error(socket, None, "agent sessions are unavailable").await;
        return true;
    };
    let (conversation, receivers, hold) = match open {
        Ok(OpenRequest::Launch { agent }) => match agents.launch(&agent).await {
            Ok((conversation, receivers)) => {
                let hold = agents.attach(&conversation);
                (conversation, receivers, hold)
            }
            Err(refusal) => {
                send_error(socket, None, refusal_text(&refusal)).await;
                return true;
            }
        },
        Ok(OpenRequest::Attach { session: id }) => {
            let Some((conversation, hold)) = agents
                .get(&id)
                .and_then(|conversation| Some((conversation.clone(), agents.hold(&conversation)?)))
            else {
                send_error(socket, None, "unknown agent session").await;
                return true;
            };
            let receivers = Receivers::subscribe(&conversation);
            (conversation, receivers, hold)
        }
        Ok(OpenRequest::Resume { session: id }) => match agents.reopen(&id).await {
            Ok(reopened) => reopened,
            Err(refusal) => {
                send_error(socket, None, refusal.to_string()).await;
                return true;
            }
        },
        Err(refusal) => {
            send_error(socket, None, refusal.to_string()).await;
            return true;
        }
    };
    attach(
        conversation,
        receivers,
        hold,
        attached,
        subscriptions,
        socket,
    )
    .await
}

/// The text of the error frame reporting a refused launch: the refusal
/// and its cause chain. A refusal's `Display` is only its own
/// message, so an unreadable agent source would otherwise reach the
/// client as the bare "agent session state unavailable" with the
/// filesystem's diagnosis gone.
fn refusal_text(refusal: &LaunchRefusal) -> String {
    let mut text = refusal.to_string();
    let mut next = std::error::Error::source(refusal);
    while let Some(cause) = next {
        let _ = std::fmt::Write::write_fmt(&mut text, format_args!(": {cause}"));
        next = cause.source();
    }
    text
}

/// Attaches the socket to `conversation`: takes `receivers` as the
/// socket's three subscriptions (subscribed before the replay, so nothing
/// lands between them unseen), acknowledges with the session frame, and
/// replays the conversation's transcript from index zero, so a client
/// that attaches while the agent waits on its inbox ends on that wait's
/// `awaiting_input`. A `false` return means the client is gone.
async fn attach(
    conversation: Conversation,
    receivers: Receivers,
    hold: Attachment,
    attached: &mut Option<Attached>,
    (events_rx, deltas_rx, errors_rx): Subscriptions<'_>,
    socket: &mut WebSocket,
) -> bool {
    let Receivers {
        events,
        deltas,
        errors,
    } = receivers;
    *events_rx = Some(events);
    *deltas_rx = Some(deltas);
    *errors_rx = Some(errors);
    let acknowledgment = AgentSessionFrame::new(
        conversation.id().to_string(),
        conversation.agent().to_owned(),
    );
    let mut state = Attached {
        conversation,
        cursor: 0,
        framed: 0,
        hold,
    };
    if !send_frame(socket, &acknowledgment).await || !drain_events(&mut state, socket).await {
        return false;
    }
    *attached = Some(state);
    true
}

/// Frames what an event wakeup delivered: the live entry itself when it
/// is the entry at the cursor (or one the replay already covered, which
/// frames nothing), else - a gap past the cursor, or a lag that delivered
/// no entry - the transcript from the cursor on. A `false` return means
/// the client is gone.
async fn on_event_wake(
    attached: &mut Attached,
    entry: Option<SessionEvent>,
    socket: &mut WebSocket,
) -> bool {
    match entry {
        Some(entry) if entry.index <= attached.cursor => {
            frame_entry(attached, &entry, socket).await
        }
        _ => drain_events(attached, socket).await,
    }
}

#[cfg(test)]
#[path = "socket-tests.rs"]
mod tests;
