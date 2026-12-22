#![allow(clippy::unwrap_used)]

use super::*;
use serde::{Deserialize, Serialize};

#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct Row {
    #[serde(with = "rfc3339")]
    at: Timestamp,
    #[serde(default, with = "rfc3339::option")]
    maybe: Option<Timestamp>,
}

fn at(nanos: i32) -> Timestamp {
    Timestamp::new(1_780_317_000, nanos).unwrap()
}

/// The four fraction widths `chrono` wrote, which existing catalogs and reports hold.
#[test]
fn written_text_pads_the_fraction_to_0_3_6_or_9_digits() {
    for (nanos, fraction) in [
        (0, ""),
        (500_000_000, ".500"),
        (25_000_000, ".025"),
        (123_450_000, ".123450"),
        (120, ".000000120"),
    ] {
        assert_eq!(at(nanos).to_rfc3339(), format!("2026-06-01T12:30:00{fraction}+00:00"));
        let json = serde_json::to_string(&Row {
            at: at(nanos),
            maybe: None,
        })
        .unwrap();
        assert_eq!(
            json,
            format!(r#"{{"at":"2026-06-01T12:30:00{fraction}Z","maybe":null}}"#)
        );
    }
}

#[test]
fn a_fraction_before_the_epoch_counts_up_from_the_second() {
    let ts = Timestamp::from_millisecond(-500).unwrap();
    assert_eq!(ts.to_rfc3339(), "1969-12-31T23:59:59.500+00:00");
}

#[test]
fn serde_reads_back_what_it_wrote_and_what_the_catalog_holds() {
    let row = Row {
        at: at(25_000_000),
        maybe: Some(at(0)),
    };
    let json = serde_json::to_string(&row).unwrap();
    assert_eq!(serde_json::from_str::<Row>(&json).unwrap(), row);
    let offset = r#"{"at":"2026-06-01T05:30:00.025-07:00"}"#;
    assert_eq!(
        serde_json::from_str::<Row>(offset).unwrap(),
        Row {
            at: at(25_000_000),
            maybe: None
        }
    );
    assert!(serde_json::from_str::<Row>(r#"{"at":"yesterday"}"#).is_err());
    assert!(serde_json::from_str::<Row>(r#"{"at":"2026-06-01T12:30:00Z","maybe":"soon"}"#).is_err());
}

#[test]
fn digits_past_the_ninth_are_cut() {
    let ts = parse_rfc3339("2026-06-01T12:30:00.1234567899Z").unwrap();
    assert_eq!(ts, at(123_456_789));
}

#[test]
fn only_a_full_rfc3339_timestamp_parses() {
    for ok in [
        "2026-06-01T12:30:00Z",
        "2026-06-01t12:30:00z",
        "2026-06-01 12:30:00+00:00",
        "2026-06-01T05:30:00-07:00",
    ] {
        assert_eq!(parse_rfc3339(ok).unwrap(), at(0), "{ok}");
    }
    for bad in [
        "",
        "2026-06-01",
        "2026-06-01T12:30Z",
        "2026-06-01T12:30:00",
        "2026-06-01T12:30:00.Z",
        "2026-06-01T12:30:00Z[UTC]",
        "2026-06-01T12:30:00+0000",
        "2026-06-01T12:30:00é",
        "2026-13-01T12:30:00Z",
        "2026-06-01T25:30:00Z",
    ] {
        assert!(parse_rfc3339(bad).is_err(), "{bad} must not parse");
    }
}

#[test]
fn utc_date_ignores_the_host_timezone() {
    assert_eq!(
        parse_rfc3339("2026-06-01T23:59:59Z").unwrap().utc_date(),
        Date::constant(2026, 6, 1)
    );
    assert_eq!(
        parse_rfc3339("2026-06-02T00:00:00Z").unwrap().utc_date(),
        Date::constant(2026, 6, 2)
    );
}

// 2026-12-23 is a Wednesday; the Sunday before it is 2026-12-20.
const WEDNESDAY: Date = Date::constant(2026, 12, 23);

#[test]
fn days_before_counts_back_across_a_month() {
    assert_eq!(days_before(WEDNESDAY, 1), Date::constant(2026, 12, 22));
    assert_eq!(days_before(WEDNESDAY, 30), Date::constant(2026, 11, 23));
}

#[test]
fn rolling_windows_include_today() {
    assert_eq!(rolling_days_start(WEDNESDAY, 1), WEDNESDAY);
    assert_eq!(rolling_days_start(WEDNESDAY, 7), Date::constant(2026, 12, 17));
    assert_eq!(rolling_weeks_start(WEDNESDAY, 1), Date::constant(2026, 12, 17));
    assert_eq!(rolling_weeks_start(WEDNESDAY, 3), Date::constant(2026, 12, 3));
}

#[test]
fn week_start_is_the_sunday_on_or_before() {
    assert_eq!(week_start(WEDNESDAY), Date::constant(2026, 12, 20));
    assert_eq!(week_start(Date::constant(2026, 12, 20)), Date::constant(2026, 12, 20));
    assert_eq!(week_start(Date::constant(2026, 12, 19)), Date::constant(2026, 12, 13));
}

#[test]
fn calendar_weeks_start_counts_the_current_week() {
    assert_eq!(calendar_weeks_start(WEDNESDAY, 1), Date::constant(2026, 12, 20));
    assert_eq!(calendar_weeks_start(WEDNESDAY, 3), Date::constant(2026, 12, 6));
}
