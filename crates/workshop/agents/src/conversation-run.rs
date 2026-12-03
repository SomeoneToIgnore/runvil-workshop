use std::sync::Arc;

use runvil::harness::{IntoShared, RunRecorder};
use runvil::ids::RoundId;
use runvil::{Error, Harness, RunReport};

use super::{Conversation, SessionState, lock, reached};
use crate::protocol::{Delta, DeltaKind};
use crate::state::FailureKind;
use crate::tee::ConversationRecorder;

/// The report of a run an uncaught stop cut short.
const CANCELED: &str = "the agent run was canceled";

impl Conversation {
    /// The recorder the run writes through: every call goes on to
    /// `inner`, and each event `inner` accepted reaches this
    /// conversation. `inner` is taken in each form in which a run's
    /// setup takes a recorder: the recorder itself, an `Arc` of it, or
    /// an `Arc<dyn RunRecorder>`.
    #[must_use]
    pub fn recorder(&self, inner: impl IntoShared<dyn RunRecorder>) -> Arc<dyn RunRecorder> {
        Arc::new(ConversationRecorder::new(self.clone(), inner.into_shared()))
    }

    /// Makes the Harness `harness` resolves to and runs it, or reports
    /// the message of a Harness that could not be made as a run with no
    /// recorded end (`FailureKind::Unrecorded`). The run takes the
    /// operator's messages once the future made beside the Harness
    /// resolves `true`, and each message sent before that waits for it,
    /// but a fresh launch refuses each one sent before its Harness is
    /// made; `false` drops them and refuses each later one. A close drops
    /// both the making and the run, and the conversation ends with no
    /// report.
    pub async fn run_harness<L: Future<Output = bool>>(
        &self,
        harness: impl Future<Output = Result<(Harness, L), String>>,
    ) {
        let _ending = Ending(self);
        tokio::select! {
            biased;
            // The sender lives in the core this handle holds, so the watch
            // never closes while this waits.
            () = reached(&self.core.state, |state| state != SessionState::Alive) => {}
            () = self.make_and_run(harness) => {}
        }
    }

    /// Makes the Harness and runs it to its report, holding the operator's
    /// messages until `live` resolves.
    async fn make_and_run<L: Future<Output = bool>>(
        &self,
        harness: impl Future<Output = Result<(Harness, L), String>>,
    ) {
        let (harness, live) = match harness.await {
            Ok(made) => made,
            Err(message) => {
                tracing::warn!(
                    conversation = %self.core.id,
                    agent = %self.core.agent,
                    %message,
                    "the agent's run could not be made"
                );
                self.report(FailureKind::Unrecorded, message);
                return;
            }
        };
        let control = harness.control();
        lock(&self.core.input).hold();
        let mut run = std::pin::pin!(harness.run());
        let result = tokio::select! {
            biased;
            live = live => {
                let dropped = lock(&self.core.input).open(live.then_some(control));
                if let Some(message) = undelivered(dropped) {
                    self.report(FailureKind::RunFailed, message);
                }
                run.await
            }
            result = &mut run => result,
        };
        if let Some(message) = undelivered(lock(&self.core.input).drop_held()) {
            self.report(FailureKind::RunFailed, message);
        }
        self.take_report(result);
    }

    /// Notes the report's run, logs how many of the operator's messages
    /// it never read, and reports a run that failed or was cut short; a
    /// completed run reports nothing.
    fn take_report(&self, result: Result<RunReport, Error>) {
        let (kind, message) = match result {
            Ok(report) => {
                self.note_run(report.run_id);
                tracing::info!(
                    conversation = %self.core.id,
                    agent = %self.core.agent,
                    unread = report.unread.len(),
                    "the agent run ended; this many of the operator's messages went unread"
                );
                match report.result {
                    Ok(_) => return,
                    Err(error) if error.is_canceled() => {
                        self.report(FailureKind::Canceled, CANCELED.to_owned());
                        return;
                    }
                    Err(error) => (FailureKind::RunFailed, error.located_message()),
                }
            }
            Err(error) => (FailureKind::Unrecorded, error.to_string()),
        };
        tracing::warn!(
            conversation = %self.core.id,
            agent = %self.core.agent,
            %message,
            "agent run failed"
        );
        self.report(kind, message);
    }

    /// Broadcasts one live piece of the run's round `round` as a
    /// [`Delta`] of `kind`, stamped with the round's id, the id the
    /// round's reply event carries. No client listening is not a failure:
    /// the completed reply travels in the round's answer.
    pub fn publish_delta(&self, round: RoundId, kind: DeltaKind, content: String) {
        if let Some(channels) = self.channels() {
            // No receiver means no client is attached; deltas are
            // ephemeral and the completed-reply event is the repair.
            let _ = channels.deltas.send(Delta {
                kind,
                content,
                reply: round.get(),
            });
        }
    }
}

struct Ending<'a>(&'a Conversation);

impl Drop for Ending<'_> {
    fn drop(&mut self) {
        self.0.end();
    }
}

fn undelivered(dropped: usize) -> Option<String> {
    match dropped {
        0 => None,
        1 => Some("1 message sent while the conversation resumed was not delivered".to_owned()),
        _ => Some(format!(
            "{dropped} messages sent while the conversation resumed were not delivered"
        )),
    }
}
