use jiff::Timestamp;
use jiff::civil::Date;
use jiff::tz::TimeZone;

/// Get the local date for a UTC timestamp.
///
/// Lives in ccu (not the library) because day-bucketing by user-local date is a
/// ccu reporting concern; the library's parse layer surfaces UTC timestamps
/// without imposing a calendar.
pub fn local_date(ts: &Timestamp) -> Date {
    ts.to_zoned_datetime(TimeZone::system()).date()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_local_date() {
        let ts: Timestamp = "2026-03-10T14:23:01.025Z".parse().expect("parse");
        let date = local_date(&ts);
        assert!(date.month() == 3);
    }
}
