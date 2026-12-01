//! A conversation over its one run: failures, parse errors, completion,
//! early messages, stop, close, and end-of-run cleanup.

use std::time::Duration;

use runvil::Harness;
use runvil::harness::RunId;
use tokio::sync::{broadcast, oneshot};
use workshop_agents::{FailureKind, SessionFailure, SessionState};

use crate::support::{AGENT, ConversationFixture, RECEIVES, prompt};

#[tokio::test]
async fn a_failed_report_becomes_a_run_failed_report_and_ends_the_conversation() {
    let mut fx = ConversationFixture::open("boom");
    fx.run_to_end(prompt("error('kaboom')")).await;

    let reports = fx.reports();
    assert_eq!(reports.len(), 1, "one report: {reports:?}");
    assert_eq!(reports[0].kind, FailureKind::RunFailed);
    assert!(
        reports[0].message.contains("kaboom"),
        "failure message: {reports:?}"
    );
    assert_eq!(fx.conversation.state(), SessionState::Closed);
    let Some(Err(error)) = fx.result() else {
        panic!("the run is recorded as failed");
    };
    assert!(!error.is_canceled(), "a failure is not a cancel: {error:?}");
    assert_eq!(reports[0].message, error.located_message());
    assert!(
        fx.table.get(fx.conversation.id()).is_none(),
        "ended conversation leaves table"
    );
    while fx.events.try_recv().is_ok() {}
    assert!(matches!(
        fx.events.try_recv(),
        Err(broadcast::error::TryRecvError::Closed)
    ));
}

#[tokio::test]
async fn an_agent_that_fails_to_parse_reports_a_run_failure_and_records_no_run() {
    let mut fx = ConversationFixture::open("unclosed");
    let unclosed = "---\nname: unclosed\ndescription: d\nrunvil: 0\n\n## Only\n".to_owned();
    let (host, _setup) = fx.run_for(unclosed.clone());
    let parse_failure = host
        .parse(AGENT)
        .expect_err("unclosed frontmatter does not parse");

    fx.run_to_end(unclosed).await;

    assert_eq!(
        fx.reports(),
        [SessionFailure {
            kind: FailureKind::RunFailed,
            message: parse_failure.located_message()
        }]
    );
    assert_eq!(fx.conversation.run_id(), None, "no run began");
    assert_eq!(
        fx.recorder.meta(RunId::from_raw(1)),
        None,
        "recorder holds no run"
    );
    assert_eq!(fx.conversation.state(), SessionState::Closed);
    assert!(fx.table.get(fx.conversation.id()).is_none());
}

#[tokio::test]
async fn a_completed_report_reports_nothing_and_ends_the_conversation() {
    let mut fx = ConversationFixture::open("done");
    fx.run_to_end(prompt("return 'finished'")).await;

    assert!(fx.reports().is_empty(), "a completed run reports nothing");
    assert_eq!(fx.conversation.state(), SessionState::Closed);
    assert_eq!(fx.result(), Some(Ok("finished".to_owned())));
    assert!(fx.table.get(fx.conversation.id()).is_none());
}

#[tokio::test]
async fn a_close_while_the_agent_waits_on_its_inbox_drops_the_run_and_records_no_end() {
    let mut fx = ConversationFixture::open("receive");
    let run = fx.start_until_waiting(prompt(RECEIVES)).await;

    assert!(
        fx.table.close(fx.conversation.id()),
        "open conversation closes"
    );
    assert_eq!(fx.conversation.state(), SessionState::Closing);
    ConversationFixture::finish(run).await;

    assert!(fx.reports().is_empty(), "a close is never an error");
    assert_eq!(fx.conversation.state(), SessionState::Closed);
    assert!(!fx.conversation.send_input("after the close".to_owned()));
    assert_eq!(fx.result(), None, "the run stays open");
    assert!(
        !fx.table.close(fx.conversation.id()),
        "second close is a no-op"
    );
}

#[tokio::test]
async fn a_close_before_the_run_starts_begins_no_run() {
    let mut fx = ConversationFixture::open("early");
    fx.conversation.close();
    fx.run_to_end(prompt("return 'never'")).await;

    assert_eq!(fx.conversation.run_id(), None, "no run began");
    assert_eq!(fx.recorder.meta(RunId::from_raw(1)), None);
    assert!(fx.reports().is_empty(), "a close is never an error");
    assert_eq!(fx.conversation.state(), SessionState::Closed);
}

#[tokio::test]
async fn a_stop_while_the_agent_waits_on_its_inbox_leaves_the_wait_and_a_message_answers_it() {
    let mut fx = ConversationFixture::open("receive");
    let run = fx.start_until_waiting(prompt(RECEIVES)).await;

    fx.conversation.stop_round();
    tokio::task::yield_now().await;
    assert!(
        fx.conversation.send_input("still here".to_owned()),
        "live run accepts input"
    );
    ConversationFixture::finish(run).await;

    assert!(fx.reports().is_empty(), "a stop is never an error");
    assert_eq!(fx.result(), Some(Ok("still here".to_owned())));
}

#[tokio::test]
async fn a_message_sent_before_the_run_is_handed_its_harness_returns_false_and_reaches_no_run() {
    let mut fx = ConversationFixture::open("early");
    assert!(!fx.conversation.send_input("too early".to_owned()));
    let run = fx.start_until_waiting(prompt(RECEIVES)).await;
    assert!(fx.conversation.send_input("in time".to_owned()));
    ConversationFixture::finish(run).await;

    assert_eq!(fx.result(), Some(Ok("in time".to_owned())));
    assert!(
        !fx.recorder
            .records(fx.run_id())
            .iter()
            .any(|record| record.payload.to_string().contains("too early")),
        "refused message reached no record"
    );
}

#[tokio::test]
async fn messages_sent_before_the_run_takes_messages_wait_and_reach_it_in_order() {
    let mut fx = ConversationFixture::open("held");
    let (open, run) = start_held(&fx, "return (tasks.receive() .. ' ' .. tasks.receive())");
    wait_for_inbox(&mut fx).await;
    assert!(fx.conversation.send_input("first".to_owned()));
    assert!(fx.conversation.send_input("second".to_owned()));
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!run.is_finished(), "a held message has not reached the run");

    open.send(()).expect("the run waits to take messages");
    ConversationFixture::finish(run).await;
    assert_eq!(fx.result(), Some(Ok("first second".to_owned())));
}

#[tokio::test]
async fn a_run_that_never_takes_messages_drops_the_held_ones_and_refuses_later_ones() {
    let mut fx = ConversationFixture::open("held");
    let (open, run) = start_held(&fx, RECEIVES);
    wait_for_inbox(&mut fx).await;
    assert!(fx.conversation.send_input("held".to_owned()));

    drop(open);
    tokio::time::timeout(Duration::from_secs(10), async {
        while fx.conversation.send_input("later".to_owned()) {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("the run refuses messages once it never takes them");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!run.is_finished(), "the held message never reached the run");
    fx.conversation.close();
    ConversationFixture::finish(run).await;
}

async fn wait_for_inbox(fx: &mut ConversationFixture) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while fx.events.recv().await.expect("event channel open").event["kind"] != "inbox_waiting" {
        }
    })
    .await
    .expect("agent waits on its inbox in time");
}

fn start_held(
    fx: &ConversationFixture,
    lua: &str,
) -> (oneshot::Sender<()>, tokio::task::JoinHandle<()>) {
    let (host, setup) = fx.run_for(prompt(lua));
    let (open, opened) = oneshot::channel::<()>();
    let conversation = fx.conversation.clone();
    let run = tokio::spawn(async move {
        conversation
            .run_harness(async move {
                let prompt = host.parse(AGENT).map_err(|error| error.to_string())?;
                Ok((Harness::new(host, prompt, setup), async move {
                    opened.await.is_ok()
                }))
            })
            .await;
    });
    (open, run)
}
