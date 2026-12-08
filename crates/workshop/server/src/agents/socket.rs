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
use axum::response::{IntoResponse, Response};
use runvil::event::Event;
use serde::Deserialize as _;
use serde_json::Value;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::{broadcast, watch};
use workshop_agents::{
    Conversation, Delta, DeltaKind, FailureKind, SessionEvent, SessionFailure, SessionState,
};
use workshop_protocol::{Activity, ErrorFrame, InputResponse};
use workshop_support::{recv_or_pending, render_message};

use super::Attachment;
use super::wire::{
    AgentDeltaFrame, AgentDeltaKind, AgentEventFrame, AgentSessionFrame, AgentsFrame,
    DiscardRefusedFrame, DiscardedFrame, RequestRefusal, SessionEndedFrame, SessionRequest,
};
use crate::error::AppError;
use crate::websocket::{SocketState, encode_frame, forward_broadcast, send_error, send_frame};

/// Upgrades a `GET /agents/ws` request to an agent-session socket. A
/// foreign `Origin` is refused with 403, as the workshop socket's
/// upgrade is.
pub(super) async fn upgrade(
    State(state): State<SocketState>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    if !state.origin_allowed(&headers) {
        return AppError::CrossSite.into_response();
    }
    ws.on_upgrade(move |socket| run_socket(socket, state))
}

/// The attachment state of one socket: the conversation it serves and the
/// per-client cursors deriving durable-frame indices.
struct Attached {
    /// The conversation this socket serves.
    conversation: Conversation,
    /// The next transcript index to consider; everything below it has
    /// been read (framed or skipped) for this client already.
    cursor: u64,
    /// The wire index the next framed entry takes: the count of
    /// transcript entries with a wire shape sent so far, so the durable
    /// frames number the transcript the client renders, gap-free.
    framed: u64,
    /// This socket's hold on the conversation, let go of when the socket
    /// goes away and released by a `close`.
    hold: Attachment,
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

type Subscriptions<'a> = (
    &'a mut Option<broadcast::Receiver<SessionEvent>>,
    &'a mut Option<broadcast::Receiver<Delta>>,
    &'a mut Option<broadcast::Receiver<SessionFailure>>,
);

/// Runs one agent-session socket until it closes or fails.
async fn run_socket(mut socket: WebSocket, state: SocketState) {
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
    // borrows `attached`; the arms keep them all in step.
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
                (Err(RecvError::Closed), Some(held)) => {
                    errors_rx = None;
                    if let Some(message) = held.conversation.unrecorded_failure() {
                        let open = end_session(held, message, &mut socket).await;
                        let_go(&mut attached, (&mut events_rx, &mut deltas_rx, &mut errors_rx));
                        open
                    } else {
                        true
                    }
                }
                (received, _) => {
                    forward_broadcast(received, &mut errors_rx, &mut socket, "agent error", |failure| {
                        encode_frame(&ErrorFrame::new(failure.message, None))
                    })
                    .await
                }
            },
            inbound = socket.recv() => match inbound {
                Some(Ok(Message::Text(text))) => 'frame: {
                    let frame: Value = match serde_json::from_str(&text) {
                        Ok(frame) => frame,
                        Err(error) => {
                            send_error(&mut socket, None, format!("invalid JSON frame: {error}"))
                                .await;
                            break 'frame true;
                        }
                    };
                    if frame.get("type").and_then(Value::as_str) == Some("input_response") {
                        let Some(current) = attached.as_ref() else {
                            send_error(
                                &mut socket,
                                None,
                                "input_response before a session is attached",
                            )
                            .await;
                            break 'frame true;
                        };
                        let response: InputResponse = match serde_json::from_value(frame) {
                            Ok(response) => response,
                            Err(error) => {
                                send_error(
                                    &mut socket,
                                    None,
                                    format!("invalid input_response: {error}"),
                                )
                                .await;
                                break 'frame true;
                            }
                        };
                        let conversation = &current.conversation;
                        if conversation.send_input(response.text) {
                            let started = state
                                .agents()
                                .is_none_or(|agents| agents.turn_started(conversation));
                            if started {
                                state.push().push_status_update(
                                    "Running agent turn",
                                    format!("agent `{}` is thinking", conversation.agent()),
                                    Activity::Thinking,
                                );
                            }
                        } else {
                            let message = if conversation.input_opened()
                                || conversation.state() != SessionState::Alive
                            {
                                "The agent's run has ended, so your message was not sent."
                            } else {
                                "The agent is not taking messages yet, so your message was not sent."
                            };
                            send_error(&mut socket, None, message).await;
                        }
                        break 'frame true;
                    }

                    let request = SessionRequest::parse(&frame);
                    match &request {
                        Ok(SessionRequest::Cancel) => {
                            if let Some(current) = attached.as_ref() {
                                // A stop is a stop reason: no reply frame of any kind. The
                                // round in flight is dropped, and a message already sent
                                // stays queued for the agent.
                                current.conversation.stop_round();
                            } else {
                                send_error(&mut socket, None, "cancel before a session is attached")
                                    .await;
                            }
                            break 'frame true;
                        }
                        Ok(SessionRequest::Close) => {
                            if !let_go(
                                &mut attached,
                                (&mut events_rx, &mut deltas_rx, &mut errors_rx),
                            ) {
                                send_error(
                                    &mut socket,
                                    None,
                                    "close before a session is attached",
                                )
                                .await;
                            }
                            break 'frame true;
                        }
                        Ok(SessionRequest::Discard { session }) => {
                            let Some(agents) = state.agents() else {
                                send_error(&mut socket, None, "agent sessions are unavailable")
                                    .await;
                                break 'frame true;
                            };
                            let conversation = attached
                                .as_ref()
                                .map(|attached| attached.conversation.clone());
                            let own = conversation.as_ref().is_some_and(|conversation| {
                                conversation.id().as_str() == session.as_str()
                            });
                            match agents.discard(session, conversation.as_ref()).await {
                                Ok(()) => {
                                    if own {
                                        let_go(
                                            &mut attached,
                                            (&mut events_rx, &mut deltas_rx, &mut errors_rx),
                                        );
                                    }
                                    break 'frame send_frame(
                                        &mut socket,
                                        &DiscardedFrame::new(session.clone()),
                                    )
                                    .await;
                                }
                                Err((refusal, stopped)) => {
                                    let gone = stopped
                                        || conversation.as_ref().is_some_and(|conversation| {
                                            conversation.state() == SessionState::Closed
                                        });
                                    let released = if gone && own {
                                        if let Some(held) = attached.as_mut()
                                            && !drain_events(held, &mut socket).await
                                        {
                                            break 'frame false;
                                        }
                                        let_go(
                                            &mut attached,
                                            (&mut events_rx, &mut deltas_rx, &mut errors_rx),
                                        )
                                    } else {
                                        false
                                    };
                                    let refused = DiscardRefusedFrame::new(
                                        session.clone(),
                                        refusal.to_string(),
                                        released,
                                    );
                                    break 'frame send_frame(&mut socket, &refused).await;
                                }
                            }
                        }
                        Ok(SessionRequest::List) => {
                            break 'frame send_agents(&state, &mut socket).await;
                        }
                        Err(
                            refusal @ (RequestRefusal::UnknownType
                            | RequestRefusal::DiscardWithoutSession),
                        ) => {
                            send_error(&mut socket, None, refusal.to_string()).await;
                            break 'frame true;
                        }
                        Ok(
                            SessionRequest::Launch { .. }
                            | SessionRequest::Attach { .. }
                            | SessionRequest::Resume { .. },
                        )
                        | Err(
                            RequestRefusal::LaunchWithoutAgent
                            | RequestRefusal::AttachWithoutSession
                            | RequestRefusal::ResumeWithoutSession,
                        ) => {}
                    }

                    // One socket serves one conversation - agent windows are modal - so
                    // a second open on an attached socket is refused, before the frame's
                    // own shape is.
                    if attached.is_some() {
                        send_error(
                            &mut socket,
                            None,
                            "this socket already serves a session; agent windows are modal",
                        )
                        .await;
                        break 'frame true;
                    }
                    let Some(agents) = state.agents() else {
                        send_error(&mut socket, None, "agent sessions are unavailable").await;
                        break 'frame true;
                    };
                    let (conversation, receivers, hold) = match request {
                        Ok(SessionRequest::Launch { agent }) => match agents.launch(&agent).await {
                            Ok(launched) => launched,
                            Err(refusal) => {
                                send_error(&mut socket, None, render_message(&refusal, true)).await;
                                break 'frame true;
                            }
                        },
                        Ok(SessionRequest::Attach { session: id }) => {
                            let Some((conversation, hold)) = agents.get(&id).and_then(|conversation| {
                                Some((conversation.clone(), agents.hold(&conversation)?))
                            }) else {
                                send_error(&mut socket, None, "unknown agent session").await;
                                break 'frame true;
                            };
                            let receivers = Receivers::subscribe(&conversation);
                            (conversation, receivers, hold)
                        }
                        Ok(SessionRequest::Resume { session: id }) => {
                            match agents.reopen(&id).await {
                                Ok(reopened) => reopened,
                                Err(refusal) => {
                                    send_error(&mut socket, None, refusal.to_string()).await;
                                    break 'frame true;
                                }
                            }
                        }
                        Err(refusal) => {
                            send_error(&mut socket, None, refusal.to_string()).await;
                            break 'frame true;
                        }
                        Ok(
                            SessionRequest::Cancel
                            | SessionRequest::Close
                            | SessionRequest::Discard { .. }
                            | SessionRequest::List,
                        ) => break 'frame true,
                    };

                    // Take the subscriptions before the replay so nothing lands
                    // between them unseen, acknowledge with the session frame,
                    // and replay the transcript from index zero.
                    let Receivers {
                        events,
                        deltas,
                        errors,
                    } = receivers;
                    events_rx = Some(events);
                    deltas_rx = Some(deltas);
                    errors_rx = Some(errors);
                    let acknowledgment =
                        AgentSessionFrame::new(conversation.id().as_str(), conversation.agent());
                    if !send_frame(&mut socket, &acknowledgment).await {
                        break 'frame false;
                    }
                    let mut next = Attached {
                        conversation,
                        cursor: 0,
                        framed: 0,
                        hold,
                    };
                    if !drain_events(&mut next, &mut socket).await {
                        break 'frame false;
                    }
                    attached = Some(next);
                    true
                }
                Some(Ok(Message::Ping(_) | Message::Pong(_) | Message::Binary(_))) => true,
                Some(Ok(Message::Close(_))) | None => false,
                Some(Err(error)) => {
                    tracing::warn!(%error, "agent session socket failed");
                    false
                }
            },
            received = recv_or_pending(&mut deltas_rx) => {
                forward_broadcast(received, &mut deltas_rx, &mut socket, "agent delta", |delta| {
                    delta_frame(delta).and_then(|frame| encode_frame(&frame))
                })
                .await
            }
            received = recv_or_pending(&mut events_rx) => match (received, attached.as_mut()) {
                (Err(RecvError::Closed), _) => {
                    events_rx = None;
                    true
                }
                (Ok(entry), Some(current)) if entry.index <= current.cursor => {
                    frame_entry(current, &entry, &mut socket).await
                }
                (_, Some(current)) => drain_events(current, &mut socket).await,
                (_, None) => true,
            },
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

async fn send_agents(state: &SocketState, socket: &mut WebSocket) -> bool {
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

/// Renders a conversation's delta as the protocol's delta frame, the reply stamp
/// passed through; `None` for a side channel the wire has no label for,
/// dropped like a lagged delta because the completed-reply event repairs
/// the transcript.
fn delta_frame(delta: Delta) -> Option<AgentDeltaFrame> {
    let channel = match delta.kind {
        DeltaKind::Text => AgentDeltaKind::Text,
        DeltaKind::Reasoning => AgentDeltaKind::Reasoning,
        // The conversation's `DeltaKind` is `#[non_exhaustive]`.
        _ => return None,
    };
    Some(AgentDeltaFrame::new(channel, delta.content, delta.reply))
}

/// Sends every transcript entry past the client's cursor as a durable
/// `agent_event` frame stamped with its wire index and, on the
/// model-round content kinds, the reply stamp its deltas had. A `false`
/// return means the client is gone.
async fn drain_events(attached: &mut Attached, socket: &mut WebSocket) -> bool {
    let transcript = attached.conversation.transcript(attached.cursor);
    for entry in &transcript {
        if !frame_entry(attached, entry, socket).await {
            return false;
        }
    }
    true
}

/// Frames one transcript entry at or past the cursor and advances the
/// cursor over it. An entry with no wire shape (every lifecycle event but
/// the run's end, task and debug events, and a task's inbox events)
/// advances the cursor without a frame or a wire index. A `false` return
/// means the client is gone.
async fn frame_entry(
    attached: &mut Attached,
    entry: &SessionEvent,
    socket: &mut WebSocket,
) -> bool {
    match advance(&mut attached.cursor, &mut attached.framed, entry) {
        Some(text) => socket.send(Message::Text(text.into())).await.is_ok(),
        None => true,
    }
}

/// Moves the transcript `cursor` past `entry` and returns the entry's
/// serialized JSON frame, stamped with the wire index `framed` and
/// advancing it. An entry below the cursor was already read and moves
/// neither; an entry with no wire shape moves only the cursor.
fn advance(cursor: &mut u64, framed: &mut u64, entry: &SessionEvent) -> Option<String> {
    if entry.index < *cursor {
        return None;
    }
    *cursor = entry.index + 1;
    // A stored payload this build cannot read has no wire shape either;
    // the transcript's index sequence stays whole.
    let event = Event::deserialize(&entry.event).ok()?;
    let frame = AgentEventFrame::new(*framed, entry.reply, &event)?;
    *framed += 1;
    serde_json::to_string(&frame).ok()
}

#[cfg(test)]
#[path = "socket-tests.rs"]
mod tests;
