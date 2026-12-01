//! Tests of the time text: fixed counts of seconds on each side of a
//! leap day, of a century year that has none, and of the end of the
//! year 9999, then the two rules for a clock outside those years.

use std::time::Duration;

use super::*;

/// The last second that RFC 3339 has a text for, `9999-12-31T23:59:59Z`.
const LAST_SECOND_OF_9999: u64 = 253_402_300_799;

const FORMAT_CASES: &[(&str, u64, &str)] = &[
    ("unix_epoch", 0, "1970-01-01T00:00:00Z"),
    ("leap_2000_start", 951_782_400, "2000-02-29T00:00:00Z"),
    ("leap_2000_end", 951_868_799, "2000-02-29T23:59:59Z"),
    ("billion_seconds", 1_000_000_000, "2001-09-09T01:46:40Z"),
    ("leap_2024_start", 1_709_164_800, "2024-02-29T00:00:00Z"),
    ("century_2100_feb_28", 4_107_542_399, "2100-02-28T23:59:59Z"),
    ("century_2100_mar_01", 4_107_542_400, "2100-03-01T00:00:00Z"),
    (
        "last_second_of_9999",
        LAST_SECOND_OF_9999,
        "9999-12-31T23:59:59Z",
    ),
    (
        "first_second_of_10000",
        LAST_SECOND_OF_9999 + 1,
        "10000-01-01T00:00:00Z",
    ),
    ("u64_max", u64::MAX, "584554051223-11-09T07:00:15Z"),
];

#[test]
fn a_count_of_seconds_formats_as_its_utc_date_and_time() {
    for &(label, seconds, text) in FORMAT_CASES {
        assert_eq!(rfc3339_of_seconds(seconds), text, "{label} ({seconds}s)");
    }
}

#[test]
fn a_time_drops_its_part_of_a_second() {
    let time = UNIX_EPOCH + Duration::new(1_000_000_000, 999_999_900);
    assert_eq!(rfc3339_of(time), "2001-09-09T01:46:40Z");
}

#[test]
fn a_time_before_the_epoch_reads_as_the_epoch() {
    let before = [
        Duration::from_nanos(100),
        Duration::from_secs(1),
        Duration::from_hours(24 * 365),
    ];
    for earlier in before {
        let time = UNIX_EPOCH
            .checked_sub(earlier)
            .expect("the system clock has a time this far before the epoch");
        assert_eq!(
            rfc3339_of(time),
            "1970-01-01T00:00:00Z",
            "{earlier:?} before the epoch"
        );
    }
}

#[test]
fn the_current_time_has_the_form_of_the_text() {
    let now = now_rfc3339();
    let form: String = now
        .chars()
        .map(|character| {
            if character.is_ascii_digit() {
                '0'
            } else {
                character
            }
        })
        .collect();
    assert_eq!(form, "0000-00-00T00:00:00Z", "{now}");
}
