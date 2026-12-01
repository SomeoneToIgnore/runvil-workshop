//! Unit tests for the Gateway version comparison.

use super::*;
use crate::test_support::StatusRecorder;

const fn ver(major: u64, minor: u64, patch: u64) -> Version {
    Version {
        major,
        minor,
        patch,
    }
}

#[test]
fn version_parse_handles_valid_and_invalid_inputs() {
    const CASES: &[(&str, &str, Option<Version>)] = &[
        ("plain three-part", "0.4.1", Some(ver(0, 4, 1))),
        ("leading v prefix", "v1.2.3", Some(ver(1, 2, 3))),
        ("prerelease suffix", "1.2.3-rc.1", Some(ver(1, 2, 3))),
        ("build metadata suffix", "1.2.3+build.7", Some(ver(1, 2, 3))),
        ("two-part defaults patch", "2.5", Some(ver(2, 5, 0))),
        ("empty string", "", None),
        ("whitespace only", "  ", None),
        ("non-numeric word", "unknown", None),
        ("non-numeric minor", "1.x.0", None),
        ("four parts rejected", "1.2.3.4", None),
        ("negative major rejected", "-1.0.0", None),
    ];

    for &(label, input, expected) in CASES {
        assert_eq!(Version::parse(input), expected, "{label}");
    }

    let older = ver(0, 9, 0);
    let newer = ver(0, 10, 0);
    assert!(newer > older);
    assert!(newer.is_at_least(older));
    assert!(!older.is_at_least(newer));
    assert_eq!(older.to_string(), "0.9.0");
}

#[test]
fn version_check_compare_classifies_all_outcomes() {
    #[derive(Clone, Copy)]
    enum Kind {
        Satisfied,
        TooOld,
        NoMinimum,
        Unreadable,
    }
    const CASES: &[(&str, &str, &str, Kind, bool)] = &[
        ("equal satisfies", "0.4.0", "0.4.0", Kind::Satisfied, false),
        ("newer satisfies", "2.0.0", "0.4.0", Kind::Satisfied, false),
        ("older is too old", "0.3.9", "0.4.0", Kind::TooOld, true),
        ("empty minimum", "0.1.0", "", Kind::NoMinimum, false),
        (
            "unreadable running",
            "nightly",
            "0.4.0",
            Kind::Unreadable,
            true,
        ),
        (
            "unreadable minimum",
            "0.4.0",
            "not a version",
            Kind::Unreadable,
            true,
        ),
    ];

    for &(label, running, minimum, kind, expected_problem) in CASES {
        let check = VersionCheck::compare(running, minimum);
        let ok = match kind {
            Kind::Satisfied => matches!(check, VersionCheck::Satisfied { .. }),
            Kind::TooOld => matches!(check, VersionCheck::TooOld { .. }),
            Kind::NoMinimum => matches!(check, VersionCheck::NoMinimumRecorded),
            Kind::Unreadable => matches!(check, VersionCheck::Unreadable { .. }),
        };
        assert!(ok, "{label}: got {check:?}");
        assert_eq!(check.is_problem(), expected_problem, "{label}");
    }
}

#[test]
fn announce_pushes_expected_status_frames() {
    type Expected = Option<(&'static str, &'static [&'static str])>;
    type Case = (&'static str, &'static str, &'static str, Build, Expected);
    const CASES: &[Case] = &[
        (
            "too old",
            "0.3.9",
            "0.4.0",
            Build::Debug,
            Some(("Gateway too old", &["0.3.9", "0.4.0"])),
        ),
        (
            "unreadable",
            "nightly",
            "0.4.0",
            Build::Debug,
            Some(("Gateway version unknown", &["nightly"])),
        ),
        ("satisfied", "0.4.0", "0.4.0", Build::Release, None),
        (
            "unfilled release",
            "0.1.0",
            "",
            Build::Release,
            Some((
                "Gateway version unchecked",
                &["no minimum version", "nothing checks"],
            )),
        ),
        ("unfilled debug", "0.1.0", "", Build::Debug, None),
    ];

    for &(label, running, minimum, build, expected) in CASES {
        let mut recorder = StatusRecorder::new();
        announce_for(
            &VersionCheck::compare(running, minimum),
            &recorder.push,
            build,
        );
        match expected {
            Some((expected_label, fragments)) => {
                let frame = recorder
                    .try_recv()
                    .unwrap_or_else(|_| panic!("{label}: expected status frame"));
                assert_eq!(frame.label, expected_label, "{label}");
                for fragment in fragments {
                    assert!(
                        frame.description.contains(fragment),
                        "{label}: `{}` missing `{fragment}`",
                        frame.description
                    );
                }
            }
            None => assert!(recorder.try_recv().is_err(), "{label}: expected silence"),
        }
    }

    let mut recorder = StatusRecorder::new();
    announce(&VersionCheck::NoMinimumRecorded, &recorder.push);
    if cfg!(debug_assertions) {
        assert!(recorder.try_recv().is_err(), "debug build logs only");
    } else {
        assert_eq!(
            recorder.try_recv().expect("release build warns").label,
            "Gateway version unchecked"
        );
    }
}

#[test]
fn the_pin_minimum_is_the_compiled_default() {
    assert!(MIN_GATEWAY.is_empty() || Version::parse(MIN_GATEWAY).is_some());
    assert!(!MIN_GATEWAY.contains("PLACEHOLDER"));
    assert_eq!(
        VersionCheck::against_pin("0.0.1"),
        VersionCheck::compare("0.0.1", MIN_GATEWAY)
    );
}
