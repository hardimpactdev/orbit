//! Shared Schedule specification rules.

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

/// A cron expression: five or more space-separated fields of cron characters. systemd takes none, and Omega fires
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
