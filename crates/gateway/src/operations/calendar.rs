//! Pure systemd `OnCalendar` expression parser and next-fire evaluator (UTC).
//!
//! Used by the Gateway's schedule-wake loop to wake a sleeping production live release
//! when an enabled Schedule becomes due (ADR 0265).

use chrono::{DateTime, Datelike as _, NaiveDate, NaiveDateTime, NaiveTime, Timelike as _, Utc, Weekday};

/// A parsed systemd `OnCalendar` specification (evaluated in UTC).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Calendar {
    /// Allowed weekdays (`None` means any weekday).
    weekdays: Option<Vec<Weekday>>,
    years: Field,
    months: Field,
    days: Field,
    hours: Field,
    minutes: Field,
    seconds: Field,
}

/// Allowed values for one numeric calendar component.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Field {
    Any,
    Set(Vec<u32>),
}

impl Field {
    fn contains(&self, value: u32) -> bool {
        match self {
            Self::Any => true,
            Self::Set(values) => values.binary_search(&value).is_ok(),
        }
    }

    fn next_at_or_after(&self, value: u32) -> Option<u32> {
        match self {
            Self::Any => Some(value),
            Self::Set(values) => match values.binary_search(&value) {
                Ok(idx) | Err(idx) => values.get(idx).copied(),
            },
        }
    }

    fn first(&self, min: u32) -> Option<u32> {
        match self {
            Self::Any => Some(min),
            Self::Set(values) => values.first().copied(),
        }
    }
}

/// Parses a systemd `OnCalendar` expression (shortcuts, optional weekdays, date, time, optional `UTC`).
pub fn parse(spec: &str) -> Result<Calendar, String> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Err("empty calendar".into());
    }
    let normalized = match trimmed.to_ascii_lowercase().as_str() {
        "minutely" => "*-*-* *:*:00",
        "hourly" => "*-*-* *:00:00",
        "daily" => "*-*-* 00:00:00",
        "monthly" => "*-*-01 00:00:00",
        "weekly" => "Mon *-*-* 00:00:00",
        "yearly" | "annually" => "*-01-01 00:00:00",
        "quarterly" => "*-01,04,07,10-01 00:00:00",
        "semiannually" | "semi-annually" => "*-01,07-01 00:00:00",
        _ => trimmed,
    };

    let mut parts: Vec<&str> = normalized.split_whitespace().collect();
    if parts.last().is_some_and(|p| p.eq_ignore_ascii_case("utc")) {
        parts.pop();
    }
    if parts.is_empty() || parts.len() > 3 {
        return Err(format!("unsupported calendar syntax: {spec}"));
    }

    let mut weekdays = None;
    let mut date_part = None;
    let mut time_part = None;

    for part in parts {
        if part.contains(':') {
            if time_part.is_some() {
                return Err(format!("duplicate time part in calendar: {spec}"));
            }
            time_part = Some(part);
        } else if part.contains('-') {
            if date_part.is_some() {
                return Err(format!("duplicate date part in calendar: {spec}"));
            }
            date_part = Some(part);
        } else {
            if weekdays.is_some() {
                return Err(format!("unexpected token {part:?} in calendar: {spec}"));
            }
            weekdays = Some(parse_weekdays(part)?);
        }
    }

    if date_part.is_none() && time_part.is_none() && weekdays.is_none() {
        return Err(format!("empty calendar: {spec}"));
    }

    let (years, months, days) = match date_part {
        Some(d) => parse_date(d)?,
        None => (Field::Any, Field::Any, Field::Any),
    };
    let (hours, minutes, seconds) = match time_part {
        Some(t) => parse_time(t)?,
        None => (
            Field::Set(vec![0]),
            Field::Set(vec![0]),
            Field::Set(vec![0]),
        ),
    };

    Ok(Calendar {
        weekdays,
        years,
        months,
        days,
        hours,
        minutes,
        seconds,
    })
}

/// The earliest timestamp strictly after `after` matching `spec`, or `None` if `spec` cannot be parsed or has no match
/// within 8 years (covers leap years).
pub fn next_fire_after(spec: &str, after: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let cal = parse(spec).ok()?;
    cal.next_after(after)
}

/// Whether `spec` has a scheduled fire time strictly after `reference` and at or before `now`.
pub fn is_due(spec: &str, reference: DateTime<Utc>, now: DateTime<Utc>) -> bool {
    next_fire_after(spec, reference).is_some_and(|next| next <= now)
}

impl Calendar {
    pub fn next_after(&self, after: DateTime<Utc>) -> Option<DateTime<Utc>> {
        // Strict: advance to the next whole second after `after`.
        let start = DateTime::from_timestamp(after.timestamp() + 1, 0)?;
        let max_year = start.year() as u32 + 8;

        let mut year = start.year() as u32;
        let mut month = start.month();
        let mut day = start.day();
        let mut hour = start.hour();
        let mut minute = start.minute();
        let mut second = start.second();

        while year <= max_year {
            let Some(next_year) = self.years.next_at_or_after(year) else {
                return None;
            };
            if next_year > max_year {
                return None;
            }
            if next_year != year {
                year = next_year;
                month = self.months.first(1)?;
                day = self.days.first(1)?;
                hour = self.hours.first(0)?;
                minute = self.minutes.first(0)?;
                second = self.seconds.first(0)?;
                continue;
            }

            let Some(next_month) = self.months.next_at_or_after(month) else {
                year += 1;
                month = 1;
                day = 1;
                hour = 0;
                minute = 0;
                second = 0;
                continue;
            };
            if next_month > 12 {
                year += 1;
                month = 1;
                day = 1;
                hour = 0;
                minute = 0;
                second = 0;
                continue;
            }
            if next_month != month {
                month = next_month;
                day = self.days.first(1)?;
                hour = self.hours.first(0)?;
                minute = self.minutes.first(0)?;
                second = self.seconds.first(0)?;
                continue;
            }

            let dim = days_in_month(year as i32, month);
            let next_day = self.days.next_at_or_after(day).filter(|d| *d <= dim);
            let Some(next_day) = next_day else {
                month += 1;
                if month > 12 {
                    year += 1;
                    month = 1;
                }
                day = 1;
                hour = 0;
                minute = 0;
                second = 0;
                continue;
            };
            if next_day != day {
                day = next_day;
                hour = self.hours.first(0)?;
                minute = self.minutes.first(0)?;
                second = self.seconds.first(0)?;
                continue;
            }

            let date = NaiveDate::from_ymd_opt(year as i32, month, day)?;
            if let Some(allowed) = &self.weekdays
                && !allowed.contains(&date.weekday())
            {
                let next_date = date.succ_opt()?;
                year = next_date.year() as u32;
                month = next_date.month();
                day = next_date.day();
                hour = 0;
                minute = 0;
                second = 0;
                continue;
            }

            let next_hour = self.hours.next_at_or_after(hour).filter(|h| *h <= 23);
            let Some(next_hour) = next_hour else {
                let next_date = date.succ_opt()?;
                year = next_date.year() as u32;
                month = next_date.month();
                day = next_date.day();
                hour = 0;
                minute = 0;
                second = 0;
                continue;
            };
            if next_hour != hour {
                hour = next_hour;
                minute = self.minutes.first(0)?;
                second = self.seconds.first(0)?;
                continue;
            }

            let next_minute = self.minutes.next_at_or_after(minute).filter(|m| *m <= 59);
            let Some(next_minute) = next_minute else {
                hour += 1;
                if hour > 23 {
                    let next_date = date.succ_opt()?;
                    year = next_date.year() as u32;
                    month = next_date.month();
                    day = next_date.day();
                    hour = 0;
                }
                minute = 0;
                second = 0;
                continue;
            };
            if next_minute != minute {
                minute = next_minute;
                second = self.seconds.first(0)?;
                continue;
            }

            let next_second = self.seconds.next_at_or_after(second).filter(|s| *s <= 59);
            let Some(next_second) = next_second else {
                minute += 1;
                if minute > 59 {
                    hour += 1;
                    minute = 0;
                    if hour > 23 {
                        let next_date = date.succ_opt()?;
                        year = next_date.year() as u32;
                        month = next_date.month();
                        day = next_date.day();
                        hour = 0;
                    }
                }
                second = 0;
                continue;
            };

            if self.years.contains(year)
                && self.months.contains(month)
                && self.days.contains(day)
                && self.hours.contains(hour)
                && self.minutes.contains(minute)
                && self.seconds.contains(next_second)
            {
                let time = NaiveTime::from_hms_opt(hour, minute, next_second)?;
                return Some(DateTime::from_naive_utc_and_offset(
                    NaiveDateTime::new(date, time),
                    Utc,
                ));
            }
            second = next_second + 1;
        }
        None
    }
}

fn days_in_month(year: i32, month: u32) -> u32 {
    let (next_year, next_month) = if month == 12 {
        (year + 1, 1)
    } else {
        (year, month + 1)
    };
    NaiveDate::from_ymd_opt(next_year, next_month, 1)
        .and_then(|d| d.pred_opt())
        .map_or(28, |d| d.day())
}

fn parse_date(s: &str) -> Result<(Field, Field, Field), String> {
    let parts: Vec<&str> = s.split('-').collect();
    match parts.as_slice() {
        [y, m, d] => Ok((
            parse_field(y, 1970, 2999)?,
            parse_field(m, 1, 12)?,
            parse_field(d, 1, 31)?,
        )),
        [m, d] => Ok((
            Field::Any,
            parse_field(m, 1, 12)?,
            parse_field(d, 1, 31)?,
        )),
        _ => Err(format!("invalid date part: {s}")),
    }
}

fn parse_time(s: &str) -> Result<(Field, Field, Field), String> {
    let parts: Vec<&str> = s.split(':').collect();
    match parts.as_slice() {
        [h, m] => Ok((
            parse_field(h, 0, 23)?,
            parse_field(m, 0, 59)?,
            Field::Set(vec![0]),
        )),
        [h, m, sec] => Ok((
            parse_field(h, 0, 23)?,
            parse_field(m, 0, 59)?,
            parse_field(sec, 0, 59)?,
        )),
        _ => Err(format!("invalid time part: {s}")),
    }
}

fn parse_field(s: &str, min: u32, max: u32) -> Result<Field, String> {
    if s == "*" {
        return Ok(Field::Any);
    }
    let mut values = Vec::new();
    for item in s.split(',') {
        if item.is_empty() {
            return Err(format!("empty item in field: {s}"));
        }
        let (base, step) = match item.split_once('/') {
            Some((b, st)) => {
                let step: u32 = st
                    .parse()
                    .ok()
                    .filter(|n| *n > 0)
                    .ok_or_else(|| format!("invalid step in {s}"))?;
                (b, Some(step))
            }
            None => (item, None),
        };
        if base == "*" {
            let step = step.unwrap_or(1);
            if step == 1 {
                return Ok(Field::Any);
            }
            let mut v = min;
            while v <= max {
                values.push(v);
                v += step;
            }
        } else if let Some((start_s, end_s)) = base.split_once("..") {
            let start = parse_num(start_s, min, max)?;
            let end = parse_num(end_s, min, max)?;
            if start > end {
                return Err(format!("inverted range in {s}"));
            }
            let step = step.unwrap_or(1);
            let mut v = start;
            while v <= end {
                values.push(v);
                v += step;
            }
        } else {
            let start = parse_num(base, min, max)?;
            match step {
                Some(step) => {
                    let mut v = start;
                    while v <= max {
                        values.push(v);
                        v += step;
                    }
                }
                None => values.push(start),
            }
        }
    }
    values.sort_unstable();
    values.dedup();
    if values.is_empty() {
        return Err(format!("empty field: {s}"));
    }
    Ok(Field::Set(values))
}

fn parse_num(s: &str, min: u32, max: u32) -> Result<u32, String> {
    // Strip optional fractional seconds (e.g., `00.0`).
    let int_part = s.split('.').next().unwrap_or(s);
    let n: u32 = int_part
        .parse()
        .map_err(|_| format!("invalid number {s:?}"))?;
    if n < min || n > max {
        return Err(format!("number {n} out of range {min}..={max}"));
    }
    Ok(n)
}

fn parse_weekdays(s: &str) -> Result<Vec<Weekday>, String> {
    let mut out = Vec::new();
    for item in s.split(',') {
        if let Some((a, b)) = item.split_once("..") {
            let start = parse_weekday(a)?;
            let end = parse_weekday(b)?;
            let mut cur = start;
            loop {
                out.push(cur);
                if cur == end {
                    break;
                }
                cur = cur.succ();
            }
        } else {
            out.push(parse_weekday(item)?);
        }
    }
    if out.is_empty() {
        return Err(format!("empty weekday list: {s}"));
    }
    Ok(out)
}

fn parse_weekday(s: &str) -> Result<Weekday, String> {
    match s.to_ascii_lowercase().as_str() {
        "mon" | "monday" => Ok(Weekday::Mon),
        "tue" | "tuesday" => Ok(Weekday::Tue),
        "wed" | "wednesday" => Ok(Weekday::Wed),
        "thu" | "thursday" => Ok(Weekday::Thu),
        "fri" | "friday" => Ok(Weekday::Fri),
        "sat" | "saturday" => Ok(Weekday::Sat),
        "sun" | "sunday" => Ok(Weekday::Sun),
        _ => Err(format!("unknown weekday {s:?}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn utc(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s)
            .expect("rfc3339")
            .with_timezone(&Utc)
    }

    #[test]
    fn shortcuts_compute_exact_next_fire() {
        let t = utc("2026-12-07T10:15:20Z"); // Monday
        assert_eq!(
            next_fire_after("minutely", t),
            Some(utc("2026-12-07T10:16:00Z"))
        );
        assert_eq!(
            next_fire_after("hourly", t),
            Some(utc("2026-12-07T11:00:00Z"))
        );
        assert_eq!(
            next_fire_after("daily", t),
            Some(utc("2026-12-08T00:00:00Z"))
        );
        assert_eq!(
            next_fire_after("weekly", t),
            Some(utc("2026-12-14T00:00:00Z"))
        );
        assert_eq!(
            next_fire_after("monthly", t),
            Some(utc("2027-01-01T00:00:00Z"))
        );
        assert_eq!(
            next_fire_after("yearly", t),
            Some(utc("2027-01-01T00:00:00Z"))
        );
    }

    #[test]
    fn steps_ranges_lists_and_weekdays_match_systemd_rules() {
        let t = utc("2026-12-07T10:12:00Z"); // Monday
        assert_eq!(
            next_fire_after("*:0/5", t),
            Some(utc("2026-12-07T10:15:00Z"))
        );
        assert_eq!(
            next_fire_after("*-*-* 02:30:00 UTC", t),
            Some(utc("2026-12-08T02:30:00Z"))
        );
        assert_eq!(
            next_fire_after("Tue..Thu *-*-* 09:00", t),
            Some(utc("2026-12-08T09:00:00Z"))
        );
        assert_eq!(
            next_fire_after("Sun *-*-* 12:00:00", t),
            Some(utc("2026-12-13T12:00:00Z"))
        );
        // Exact boundary: strictly after `after`.
        assert_eq!(
            next_fire_after("minutely", utc("2026-12-07T10:16:00Z")),
            Some(utc("2026-12-07T10:17:00Z"))
        );
    }

    #[test]
    fn is_due_reports_missed_fires_between_reference_and_now() {
        let slept_at = utc("2026-12-07T10:00:15Z");
        assert!(!is_due("minutely", slept_at, utc("2026-12-07T10:00:59Z")));
        assert!(is_due("minutely", slept_at, utc("2026-12-07T10:01:00Z")));
        assert!(is_due("minutely", slept_at, utc("2026-12-07T10:01:05Z")));
        assert!(!is_due("daily", slept_at, utc("2026-12-07T23:59:59Z")));
        assert!(is_due("daily", slept_at, utc("2026-12-08T00:00:00Z")));
    }

    #[test]
    fn invalid_specs_return_none() {
        assert!(next_fire_after("", utc("2026-12-07T10:00:00Z")).is_none());
        assert!(next_fire_after("*/5 * * * *", utc("2026-12-07T10:00:00Z")).is_none());
        assert!(next_fire_after("*-*-* 25:00:00", utc("2026-12-07T10:00:00Z")).is_none());
    }
}
