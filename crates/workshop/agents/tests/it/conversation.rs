//! A conversation over its one run: the run's report becomes the
//! conversation's failure report, an agent that fails to parse is a
//! run-failed report with no run recorded, a message sent before the run
//! is handed its Harness reaches no run, a message sent before the run
//! takes messages waits for it, a stop leaves the agent waiting on its
//! inbox, a close drops the run without ending it, and the conversation
//! ends with its run.

// clippy.toml's allow-expect-in-tests covers #[test] functions only, not
// the helpers they share; failing a test by panicking with the invariant
// named is exactly what these are for.
#![expect(
    clippy::expect_used,
    reason = "test helpers fail by panicking with the invariant named"
)]

use std::sync::Arc;
use std::time::Duration;

use runvil::harness::{MemoryRecorder, RunId};
use runvil::{Harness, Host, RunSetup};
use tokio::sync::{broadcast, oneshot};
use workshop_agents::{
    Conversation, ConversationId, Conversations, FailureKind, SessionEvent, SessionFailure,
    SessionState,
};

use crate::support::{AGENT, prompt, run_for};

const DEADLINE: Duration = Duration::from_secs(10);

/// A section that returns the operator's next message.
const RECEIVES: &str = "return (tasks.receive())";

/// Runs the conversation's one run over `source` on its own task.
fn start(
    conversation: &Conversation,
    recorder: &Arc<MemoryRecorder>,
    source: String,
) -> tokio::task::JoinHandle<()> {
    let (host, setup) = run_for(conversation, Arc::clone(recorder), source);
    let conversation = conversation.clone();
    tokio::spawn(async move {
        conversation
            .run_harness(async move { made(host, setup, async { true }) })
            .await;
    })
}

/// Waits until the run's main chain parks on its empty inbox, as the
/// conversation's live events report it.
async fn waits_on_its_inbox(events: &mut broadcast::Receiver<SessionEvent>) {
    tokio::time::timeout(DEADLINE, async {
        loop {
            let entry = events.recv().await.expect("the event channel is open");
            if entry.event["kind"] == "inbox_waiting" {
                return;
            }
        }
    })
    .await
    .expect("the agent waits on its inbox in time");
}

async fn ended(run: tokio::task::JoinHandle<()>) {
    tokio::time::timeout(DEADLINE, run)
        .await
        .expect("the run ends in time")
        .expect("the run's task joins");
}

/// Every failure report still queued.
fn reports(errors: &mut broadcast::Receiver<SessionFailure>) -> Vec<SessionFailure> {
    std::iter::from_fn(|| errors.try_recv().ok()).collect()
}

#[tokio::test]
async fn a_failed_report_becomes_a_run_failed_report_and_ends_the_conversation() {
    let table = Conversations::new();
    let conversation = table.open("boom");
    let recorder = Arc::new(MemoryRecorder::new());
    let mut errors = conversation.subscribe_errors();
    let mut events = conversation.subscribe_events();

    ended(start(&conversation, &recorder, prompt("error('kaboom')"))).await;

    let reports = reports(&mut errors);
    assert_eq!(reports.len(), 1, "one report: {reports:?}");
    assert_eq!(reports[0].kind, FailureKind::RunFailed);
    assert!(
        reports[0].message.contains("kaboom"),
        "the run's own failure is the message: {reports:?}"
    );
    assert_eq!(conversation.state(), SessionState::Closed);
    let run = conversation.run_id().expect("the recorder began the run");
    let Some(Err(error)) = recorder.result(run) else {
        panic!("the run is recorded as failed");
    };
    assert!(!error.is_canceled(), "a failure is not a cancel: {error:?}");
    assert_eq!(
        reports[0].message,
        error.located_message(),
        "the report is the recorded failure's located message"
    );
    assert!(
        table.get(conversation.id()).is_none(),
        "an ended conversation leaves the table"
    );
    while let Ok(_entry) = events.try_recv() {}
    assert!(
        matches!(
            events.try_recv(),
            Err(broadcast::error::TryRecvError::Closed)
        ),
        "an ended conversation's channels close"
    );
}

#[tokio::test]
async fn an_agent_that_fails_to_parse_reports_an_unrecorded_run_and_records_no_run() {
    let table = Conversations::new();
    let conversation = table.open("unclosed");
    let recorder = Arc::new(MemoryRecorder::new());
    let mut errors = conversation.subscribe_errors();
    let unclosed = "---\nname: unclosed\ndescription: d\nrunvil: 0\n\n## Only\n".to_owned();
    let (host, _setup) = run_for(&conversation, Arc::clone(&recorder), unclosed.clone());
    let parse_failure = host
        .parse(AGENT)
        .expect_err("a frontmatter that is never closed does not parse");

    ended(start(&conversation, &recorder, unclosed)).await;

    let reports = reports(&mut errors);
    assert_eq!(
        reports,
        [SessionFailure {
            kind: FailureKind::Unrecorded,
            message: parse_failure.located_message(),
        }],
        "the parse failure's located message is the one report, of a run with no recorded end"
    );
    assert_eq!(conversation.run_id(), None, "no run began");
    assert_eq!(
        recorder.meta(RunId::from_raw(1)),
        None,
        "the recorder holds no run"
    );
    assert_eq!(conversation.state(), SessionState::Closed);
    assert!(
        table.get(conversation.id()).is_none(),
        "the conversation ends with its parse failure"
    );
}

#[tokio::test]
async fn a_completed_report_reports_nothing_and_ends_the_conversation() {
    let table = Conversations::new();
    let conversation = table.open("done");
    let recorder = Arc::new(MemoryRecorder::new());
    let mut errors = conversation.subscribe_errors();

    ended(start(&conversation, &recorder, prompt("return 'finished'"))).await;

    assert!(
        reports(&mut errors).is_empty(),
        "a completed run reports nothing"
    );
    assert_eq!(conversation.state(), SessionState::Closed);
    let run = conversation.run_id().expect("the recorder began the run");
    assert_eq!(
        recorder.result(run),
        Some(Ok("finished".to_owned())),
        "the result is the text the agent's Lua returned, where a run with no text ends as `done`"
    );
    assert!(table.get(conversation.id()).is_none());
}

#[tokio::test]
async fn a_close_while_the_agent_waits_on_its_inbox_drops_the_run_and_records_no_end() {
    let table = Conversations::new();
    let conversation = table.open("receive");
    let recorder = Arc::new(MemoryRecorder::new());
    let mut errors = conversation.subscribe_errors();
    let mut events = conversation.subscribe_events();
    let run = start(&conversation, &recorder, prompt(RECEIVES));
    waits_on_its_inbox(&mut events).await;

    assert!(
        table.close(conversation.id()),
        "the open conversation closes"
    );
    assert_eq!(
        conversation.state(),
        SessionState::Closing,
        "a close is Closing until the run ends"
    );
    ended(run).await;

    assert!(reports(&mut errors).is_empty(), "a close is never an error");
    assert_eq!(conversation.state(), SessionState::Closed);
    assert!(
        !conversation.send_input("after the close".to_owned()),
        "an ended run refuses the message"
    );
    let run = conversation.run_id().expect("the recorder began the run");
    assert_eq!(recorder.result(run), None, "the run stays open");
    assert!(!table.close(conversation.id()), "a second close is a no-op");
}

#[tokio::test]
async fn a_close_before_the_run_starts_begins_no_run() {
    let table = Conversations::new();
    let conversation = table.open("early");
    let recorder = Arc::new(MemoryRecorder::new());
    let mut errors = conversation.subscribe_errors();

    conversation.close();
    ended(start(&conversation, &recorder, prompt("return 'never'"))).await;

    assert_eq!(conversation.run_id(), None, "no run began");
    assert_eq!(recorder.meta(RunId::from_raw(1)), None);
    assert!(reports(&mut errors).is_empty(), "a close is never an error");
    assert_eq!(conversation.state(), SessionState::Closed);
}

#[tokio::test]
async fn a_stop_while_the_agent_waits_on_its_inbox_leaves_the_wait_and_a_message_answers_it() {
    let table = Conversations::new();
    let conversation = table.open("receive");
    let recorder = Arc::new(MemoryRecorder::new());
    let mut errors = conversation.subscribe_errors();
    let mut events = conversation.subscribe_events();
    let run = start(&conversation, &recorder, prompt(RECEIVES));
    waits_on_its_inbox(&mut events).await;

    conversation.stop_round();
    // The stop is taken by the run's loop; the agent's wait on its inbox
    // has nothing in flight for it to drop, so a message still answers it.
    tokio::task::yield_now().await;
    assert!(
        conversation.send_input("still here".to_owned()),
        "the live run accepts the message"
    );
    ended(run).await;

    assert!(reports(&mut errors).is_empty(), "a stop is never an error");
    let run = conversation.run_id().expect("the recorder began the run");
    assert_eq!(
        recorder.result(run),
        Some(Ok("still here".to_owned())),
        "the run went on past the stop to the operator's message"
    );
}

#[tokio::test]
async fn a_message_sent_before_the_run_is_handed_its_harness_returns_false_and_reaches_no_run() {
    let table = Conversations::new();
    let conversation = table.open("early");
    let recorder = Arc::new(MemoryRecorder::new());
    assert!(
        !conversation.send_input("too early".to_owned()),
        "a conversation whose run has no Harness yet refuses the message"
    );
    let mut events = conversation.subscribe_events();
    let run = start(&conversation, &recorder, prompt(RECEIVES));
    waits_on_its_inbox(&mut events).await;
    assert!(
        conversation.send_input("in time".to_owned()),
        "the run, handed its Harness, accepts the message"
    );
    ended(run).await;

    let run = conversation.run_id().expect("the recorder began the run");
    assert_eq!(
        recorder.result(run),
        Some(Ok("in time".to_owned())),
        "the run read the message sent once it had its Harness"
    );
    assert!(
        !recorder
            .records(run)
            .iter()
            .any(|record| record.payload.to_string().contains("too early")),
        "the refused message reached no record"
    );
}

#[tokio::test]
async fn messages_sent_before_the_run_takes_messages_wait_and_reach_it_in_order() {
    let table = Conversations::new();
    let conversation = table.open("held");
    let recorder = Arc::new(MemoryRecorder::new());
    let mut events = conversation.subscribe_events();
    let (open, run) = start_held(
        &conversation,
        &recorder,
        "return (tasks.receive() .. ' ' .. tasks.receive())",
    );
    waits_on_its_inbox(&mut events).await;
    assert!(conversation.send_input("first".to_owned()));
    assert!(conversation.send_input("second".to_owned()));
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!run.is_finished(), "a held message has not reached the run");

    open.send(()).expect("the run waits to take messages");
    ended(run).await;
    let run = conversation.run_id().expect("the recorder began the run");
    assert_eq!(recorder.result(run), Some(Ok("first second".to_owned())));
}

#[tokio::test]
async fn a_run_that_never_takes_messages_drops_the_held_ones_and_refuses_later_ones() {
    let table = Conversations::new();
    let conversation = table.open("held");
    let recorder = Arc::new(MemoryRecorder::new());
    let mut events = conversation.subscribe_events();
    let mut errors = conversation.subscribe_errors();
    let (open, run) = start_held(&conversation, &recorder, RECEIVES);
    waits_on_its_inbox(&mut events).await;
    assert!(conversation.send_input("held".to_owned()));

    drop(open);
    let accepted = tokio::time::timeout(DEADLINE, async {
        let mut accepted = 1;
        while conversation.send_input("later".to_owned()) {
            accepted += 1;
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        accepted
    })
    .await
    .expect("the run refuses messages once it never takes them");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!run.is_finished(), "the held message never reached the run");
    conversation.close();
    ended(run).await;
    assert_eq!(
        errors.try_recv().ok(),
        Some(SessionFailure {
            kind: FailureKind::RunFailed,
            message: if accepted == 1 {
                "1 message sent while the conversation resumed was not delivered".to_owned()
            } else {
                format!(
                    "{accepted} messages sent while the conversation resumed were not delivered"
                )
            },
        })
    );
}

#[tokio::test]
async fn a_closing_conversation_keeps_its_id_until_its_run_is_dropped() {
    let table = Conversations::new();
    let conversation = table.open("receive");
    let recorder = Arc::new(MemoryRecorder::new());
    let mut events = conversation.subscribe_events();
    let run = start(&conversation, &recorder, prompt(RECEIVES));
    waits_on_its_inbox(&mut events).await;

    assert!(table.close(conversation.id()));
    assert_eq!(
        table.reopen(conversation.id().clone(), "receive"),
        None,
        "the closing conversation still holds its id"
    );
    ended(run).await;
    assert_eq!(table.get(conversation.id()), None);
    let reopened = table.reopen(conversation.id().clone(), "receive");
    assert_eq!(
        reopened.as_ref().map(Conversation::id),
        Some(conversation.id())
    );
}

#[tokio::test]
async fn a_close_while_messages_are_held_refuses_each_later_message() {
    let table = Conversations::new();
    let conversation = table.open("held");
    let recorder = Arc::new(MemoryRecorder::new());
    let mut events = conversation.subscribe_events();
    let (_open, run) = start_held(&conversation, &recorder, RECEIVES);
    waits_on_its_inbox(&mut events).await;
    assert!(conversation.send_input("held".to_owned()));

    conversation.close();
    ended(run).await;

    assert!(!conversation.send_input("after the close".to_owned()));
}

#[tokio::test]
async fn a_reopened_conversation_holds_a_message_sent_before_its_harness_is_made() {
    let table = Conversations::new();
    let conversation = table
        .reopen(ConversationId::fresh(), "held")
        .expect("a fresh id opens");
    let recorder = Arc::new(MemoryRecorder::new());
    assert!(
        conversation.send_input("early".to_owned()),
        "a reopened conversation holds the message for its run"
    );

    ended(start(&conversation, &recorder, prompt(RECEIVES))).await;

    let run = conversation.run_id().expect("the recorder began the run");
    assert_eq!(recorder.result(run), Some(Ok("early".to_owned())));
}

#[tokio::test]
async fn entries_recorded_before_the_run_takes_messages_are_marked_replayed() {
    let table = Conversations::new();
    let conversation = table.open("held");
    let recorder = Arc::new(MemoryRecorder::new());
    let mut events = conversation.subscribe_events();
    let (open, run) = start_held(&conversation, &recorder, RECEIVES);
    waits_on_its_inbox(&mut events).await;
    let held = conversation.transcript(0).len();
    assert!(conversation.send_input("answer".to_owned()));

    open.send(()).expect("the run waits to take messages");
    ended(run).await;

    let flags = conversation
        .transcript(0)
        .iter()
        .map(|entry| entry.replayed)
        .collect::<Vec<_>>();
    let (replayed, live) = flags.split_at(held);
    assert_eq!(
        (
            replayed.is_empty(),
            replayed.contains(&false),
            live.is_empty(),
            live.contains(&true)
        ),
        (false, false, false, false)
    );
}

/// Runs the conversation's one run over `lua` on its own task, taking the
/// operator's messages once the returned sender fires and never when it
/// drops.
fn start_held(
    conversation: &Conversation,
    recorder: &Arc<MemoryRecorder>,
    lua: &str,
) -> (oneshot::Sender<()>, tokio::task::JoinHandle<()>) {
    let (host, setup) = run_for(conversation, Arc::clone(recorder), prompt(lua));
    let (open, opened) = oneshot::channel::<()>();
    let conversation = conversation.clone();
    let run = tokio::spawn(async move {
        conversation
            .run_harness(async move { made(host, setup, async move { opened.await.is_ok() }) })
            .await;
    });
    (open, run)
}

fn made<L>(host: Arc<Host>, setup: RunSetup, live: L) -> Result<(Harness, L), String> {
    let prompt = host.parse(AGENT).map_err(|error| error.located_message())?;
    Ok((Harness::new(host, prompt, setup), live))
}
