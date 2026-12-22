use common::time::day_span;
use jiff::ZonedDateTime;

use crate::output::DaySummary;

/// Fraction of the current day that has elapsed (0.0 to 1.0)
pub fn day_fraction() -> f64 {
    let now = ZonedDateTime::now();
    let secs = i32::from(now.hour()) * 3600 + i32::from(now.minute()) * 60 + i32::from(now.second());
    secs as f64 / 86400.0
}

/// Fraction of the current Sunday-based week that has elapsed (Sun-Sat)
pub fn week_fraction() -> f64 {
    let now = ZonedDateTime::now();
    let days_from_sunday = now.weekday().to_sunday_zero_offset() as f64;
    (days_from_sunday + day_fraction()) / 7.0
}

/// Fraction of the current month that has elapsed
pub fn month_fraction() -> f64 {
    let now = ZonedDateTime::now();
    let today = now.date();
    let dim = today.days_in_month();
    ((today.day() - 1) as f64 + day_fraction()) / dim as f64
}

/// Compute effective day count for averaging
pub fn effective_days(days: &[DaySummary]) -> f64 {
    let today = ZonedDateTime::now().date();
    let mut eff = 0.0;
    for day in days {
        if day.date == today {
            eff += day_fraction();
        } else {
            eff += 1.0;
        }
    }
    eff
}

/// Compute effective week count for averaging (Sunday-based weeks)
pub fn effective_weeks(weeks: &[(String, f64, usize)]) -> f64 {
    let today = ZonedDateTime::now().date();
    let days_since_sunday = today.weekday().to_sunday_zero_offset() as i64;
    let current_sunday = today - day_span(days_since_sunday);
    let current_key = format!("{}", current_sunday);
    let mut eff = 0.0;
    for (key, _, _) in weeks {
        if *key == current_key {
            eff += week_fraction();
        } else {
            eff += 1.0;
        }
    }
    eff
}

/// Compute effective month count for averaging
pub fn effective_months(months: &[(String, f64, usize)]) -> f64 {
    let today = ZonedDateTime::now().date();
    let current_key = format!("{}-{:02}", today.year(), today.month());
    let mut eff = 0.0;
    for (key, _, _) in months {
        if *key == current_key {
            eff += month_fraction();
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

    #[test]
    fn test_day_fraction_in_range() {
        let frac = day_fraction();
        assert!((0.0..=1.0).contains(&frac));
    }

    #[test]
    fn test_week_fraction_in_range() {
        let frac = week_fraction();
        assert!((0.0..=1.0).contains(&frac));
    }

    #[test]
    fn test_month_fraction_in_range() {
        let frac = month_fraction();
        assert!((0.0..=1.0).contains(&frac));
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
        let eff = effective_days(&days);
        assert!((eff - 2.0).abs() < f64::EPSILON);
    }

    #[test]
    fn test_effective_days_with_today() {
        let today = ZonedDateTime::now().date();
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
        let eff = effective_days(&days);
        // Should be 1.0 (past day) + day_fraction (today)
        assert!(eff > 1.0 && eff <= 2.0);
    }

    #[test]
    fn test_effective_weeks_no_current() {
        // Sunday-based week keys (date of the Sunday)
        let weeks = vec![
            ("2020-01-05".to_string(), 100.0, 10),
            ("2020-01-12".to_string(), 200.0, 20),
        ];
        let eff = effective_weeks(&weeks);
        assert!((eff - 2.0).abs() < f64::EPSILON);
    }

    #[test]
    fn test_effective_months_no_current() {
        let months = vec![("2020-01".to_string(), 100.0, 10), ("2020-02".to_string(), 200.0, 20)];
        let eff = effective_months(&months);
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
        let eff = effective_days(&days);
        assert!((eff - 0.0).abs() < f64::EPSILON);
    }
}
