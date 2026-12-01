//! The anti-flicker presenter pinned with explicit instants: show delay,
//! symmetric idle/detach deferral and immediate rest, text republishing,
//! and work resuming during the minimum-visible hold.

use super::*;

fn wired() -> (Presenter, StatusRecorder) {
    (Presenter::new(Policy::DEFAULT), StatusRecorder::new())
}

fn busy(text: &str) -> Progress {
    Progress {
        busy: true,
        text: text.to_owned(),
    }
}

#[derive(Clone, Copy)]
enum Trigger {
    Idle,
    Detach,
}

impl Trigger {
    const ALL: [(&'static str, Self); 2] = [("idle", Self::Idle), ("detach", Self::Detach)];

    fn fire(self, presenter: &mut Presenter, at: Instant, push: &Push) {
        match self {
            Self::Idle => presenter.apply(Progress::default(), at, push),
            Self::Detach => presenter.detach(at, push),
        }
    }
}

#[tokio::test]
async fn a_busy_snapshot_pushes_only_once_the_show_delay_has_passed() {
    let (mut presenter, recorder) = wired();
    let start = Instant::now();
    presenter.apply(busy("Downloading model"), start, &recorder.push);
    assert!(recorder.pushed().is_empty());
    assert_eq!(presenter.next_wake(), Some(start + SHOW_DELAY));

    presenter.tick(
        start + SHOW_DELAY - Duration::from_millis(1),
        &recorder.push,
    );
    assert!(recorder.pushed().is_empty());

    presenter.tick(start + SHOW_DELAY, &recorder.push);
    assert_eq!(recorder.pushed(), [("Downloading model".to_owned(), true)]);
    assert_eq!(presenter.next_wake(), None);
}

#[tokio::test]
async fn idle_and_detach_obey_symmetric_delay_and_min_visible_rules() {
    #[derive(Clone, Copy)]
    enum Phase {
        Rested,
        Pending(u64),
        Shown(u64, bool),
    }
    const CASES: &[(&str, Phase)] = &[
        ("while rested is no-op", Phase::Rested),
        ("before show delay pushes nothing", Phase::Pending(300)),
        ("inside min_visible defers", Phase::Shown(100, true)),
        ("1ms before min_visible defers", Phase::Shown(499, true)),
        (
            "at exact min_visible rests immediately",
            Phase::Shown(500, false),
        ),
        (
            "well past min_visible rests immediately",
            Phase::Shown(2000, false),
        ),
    ];

    for (trigger_name, trigger) in Trigger::ALL {
        for &(scenario, phase) in CASES {
            let label = format!("{trigger_name} {scenario}");
            let (mut presenter, recorder) = wired();
            let start = Instant::now();
            match phase {
                Phase::Rested => {
                    trigger.fire(&mut presenter, start, &recorder.push);
                    assert!(recorder.pushed().is_empty(), "{label}");
                    assert_eq!(presenter.next_wake(), None, "{label}");
                }
                Phase::Pending(ms) => {
                    presenter.apply(busy("Loading profile"), start, &recorder.push);
                    trigger.fire(
                        &mut presenter,
                        start + Duration::from_millis(ms),
                        &recorder.push,
                    );
                    assert_eq!(presenter.next_wake(), None, "{label}");
                    presenter.tick(start + SHOW_DELAY * 2, &recorder.push);
                    assert!(recorder.pushed().is_empty(), "{label}");
                }
                Phase::Shown(ms, defers) => {
                    presenter.apply(busy("Downloading model"), start, &recorder.push);
                    let shown = start + SHOW_DELAY;
                    presenter.tick(shown, &recorder.push);
                    trigger.fire(
                        &mut presenter,
                        shown + Duration::from_millis(ms),
                        &recorder.push,
                    );
                    if defers {
                        assert_eq!(recorder.pushed().len(), 1, "{label}");
                        assert_eq!(presenter.next_wake(), Some(shown + MIN_VISIBLE), "{label}");
                        presenter.tick(
                            shown + MIN_VISIBLE - Duration::from_millis(1),
                            &recorder.push,
                        );
                        assert_eq!(recorder.pushed().len(), 1, "{label}");
                        presenter.tick(shown + MIN_VISIBLE, &recorder.push);
                    }
                    assert_eq!(
                        recorder.pushed(),
                        [
                            ("Downloading model".to_owned(), true),
                            ("Ready".to_owned(), false)
                        ],
                        "{label}"
                    );
                    assert_eq!(presenter.next_wake(), None, "{label}");
                }
            }
        }
    }
}

#[tokio::test]
async fn a_text_change_while_shown_republishes_and_an_unchanged_text_does_not() {
    let (mut presenter, recorder) = wired();
    let start = Instant::now();
    presenter.apply(busy("Downloading model 10%"), start, &recorder.push);
    presenter.apply(
        busy("Downloading model 20%"),
        start + Duration::from_millis(500),
        &recorder.push,
    );
    assert!(recorder.pushed().is_empty());

    let shown = start + SHOW_DELAY;
    presenter.tick(shown, &recorder.push);
    assert_eq!(
        recorder.pushed(),
        [("Downloading model 20%".to_owned(), true)]
    );

    presenter.apply(
        busy("Downloading model 20%"),
        shown + Duration::from_millis(10),
        &recorder.push,
    );
    assert_eq!(recorder.pushed().len(), 1);

    presenter.apply(
        busy("Downloading model 30%"),
        shown + Duration::from_millis(20),
        &recorder.push,
    );
    assert_eq!(
        recorder.pushed().last(),
        Some(&("Downloading model 30%".to_owned(), true))
    );
}

#[tokio::test]
async fn work_resuming_during_the_hold_keeps_the_bar_up_without_a_new_delay() {
    for (label, trigger) in Trigger::ALL {
        let (mut presenter, recorder) = wired();
        let start = Instant::now();
        presenter.apply(busy("Selecting profile"), start, &recorder.push);
        let shown = start + SHOW_DELAY;
        presenter.tick(shown, &recorder.push);
        trigger.fire(
            &mut presenter,
            shown + Duration::from_millis(100),
            &recorder.push,
        );
        presenter.apply(
            busy("Starting models"),
            shown + Duration::from_millis(200),
            &recorder.push,
        );
        assert_eq!(
            recorder.pushed(),
            [
                ("Selecting profile".to_owned(), true),
                ("Starting models".to_owned(), true)
            ],
            "{label}"
        );
        assert_eq!(presenter.next_wake(), None, "{label}");
    }
}
