//! Numeric UTC calendars with the wildcard, range and day rules of Croner 9.1.0.

use jiff::{Timestamp, civil::Date, tz::TimeZone};

const DAY: i64 = 86_400;
const YEAR_LIMIT: i16 = 3000;
const DAYS_PER_GREGORIAN_CYCLE: usize = 146_097;

#[derive(Clone, Copy)]
struct Field {
    bits: u64,
    wildcard: bool,
}

impl Field {
    fn parse(text: &str, min: u8, max: u8, step_limit: u8) -> Option<Self> {
        let mut bits = 0;
        for member in text.split(',') {
            let (base, step) = match member.split_once('/') {
                Some((base, raw)) => {
                    let step = number(raw)?;
                    if step == 0 || step > step_limit || (base != "*" && !base.contains('-')) {
                        return None;
                    }
                    (base, step)
                }
                None => (member, 1),
            };
            let (first, last) = if base == "*" {
                (min, if max == 7 { 6 } else { max })
            } else if let Some((first, last)) = base.split_once('-') {
                (number(first)?, number(last)?)
            } else {
                let value = number(base)?;
                (value, value)
            };
            if first < min || last > max || first > last {
                return None;
            }
            for value in (first..=last).step_by(usize::from(step)) {
                let value = if max == 7 && value == 7 { 0 } else { value };
                bits |= 1_u64 << value;
            }
        }
        Some(Self {
            bits,
            wildcard: text == "*",
        })
    }

    fn includes(self, value: u8) -> bool {
        self.bits & (1_u64 << value) != 0
    }

    fn first(self, lower: u32) -> Option<i64> {
        let candidates = self.bits >> lower;
        (candidates != 0).then(|| i64::from(lower + candidates.trailing_zeros()))
    }

    fn last(self, upper: u32) -> Option<i64> {
        let candidates = self.bits & ((1_u64 << (upper + 1)) - 1);
        (candidates != 0).then(|| i64::from(63 - candidates.leading_zeros()))
    }
}

fn number(text: &str) -> Option<u8> {
    text.bytes()
        .all(|byte| byte.is_ascii_digit())
        .then(|| text.parse().ok())
        .flatten()
}

#[derive(Clone, Copy)]
pub(super) struct CronCalendar {
    second: Field,
    minute: Field,
    hour: Field,
    day: Field,
    month: Field,
    weekday: Field,
}

impl CronCalendar {
    /// Select only the qualified numeric subset. Five fields use second zero.
    pub(super) fn parse(text: &str) -> Option<Self> {
        let shorthand = text.trim().to_ascii_lowercase();
        let text = match shorthand.as_str() {
            "@yearly" | "@annually" => "0 0 1 1 *",
            "@monthly" => "0 0 1 * *",
            "@weekly" => "0 0 * * 0",
            "@daily" => "0 0 * * *",
            "@hourly" => "0 * * * *",
            _ => text,
        };
        let mut parts = text.split_whitespace();
        let first = parts.next()?;
        let (second, minute) = if parts.clone().count() == 5 {
            (first, parts.next()?)
        } else {
            ("0", first)
        };
        let calendar = Self {
            second: Field::parse(second, 0, 59, 60)?,
            minute: Field::parse(minute, 0, 59, 60)?,
            hour: Field::parse(parts.next()?, 0, 23, 24)?,
            day: Field::parse(parts.next()?, 1, 31, 31)?,
            month: Field::parse(parts.next()?, 1, 12, 12)?,
            weekday: Field::parse(parts.next()?, 0, 7, 7)?,
        };
        if parts.next().is_some() || !calendar.possible() {
            return None;
        }
        Some(calendar)
    }

    fn possible(self) -> bool {
        !self.weekday.wildcard
            || [31, 29, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31]
                .iter()
                .enumerate()
                .any(|(index, &days)| {
                    self.month.includes(index as u8 + 1)
                        && (1..=days).any(|day| self.day.includes(day))
                })
    }

    fn day_matches(self, date: Date) -> bool {
        let day = self.day.includes(date.day() as u8);
        let weekday = self
            .weekday
            .includes(date.weekday().to_sunday_zero_offset() as u8);
        self.month.includes(date.month() as u8)
            && if self.day.wildcard || self.weekday.wildcard {
                day && weekday
            } else {
                day || weekday
            }
    }

    pub(super) fn next_after(self, unix_second: i64) -> Option<i64> {
        let after = unix_second.checked_add(1)?;
        let mut date = TimeZone::UTC
            .to_datetime(Timestamp::from_second(after).ok()?)
            .date();
        let mut midnight = after.div_euclid(DAY) * DAY;
        let mut lower = after.rem_euclid(DAY);
        for _ in 0..=DAYS_PER_GREGORIAN_CYCLE {
            if date.year() >= YEAR_LIMIT {
                return None;
            }
            if self.day_matches(date)
                && let Some(time) = self.next_time(lower)
            {
                return Some(midnight + time);
            }
            date = date.tomorrow().ok()?;
            midnight += DAY;
            lower = 0;
        }
        None
    }

    pub(super) fn previous_at_or_before(self, unix_second: i64) -> Option<i64> {
        let mut date = TimeZone::UTC
            .to_datetime(Timestamp::from_second(unix_second).ok()?)
            .date();
        let mut midnight = unix_second.div_euclid(DAY) * DAY;
        if date.year() >= YEAR_LIMIT {
            return None;
        }
        let mut upper = unix_second.rem_euclid(DAY);
        for _ in 0..=DAYS_PER_GREGORIAN_CYCLE {
            if self.day_matches(date)
                && let Some(time) = self.previous_time(upper)
            {
                return Some(midnight + time);
            }
            date = date.yesterday().ok()?;
            midnight -= DAY;
            upper = DAY - 1;
        }
        None
    }

    fn matches_minute(self, minute: i64) -> bool {
        self.hour.includes((minute / 60) as u8) && self.minute.includes((minute % 60) as u8)
    }

    fn next_time(self, lower: i64) -> Option<i64> {
        let start = lower / 60;
        for minute in start..(DAY / 60) {
            let second_start = if minute == start {
                (lower % 60) as u32
            } else {
                0
            };
            if self.matches_minute(minute)
                && let Some(second) = self.second.first(second_start)
            {
                return Some(minute * 60 + second);
            }
        }
        None
    }

    fn previous_time(self, upper: i64) -> Option<i64> {
        let end = upper / 60;
        for minute in (0..=end).rev() {
            let second_end = if minute == end {
                (upper % 60) as u32
            } else {
                59
            };
            if self.matches_minute(minute)
                && let Some(second) = self.second.last(second_end)
            {
                return Some(minute * 60 + second);
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn utc(text: &str) -> i64 {
        text.parse::<Timestamp>().unwrap().as_second()
    }

    #[test]
    fn matches_pinned_next_slots_and_preceding_boundaries() {
        for (pattern, before, expected) in [
            ("@WEEKLY", "2026-03-08T00:00:00Z", "2026-03-15T00:00:00Z"),
            ("@annually", "2026-01-01T00:00:00Z", "2027-01-01T00:00:00Z"),
            (
                "0 12 13 * 1",
                "2026-03-09T12:00:00Z",
                "2026-03-13T12:00:00Z",
            ),
            (
                "0 12 */1 * 1",
                "2026-03-09T12:00:00Z",
                "2026-03-10T12:00:00Z",
            ),
            ("0 0 * * 7", "2026-03-08T00:00:00Z", "2026-03-15T00:00:00Z"),
            (
                "0 0 */2 2 *",
                "2026-02-01T00:00:00Z",
                "2026-02-03T00:00:00Z",
            ),
            (
                "5-10/2 0 0 * * *",
                "2026-03-09T00:00:07Z",
                "2026-03-09T00:00:09Z",
            ),
            ("0 0 29 2 *", "2024-02-29T00:00:00Z", "2028-02-29T00:00:00Z"),
            ("0 0 31 2 1", "2026-02-01T00:00:00Z", "2026-02-02T00:00:00Z"),
        ] {
            let calendar = CronCalendar::parse(pattern).unwrap();
            let expected = utc(expected);
            assert_eq!(
                calendar.next_after(utc(before)),
                Some(expected),
                "{pattern}"
            );
            assert_eq!(
                calendar.previous_at_or_before(expected),
                Some(expected),
                "{pattern}"
            );
            assert!(
                calendar.previous_at_or_before(expected - 1).unwrap() < expected,
                "{pattern}"
            );
        }
    }

    #[test]
    fn declines_impossible_days_or_unsupported_grammar() {
        for pattern in [
            "0 0 31 2 *",
            "0 0 0 * *",
            "* * * * MON",
            "* * * ? *",
            "0 0 L * *",
            "0 0 * * 0#2",
            "0 0 * * 1-0",
            "0 0 * * */8",
            "0 0 * * 1/2",
            "0 0 * 13 *",
            "60 * * * * *",
            "1, 0 * * *",
            "* * * * * * *",
        ] {
            assert!(CronCalendar::parse(pattern).is_none(), "{pattern}");
        }
    }

    #[test]
    fn bounds_outside_timestamp_and_croner_ranges() {
        let calendar = CronCalendar::parse("* * * * * *").unwrap();
        assert_eq!(calendar.next_after(i64::MAX), None);
        assert_eq!(calendar.previous_at_or_before(i64::MIN + 30_000), None);
        assert_eq!(calendar.next_after(utc("2999-12-31T23:59:59Z")), None);
    }
}
