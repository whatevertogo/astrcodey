//! Minimal, deterministic 5-field standard cron parser and next-fire calculator.
//!
//! Format: `minute hour day_of_month month day_of_week`
//! Supports `*`, `*/step`, `n`, `a-b`, `a-b/step`, and comma-separated lists.

use jiff::{Timestamp, civil::DateTime, tz::TimeZone};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CronSchedule {
    minutes: [bool; 60],
    hours: [bool; 24],
    days: [bool; 32],
    months: [bool; 13],
    weekdays: [bool; 7],
    day_is_wildcard: bool,
    weekday_is_wildcard: bool,
}

impl CronSchedule {
    pub(crate) fn parse(expr: &str) -> Result<Self, String> {
        let fields: Vec<&str> = expr.split_whitespace().collect();
        if fields.len() != 5 {
            return Err("cron expression must have exactly 5 fields: min hour dom mon dow".into());
        }
        let mut minutes = [false; 60];
        let mut hours = [false; 24];
        let mut days = [false; 32];
        let mut months = [false; 13];
        let mut weekdays = [false; 7];

        parse_field(fields[0], 0, 59, &mut minutes)?;
        parse_field(fields[1], 0, 23, &mut hours)?;
        parse_field(fields[2], 1, 31, &mut days)?;
        parse_field(fields[3], 1, 12, &mut months)?;
        parse_weekday_field(fields[4], &mut weekdays)?;

        Ok(Self {
            minutes,
            hours,
            days,
            months,
            weekdays,
            day_is_wildcard: fields[2] == "*",
            weekday_is_wildcard: fields[4] == "*",
        })
    }

    pub(crate) fn matches(&self, dt: DateTime) -> bool {
        let minute = dt.minute() as usize;
        let hour = dt.hour() as usize;
        let day = dt.day() as usize;
        let month = dt.month() as usize;
        let weekday = dt.weekday().to_sunday_zero_offset() as usize;

        if !self.minutes[minute] || !self.hours[hour] || !self.months[month] {
            return false;
        }
        let dom_match = self.days[day];
        let dow_match = self.weekdays[weekday];
        match (self.day_is_wildcard, self.weekday_is_wildcard) {
            (true, true) => true,
            (false, true) => dom_match,
            (true, false) => dow_match,
            (false, false) => dom_match || dow_match,
        }
    }

    /// Compute the next fire timestamp strictly after `after` in the local system timezone
    /// (searching up to 366 days ahead).
    pub(crate) fn next_fire_after(&self, after: Timestamp) -> Option<Timestamp> {
        let tz = TimeZone::system();
        let mut sec = after
            .as_second()
            .div_euclid(60)
            .checked_add(1)?
            .checked_mul(60)?;
        let deadline = sec.checked_add(366 * 24 * 3600)?;

        while sec <= deadline {
            let ts = Timestamp::from_second(sec).ok()?;
            let dt = tz.to_datetime(ts);
            let month = dt.month() as usize;
            let day = dt.day() as usize;
            let weekday = dt.weekday().to_sunday_zero_offset() as usize;
            let day_ok = match (self.day_is_wildcard, self.weekday_is_wildcard) {
                (true, true) => true,
                (false, true) => self.days[day],
                (true, false) => self.weekdays[weekday],
                (false, false) => self.days[day] || self.weekdays[weekday],
            };
            if !self.months[month] || !day_ok {
                let remaining_in_hour = (60 - i64::from(dt.minute())) * 60;
                sec = sec.checked_add(remaining_in_hour)?;
                continue;
            }
            if !self.hours[dt.hour() as usize] {
                let remaining_in_hour = (60 - i64::from(dt.minute())) * 60;
                sec = sec.checked_add(remaining_in_hour)?;
                continue;
            }
            if self.matches(dt) {
                return Some(ts);
            }
            sec = sec.checked_add(60)?;
        }
        None
    }
}

fn parse_field(raw: &str, min: usize, max: usize, slots: &mut [bool]) -> Result<(), String> {
    if raw.is_empty() {
        return Err("empty cron field".into());
    }
    for part in raw.split(',') {
        let (range_part, step) = match part.split_once('/') {
            Some((lhs, rhs)) => {
                let step: usize = rhs
                    .parse()
                    .map_err(|_| format!("invalid cron step `{rhs}`"))?;
                if step == 0 {
                    return Err("cron step must be >= 1".into());
                }
                (lhs, step)
            },
            None => (part, 1),
        };
        let (start, end) = if range_part == "*" {
            (min, max)
        } else if let Some((a, b)) = range_part.split_once('-') {
            let start = parse_num(a, min, max)?;
            let end = parse_num(b, min, max)?;
            if start > end {
                return Err(format!("invalid cron range `{range_part}`"));
            }
            (start, end)
        } else {
            let val = parse_num(range_part, min, max)?;
            if step == 1 { (val, val) } else { (val, max) }
        };
        let mut cur = start;
        while cur <= end {
            slots[cur] = true;
            cur = cur.saturating_add(step);
        }
    }
    Ok(())
}

fn parse_weekday_field(raw: &str, slots: &mut [bool; 7]) -> Result<(), String> {
    let mut temp = [false; 8];
    parse_field(raw, 0, 7, &mut temp)?;
    for (idx, flag) in temp.iter().enumerate() {
        if *flag {
            slots[idx % 7] = true;
        }
    }
    Ok(())
}

fn parse_num(raw: &str, min: usize, max: usize) -> Result<usize, String> {
    let value: usize = raw
        .parse()
        .map_err(|_| format!("invalid cron value `{raw}`"))?;
    if value < min || value > max {
        return Err(format!("cron value `{value}` out of range {min}..={max}"));
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_standard_cron_expressions_and_computes_next_fire() {
        let every_5m = CronSchedule::parse("*/5 * * * *").unwrap();
        let now = Timestamp::from_second(1_700_000_000).unwrap();
        let next = every_5m.next_fire_after(now).unwrap();
        assert!(next > now);
        assert_eq!(TimeZone::system().to_datetime(next).minute() % 5, 0);

        let sunday_7 = CronSchedule::parse("0 9 * * 7").unwrap();
        assert!(sunday_7.weekdays[0]);

        assert!(CronSchedule::parse("bad cron").is_err());
        assert!(CronSchedule::parse("60 * * * *").is_err());
        assert!(CronSchedule::parse("*/0 * * * *").is_err());
    }
}
