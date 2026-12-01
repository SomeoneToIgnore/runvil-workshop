//! Per-profile model memory: remembered selections across switches, the
//! state file's round trip and its tolerated failures, latest-wins
//! writes, and the boot-time selection restore.

use super::*;

#[test]
fn a_selection_is_remembered_per_profile_across_switches() {
    let menu = menu_of(&["model-a", "model-b", "model-c"]);
    onto_profile(&menu, "main");
    menu.set_selected("model-c")
        .expect("the id is in the catalog");
    menu.begin_switch(Some("coding"))
        .expect("no switch is running");
    menu.finish_switch(SwitchOutcome::Completed);
    assert_eq!(
        snapshot(&menu).selected_model.as_deref(),
        Some("model-a"),
        "a profile with no memory selects the first model"
    );
    menu.set_selected("model-b")
        .expect("the id is in the catalog");
    menu.begin_switch(Some("main"))
        .expect("no switch is running");
    menu.finish_switch(SwitchOutcome::Completed);
    assert_eq!(
        snapshot(&menu).selected_model.as_deref(),
        Some("model-c"),
        "the remembered model for the profile is restored"
    );
}

#[test]
fn model_memory_round_trips_through_the_state_file() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let catalog = catalog_of(&["model-a", "model-b"]);
    {
        let menu = MenuBus::new(catalog.clone(), Some(dir.path()));
        onto_profile(&menu, "main");
        menu.set_selected("model-b")
            .expect("the id is in the catalog");
    }
    let reborn = MenuBus::new(catalog, Some(dir.path()));
    onto_profile(&reborn, "main");
    assert_eq!(
        snapshot(&reborn).selected_model.as_deref(),
        Some("model-b"),
        "the persisted memory survives a restart"
    );
}

const AB: &[&str] = &["model-a", "model-b"];
const MEM_B: &str = r#"{"last_selected":{"main":"model-b"}}"#;
const MEM_STALE: &str = r#"{"last_selected":{"main":"retired"}}"#;
const MEM_OTHER: &str = r#"{"last_selected":{"coding":"model-b"}}"#;

#[derive(Clone, Copy)]
enum StateFixture {
    Missing,
    File(&'static str),
    Directory,
}

const DEGRADED_MEMORY_CASES: &[(&str, StateFixture)] = {
    use StateFixture as F;
    &[
        ("missing", F::Missing),
        ("empty", F::File("")),
        ("corrupt_json", F::File("not json {")),
        ("wrong_shape", F::File(r#"{"last_selected":"bad"}"#)),
        ("unreadable_dir", F::Directory),
        ("retired_model", F::File(MEM_STALE)),
    ]
};

/// Boot-time restore row: `(label, catalog, stored, active, preselected, publishes, expected)`.
type RestoreRow = (
    &'static str,
    &'static [&'static str],
    Option<&'static str>,
    Option<&'static str>,
    Option<&'static str>,
    bool,
    Option<&'static str>,
);

const RESTORE_CASES: &[RestoreRow] = {
    const A: Option<&str> = Some("model-a");
    const B: Option<&str> = Some("model-b");
    const M: Option<&str> = Some("main");
    &[
        ("remembered", AB, Some(MEM_B), M, None, true, B),
        ("stale", AB, Some(MEM_STALE), M, None, true, A),
        ("other_prof", AB, Some(MEM_OTHER), M, None, true, A),
        ("no_active", AB, Some(MEM_B), None, None, true, A),
        ("preselected", AB, None, None, B, false, B),
        ("empty_cat", &[], Some(MEM_B), M, None, false, None),
    ]
};

#[test]
fn degraded_or_stale_state_files_fall_back_to_the_first_model() {
    for &(label, fixture) in DEGRADED_MEMORY_CASES {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let path = dir.path().join(WORKSHOP_STATE_FILE);
        match fixture {
            StateFixture::Missing => {}
            StateFixture::File(body) => std::fs::write(&path, body).expect("write fixture"),
            StateFixture::Directory => std::fs::create_dir(&path).expect("create dir"),
        }
        let menu = MenuBus::new(catalog_of(&["model-a"]), Some(dir.path()));
        onto_profile(&menu, "main");
        assert_eq!(
            snapshot(&menu).selected_model.as_deref(),
            Some("model-a"),
            "{label}"
        );
    }
}

#[test]
fn writes_landing_newest_first_leave_the_newest_snapshot_on_disk() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let path = dir.path().join(WORKSHOP_STATE_FILE);
    let mut writer = MemoryWriter::new(path.clone());
    let older = writer.pending(br#"{"last_selected":{"main":"model-a"}}"#.to_vec());
    let newer = writer.pending(br#"{"last_selected":{"main":"model-b"}}"#.to_vec());
    store_memory(&newer);
    store_memory(&older);
    assert_eq!(
        std::fs::read_to_string(&path).expect("newer snapshot written"),
        r#"{"last_selected":{"main":"model-b"}}"#
    );
}

#[test]
fn restore_selection_applies_memory_fallback_and_noop_rules() {
    for &(label, catalog, stored, active, preselected, publishes, expected) in RESTORE_CASES {
        let dir = tempfile::TempDir::new().expect("tempdir");
        if let Some(body) = stored {
            std::fs::write(dir.path().join(WORKSHOP_STATE_FILE), body).expect("write fixture");
        }
        let menu = MenuBus::new(catalog_of(catalog), Some(dir.path()));
        if let Some(profile) = active {
            menu.set_profiles(vec![profile.to_string()], Some(profile.to_string()));
        }
        if let Some(model) = preselected {
            menu.set_selected(model).expect("in catalog");
        }
        let mut receiver = menu.subscribe();
        menu.restore_selection();

        assert_eq!(receiver.try_recv().is_ok(), publishes, "{label}: publish");
        assert_eq!(
            menu.latest()
                .and_then(|snap| snap.selected_model)
                .as_deref(),
            expected,
            "{label}: selected"
        );
    }
}
