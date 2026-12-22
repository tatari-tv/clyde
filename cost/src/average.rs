use common::time::week_start;
use jiff::ZonedDateTime;

use crate::output::DaySummary;

/// Fraction of the current day that has elapsed (0.0 to 1.0)
fn day_fraction(now: &ZonedDateTime) -> f64 {
    let secs = i32::from(now.hour()) * 3600 + i32::from(now.minute()) * 60 + i32::from(now.second());
    secs as f64 / 86400.0
}

/// Fraction of the current Sunday-based week that has elapsed (Sun-Sat)
fn week_fraction(now: &ZonedDateTime) -> f64 {
    let days_from_sunday = now.weekday().to_sunday_zero_offset() as f64;
    (days_from_sunday + day_fraction(now)) / 7.0
}

/// Fraction of the current month that has elapsed
fn month_fraction(now: &ZonedDateTime) -> f64 {
    let today = now.date();
    let dim = today.days_in_month();
    ((today.day() - 1) as f64 + day_fraction(now)) / dim as f64
}

/// Compute effective day count for averaging
pub fn effective_days(days: &[DaySummary], now: &ZonedDateTime) -> f64 {
    let today = now.date();
    let mut eff = 0.0;
    for day in days {
        if day.date == today {
            eff += day_fraction(now);
        } else {
            eff += 1.0;
        }
    }
    eff
}

/// Compute effective week count for averaging (Sunday-based weeks)
pub fn effective_weeks(weeks: &[(String, f64, usize)], now: &ZonedDateTime) -> f64 {
    let current_key = week_start(now.date()).to_string();
    let mut eff = 0.0;
    for (key, _, _) in weeks {
        if *key == current_key {
            eff += week_fraction(now);
        } else {
            eff += 1.0;
        }
    }
    eff
}

/// Compute effective month count for averaging
pub fn effective_months(months: &[(String, f64, usize)], now: &ZonedDateTime) -> f64 {
    let today = now.date();
    let current_key = format!("{}-{:02}", today.year(), today.month());
    let mut eff = 0.0;
    for (key, _, _) in months {
        if *key == current_key {
            eff += month_fraction(now);
        } else {
            eff += 1.0;
        }
    }
    eff
}

/// Format the average line for text output
pub fn format_average_text(period: &str, avg: f64) -> String {
    format!("Average: ${:.2}/{}", avg, period)
}

#[cfg(test)]
mod tests {
    use super::*;
    use jiff::civil::Date;
    use jiff::tz::TimeZone;

    /// Wednesday 2026-12-23 18:07:30: 0.7552083... of the day gone.
    fn wednesday() -> ZonedDateTime {
        Date::constant(2026, 12, 23)
            .at(18, 7, 30, 0)
            .to_zoned_datetime(TimeZone::UTC)
            .expect("valid instant")
    }

    const DAY_GONE: f64 = 65_250.0 / 86_400.0;

    fn assert_close(got: f64, want: f64) {
        assert!((got - want).abs() < 1e-12, "got {got}, want {want}");
    }

    #[test]
    fn fractions_measure_the_elapsed_part_of_each_period() {
        assert_close(day_fraction(&wednesday()), DAY_GONE);
        assert_close(week_fraction(&wednesday()), (3.0 + DAY_GONE) / 7.0);
        assert_close(month_fraction(&wednesday()), (22.0 + DAY_GONE) / 31.0);
    }

    #[test]
    fn the_current_week_and_month_count_only_their_elapsed_part() {
        let weeks = vec![("2026-12-13".to_string(), 1.0, 1), ("2026-12-20".to_string(), 1.0, 1)];
        assert_close(effective_weeks(&weeks, &wednesday()), 1.0 + (3.0 + DAY_GONE) / 7.0);
        let months = vec![("2026-11".to_string(), 1.0, 1), ("2026-12".to_string(), 1.0, 1)];
        assert_close(effective_months(&months, &wednesday()), 1.0 + (22.0 + DAY_GONE) / 31.0);
    }

    #[test]
    fn test_effective_days_no_today() {
        let days = vec![
            DaySummary {
                date: Date::constant(2020, 1, 1),
                cost: 10.0,
                sessions: 1,
            },
            DaySummary {
                date: Date::constant(2020, 1, 2),
                cost: 20.0,
                sessions: 2,
            },
        ];
        let eff = effective_days(&days, &wednesday());
        assert!((eff - 2.0).abs() < f64::EPSILON);
    }

    #[test]
    fn test_effective_days_with_today() {
        let today = wednesday().date();
        let days = vec![
            DaySummary {
                date: Date::constant(2020, 1, 1),
                cost: 10.0,
                sessions: 1,
            },
            DaySummary {
                date: today,
                cost: 5.0,
                sessions: 1,
            },
        ];
        let eff = effective_days(&days, &wednesday());
        assert_close(eff, 1.0 + DAY_GONE);
    }

    #[test]
    fn test_effective_weeks_no_current() {
        // Sunday-based week keys (date of the Sunday)
        let weeks = vec![
            ("2020-01-05".to_string(), 100.0, 10),
            ("2020-01-12".to_string(), 200.0, 20),
        ];
        let eff = effective_weeks(&weeks, &wednesday());
        assert!((eff - 2.0).abs() < f64::EPSILON);
    }

    #[test]
    fn test_effective_months_no_current() {
        let months = vec![("2020-01".to_string(), 100.0, 10), ("2020-02".to_string(), 200.0, 20)];
        let eff = effective_months(&months, &wednesday());
        assert!((eff - 2.0).abs() < f64::EPSILON);
    }

    #[test]
    fn test_format_average_text() {
        assert_eq!(format_average_text("day", 14.60), "Average: $14.60/day");
        assert_eq!(format_average_text("week", 100.0), "Average: $100.00/week");
        assert_eq!(format_average_text("month", 250.50), "Average: $250.50/month");
    }

    #[test]
    fn test_effective_days_empty() {
        let days: Vec<DaySummary> = vec![];
        let eff = effective_days(&days, &wednesday());
        assert!((eff - 0.0).abs() < f64::EPSILON);
    }
}
