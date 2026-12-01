//! Menu bus tests: model selection, profile switches, refusals, and the published snapshots.

use super::*;

use tokio::sync::broadcast::error::{RecvError, TryRecvError};

#[path = "tests-memory.rs"]
mod memory;

/// A catalog bus already holding one push of the given model ids.
fn catalog_of(ids: &[&str]) -> CatalogBus {
    let catalog = CatalogBus::new();
    catalog.publish(ids.iter().map(|id| serde_json::json!({"id": id})).collect());
    catalog
}

/// A menu with no persistence, on a catalog of the given model ids.
fn menu_of(ids: &[&str]) -> MenuBus {
    MenuBus::new(catalog_of(ids), None)
}

/// Drives `menu` to full readiness on `profile`: gateway reachable
/// and a completed switch, which selects a model.
fn onto_profile(menu: &MenuBus, profile: &str) {
    menu.set_gateway_reachable(true);
    menu.begin_switch(Some(profile))
        .expect("no switch is running");
    menu.finish_switch(SwitchOutcome::Completed);
}

/// The retained snapshot, which every mutation publishes.
fn snapshot(menu: &MenuBus) -> WorkbenchSnapshot {
    menu.latest().expect("a mutation published a snapshot")
}

#[test]
fn a_known_model_selects_and_publishes_the_snapshot() {
    let menu = menu_of(&["model-a", "model-b"]);
    menu.set_selected("model-b")
        .expect("the id is in the catalog");
    assert_eq!(snapshot(&menu).selected_model.as_deref(), Some("model-b"));
}

#[test]
fn an_unknown_model_is_refused_and_not_applied() {
    let menu = menu_of(&["model-a"]);
    menu.set_selected("model-a")
        .expect("the id is in the catalog");
    let refusal = menu
        .set_selected("model-x")
        .expect_err("an unknown id is refused");
    assert_eq!(
        refusal,
        MenuRefusal::UnknownModel {
            id: "model-x".to_string()
        }
    );
    assert_eq!(
        snapshot(&menu).selected_model.as_deref(),
        Some("model-a"),
        "a refused selection leaves the applied one in place"
    );
}

/// Profile-switch row: `(label, initial, target, outcome, active_after, selected_after)`.
type SwitchRow = (
    &'static str,
    Option<&'static str>,
    Option<&'static str>,
    SwitchOutcome,
    Option<&'static str>,
    &'static str,
);

const SWITCH_CASES: &[SwitchRow] = {
    const OK: SwitchOutcome = SwitchOutcome::Completed;
    const FAIL: SwitchOutcome = SwitchOutcome::Failed;
    const DEFER: SwitchOutcome = SwitchOutcome::Deferred;
    const M: Option<&str> = Some("m");
    const C: Option<&str> = Some("c");
    &[
        ("boot_named_ok", None, C, OK, C, "model-a"),
        ("named_named_ok", M, C, OK, C, "model-a"),
        ("named_none_ok", M, None, OK, None, "model-a"),
        ("named_named_fail", M, C, FAIL, M, "model-b"),
        ("named_named_defer", M, C, DEFER, M, "model-b"),
        ("named_none_fail", M, None, FAIL, M, "model-b"),
        ("named_none_defer", M, None, DEFER, M, "model-b"),
    ]
};

/// `set_profiles` cases: `(label, seed_ready, profiles, active)`.
const SET_PROFILES_CASES: &[(&str, bool, &[&str], Option<&str>)] = &[
    ("populate", false, &["main", "coding"], Some("main")),
    ("refresh_ready", true, &["main"], Some("main")),
    ("clear_empty", true, &[], None),
    ("no_active", false, &["main", "coding"], None),
    ("gateway_order", false, &["coding", "main"], Some("coding")),
];

#[test]
fn profile_switches_enforce_single_flight_and_apply_each_outcome() {
    for &(label, initial, target, outcome, exp_active, exp_selected) in SWITCH_CASES {
        let menu = menu_of(&["model-a", "model-b"]);
        if let Some(profile) = initial {
            onto_profile(&menu, profile);
            menu.set_selected("model-b").expect("model-b in catalog");
        } else {
            menu.set_gateway_reachable(true);
        }

        menu.begin_switch(target)
            .unwrap_or_else(|err| panic!("{label}: begin: {err}"));
        let during = snapshot(&menu);
        assert_eq!(during.switching.as_deref(), target, "{label}: switching");
        assert!(
            during.switch_in_flight && !during.chat_ready,
            "{label}: in-flight blocks chat"
        );
        assert_eq!(during.active.as_deref(), initial, "{label}: active during");

        let refusal = menu
            .begin_switch(Some("writing"))
            .expect_err(&format!("{label}: concurrent"));
        assert_eq!(
            refusal,
            MenuRefusal::SwitchInProgress {
                name: target.map(str::to_owned)
            },
            "{label}: refusal"
        );
        let expected_msg = target.map_or_else(
            || "a switch to no profile is already in progress".to_string(),
            |name| format!("a switch to {name:?} is already in progress"),
        );
        assert_eq!(refusal.to_string(), expected_msg, "{label}: refusal msg");
        assert_eq!(
            snapshot(&menu).switching.as_deref(),
            target,
            "{label}: target untouched"
        );

        menu.finish_switch(outcome);
        let after = snapshot(&menu);
        assert_eq!(after.active.as_deref(), exp_active, "{label}: active after");
        assert_eq!(after.switching, None, "{label}: switching cleared");
        assert!(
            !after.switch_in_flight && after.chat_ready,
            "{label}: settled ready"
        );
        assert_eq!(
            after.selected_model.as_deref(),
            Some(exp_selected),
            "{label}: selected"
        );
    }
}

#[test]
fn finishing_with_no_switch_in_flight_is_tolerated() {
    for outcome in [
        SwitchOutcome::Completed,
        SwitchOutcome::Deferred,
        SwitchOutcome::Failed,
    ] {
        let menu = menu_of(&[]);
        menu.finish_switch(outcome);
        assert!(
            menu.latest().is_none(),
            "{outcome:?}: no-op publishes nothing"
        );
    }
}

#[test]
fn the_newest_snapshot_is_retained_for_the_connect_snapshot() {
    let menu = menu_of(&["model-a", "model-b"]);
    assert!(menu.latest().is_none(), "an untouched menu has no snapshot");
    menu.set_selected("model-a")
        .expect("the id is in the catalog");
    menu.set_selected("model-b")
        .expect("the id is in the catalog");
    assert_eq!(
        snapshot(&menu).selected_model.as_deref(),
        Some("model-b"),
        "a session connecting now snapshots the newest state"
    );
}

#[tokio::test]
async fn a_lagged_receiver_skips_ahead_instead_of_blocking() {
    let menu = menu_of(&["model-a"]);
    let mut receiver = menu.subscribe();
    for _ in 0..=MENU_CHANNEL_CAPACITY {
        menu.set_gateway_reachable(true);
    }
    match receiver.recv().await {
        Err(RecvError::Lagged(1)) => {}
        other => panic!("expected a lag report of one, got {other:?}"),
    }
    receiver
        .recv()
        .await
        .expect("the ring still holds snapshots");
}

#[test]
fn a_catalog_change_clears_a_selection_it_no_longer_holds() {
    let catalog = catalog_of(&["model-a"]);
    let menu = MenuBus::new(catalog.clone(), None);
    menu.set_selected("model-a")
        .expect("the id is in the catalog");
    catalog.publish(vec![serde_json::json!({"id": "model-b"})]);
    menu.reconcile_catalog();
    assert_eq!(
        snapshot(&menu).selected_model,
        None,
        "the vanished selection is revalidated away"
    );
}

#[test]
fn a_catalog_change_that_keeps_the_selection_republishes_nothing() {
    let catalog = catalog_of(&["model-a"]);
    let menu = MenuBus::new(catalog.clone(), None);
    menu.set_selected("model-a")
        .expect("the id is in the catalog");
    let mut receiver = menu.subscribe();
    catalog.publish(vec![
        serde_json::json!({"id": "model-a"}),
        serde_json::json!({"id": "model-b"}),
    ]);
    menu.reconcile_catalog();
    assert!(
        matches!(receiver.try_recv(), Err(TryRecvError::Empty)),
        "an unchanged snapshot is not republished"
    );
}

#[test]
fn chat_ready_is_true_only_when_every_condition_holds() {
    let catalog = catalog_of(&["model-a"]);
    let menu = MenuBus::new(catalog.clone(), None);
    onto_profile(&menu, "main");
    assert!(
        snapshot(&menu).chat_ready,
        "non-empty catalog, a selection, no switch, gateway up"
    );

    menu.set_gateway_reachable(false);
    assert!(!snapshot(&menu).chat_ready, "gateway down forces false");
    menu.set_gateway_reachable(true);

    menu.begin_switch(Some("coding"))
        .expect("no switch is running");
    assert!(
        !snapshot(&menu).chat_ready,
        "a switch in flight forces false"
    );
    menu.finish_switch(SwitchOutcome::Completed);
    assert!(
        snapshot(&menu).chat_ready,
        "the finished switch restores readiness"
    );

    catalog.publish(vec![serde_json::json!({"id": "model-b"})]);
    menu.reconcile_catalog();
    let cleared = snapshot(&menu);
    assert_eq!(cleared.selected_model, None);
    assert!(!cleared.chat_ready, "no selection forces false");

    menu.set_selected("model-b")
        .expect("the id is in the catalog");
    catalog.publish(Vec::new());
    menu.reconcile_catalog();
    assert!(!snapshot(&menu).chat_ready, "an empty catalog forces false");
}

#[test]
fn chat_ready_is_false_before_the_heartbeat_reports_reachability() {
    let menu = menu_of(&["model-a"]);
    menu.set_selected("model-a")
        .expect("the id is in the catalog");
    assert!(
        !snapshot(&menu).chat_ready,
        "a fresh menu boots unreachable: catalog and selection alone \
         must not open chat before the heartbeat's first verdict"
    );
}

#[test]
fn set_profiles_updates_list_and_active_without_disturbing_selection() {
    for &(label, seed_ready, profiles, active) in SET_PROFILES_CASES {
        let menu = menu_of(&["model-a"]);
        if seed_ready {
            onto_profile(&menu, "main");
            menu.set_profiles(vec!["main".to_string()], Some("main".to_string()));
        }
        menu.set_profiles(
            profiles.iter().map(|p| (*p).to_string()).collect(),
            active.map(str::to_string),
        );
        let after = snapshot(&menu);
        assert_eq!(after.profiles, profiles, "{label}: profiles");
        assert_eq!(after.active.as_deref(), active, "{label}: active");
        if seed_ready {
            assert_eq!(
                after.selected_model.as_deref(),
                Some("model-a"),
                "{label}: selection survives"
            );
            assert!(after.chat_ready, "{label}: readiness survives");
        }
    }
}
