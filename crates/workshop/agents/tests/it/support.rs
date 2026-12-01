//! Shared fixtures: a Host, a per-run setup built around the recorder
//! tee, and [`ConversationFixture`] for driving a run through a Harness.

#![expect(clippy::expect_used, reason = "test helpers fail by panicking")]

use std::sync::Arc;
use std::time::Duration;

use harness_gateway_client::TokioTimer;
use runvil::harness::{FindTextPrompt, MemoryRecorder, OfflineBroker, RunId};
use runvil::{Error, Host, RunSetup};
use tokio::sync::broadcast;
use tokio::task::JoinHandle;
use workshop_agents::{Conversation, Conversations, FailureKind, SessionEvent, SessionFailure};

pub(crate) const AGENT: &str = "fixture";
pub(crate) const RECEIVES: &str = "return (tasks.receive())";
const DEADLINE: Duration = Duration::from_secs(10);

pub(crate) fn prompt(lua: &str) -> String {
    format!(
        "---\nname: fixture\ndescription: a conversation fixture\nrunvil: 0\n\
         uses:\n  - user\n---\n\n\
         ## Conversation\n\n```lua\n{lua}\n```\n"
    )
}

pub(crate) struct ConversationFixture {
    pub(crate) table: Conversations,
    pub(crate) conversation: Conversation,
    pub(crate) recorder: Arc<MemoryRecorder>,
    pub(crate) errors: broadcast::Receiver<SessionFailure>,
    pub(crate) events: broadcast::Receiver<SessionEvent>,
}

impl ConversationFixture {
    pub(crate) fn open(agent: &str) -> Self {
        let table = Conversations::new();
        let conversation = table.open(agent);
        let errors = conversation.subscribe_errors();
        let events = conversation.subscribe_events();
        Self {
            table,
            conversation,
            recorder: Arc::new(MemoryRecorder::new()),
            errors,
            events,
        }
    }

    pub(crate) fn run_for(&self, source: String) -> (Arc<Host>, RunSetup) {
        let host = Host::builder(FindTextPrompt::new(AGENT, source)).build();
        let tee = self.conversation.recorder(Arc::clone(&self.recorder));
        let setup = RunSetup::new(tee, OfflineBroker, TokioTimer).has_user(true);
        (host, setup)
    }

    pub(crate) fn start(&self, source: String) -> JoinHandle<()> {
        let (host, setup) = self.run_for(source);
        let conversation = self.conversation.clone();
        tokio::spawn(async move { conversation.run(host, AGENT, setup).await })
    }

    pub(crate) async fn run_to_end(&self, source: String) {
        Self::finish(self.start(source)).await;
    }

    pub(crate) async fn start_until_waiting(&mut self, source: String) -> JoinHandle<()> {
        let handle = self.start(source);
        tokio::time::timeout(DEADLINE, async {
            while self.events.recv().await.expect("event channel open").event["kind"]
                != "inbox_waiting"
            {}
        })
        .await
        .expect("agent waits on its inbox in time");
        handle
    }

    pub(crate) async fn finish(run: JoinHandle<()>) {
        tokio::time::timeout(DEADLINE, run)
            .await
            .expect("run ends in time")
            .expect("run task joins");
    }

    pub(crate) fn reports(&mut self) -> Vec<SessionFailure> {
        std::iter::from_fn(|| self.errors.try_recv().ok()).collect()
    }

    pub(crate) fn failure_kinds(&mut self) -> Vec<FailureKind> {
        self.reports().into_iter().map(|r| r.kind).collect()
    }

    pub(crate) fn run_id(&self) -> RunId {
        self.conversation.run_id().expect("recorder began the run")
    }

    pub(crate) fn result(&self) -> Option<Result<String, Error>> {
        self.recorder.result(self.run_id())
    }
}
