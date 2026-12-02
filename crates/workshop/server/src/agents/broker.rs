//! The agent conversations' inference broker: [`WorkshopBroker`], which
//! sends every model round and model list through the current Gateway
//! generation. It streams: each round's callback for live pieces goes on
//! to the Gateway broker that serves the round, and the broker says so
//! through `supports_streaming`.
//!
//! The Workshop broker holds the server's [`Registry`] and reads the
//! gateway through it on every call, as the resources for the library
//! Plugins do, so a replaced gateway serves the next round. It keeps the
//! Gateway broker of the last generation it served under. A model list
//! first waits until the menu's catalog holds a chat-capable model, so a
//! conversation launched before the Gateway's catalog arrives starts its
//! run only once it can bind one.
//!
//! Each round reads the dropdown's pick through the registry as it is
//! sent, so a model picked between rounds serves the next one; a round
//! already in flight finishes on its model.

use std::num::NonZeroU32;
use std::sync::{Arc, Mutex, PoisonError};

use harness_gateway_client::GatewayBroker;
use runvil::effect::Round;
use runvil::harness::{InferenceBroker, PieceSink};
use runvil::model::{
    Completion, CompletionOptions, Message, ModelBinding, ModelCatalog, make_completion_error,
    phrase,
};
use runvil::{BoxFuture, Error, ErrorCode, ToolInfo};
use serde_json::Value;
use workshop_menu::MenuHandles;
use workshop_registry::Registry;

use super::usable_gateway;

/// Serves rounds and model lists through the Gateway the server's registry
/// currently holds.
#[derive(Clone)]
pub(super) struct WorkshopBroker {
    /// The subsystem registry the gateway and menu handles are read
    /// through.
    registry: Registry,
    /// The broker built for the last generation served under, shared with
    /// the model lists still waiting.
    cached: Arc<Mutex<Option<(u64, GatewayBroker)>>>,
}

impl WorkshopBroker {
    /// Builds the broker over the server's subsystem registry.
    pub(super) fn new(registry: Registry) -> Self {
        Self {
            registry,
            cached: Arc::new(Mutex::new(None)),
        }
    }

    /// The Gateway broker for the current generation, built on the first
    /// call under it. No usable gateway fails as `Unavailable` with the
    /// code's fixed phrase, so no URL or key reaches the message.
    fn current(&self) -> Result<GatewayBroker, Error> {
        let unavailable = ErrorCode::Unavailable;
        let gateway = usable_gateway(&self.registry)
            .ok_or_else(|| make_completion_error(unavailable, phrase(unavailable)))?;
        // A poisoned lock holds a pair written whole by one store.
        let mut cached = self.cached.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((generation, broker)) = cached.as_ref()
            && *generation == gateway.generation
        {
            return Ok(broker.clone());
        }
        let broker = GatewayBroker::new(gateway.endpoint, gateway.key);
        *cached = Some((gateway.generation, broker.clone()));
        Ok(broker)
    }

    /// Resolves once the menu's catalog holds a chat-capable model, at
    /// once when no menu is registered. The watch is taken before the first
    /// read, so a generation published between the two still wakes the wait.
    pub(super) async fn chat_model_ready(&self) {
        let Some(menu) = self.registry.state::<MenuHandles>() else {
            return;
        };
        let catalog = menu.catalog();
        let mut generation = catalog.subscribe_chat_generation();
        while catalog.latest_chat().is_none() {
            if generation.changed().await.is_err() {
                return;
            }
        }
    }
}

impl InferenceBroker for WorkshopBroker {
    fn models(&self) -> BoxFuture<'static, Result<ModelCatalog, Error>> {
        let broker = self.clone();
        Box::pin(async move {
            broker.chat_model_ready().await;
            broker.current()?.models().await
        })
    }

    fn supports_streaming(&self) -> bool {
        // Every broker it serves a round through is a `GatewayBroker`.
        true
    }

    /// Runs one round through the current generation's Gateway broker,
    /// sent to the dropdown's current pick, handing `on_piece` each live
    /// piece of the reply as it arrives.
    fn chat(
        &self,
        binding: ModelBinding,
        messages: Vec<Message>,
        tools: Vec<Arc<ToolInfo>>,
        mut options: CompletionOptions,
        round: Round,
        on_piece: Option<PieceSink>,
    ) -> BoxFuture<'static, Result<Box<Completion>, Error>> {
        match self.current() {
            Ok(broker) => {
                if let Some(menu) = self.registry.state::<MenuHandles>()
                    && let Some(pick) = menu
                        .menu()
                        .latest()
                        .and_then(|snapshot| snapshot.selected_model)
                    && pick != options.model()
                {
                    let models = menu
                        .catalog()
                        .latest()
                        .map_or_else(Vec::new, |push| push.models);
                    if let Some(bound) = binding.context()
                        && let Some(pick_window) = narrower_pick_window(&models, &pick, bound)
                    {
                        tracing::warn!(
                            pick_window,
                            binding_window = bound.get(),
                            "the selected model's context window is smaller than the launch model's; \
                             the round is sent to the selected model anyway"
                        );
                    }
                    options = options.with_model(pick);
                }
                broker.chat(binding, messages, tools, options, round, on_piece)
            }
            Err(error) => Box::pin(async move { Err(error) }),
        }
    }
}

/// The context window `models`, the menu's catalog, lists for `pick`
/// when it is smaller than `bound`, the window the round's binding holds.
/// A pick the catalog does not list, or lists without a window, has
/// nothing to compare.
fn narrower_pick_window(models: &[Value], pick: &str, bound: NonZeroU32) -> Option<u64> {
    models
        .iter()
        .find(|model| model.get("id").and_then(Value::as_str) == Some(pick))
        .and_then(|model| model.get("context"))
        .and_then(Value::as_u64)
        .filter(|window| *window < u64::from(bound.get()))
}

#[cfg(test)]
#[path = "broker-tests.rs"]
mod tests;
