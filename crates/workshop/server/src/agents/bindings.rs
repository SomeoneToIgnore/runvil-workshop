//! The Host state a conversation's run carries in its setup: the menu's
//! selected model, read through the registry as the run starts. The
//! Harness resolves the run's model from it.

use workshop_menu::MenuHandles;
use workshop_registry::Registry;

pub(super) fn selected_model(registry: &Registry) -> Option<String> {
    registry
        .state::<MenuHandles>()
        .and_then(|handles| handles.menu().latest())
        .and_then(|snapshot| snapshot.selected_model)
}

#[cfg(test)]
#[path = "bindings-tests.rs"]
mod tests;
