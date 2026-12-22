//! Timestamp text in the forms clyde already has on disk.
//!
//! The catalog stores timestamps as TEXT and compares them as text, and reports and caches are
//! re-read by later versions, so every written form here is fixed: a fraction has 0, 3, 6 or 9
//! digits. `jiff`'s own output trims trailing zeros, which would change both the bytes and the sort
//! order.

use jiff::civil::Date;
use jiff::tz::TimeZone;
use jiff::{Error, SignedDuration, Timestamp};

/// The most fraction digits a [`Timestamp`] can hold; later digits are cut, not rejected.
const MAX_FRACTION: usize = 9;

pub trait TimestampExt {
    /// RFC 3339 in UTC with a `+00:00` offset, the form the catalog columns hold.
    fn to_rfc3339(&self) -> String;
    fn utc_date(&self) -> Date;
}

impl TimestampExt for Timestamp {
    fn to_rfc3339(&self) -> String {
        format!("{}+00:00", utc_text(*self))
    }

    fn utc_date(&self) -> Date {
        TimeZone::UTC.to_datetime(*self).date()
    }
}

fn utc_text(ts: Timestamp) -> String {
    let at = TimeZone::UTC.to_datetime(ts);
    let format = match at.subsec_nanosecond() {
        0 => "%Y-%m-%dT%H:%M:%S",
        n if n % 1_000_000 == 0 => "%Y-%m-%dT%H:%M:%S%.3f",
        n if n % 1_000 == 0 => "%Y-%m-%dT%H:%M:%S%.6f",
        _ => "%Y-%m-%dT%H:%M:%S%.9f",
    };
    at.strftime(format).to_string()
}

/// A span of 24-hour days.
pub fn day_span(n: i64) -> SignedDuration {
    SignedDuration::from_secs(n.saturating_mul(86_400))
}

/// The date `n` days before `date`.
pub fn days_before(date: Date, n: i64) -> Date {
    date - day_span(n)
}

/// First day of the `days`-day window that ends on (and includes) `today`.
pub fn rolling_days_start(today: Date, days: u32) -> Date {
    days_before(today, i64::from(days) - 1)
}

/// First day of the `weeks` * 7-day window that ends on (and includes) `today`.
pub fn rolling_weeks_start(today: Date, weeks: u32) -> Date {
    days_before(today, i64::from(weeks) * 7 - 1)
}

/// The Sunday on or before `date`.
pub fn week_start(date: Date) -> Date {
    days_before(date, i64::from(date.weekday().to_sunday_zero_offset()))
}

/// The Sunday that starts the earliest of `weeks` Sunday-based weeks, the last being `today`'s.
pub fn calendar_weeks_start(today: Date, weeks: u32) -> Date {
    days_before(week_start(today), 7 * (i64::from(weeks) - 1))
}

/// Parse an RFC 3339 timestamp. Stricter than `jiff`'s own parser, which also takes a missing
/// seconds field or a `[Zone]` suffix.
pub fn parse_rfc3339(s: &str) -> Result<Timestamp, Error> {
    let invalid = || Error::from_args(format_args!("{s:?} is not an RFC 3339 timestamp"));
    let (head, rest) = s.split_at_checked(19).ok_or_else(invalid)?;
    let head_ok = head.bytes().enumerate().all(|(i, b)| match i {
        4 | 7 => b == b'-',
        10 => matches!(b, b'T' | b't' | b' '),
        13 | 16 => b == b':',
        _ => b.is_ascii_digit(),
    });
    let (fraction, offset) = match rest.strip_prefix('.') {
        Some(r) => r.split_at(r.bytes().take_while(u8::is_ascii_digit).count()),
        None => ("", rest),
    };
    let offset_ok = match offset.as_bytes() {
        [b'Z' | b'z'] => true,
        [b'+' | b'-', h1, h2, b':', m1, m2] => [h1, h2, m1, m2].iter().all(|b| b.is_ascii_digit()),
        _ => false,
    };
    if !head_ok || !offset_ok || (rest.starts_with('.') && fraction.is_empty()) {
        return Err(invalid());
    }
    if fraction.len() <= MAX_FRACTION {
        return s.parse();
    }
    format!("{head}.{fraction:.MAX_FRACTION$}{offset}").parse()
}

/// `#[serde(with = "...")]` for a timestamp field: RFC 3339 in UTC with a `Z` suffix.
pub mod rfc3339 {
    use super::{Timestamp, parse_rfc3339, utc_text};
    use serde::{Deserialize, Deserializer, Serializer, de::Error};

    pub fn serialize<S: Serializer>(ts: &Timestamp, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(&format_args!("{}Z", utc_text(*ts)))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Timestamp, D::Error> {
        parse_rfc3339(&String::deserialize(deserializer)?).map_err(D::Error::custom)
    }

    /// The same for an `Option` field. Pair it with `default` so an absent field still reads as `None`.
    pub mod option {
        use super::*;

        pub fn serialize<S: Serializer>(ts: &Option<Timestamp>, serializer: S) -> Result<S::Ok, S::Error> {
            match ts {
                Some(ts) => super::serialize(ts, serializer),
                None => serializer.serialize_none(),
            }
        }

        pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<Timestamp>, D::Error> {
            Option::<String>::deserialize(deserializer)?
                .map(|s| parse_rfc3339(&s).map_err(D::Error::custom))
                .transpose()
        }
    }
}

#[cfg(test)]
mod tests;
