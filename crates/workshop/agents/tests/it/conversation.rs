//! A conversation over its one run: failures, parse errors, completion,
//! early messages, stop, close, and end-of-run cleanup.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use runvil::event::Event;
use runvil::harness::{MemoryRecorder, Record, RunId, RunMeta, RunRecorder, StopAt};
use runvil::{BoxFuture, Error, Harness, Host, RunSetup};
use tokio::sync::{broadcast, oneshot};
use workshop_agents::{Conversation, ConversationId, FailureKind, SessionFailure, SessionState};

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
async fn an_agent_that_fails_to_parse_reports_an_unrecorded_run_and_records_no_run() {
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
            kind: FailureKind::Unrecorded,
            message: parse_failure.located_message(),
        }],
        "the parse failure's located message is the one report, of a run with no recorded end"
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
    fx.wait_for_inbox().await;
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
    fx.wait_for_inbox().await;
    assert!(fx.conversation.send_input("held".to_owned()));

    drop(open);
    let accepted = tokio::time::timeout(Duration::from_secs(10), async {
        let mut accepted = 1;
        while fx.conversation.send_input("later".to_owned()) {
            accepted += 1;
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        accepted
    })
    .await
    .expect("the run refuses messages once it never takes them");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!run.is_finished(), "the held message never reached the run");
    fx.conversation.close();
    ConversationFixture::finish(run).await;
    assert_eq!(
        fx.errors.try_recv().ok(),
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
    let mut fx = ConversationFixture::open("receive");
    let run = fx.start_until_waiting(prompt(RECEIVES)).await;

    assert!(fx.table.close(fx.conversation.id()));
    assert_eq!(
        fx.table.reopen(fx.conversation.id().clone(), "receive"),
        None,
        "the closing conversation still holds its id"
    );
    ConversationFixture::finish(run).await;
    assert_eq!(fx.table.get(fx.conversation.id()), None);
    let reopened = fx.table.reopen(fx.conversation.id().clone(), "receive");
    assert_eq!(
        reopened.as_ref().map(Conversation::id),
        Some(fx.conversation.id())
    );
}

#[tokio::test]
async fn a_close_while_messages_are_held_refuses_each_later_message() {
    let mut fx = ConversationFixture::open("held");
    let (_open, run) = start_held(&fx, RECEIVES);
    fx.wait_for_inbox().await;
    assert!(fx.conversation.send_input("held".to_owned()));

    fx.conversation.close();
    ConversationFixture::finish(run).await;

    assert!(!fx.conversation.send_input("after the close".to_owned()));
}

#[tokio::test]
async fn a_reopened_conversation_holds_a_message_sent_before_its_harness_is_made() {
    let fx = ConversationFixture::reopen(ConversationId::fresh(), "held");
    assert!(
        fx.conversation.send_input("early".to_owned()),
        "a reopened conversation holds the message for its run"
    );

    fx.run_to_end(prompt(RECEIVES)).await;

    assert_eq!(fx.result(), Some(Ok("early".to_owned())));
}

#[tokio::test]
async fn entries_recorded_before_the_run_takes_messages_are_marked_replayed() {
    let mut fx = ConversationFixture::open("held");
    let replaying = Arc::new(AtomicBool::new(true));
    let (open, run) = start_held_replaying(&fx, RECEIVES, Arc::clone(&replaying));
    fx.wait_for_inbox().await;
    let held = fx.conversation.transcript(0).len();
    assert!(fx.conversation.send_input("answer".to_owned()));

    replaying.store(false, Ordering::SeqCst);
    open.send(()).expect("the run waits to take messages");
    ConversationFixture::finish(run).await;

    let flags = fx
        .conversation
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

#[tokio::test]
async fn replay_boundary_tags_the_last_replayed_and_first_live_event_accurately() {
    for yield_at_boundary in [true, false] {
        let fx = ConversationFixture::open("boundary");
        let replaying = Arc::new(AtomicBool::new(true));
        let (open, opened) = oneshot::channel::<()>();
        let inner = Arc::new(BoundaryRecorder {
            inner: Arc::clone(&fx.recorder),
            replaying: Arc::clone(&replaying),
            settle_on: 2,
            seen: AtomicUsize::new(0),
            yield_on_settle: yield_at_boundary,
            open: Mutex::new(Some(open)),
        });
        let flag = Arc::clone(&replaying);
        let (host, setup) = fx.run_for_with(prompt("return 'done'"), inner, move || {
            flag.load(Ordering::SeqCst)
        });
        let conversation = fx.conversation.clone();
        let run = tokio::spawn(async move {
            conversation
                .run_harness(async move { made(host, setup, async move { opened.await.is_ok() }) })
                .await;
        });
        ConversationFixture::finish(run).await;

        let flags = fx
            .conversation
            .transcript(0)
            .iter()
            .map(|entry| entry.replayed)
            .collect::<Vec<_>>();
        let (replayed, live) = flags.split_at(2);
        assert_eq!(
            (replayed, live.is_empty(), live.contains(&true),),
            ([true, true].as_slice(), false, false)
        );
    }
}

#[tokio::test]
async fn a_reopened_conversation_that_fails_to_build_reports_held_messages_undelivered() {
    let mut fx = ConversationFixture::reopen(ConversationId::fresh(), "held");
    assert!(fx.conversation.send_input("early".to_owned()));

    fx.conversation
        .run_harness(async { Err::<(_, std::future::Ready<bool>), _>("setup failed".to_owned()) })
        .await;

    assert_eq!(
        (fx.errors.try_recv().ok(), fx.errors.try_recv().ok()),
        (
            Some(SessionFailure {
                kind: FailureKind::RunFailed,
                message: "1 message sent while the conversation resumed was not delivered"
                    .to_owned(),
            }),
            Some(SessionFailure {
                kind: FailureKind::Unrecorded,
                message: "setup failed".to_owned(),
            }),
        )
    );
}

#[tokio::test]
async fn held_messages_dropped_when_live_opens_after_inbox_closes_report_undelivered() {
    let mut fx = ConversationFixture::reopen(ConversationId::fresh(), "held");
    let (open, opened) = oneshot::channel::<()>();
    let input_opened = Arc::new(AtomicBool::new(false));
    let inner = Arc::new(OpenOnEndRecorder {
        inner: Arc::clone(&fx.recorder),
        conversation: fx.conversation.clone(),
        open: Mutex::new(Some(open)),
        input_opened: Arc::clone(&input_opened),
    });
    let (host, setup) = fx.run_for_with(prompt("return 'done'"), inner, || false);
    assert!(fx.conversation.send_input("late".to_owned()));
    let conversation = fx.conversation.clone();
    let run = tokio::spawn(async move {
        conversation
            .run_harness(async move { made(host, setup, async move { opened.await.is_ok() }) })
            .await;
    });

    ConversationFixture::finish(run).await;

    assert_eq!(
        (
            input_opened.load(Ordering::SeqCst),
            fx.errors.try_recv().ok()
        ),
        (
            true,
            Some(SessionFailure {
                kind: FailureKind::RunFailed,
                message: "1 message sent while the conversation resumed was not delivered"
                    .to_owned(),
            })
        )
    );
}

#[tokio::test]
async fn failed_replay_wind_down_marks_input_closed_before_end() {
    let fx = ConversationFixture::reopen(ConversationId::fresh(), "held");
    let (open, opened) = oneshot::channel::<()>();
    let input_opened = Arc::new(AtomicBool::new(false));
    let inner = Arc::new(OpenOnEndRecorder {
        inner: Arc::clone(&fx.recorder),
        conversation: fx.conversation.clone(),
        open: Mutex::new(Some(open)),
        input_opened: Arc::clone(&input_opened),
    });
    let (host, setup) = fx.run_for_with(prompt("return 'done'"), inner, || false);
    let conversation = fx.conversation.clone();
    let run = tokio::spawn(async move {
        conversation
            .run_harness(async move {
                made(host, setup, async move {
                    let _ = opened.await;
                    false
                })
            })
            .await;
    });

    ConversationFixture::finish(run).await;

    assert!(input_opened.load(Ordering::SeqCst));
}

struct BoundaryRecorder {
    inner: Arc<MemoryRecorder>,
    replaying: Arc<AtomicBool>,
    settle_on: usize,
    seen: AtomicUsize,
    yield_on_settle: bool,
    open: Mutex<Option<oneshot::Sender<()>>>,
}

impl RunRecorder for BoundaryRecorder {
    fn begin_run(&self, meta: RunMeta) -> BoxFuture<'_, Result<RunId, Error>> {
        self.inner.begin_run(meta)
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
            let count = self.seen.fetch_add(1, Ordering::SeqCst) + 1;
            if count == self.settle_on {
                self.replaying.store(false, Ordering::SeqCst);
                if let Some(open) = self
                    .open
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .take()
                {
                    let _ = open.send(());
                }
                if self.yield_on_settle {
                    tokio::task::yield_now().await;
                }
            }
            Ok(())
        })
    }

    fn record_stop(&self, run: RunId, stop: StopAt) -> BoxFuture<'_, Result<(), Error>> {
        self.inner.record_stop(run, stop)
    }

    fn end_run(
        &self,
        run: RunId,
        result: Result<String, Error>,
    ) -> BoxFuture<'_, Result<(), Error>> {
        self.inner.end_run(run, result)
    }
}

fn start_held(
    fx: &ConversationFixture,
    lua: &str,
) -> (oneshot::Sender<()>, tokio::task::JoinHandle<()>) {
    start_held_replaying(fx, lua, Arc::new(AtomicBool::new(false)))
}

fn start_held_replaying(
    fx: &ConversationFixture,
    lua: &str,
    replaying: Arc<AtomicBool>,
) -> (oneshot::Sender<()>, tokio::task::JoinHandle<()>) {
    let (host, setup) = fx.run_for_with(prompt(lua), Arc::clone(&fx.recorder), move || {
        replaying.load(Ordering::SeqCst)
    });
    let (open, opened) = oneshot::channel::<()>();
    let conversation = fx.conversation.clone();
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

struct OpenOnEndRecorder {
    inner: Arc<MemoryRecorder>,
    conversation: Conversation,
    open: Mutex<Option<oneshot::Sender<()>>>,
    input_opened: Arc<AtomicBool>,
}

impl RunRecorder for OpenOnEndRecorder {
    fn begin_run(&self, meta: RunMeta) -> BoxFuture<'_, Result<RunId, Error>> {
        self.inner.begin_run(meta)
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
        self.inner.append_event(run, record, event)
    }

    fn record_stop(&self, run: RunId, stop: StopAt) -> BoxFuture<'_, Result<(), Error>> {
        self.inner.record_stop(run, stop)
    }

    fn end_run(
        &self,
        run: RunId,
        result: Result<String, Error>,
    ) -> BoxFuture<'_, Result<(), Error>> {
        Box::pin(async move {
            if let Some(open) = self
                .open
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take()
            {
                let _ = open.send(());
            }
            tokio::task::yield_now().await;
            self.input_opened
                .store(self.conversation.input_opened(), Ordering::SeqCst);
            self.inner.end_run(run, result).await
        })
    }
}
