//! Session lifecycle over `/agents/ws`: session isolation, status-bus
//! ordering with the backoff reset, a close ending a waiting session, a
//! program that returns framing its run's end and refusing a later
//! message, a terminal agent failure and a parse failure each surfacing
//! as an error frame, and a closed conversation resuming from its journal
//! under the state directory.

use std::path::Path;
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
async fn every_socket_gets_the_list_when_a_chat_takes_its_first_message() {
    let (base, _dir, _state) = spawn_agent_server().await;
    let mut socket = connect(&base).await;
    let mut other = connect(&base).await;
    let session = launch_echo(&mut socket).await;
    next_wait(&mut socket).await;
    answer(&mut socket, "ping").await;
    collect_turn(&mut socket).await;

    let pushed = tokio::time::timeout(Duration::from_secs(10), other.recv_json())
        .await
        .expect("the other socket gets a list without asking");
    assert_eq!(
        (&pushed["type"], &pushed["resumable"]),
        (
            &json!("agents"),
            &json!([{ "session": session, "agent": "echo", "title": "ping" }])
        )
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
async fn an_agent_that_fails_to_parse_ends_its_session_on_the_socket() {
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

    let ended = socket
        .recv_until(Duration::from_secs(10), |frame| {
            frame["type"] == "session_ended" || frame["type"] == "error"
        })
        .await;
    assert_eq!(
        (ended["type"].clone(), ended["session"].clone()),
        (json!("session_ended"), frame["session"].clone())
    );
    assert!(
        ended["message"]
            .as_str()
            .is_some_and(|message| message.contains("frontmatter delimiter")),
        "the parse failure reaches the SPA as the session's end: {ended}"
    );
    socket.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_message_to_a_sub_task_does_not_stand_in_for_the_chats_first_message() {
    let (base, dir, _state) = spawn_agent_server().await;
    std::fs::write(dir.path().join("agents").join("relay.md"), RELAY)
        .expect("the relay agent writes");
    let mut socket = JsonSocket::connect(&format!("{base}/agents/ws")).await;
    let mut other = JsonSocket::connect(&format!("{base}/agents/ws")).await;
    socket.recv_json().await;
    other.recv_json().await;
    let session = launch(&mut socket, "relay").await;
    next_wait(&mut socket).await;
    answer(&mut socket, "ping").await;

    let listed = json!([{ "session": session, "agent": "relay", "title": "ping" }]);
    let pushed = other
        .recv_until(Duration::from_secs(10), |frame| {
            frame["type"] == "agents" && frame["resumable"] == listed
        })
        .await;
    assert_eq!(pushed["resumable"], listed);
    other.close().await;
    socket.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn every_socket_gets_the_list_when_a_run_ends() {
    let (base, dir, _state) = spawn_agent_server().await;
    std::fs::write(dir.path().join("agents").join("broken.md"), "# Broken\n")
        .expect("the broken agent writes");
    let mut socket = JsonSocket::connect(&format!("{base}/agents/ws")).await;
    let mut other = JsonSocket::connect(&format!("{base}/agents/ws")).await;
    let connected = (socket.recv_json().await, other.recv_json().await);
    socket
        .send_json(&json!({ "type": "launch", "agent": "broken" }))
        .await;

    let pushed = tokio::time::timeout(Duration::from_secs(10), other.recv_json())
        .await
        .expect("the other socket gets a list once the run ends");
    assert_eq!(
        (&connected.1["type"], &pushed["type"], &pushed["resumable"]),
        (&json!("agents"), &json!("agents"), &json!([]))
    );
    other.close().await;
    socket.close().await;
}

#[tokio::test]
async fn a_closed_conversation_resumes_from_its_journal_in_the_same_server() {
    let (base, _dir, state) = spawn_agent_server().await;
    let mut socket = connect(&base).await;
    let session = launch_echo(&mut socket).await;
    next_wait(&mut socket).await;
    answer(&mut socket, "ping").await;
    collect_turn(&mut socket).await;
    next_wait(&mut socket).await;
    socket.close().await;
    assert!(state.agents().close(&session), "the session closes");
    left_the_registry(&state, &session).await;

    let mut again = connect(&base).await;
    again
        .send_json(&json!({ "type": "resume", "session": session }))
        .await;
    let acknowledged = again
        .recv_until(Duration::from_secs(10), |frame| {
            frame["type"] == "agent_session" || frame["type"] == "error"
        })
        .await;
    assert_eq!(acknowledged["type"], "agent_session", "{acknowledged}");
    collect_turn(&mut again).await;
    next_wait(&mut again).await;
    answer(&mut again, "pong").await;
    assert_eq!(delta_text(&collect_turn(&mut again).await), "echo:pong");
    again.close().await;
}

#[tokio::test]
async fn a_resume_whose_replay_diverges_ends_the_session_after_its_transcript_and_frees_the_socket()
{
    let (base, dir, state) = spawn_agent_server().await;
    let mut socket = connect(&base).await;
    let session = launch_echo(&mut socket).await;
    next_wait(&mut socket).await;
    answer(&mut socket, "ping").await;
    collect_turn(&mut socket).await;
    next_wait(&mut socket).await;
    socket.close().await;
    assert!(state.agents().close(&session), "the session closes");
    left_the_registry(&state, &session).await;
    let echo = dir.path().join("agents").join("echo.md");
    let edited = std::fs::read_to_string(&echo)
        .expect("the echo agent reads")
        .replace("messages:user(text)", "messages:user(text .. '!')");
    std::fs::write(&echo, edited).expect("the echo agent rewrites");

    let mut again = connect(&base).await;
    again
        .send_json(&json!({ "type": "resume", "session": session }))
        .await;
    let mut frames = Vec::new();
    while frames
        .last()
        .is_none_or(|frame: &serde_json::Value| frame["type"] != "session_ended")
    {
        frames.push(
            again
                .recv_until(Duration::from_secs(10), |frame| frame["type"] != "agents")
                .await,
        );
    }
    let ended = frames.last().cloned().unwrap_or_default();
    let relaunched = launch_echo(&mut again).await;

    assert_eq!(
        (
            frames.first().map(|frame| frame["type"].clone()),
            frames
                .iter()
                .any(|frame| frame["event"]["kind"] == "user_message"
                    && frame["event"]["content"] == "ping"),
            frames.iter().any(|frame| frame["type"] == "error"),
            ended["session"].clone(),
            ended["message"]
                .as_str()
                .is_some_and(|message| message.contains("replay diverged")),
            relaunched != session,
        ),
        (
            Some(json!("agent_session")),
            true,
            false,
            json!(session),
            true,
            true
        ),
        "{frames:#?}"
    );
    again.close().await;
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
async fn the_list_removes_a_journal_that_is_stale_or_long_empty_and_keeps_the_rest() {
    let (base, dir, state) = spawn_agent_server().await;
    let journals = dir.path().join("harness").join("conversations");
    let mut listed = connect(&base).await;
    let kept = launch_echo(&mut listed).await;
    next_wait(&mut listed).await;
    answer(&mut listed, "ping").await;
    collect_turn(&mut listed).await;
    let mut quitting = connect(&base).await;
    let ended = launch_echo(&mut quitting).await;
    next_wait(&mut quitting).await;
    answer(&mut quitting, "quit").await;
    left_the_registry(&state, &ended).await;
    let fresh = closed_empty_chat(&base, &state).await;
    let old = closed_empty_chat(&base, &state).await;
    let two_days_ago = SystemTime::now() - Duration::from_hours(48);
    let expired = "0".repeat(32);
    for name in [format!("{expired}.db"), format!("{expired}.db-wal")] {
        std::fs::File::create(journals.join(name)).expect("the stale journal file writes");
    }
    std::fs::File::create(journals.join(format!("{}.db-wal", "1".repeat(32))))
        .expect("the side file of no database writes");
    for id in [&old, &expired] {
        let age = if *id == expired {
            SystemTime::now() - Duration::from_hours(31 * 24)
        } else {
            two_days_ago
        };
        for entry in std::fs::read_dir(&journals).expect("the journal directory reads") {
            let path = entry.expect("the entry reads").path();
            if path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with(&format!("{id}.db")))
            {
                std::fs::File::options()
                    .write(true)
                    .open(&path)
                    .expect("the journal file opens")
                    .set_modified(age)
                    .expect("the journal file ages");
            }
        }
    }

    let mut reader = JsonSocket::connect(&format!("{base}/agents/ws")).await;

    assert_eq!(
        reader.recv_json().await["resumable"],
        json!([{ "session": kept, "agent": "echo", "title": "ping" }])
    );
    let mut left = Vec::from([kept, fresh, ended]);
    left.sort_unstable();
    assert_eq!(journal_ids(&journals), left);
    reader.close().await;
    quitting.close().await;
    listed.close().await;
}

#[tokio::test]
async fn a_discard_deletes_a_conversation_no_other_tab_holds_and_every_socket_gets_the_list() {
    let (base, dir, state) = spawn_agent_server().await;
    let journals = dir.path().join("harness").join("conversations");
    let mut open = connect(&base).await;
    let held = launch_echo(&mut open).await;
    next_wait(&mut open).await;
    answer(&mut open, "ping").await;
    collect_turn(&mut open).await;
    let mut closed = connect(&base).await;
    let gone = launch_echo(&mut closed).await;
    next_wait(&mut closed).await;
    answer(&mut closed, "pong").await;
    collect_turn(&mut closed).await;
    closed.send_json(&json!({ "type": "close" })).await;
    left_the_registry(&state, &gone).await;
    let mut picker = JsonSocket::connect(&format!("{base}/agents/ws")).await;
    picker.recv_json().await;

    picker
        .send_json(&json!({ "type": "discard", "session": held }))
        .await;
    assert_eq!(
        picker
            .recv_until(Duration::from_secs(10), |frame| frame["type"] != "agents")
            .await,
        json!({
            "type": "discard_refused",
            "session": held,
            "message": "the conversation is open in a chat tab; close that tab to delete it",
            "released": false,
        })
    );
    picker
        .send_json(&json!({ "type": "discard", "session": gone }))
        .await;
    assert_eq!(
        picker
            .recv_until(Duration::from_secs(10), |frame| frame["type"] != "agents")
            .await,
        json!({ "type": "discarded", "session": gone })
    );
    let listed = json!([{ "session": held, "agent": "echo", "title": "ping" }]);
    for socket in [&mut picker, &mut closed, &mut open] {
        let pushed = socket
            .recv_until(Duration::from_secs(10), |frame| {
                frame["type"] == "agents" && frame["resumable"] == listed
            })
            .await;
        assert_eq!(pushed["resumable"], listed);
    }
    assert_eq!(journal_ids(&journals), [held.as_str()]);

    open.send_json(&json!({ "type": "discard", "session": held }))
        .await;
    assert_eq!(
        open.recv_until(Duration::from_secs(10), |frame| frame["type"] != "agents")
            .await,
        json!({ "type": "discarded", "session": held })
    );
    let pushed = open
        .recv_until(Duration::from_secs(10), |frame| {
            frame["type"] == "agents" && frame["resumable"] == json!([])
        })
        .await;
    assert_eq!(
        (pushed["resumable"].clone(), journal_ids(&journals)),
        (json!([]), Vec::<String>::new())
    );
    let relaunched = launch_echo(&mut open).await;
    assert_ne!(relaunched, held);
    picker.close().await;
    closed.close().await;
    open.close().await;
}

#[cfg(unix)]
#[tokio::test]
async fn a_delete_of_a_sockets_own_chat_refused_after_its_run_stopped_lets_the_chat_go() {
    use std::os::unix::fs::PermissionsExt as _;

    let (base, dir, _state) = spawn_agent_server().await;
    let journals = dir.path().join("harness").join("conversations");
    let mut open = connect(&base).await;
    let held = launch_echo(&mut open).await;
    next_wait(&mut open).await;
    answer(&mut open, "ping").await;
    collect_turn(&mut open).await;
    let writable = std::fs::metadata(&journals)
        .expect("the journal directory exists")
        .permissions();
    std::fs::set_permissions(&journals, std::fs::Permissions::from_mode(0o555))
        .expect("the journal directory turns read-only");

    open.send_json(&json!({ "type": "discard", "session": held }))
        .await;
    let refused = open
        .recv_until(Duration::from_secs(10), |frame| {
            frame["type"] == "discard_refused"
        })
        .await;
    std::fs::set_permissions(&journals, writable).expect("the journal directory turns writable");
    let list = open
        .recv_until(Duration::from_secs(10), |frame| frame["type"] == "agents")
        .await;
    let still_resumable = list["resumable"]
        .as_array()
        .is_some_and(|listed| listed.iter().any(|entry| entry["session"] == held));
    let relaunched = launch_echo(&mut open).await;

    assert_eq!(
        (
            refused,
            journal_ids(&journals).contains(&held),
            still_resumable,
            relaunched != held
        ),
        (
            json!({
                "type": "discard_refused",
                "session": held,
                "message": "the conversation's journal could not be removed",
                "released": true,
            }),
            true,
            true,
            true
        )
    );
    open.close().await;
}

#[cfg(unix)]
#[tokio::test]
async fn a_refused_delete_of_a_naturally_ended_chat_still_frees_the_socket() {
    use std::os::unix::fs::PermissionsExt as _;

    let (base, dir, state) = spawn_agent_server().await;
    let journals = dir.path().join("harness").join("conversations");
    let mut open = connect(&base).await;
    let held = launch_echo(&mut open).await;
    next_wait(&mut open).await;
    answer(&mut open, "quit").await;
    open.recv_until(Duration::from_secs(10), |frame| {
        frame["type"] == "agent_event" && frame["event"]["kind"] == "run_ended"
    })
    .await;
    left_the_registry(&state, &held).await;

    let writable = std::fs::metadata(&journals)
        .expect("the journal directory exists")
        .permissions();
    std::fs::set_permissions(&journals, std::fs::Permissions::from_mode(0o555))
        .expect("the journal directory turns read-only");

    open.send_json(&json!({ "type": "discard", "session": held }))
        .await;
    let refused = open
        .recv_until(Duration::from_secs(10), |frame| {
            frame["type"] == "discard_refused"
        })
        .await;
    std::fs::set_permissions(&journals, writable).expect("the journal directory turns writable");
    let relaunched = launch_echo(&mut open).await;

    assert_eq!(
        (refused, relaunched != held),
        (
            json!({
                "type": "discard_refused",
                "session": held,
                "message": "the conversation's journal could not be removed",
                "released": true,
            }),
            true
        )
    );
    open.close().await;
}

fn events_of(frames: &[serde_json::Value]) -> Vec<&serde_json::Value> {
    frames.iter().map(|frame| &frame["event"]).collect()
}

async fn left_the_registry(state: &AppState, session: &str) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while state.agents().run_id(session).is_some() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the closed conversation leaves the registry");
}

fn journal_ids(journals: &Path) -> Vec<String> {
    let mut ids = std::fs::read_dir(journals)
        .expect("the journal directory reads")
        .filter_map(|entry| {
            let name = entry.expect("the entry reads").file_name();
            Some(name.to_str()?.split_once(".db")?.0.to_owned())
        })
        .collect::<Vec<_>>();
    ids.sort_unstable();
    ids.dedup();
    ids
}

async fn closed_empty_chat(base: &str, state: &AppState) -> String {
    let mut socket = connect(base).await;
    let session = launch_echo(&mut socket).await;
    next_wait(&mut socket).await;
    socket.send_json(&json!({ "type": "close" })).await;
    left_the_registry(state, &session).await;
    socket.close().await;
    session
}

const RELAY: &str = "---\nname: relay\ndescription: d\nrunvil: 0\n---\n\n\
    ## Main\n\n```lua\n\
    local child = tasks.spawn('../Child')\n\
    tasks.send(child, 'first')\n\
    tasks.join_any({ child })\n\
    tasks.receive()\n\
    return tasks.receive()\n```\n\n\
    ## Child\n\n```lua\nreturn (tasks.receive())\n```\n";
