//! Shared Schedule specification rules, and the calendars the Hub evaluates itself.
//!
//! systemd on the node decides whether a `command` calendar is valid, so [`check_spec`] refuses only what no systemd
//! accepts. [`OnCalendar`] is for the targets the Hub starts itself: a small part of the same syntax, always in UTC.

use chrono::{DateTime, Datelike, Days, NaiveTime, Timelike, Utc};

pub const MAX_TIMEOUT: i64 = 86_400;

pub const MAX_COMMAND_BYTES: usize = 4096;

/// A Schedule name: lowercase letters and digits in hyphen-joined parts, at most 63.
pub fn valid_name(n: &str) -> bool {
    n.len() <= 63
        && !n.is_empty()
        && n.split('-').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        })
}

/// A cron expression: five or more space-separated fields of cron characters. systemd takes none, and Orbit fires
/// Schedules only from systemd timers.
fn looks_like_cron(calendar: &str) -> bool {
    let fields: Vec<&str> = calendar.split_whitespace().collect();
    (5..=7).contains(&fields.len())
        && fields.iter().all(|f| {
            f.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"*/,-?#".contains(&b))
        })
}

/// Orbit's `ScheduleSpecificationValidator`, plus the refusal of cron expressions. Answers the code and message of the
/// first broken rule.
pub fn check_spec(
    name: &str,
    calendar: &str,
    command: &str,
    timeout_seconds: i64,
) -> Result<(), (&'static str, &'static str)> {
    if !valid_name(name) {
        return Err(("schedule.name_invalid", "The Schedule name is invalid."));
    }
    if calendar.is_empty()
        || calendar.len() > 255
        || !calendar.bytes().all(|b| (0x20..=0x7e).contains(&b))
    {
        return Err((
            "schedule.calendar_invalid",
            "The Schedule calendar is invalid.",
        ));
    }
    if looks_like_cron(calendar) {
        return Err((
            "schedule.calendar_invalid",
            "The Schedule calendar is a cron expression; use a systemd calendar such as minutely or *:0/5.",
        ));
    }
    if command.is_empty()
        || command.len() > MAX_COMMAND_BYTES
        || command.contains(['\0', '\r', '\n'])
    {
        return Err((
            "schedule.command_invalid",
            "The Schedule command is invalid.",
        ));
    }
    if !(1..=MAX_TIMEOUT).contains(&timeout_seconds) {
        return Err((
            "schedule.timeout_invalid",
            "The Schedule timeout is invalid.",
        ));
    }
    Ok(())
}

/// A rule of a calendar the Hub evaluates that a value breaks, as [`check_spec`] answers it.
const HUB_CALENDAR_INVALID: (&str, &str) = (
    "schedule.calendar_invalid",
    "The calendar must be minutely, hourly, daily, weekly, or [weekdays] [*-*-*] HH:MM[:SS] [UTC], where HH and MM may be *.",
);

/// A calendar the Hub evaluates itself, in UTC: `minutely`, `hourly`, `daily`, `weekly`, or systemd's
/// `[weekdays] [*-*-*] [HH:MM[:SS]] [UTC]`. Weekdays are names, `Mon..Fri` ranges and comma lists of both. The hour and
/// the minute may be `*`. Without a time it is midnight. Every expression it takes means the same to systemd on a host
/// in UTC; it refuses the rest, also what systemd would take.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OnCalendar {
    /// The days it runs, from Monday.
    weekdays: [bool; 7],
    /// `None` is every hour.
    hour: Option<u32>,
    /// `None` is every minute.
    minute: Option<u32>,
    second: u32,
}

impl std::str::FromStr for OnCalendar {
    type Err = (&'static str, &'static str);

    fn from_str(calendar: &str) -> Result<Self, Self::Err> {
        Self::parse(calendar).ok_or(HUB_CALENDAR_INVALID)
    }
}

impl OnCalendar {
    fn parse(calendar: &str) -> Option<Self> {
        let mut fields: Vec<&str> = calendar.split_ascii_whitespace().collect();
        if fields.last().is_some_and(|f| f.eq_ignore_ascii_case("UTC")) {
            fields.pop();
        }
        let every_day = |hour, minute| Self {
            weekdays: [true; 7],
            hour,
            minute,
            second: 0,
        };
        if let [word] = fields[..] {
            match word.to_ascii_lowercase().as_str() {
                "minutely" => return Some(every_day(None, None)),
                "hourly" => return Some(every_day(None, Some(0))),
                "daily" => return Some(every_day(Some(0), Some(0))),
                "weekly" => fields = vec!["Mon"],
                _ => {}
            }
        }
        let mut rest = &fields[..];
        let mut parsed = every_day(Some(0), Some(0));
        if let [first, tail @ ..] = rest
            && first.starts_with(|c: char| c.is_ascii_alphabetic())
        {
            parsed.weekdays = weekdays(first)?;
            rest = tail;
        }
        if let ["*-*-*", tail @ ..] = rest {
            rest = tail;
        }
        match rest {
            // A bare UTC, or nothing, names no time at all.
            [] if fields.is_empty() => None,
            [] => Some(parsed),
            [time] => {
                let mut parts = time.split(':');
                parsed.hour = any_or(parts.next()?, 23)?;
                parsed.minute = any_or(parts.next()?, 59)?;
                parsed.second = parts.next().map_or(Some(0), |s| number(s, 59))?;
                parts.next().is_none().then_some(parsed)
            }
            _ => None,
        }
    }

    /// The first run strictly after `after`; `None` only past the last date chrono holds.
    pub fn next_after(&self, after: DateTime<Utc>) -> Option<DateTime<Utc>> {
        // Runs are on whole seconds, so the earliest candidate is the next one.
        let from = after
            .with_nanosecond(0)?
            .checked_add_signed(chrono::TimeDelta::seconds(1))?;
        // Today may be past its last run, so the same weekday a week later counts too.
        (0..=7).find_map(|ahead| {
            let day = from.date_naive().checked_add_days(Days::new(ahead))?;
            if !self.weekdays[day.weekday().num_days_from_monday() as usize] {
                return None;
            }
            let earliest = if ahead == 0 {
                from.time()
            } else {
                NaiveTime::MIN
            };
            let time = self.times().find(|time| *time >= earliest)?;
            Some(day.and_time(time).and_utc())
        })
    }

    /// The times of a day it runs, in order.
    fn times(&self) -> impl Iterator<Item = NaiveTime> + '_ {
        let every = |field: Option<u32>, end| field.map_or(0..end, |at| at..at + 1);
        every(self.hour, 24).flat_map(move |hour| {
            every(self.minute, 60)
                .filter_map(move |minute| NaiveTime::from_hms_opt(hour, minute, self.second))
        })
    }
}

/// One or two digits, up to `max`.
fn number(text: &str, max: u32) -> Option<u32> {
    if !(1..=2).contains(&text.len()) || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.parse().ok().filter(|n| *n <= max)
}

/// `Some(None)` for `*`.
fn any_or(text: &str, max: u32) -> Option<Option<u32>> {
    if text == "*" {
        Some(None)
    } else {
        number(text, max).map(Some)
    }
}

/// `Mon`, `Monday`, `Mon..Fri`, or a comma list of them. As in systemd, a range does not go back over Sunday.
fn weekdays(list: &str) -> Option<[bool; 7]> {
    const NAMES: [&str; 7] = [
        "monday",
        "tuesday",
        "wednesday",
        "thursday",
        "friday",
        "saturday",
        "sunday",
    ];
    let day = |name: &str| {
        let name = name.to_ascii_lowercase();
        NAMES
            .iter()
            .position(|full| name == *full || name == full[..3])
    };
    let mut days = [false; 7];
    for part in list.split(',') {
        let (first, last) = part.split_once("..").unwrap_or((part, part));
        let (first, last) = (day(first)?, day(last)?);
        if first > last {
            return None;
        }
        days[first..=last].fill(true);
    }
    Some(days)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(text: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(text).unwrap().to_utc()
    }

    #[test]
    fn hub_calendars_give_the_exact_next_run_in_utc() {
        // 2026-12-27 is a Sunday; 2028 is a leap year.
        for (calendar, after, next) in [
            ("minutely", "2026-12-27T10:15:00Z", "2026-12-27T10:16:00Z"),
            ("minutely", "2026-12-27T10:15:59.9Z", "2026-12-27T10:16:00Z"),
            ("minutely", "2026-12-31T23:59:30Z", "2027-01-01T00:00:00Z"),
            (
                "*-*-* *:*:00",
                "2026-12-27T10:15:01Z",
                "2026-12-27T10:16:00Z",
            ),
            (
                "*-*-* *:*:30",
                "2026-12-27T10:15:01Z",
                "2026-12-27T10:15:30Z",
            ),
            ("hourly", "2026-12-27T10:00:00Z", "2026-12-27T11:00:00Z"),
            ("hourly", "2026-02-28T23:00:01Z", "2026-03-01T00:00:00Z"),
            (
                "*-*-* *:30:00",
                "2026-12-27T10:30:00Z",
                "2026-12-27T11:30:00Z",
            ),
            (
                "*-*-* 04:*:00",
                "2026-12-27T04:59:00Z",
                "2026-12-28T04:00:00Z",
            ),
            ("daily", "2026-12-27T00:00:00Z", "2026-12-28T00:00:00Z"),
            // An offset does not change the UTC day.
            ("daily", "2026-12-27T01:00:00+02:00", "2026-12-27T00:00:00Z"),
            ("Daily UTC", "2028-02-28T12:00:00Z", "2028-02-29T00:00:00Z"),
            ("daily", "2028-02-29T12:00:00Z", "2028-03-01T00:00:00Z"),
            ("daily", "2027-02-28T12:00:00Z", "2027-03-01T00:00:00Z"),
            ("weekly", "2026-12-27T23:59:59Z", "2026-12-28T00:00:00Z"),
            ("weekly", "2026-12-28T00:00:00Z", "2027-01-04T00:00:00Z"),
            (
                "*-*-* 04:05:06 UTC",
                "2026-12-31T04:05:05.5Z",
                "2026-12-31T04:05:06Z",
            ),
            (
                "*-*-* 04:05:06 UTC",
                "2026-12-31T04:05:06Z",
                "2027-01-01T04:05:06Z",
            ),
            (
                "Mon..Fri *-*-* 09:00:00 UTC",
                "2027-01-01T09:00:00Z",
                "2027-01-04T09:00:00Z",
            ),
            (
                "Tue *-*-* 06:00:00",
                "2028-02-23T00:00:00Z",
                "2028-02-29T06:00:00Z",
            ),
            (
                "sat,Sunday 9:30",
                "2026-12-26T09:30:00Z",
                "2026-12-27T09:30:00Z",
            ),
            ("Sun 10:00", "2026-12-27T10:00:00Z", "2027-01-03T10:00:00Z"),
            ("Wed", "2026-12-27T10:00:00Z", "2026-12-30T00:00:00Z"),
        ] {
            let parsed: OnCalendar = calendar.parse().unwrap();
            assert_eq!(
                parsed.next_after(at(after)),
                Some(at(next)),
                "{calendar} after {after}"
            );
        }
        let last: OnCalendar = "daily".parse().unwrap();
        assert_eq!(last.next_after(DateTime::<Utc>::MAX_UTC), None);
    }

    #[test]
    fn hub_calendars_refuse_cron_and_what_the_hub_does_not_evaluate() {
        for calendar in [
            "",
            "UTC",
            "* * * * *",
            "0 3 * * *",
            "monthly",
            "*:0/15",
            "*-*-01..07 04:00:00",
            "2027-01-01 00:00:00",
            "*-*-* 24:00:00",
            "*-*-* 10:60:00",
            "*-*-* 10:00:60",
            "*-*-* *:*:*",
            "*-*-* +1:00:00",
            "*-*-* 10",
            "*-*-* 10:00:00:00",
            "*-*-* 10:00:00 Europe/Amsterdam",
            "Mon.. 10:00",
            "Mon, 10:00",
            "Fri..Mon 10:00",
            "Noday 10:00",
            "10:00 Mon",
            "daily daily",
        ] {
            let refused = calendar.parse::<OnCalendar>().unwrap_err();
            assert_eq!(refused.0, "schedule.calendar_invalid", "{calendar}");
        }
    }

    #[test]
    fn command_calendars_stay_systemds_to_judge() {
        let check = |calendar| check_spec("scheduler", calendar, "true", 60);
        for calendar in [
            "minutely",
            "monthly",
            "*:0/15",
            "*:*:0/2",
            "*-*-* *:*:00",
            "*-*-01..07 04:00:00",
            "Mon..Fri *-*-* 09:00:00 Europe/Amsterdam",
            "2027-02-29 00:00:00",
        ] {
            assert_eq!(check(calendar), Ok(()), "{calendar}");
        }
        for calendar in ["* * * * *", "*/5 * * * *", "0 3 * * 1-5", ""] {
            assert_eq!(
                check(calendar).unwrap_err().0,
                "schedule.calendar_invalid",
                "{calendar}"
            );
        }
    }
}
