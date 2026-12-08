//! Shared fixtures: a Host, a per-run setup built around the recorder
//! tee, and [`ConversationFixture`] for driving a run through a Harness.

#![expect(clippy::expect_used, reason = "test helpers fail by panicking")]

use std::sync::Arc;
use std::time::Duration;

use harness_gateway_client::TokioTimer;
use runvil::harness::{
    FindTextPrompt, IntoShared, MemoryRecorder, OfflineBroker, RunId, RunRecorder,
};
use runvil::{Error, Harness, Host, RunSetup};
use tokio::sync::broadcast;
use tokio::task::JoinHandle;
use workshop_agents::{Conversation, ConversationId, Conversations, SessionEvent, SessionFailure};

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
        Self::from_conversation(table, conversation)
    }

    pub(crate) fn reopen(id: ConversationId, agent: &str) -> Self {
        let table = Conversations::new();
        let conversation = table.reopen(id, agent).expect("fresh id opens");
        Self::from_conversation(table, conversation)
    }

    fn from_conversation(table: Conversations, conversation: Conversation) -> Self {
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
        self.run_for_with(source, Arc::clone(&self.recorder), || false)
    }

    pub(crate) fn run_for_with(
        &self,
        source: String,
        recorder: impl IntoShared<dyn RunRecorder>,
        replaying: impl Fn() -> bool + Send + Sync + 'static,
    ) -> (Arc<Host>, RunSetup) {
        let host = Host::builder(FindTextPrompt::new(AGENT, source)).build();
        let tee = self.conversation.recorder(recorder, replaying);
        let setup = RunSetup::new(tee, OfflineBroker, TokioTimer).has_user(true);
        (host, setup)
    }

    pub(crate) fn start(&self, source: String) -> JoinHandle<()> {
        let (host, setup) = self.run_for(source);
        let conversation = self.conversation.clone();
        tokio::spawn(async move {
            conversation
                .run_harness(async move {
                    let prompt = host.parse(AGENT).map_err(|error| error.located_message())?;
                    Ok((Harness::new(host, prompt, setup), std::future::ready(true)))
                })
                .await;
        })
    }

    pub(crate) async fn run_to_end(&self, source: String) {
        Self::finish(self.start(source)).await;
    }

    pub(crate) async fn wait_for_inbox(&mut self) {
        tokio::time::timeout(DEADLINE, async {
            while self.events.recv().await.expect("event channel open").event["kind"]
                != "inbox_waiting"
            {}
        })
        .await
        .expect("agent waits on its inbox in time");
    }

    pub(crate) async fn start_until_waiting(&mut self, source: String) -> JoinHandle<()> {
        let handle = self.start(source);
        self.wait_for_inbox().await;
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

    pub(crate) fn run_id(&self) -> RunId {
        self.conversation.run_id().expect("recorder began the run")
    }

    pub(crate) fn result(&self) -> Option<Result<String, Error>> {
        self.recorder.result(self.run_id())
    }
}
