//! A conversation over its one run: failures, parse errors, completion,
//! early messages, stop, close, and end-of-run cleanup.

use runvil::harness::RunId;
use tokio::sync::broadcast;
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
async fn a_close_while_the_agent_waits_on_its_inbox_cancels_the_run_and_reports_the_cancel() {
    let mut fx = ConversationFixture::open("receive");
    let run = fx.start_until_waiting(prompt(RECEIVES)).await;

    assert!(
        fx.table.close(fx.conversation.id()),
        "open conversation closes"
    );
    assert_eq!(fx.conversation.state(), SessionState::Closing);
    ConversationFixture::finish(run).await;

    assert_eq!(fx.failure_kinds(), [FailureKind::Canceled]);
    assert_eq!(fx.conversation.state(), SessionState::Closed);
    assert!(!fx.conversation.send_input("after the close".to_owned()));
    assert!(matches!(fx.result(), Some(Err(error)) if error.is_canceled()));
    assert!(
        !fx.table.close(fx.conversation.id()),
        "second close is a no-op"
    );
}

#[tokio::test]
async fn a_close_before_the_run_starts_ends_its_recorded_run_canceled() {
    let mut fx = ConversationFixture::open("early");
    fx.conversation.close();
    fx.run_to_end(prompt("return 'never'")).await;

    assert!(matches!(fx.result(), Some(Err(error)) if error.is_canceled()));
    assert!(
        fx.recorder.records(fx.run_id()).is_empty(),
        "ended before starting"
    );
    assert_eq!(fx.failure_kinds(), [FailureKind::Canceled]);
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
