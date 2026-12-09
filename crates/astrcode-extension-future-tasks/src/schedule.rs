//! Cron and one-time schedule parsing and next-fire computation for Future Tasks.
//!
//! Supports standard 5-field cron expressions (`minute hour day-of-month month day-of-week`)
//! with named months (`jan`..`dec`), named weekdays (`sun`..`sat`), ranges, steps, and lists,
//! as well as one-time ISO-8601 / RFC-3339 timestamps with optional IANA timezone resolution.

use std::str::FromStr;

use jiff::{Timestamp, ZonedDateTime, civil::DateTime, tz::TimeZone};

/// Maximum forward scan window (4 years) when searching for the next matching cron minute.
const MAX_SCAN_SECONDS: i64 = 4 * 366 * 24 * 3600;

/// Format a [`Timestamp`] as a fixed-width whole-second UTC RFC-3339 string
/// (`YYYY-MM-DDTHH:MM:SSZ`) so SQLite lexicographical range comparisons stay exact.
pub(crate) fn format_utc_second(ts: Timestamp) -> String {
    Timestamp::from_second(ts.as_second())
        .unwrap_or(ts)
        .to_string()
}

/// Normalize a timestamp down to whole seconds.
pub(crate) fn truncate_to_second(ts: Timestamp) -> Timestamp {
    Timestamp::from_second(ts.as_second()).unwrap_or(ts)
}

/// Resolve an optional IANA timezone name, defaulting to the host system timezone when omitted.
pub(crate) fn resolve_timezone(raw: Option<&str>) -> Result<TimeZone, String> {
    let Some(trimmed) = raw.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(TimeZone::system());
    };
    TimeZone::get(trimmed).map_err(|err| format!("invalid timezone `{trimmed}`: {err}"))
}

/// Return the best-effort IANA name of the host system timezone for UI display.
pub(crate) fn system_timezone_name() -> String {
    TimeZone::system().iana_name().unwrap_or("local").to_owned()
}

/// Parse a one-time execution timestamp from RFC-3339 (`2026-12-10T09:00:00+08:00` or `...Z`),
/// zoned ISO-8601, or naive local civil datetime (`2026-12-10T09:00`) in the target timezone.
pub(crate) fn parse_run_at(raw: &str, timezone: Option<&str>) -> Result<Timestamp, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("runAt cannot be empty for one-time tasks".into());
    }
    if let Ok(ts) = Timestamp::from_str(trimmed) {
        return Ok(truncate_to_second(ts));
    }
    if let Ok(zoned) = ZonedDateTime::from_str(trimmed) {
        return Ok(truncate_to_second(zoned.timestamp()));
    }
    let tz = resolve_timezone(timezone)?;
    let civil = DateTime::from_str(trimmed).map_err(|_| {
        format!(
            "invalid runAt `{trimmed}`: expected ISO-8601 datetime such as \
             2026-12-10T09:00:00+08:00 or 2026-12-10T09:00"
        )
    })?;
    let ts = tz
        .to_timestamp(civil)
        .map_err(|err| format!("failed to map runAt `{trimmed}` into timezone: {err}"))?;
    Ok(truncate_to_second(ts))
}

#[derive(Debug, Clone)]
pub(crate) struct CronSchedule {
    minutes: [bool; 60],
    hours: [bool; 24],
    days: [bool; 32],
    months: [bool; 13],
    weekdays: [bool; 7],
    day_wildcard: bool,
    weekday_wildcard: bool,
}

impl CronSchedule {
    pub(crate) fn parse(expr: &str) -> Result<Self, String> {
        let fields: Vec<&str> = expr.split_whitespace().collect();
        if fields.len() != 5 {
            return Err(format!(
                "cron expression must have 5 fields (min hour dom mon dow), got {}",
                fields.len()
            ));
        }
        let mut minutes = [false; 60];
        parse_numeric_field(fields[0], 0, 59, &mut minutes, |v| v)?;

        let mut hours = [false; 24];
        parse_numeric_field(fields[1], 0, 23, &mut hours, |v| v)?;

        let day_wildcard = fields[2] == "*";
        let mut days = [false; 32];
        parse_numeric_field(fields[2], 1, 31, &mut days, |v| v)?;

        let mut months = [false; 13];
        parse_named_field(fields[3], 1, 12, &mut months, parse_month_token, |v| v)?;

        let weekday_wildcard = fields[4] == "*";
        let mut weekdays = [false; 7];
        parse_named_field(fields[4], 0, 7, &mut weekdays, parse_weekday_token, |v| {
            if v == 7 { 0 } else { v }
        })?;

        Ok(Self {
            minutes,
            hours,
            days,
            months,
            weekdays,
            day_wildcard,
            weekday_wildcard,
        })
    }

    /// Compute the next fire timestamp strictly after `after` in the given timezone.
    pub(crate) fn next_fire_after(&self, after: Timestamp, tz: &TimeZone) -> Option<Timestamp> {
        let mut sec = after
            .as_second()
            .div_euclid(60)
            .checked_add(1)?
            .checked_mul(60)?;
        let deadline = sec.checked_add(MAX_SCAN_SECONDS)?;

        while sec <= deadline {
            let ts = Timestamp::from_second(sec).ok()?;
            let dt = tz.to_datetime(ts);
            let month = dt.month() as usize;
            let day = dt.day() as usize;
            let weekday = dt.weekday().to_sunday_zero_offset() as usize;
            let hour = dt.hour() as usize;
            let minute = dt.minute() as usize;

            let day_match = match (self.day_wildcard, self.weekday_wildcard) {
                (true, true) => true,
                (false, true) => self.days[day],
                (true, false) => self.weekdays[weekday],
                (false, false) => self.days[day] || self.weekdays[weekday],
            };

            if !self.months[month] || !day_match || !self.hours[hour] {
                let remaining_in_hour = (60 - i64::from(dt.minute())) * 60;
                sec = sec.checked_add(remaining_in_hour)?;
                continue;
            }
            if self.minutes[minute] {
                return Some(ts);
            }
            sec = sec.checked_add(60)?;
        }
        None
    }
}

fn parse_numeric_field<F>(
    raw: &str,
    min: usize,
    max: usize,
    out: &mut [bool],
    map_idx: F,
) -> Result<(), String>
where
    F: Fn(usize) -> usize,
{
    parse_named_field(
        raw,
        min,
        max,
        out,
        |token, _| {
            token
                .parse::<usize>()
                .map_err(|_| format!("invalid cron number `{token}`"))
        },
        map_idx,
    )
}

fn parse_named_field<P, F>(
    raw: &str,
    min: usize,
    max: usize,
    out: &mut [bool],
    parse_token: P,
    map_idx: F,
) -> Result<(), String>
where
    P: Fn(&str, bool) -> Result<usize, String>,
    F: Fn(usize) -> usize,
{
    if raw.is_empty() {
        return Err("empty cron field".into());
    }
    for segment in raw.split(',') {
        let (base, step) = match segment.split_once('/') {
            Some((left, step_raw)) => {
                let step = step_raw
                    .parse::<usize>()
                    .map_err(|_| format!("invalid cron step `{step_raw}`"))?;
                if step == 0 {
                    return Err("cron step must be >= 1".into());
                }
                (left, step)
            },
            None => (segment, 1),
        };

        let (start, end) = if base == "*" {
            (min, max)
        } else if let Some((a, b)) = base.split_once('-') {
            let start = parse_token(a, false)?;
            let mut end = parse_token(b, true)?;
            if end == 0 && b.eq_ignore_ascii_case("sun") && start > 0 {
                end = 7;
            }
            if start < min || end > max || start > end {
                return Err(format!("cron range `{base}` out of bounds ({min}..={max})"));
            }
            (start, end)
        } else {
            let val = parse_token(base, false)?;
            if val < min || val > max {
                return Err(format!("cron value `{val}` out of bounds ({min}..={max})"));
            }
            let end = if step > 1 { max } else { val };
            (val, end)
        };

        let mut value = start;
        while value <= end {
            let idx = map_idx(value);
            if let Some(slot) = out.get_mut(idx) {
                *slot = true;
            }
            value += step;
        }
    }
    if !out.iter().any(|&v| v) {
        return Err(format!("cron field `{raw}` matches no values"));
    }
    Ok(())
}

fn parse_month_token(raw: &str, _is_range_end: bool) -> Result<usize, String> {
    if let Ok(num) = raw.parse::<usize>() {
        return Ok(num);
    }
    match raw.to_ascii_lowercase().as_str() {
        "jan" => Ok(1),
        "feb" => Ok(2),
        "mar" => Ok(3),
        "apr" => Ok(4),
        "may" => Ok(5),
        "jun" => Ok(6),
        "jul" => Ok(7),
        "aug" => Ok(8),
        "sep" => Ok(9),
        "oct" => Ok(10),
        "nov" => Ok(11),
        "dec" => Ok(12),
        _ => Err(format!("invalid cron month `{raw}`")),
    }
}

fn parse_weekday_token(raw: &str, _is_range_end: bool) -> Result<usize, String> {
    if let Ok(num) = raw.parse::<usize>() {
        return Ok(num);
    }
    match raw.to_ascii_lowercase().as_str() {
        "sun" => Ok(0),
        "mon" => Ok(1),
        "tue" => Ok(2),
        "wed" => Ok(3),
        "thu" => Ok(4),
        "fri" => Ok(5),
        "sat" => Ok(6),
        _ => Err(format!("invalid cron weekday `{raw}`")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_named_weekdays_and_months() {
        let sched = CronSchedule::parse("30 9 * jan-dec mon-fri").unwrap();
        assert!(sched.weekdays[1]);
        assert!(sched.weekdays[5]);
        assert!(!sched.weekdays[0]);
        assert!(!sched.weekdays[6]);

        let weekend = CronSchedule::parse("0 10 * * fri-sun").unwrap();
        assert!(weekend.weekdays[5]);
        assert!(weekend.weekdays[6]);
        assert!(weekend.weekdays[0]);
        assert!(!weekend.weekdays[1]);

        let single_sun = CronSchedule::parse("0 10 * * sun-sun").unwrap();
        assert!(single_sun.weekdays[0]);
        assert!(!single_sun.weekdays[1]);
    }

    #[test]
    fn computes_next_fire_in_explicit_timezone() {
        let tz = resolve_timezone(Some("UTC")).unwrap();
        let sched = CronSchedule::parse("*/15 * * * *").unwrap();
        let now: Timestamp = "2026-12-10T08:05:30Z".parse().unwrap();
        let next = sched.next_fire_after(now, &tz).unwrap();
        assert_eq!(format_utc_second(next), "2026-12-10T08:15:00Z");
    }

    #[test]
    fn parses_offset_and_civil_run_at_timestamps() {
        let with_offset = parse_run_at("2026-12-10T17:30:00+08:00", None).unwrap();
        assert_eq!(format_utc_second(with_offset), "2026-12-10T09:30:00Z");

        let civil_utc = parse_run_at("2026-12-10T09:30", Some("UTC")).unwrap();
        assert_eq!(format_utc_second(civil_utc), "2026-12-10T09:30:00Z");

        assert!(resolve_timezone(Some("Mars/Olympus")).is_err());
        assert!(parse_run_at("not-a-time", None).is_err());
    }

    #[test]
    fn rejects_invalid_cron_expressions() {
        assert!(CronSchedule::parse("* * *").is_err());
        assert!(CronSchedule::parse("60 * * * *").is_err());
        assert!(CronSchedule::parse("*/0 * * * *").is_err());
        assert!(CronSchedule::parse("0 9 * * funday").is_err());
    }
}
