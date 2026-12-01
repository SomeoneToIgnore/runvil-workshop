//! Session lifecycle over `/agents/ws`: session isolation, status-bus
//! ordering with the backoff reset, a close ending a waiting session, a
//! program that returns framing its run's end and refusing a later
//! message, a terminal agent failure and a parse failure each surfacing
//! as an error frame, and a closed conversation resuming from its journal
//! under the state directory.

use std::time::SystemTime;

use super::*;

#[tokio::test]
async fn two_sessions_do_not_cross_talk() {
    let (base, _dir, _state) = spawn_agent_server().await;
    let mut first = connect(&base).await;
    let mut second = connect(&base).await;
    let first_id = launch_echo(&mut first).await;
    let second_id = launch_echo(&mut second).await;
    assert_ne!(first_id, second_id, "every launch is its own session");

    next_wait(&mut first).await;
    next_wait(&mut second).await;
    answer(&mut first, "alpha").await;
    answer(&mut second, "beta").await;
    let first_turn = collect_turn(&mut first).await;
    let second_turn = collect_turn(&mut second).await;

    assert_eq!(delta_text(&first_turn), "echo:alpha");
    assert_eq!(delta_text(&second_turn), "echo:beta");
    for turn in [&first_turn, &second_turn] {
        let indices: Vec<u64> = turn
            .events
            .iter()
            .filter_map(|event| event["index"].as_u64())
            .collect();
        assert_eq!(
            indices,
            [1, 2, 3],
            "each session's log is its own: after its own wait at 0, no foreign entries \
             shift the indices"
        );
    }
    assert_eq!(
        first_turn.events[0]["event"]["content"], "alpha",
        "the first session's history holds only its own input"
    );
    assert_eq!(
        second_turn.events[0]["event"]["content"], "beta",
        "the second session's history holds only its own input"
    );
    first.close().await;
    second.close().await;
}

#[tokio::test]
async fn status_frames_fire_in_order_and_a_completed_reply_resets_the_backoff() {
    let (base, _dir, state) = spawn_agent_server().await;
    // The backoff stands escalated, as after an outage; the completed
    // reply is the useful work that returns it to base.
    let _ = state.backoff().next_delay();
    let _ = state.backoff().next_delay();
    assert!(state.backoff().is_escalated_for_test());

    // Status updates arrive on the main `/ws` socket as unsolicited frames.
    let mut status = JsonSocket::connect(&format!("{base}/ws")).await;
    let mut socket = connect(&base).await;
    let _session = launch_echo(&mut socket).await;
    next_wait(&mut socket).await;
    answer(&mut socket, "ping").await;
    let turn = collect_turn(&mut socket).await;
    assert_eq!(delta_text(&turn), "echo:ping");

    // Thinking on turn dispatch, Generating on the first answer delta,
    // idle at the agent's next wait on its inbox - scanned in order
    // through the status stream.
    let deadline = Duration::from_secs(10);
    let thinking = status
        .recv_until(deadline, |frame| {
            frame["type"] == "status" && frame["activity"] == "thinking"
        })
        .await;
    assert_eq!(thinking["label"], "Running agent turn");
    let generating = status
        .recv_until(deadline, |frame| {
            frame["type"] == "status" && frame["activity"] == "generating"
        })
        .await;
    assert_eq!(generating["label"], "Streaming response...");
    let idle = status
        .recv_until(deadline, |frame| {
            frame["type"] == "status" && frame["label"] == "Ready"
        })
        .await;
    assert_eq!(idle["activity"], "general");
    assert!(
        !state.backoff().is_escalated_for_test(),
        "a completed reply records useful work and resets the backoff"
    );
    socket.close().await;
    status.close().await;
}

#[tokio::test]
async fn a_close_frame_ends_a_waiting_session_and_leaves_it_listed() {
    let (base, _dir, state) = spawn_agent_server().await;
    let mut socket = connect(&base).await;
    let session = launch_echo(&mut socket).await;
    next_wait(&mut socket).await;
    answer(&mut socket, "ping").await;
    collect_turn(&mut socket).await;
    assert!(
        state.agents().run_id(&session).is_some(),
        "the session waiting on its inbox holds its begun run"
    );

    socket.send_json(&json!({ "type": "close" })).await;
    tokio::time::timeout(Duration::from_secs(10), async {
        while state.agents().run_id(&session).is_some() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("a closed session leaves the registry");
    assert!(
        !state.agents().close(&session),
        "closing an already-closed session is a no-op"
    );
    let mut other = JsonSocket::connect(&format!("{base}/agents/ws")).await;
    assert_eq!(
        other.recv_json().await["resumable"],
        json!([{ "session": session, "agent": "echo", "title": "ping" }]),
        "the closed conversation stays open in its journal"
    );
    other.close().await;
    socket.close().await;
}

#[tokio::test]
async fn a_close_from_one_of_two_sockets_leaves_the_conversation_running_for_the_other() {
    let (base, _dir, state) = spawn_agent_server().await;
    let mut first = connect(&base).await;
    let session = launch_echo(&mut first).await;
    next_wait(&mut first).await;
    let mut second = connect(&base).await;
    second
        .send_json(&json!({ "type": "attach", "session": session }))
        .await;
    assert_eq!(second.recv_json().await["type"], "agent_session");
    next_wait(&mut second).await;

    first.send_json(&json!({ "type": "close" })).await;
    first.close().await;
    answer(&mut second, "still here").await;
    let turn = collect_turn(&mut second).await;
    assert_eq!(
        delta_text(&turn),
        "echo:still here",
        "the other socket's conversation goes on after the first one closes it"
    );
    assert!(state.agents().run_id(&session).is_some());

    second.send_json(&json!({ "type": "close" })).await;
    tokio::time::timeout(Duration::from_secs(10), async {
        while state.agents().run_id(&session).is_some() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the close from the last socket ends the conversation");
    second.close().await;
}

#[tokio::test]
async fn a_program_that_returns_frames_run_ended_and_a_later_message_is_refused() {
    let (base, _dir, _state) = spawn_agent_server().await;
    let mut socket = connect(&base).await;
    let _session = launch_echo(&mut socket).await;
    next_wait(&mut socket).await;

    answer(&mut socket, "quit").await;
    let ended = socket
        .recv_until(Duration::from_secs(10), |frame| {
            assert_ne!(
                frame["type"], "error",
                "a program that returns ends its run without an error: {frame}"
            );
            frame["type"] == "agent_event" && frame["event"]["kind"] == "run_ended"
        })
        .await;
    assert_eq!(
        ended,
        json!({
            "type": "agent_event",
            "index": 2,
            "event": { "kind": "run_ended", "section": "echo", "turn": 0, "content": "" },
        }),
        "the run's end frames right after the message it returned on, under the prompt's name"
    );

    answer(&mut socket, "too late").await;
    let refusal = socket
        .recv_until(Duration::from_secs(10), |frame| frame["type"] == "error")
        .await;
    assert_eq!(
        refusal["message"], "The agent's run has ended, so your message was not sent.",
        "a message after the run's end is refused out loud: {refusal}"
    );
    socket.close().await;
}

#[tokio::test]
async fn a_terminal_agent_failure_reaches_the_socket_as_an_error_frame() {
    let (base, dir, state) = spawn_agent_server().await;
    // An agent that dies after its first input, so the socket is attached
    // and subscribed long before the failure fires.
    std::fs::write(
        dir.path().join("agents").join("boom.md"),
        r"---
name: boom
description: The terminally failing test agent.
runvil: 0
uses:
  - user
---

## Conversation

```lua
tasks.receive()
error('kaboom')
```
",
    )
    .expect("the boom agent writes");
    let mut socket = JsonSocket::connect(&format!("{base}/agents/ws")).await;
    assert_eq!(
        socket.recv_json().await,
        json!({ "type": "agents", "agents": ["boom", "chat", "echo"], "resumable": [] }),
        "the freshly written agent is discovered on this connect"
    );
    socket
        .send_json(&json!({ "type": "launch", "agent": "boom" }))
        .await;
    let frame = socket.recv_json().await;
    assert_eq!(frame["type"], "agent_session");
    let session = frame["session"]
        .as_str()
        .expect("the acknowledgment includes the session id")
        .to_owned();

    next_wait(&mut socket).await;
    answer(&mut socket, "go").await;
    let error = socket
        .recv_until(Duration::from_secs(10), |frame| frame["type"] == "error")
        .await;
    assert!(
        error["message"]
            .as_str()
            .is_some_and(|message| message.contains("kaboom")),
        "the run's own failure reaches the SPA as an error frame, not just \
         the status bus: {error}"
    );
    // The failed run ends the session; the registry lets it go.
    tokio::time::timeout(Duration::from_secs(10), async {
        while state.agents().run_id(&session).is_some() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("a failed run leaves the registry");
    socket.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_that_fails_to_parse_reaches_the_socket_as_an_error_frame() {
    let (base, dir, _state) = spawn_agent_server().await;
    // Readable, so the launch is accepted, but with no frontmatter, so
    // the run fails at once, before the socket has attached.
    std::fs::write(dir.path().join("agents").join("broken.md"), "# Broken\n")
        .expect("the broken agent writes");
    let mut socket = JsonSocket::connect(&format!("{base}/agents/ws")).await;
    assert_eq!(
        socket.recv_json().await,
        json!({ "type": "agents", "agents": ["broken", "chat", "echo"], "resumable": [] }),
        "the freshly written agent is discovered on this connect"
    );
    socket
        .send_json(&json!({ "type": "launch", "agent": "broken" }))
        .await;
    let frame = socket.recv_json().await;
    assert_eq!(frame["type"], "agent_session", "the launch is acknowledged");

    let error = socket
        .recv_until(Duration::from_secs(10), |frame| frame["type"] == "error")
        .await;
    assert!(
        error["message"]
            .as_str()
            .is_some_and(|message| message.contains("frontmatter delimiter")),
        "the parse failure reaches the SPA as an error frame: {error}"
    );
    socket.close().await;
}

#[tokio::test]
async fn a_closed_conversation_resumes_from_its_journal_in_a_new_server() {
    let gateway = echo_gateway().await;
    let (base, dir, state) = spawn_agent_server_for_gateway(gateway.clone()).await;
    assert!(
        !dir.path().join("harness").join("conversations").exists(),
        "the server opens no journal until a run starts"
    );
    let mut socket = connect(&base).await;
    let session = launch_echo(&mut socket).await;
    let opening = next_wait(&mut socket).await;
    answer(&mut socket, "ping").await;
    let live = collect_turn(&mut socket).await;
    let pending = next_wait(&mut socket).await;
    let mut other = JsonSocket::connect(&format!("{base}/agents/ws")).await;
    assert_eq!(
        other.recv_json().await["resumable"],
        json!([{ "session": session, "agent": "echo", "title": "ping" }]),
        "a running conversation is listed too"
    );
    other
        .send_json(&json!({ "type": "resume", "session": session }))
        .await;
    assert_eq!(
        other.recv_json().await["session"],
        session,
        "a resume of a running conversation attaches to it"
    );
    other.close().await;
    socket.close().await;
    assert!(state.agents().close(&session), "the session closes");

    let (base, _state) = serve_agents_in(&gateway, dir.path()).await;
    let mut socket = JsonSocket::connect(&format!("{base}/agents/ws")).await;
    assert_eq!(
        socket.recv_json().await,
        json!({
            "type": "agents",
            "agents": ["chat", "echo"],
            "resumable": [{ "session": session, "agent": "echo", "title": "ping" }],
        }),
        "a close leaves the run open, so the new server lists it by its first message"
    );
    socket
        .send_json(&json!({ "type": "resume", "session": session }))
        .await;
    assert_eq!(socket.recv_json().await["type"], "agent_session");
    let replayed = collect_turn(&mut socket).await;
    assert_eq!(
        events_of(&replayed.waits),
        events_of(&[opening]),
        "the replay opens with the wait the first message answered"
    );
    assert_eq!(
        events_of(&replayed.events),
        events_of(&live.events),
        "the journal replays the turn's events as they were"
    );
    assert_eq!(
        next_wait(&mut socket).await["event"],
        pending["event"],
        "the replay ends on the agent's wait for its next message"
    );

    answer(&mut socket, "pong").await;
    let turn = collect_turn(&mut socket).await;
    assert_eq!(
        delta_text(&turn),
        "echo:pong",
        "the resumed run goes on live"
    );
    socket.close().await;
}

#[tokio::test]
async fn a_journal_untouched_for_30_days_is_removed_when_the_list_is_read() {
    let (base, dir, _state) = spawn_agent_server().await;
    let journals = dir.path().join("harness").join("conversations");
    std::fs::create_dir_all(&journals).expect("the journal directory creates");
    let stale = "0".repeat(32);
    let fresh = "1".repeat(32);
    let old = SystemTime::now() - Duration::from_hours(31 * 24);
    for name in [format!("{stale}.db"), format!("{stale}.db-wal")] {
        std::fs::File::create(journals.join(name))
            .expect("the stale journal file writes")
            .set_modified(old)
            .expect("the stale journal file ages");
    }
    std::fs::File::create(journals.join(format!("{fresh}.db"))).expect("the fresh journal writes");

    let _socket = connect(&base).await;
    let mut left = std::fs::read_dir(&journals)
        .expect("the journal directory reads")
        .filter_map(|entry| {
            let name = entry.expect("the entry reads").file_name();
            Some(name.to_str()?.split_once(".db")?.0.to_owned())
        })
        .collect::<Vec<_>>();
    left.dedup();
    assert_eq!(left, [fresh], "only the stale journal's files are removed");
}

fn events_of(frames: &[serde_json::Value]) -> Vec<&serde_json::Value> {
    frames.iter().map(|frame| &frame["event"]).collect()
}
