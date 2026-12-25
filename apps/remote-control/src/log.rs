//! The service's log lines on stderr (`~/Library/Logs/orbit-remote-control.log` under launchd):
//! `<UTC time to the millisecond> pid=<pid> <message>`, the same prefix the helper's
//! `orbit-remote-control-helper.log` and Commander's `handover.log` use, so one lag or drop can be
//! lined up across all three.
//!
//! Never log tokens, keycodes, typed text or clipboard contents.

use std::time::{SystemTime, UNIX_EPOCH};

/// The commit the bundle was built from, as `build-app.sh` stamps it in `OrbitSourceCommit`.
/// `unknown` for a build outside `build-app.sh`, such as `cargo test`.
pub const SOURCE_COMMIT: &str = match option_env!("ORBIT_SOURCE_COMMIT") {
    Some(commit) => commit,
    None => "unknown",
};

/// Writes one line with the time and process prefix.
#[macro_export]
macro_rules! log {
    ($($arg:tt)*) => {
        $crate::log::write(format_args!($($arg)*))
    };
}

#[doc(hidden)]
pub fn write(message: std::fmt::Arguments<'_>) {
    eprintln!("{}", line(SystemTime::now(), std::process::id(), message));
}

/// The first line a serving process writes.
pub fn started() {
    write(format_args!(
        "orbit-remote-control: starting version={} commit={SOURCE_COMMIT}",
        env!("CARGO_PKG_VERSION")
    ));
}

fn line(now: SystemTime, pid: u32, message: std::fmt::Arguments<'_>) -> String {
    let since = now.duration_since(UNIX_EPOCH).unwrap_or_default();
    format!(
        "{} pid={pid} {message}",
        utc_millis(since.as_secs(), since.subsec_millis())
    )
}

/// `YYYY-MM-DDTHH:MM:SS.mmmZ` for a Unix time.
fn utc_millis(secs: u64, millis: u32) -> String {
    let days = i64::try_from(secs / 86_400).unwrap_or(i64::MAX);
    let rem = secs % 86_400;
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{millis:03}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

/// Howard Hinnant's days-to-civil for the proleptic Gregorian calendar.
const fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = yoe + era * 400 + if month <= 2 { 1 } else { 0 };
    (year, month, day)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn lines_carry_utc_milliseconds_and_the_pid() {
        let at = UNIX_EPOCH + Duration::from_millis(1_798_090_490_111);
        assert_eq!(
            line(at, 4242, format_args!("remote-control: viewer left")),
            "2026-12-24T05:34:50.111Z pid=4242 remote-control: viewer left"
        );
        assert_eq!(utc_millis(0, 7), "1970-01-01T00:00:00.007Z");
        // A leap day and the end of a year.
        assert_eq!(utc_millis(951_782_400, 0), "2000-02-29T00:00:00.000Z");
        assert_eq!(utc_millis(1_830_297_599, 999), "2027-12-31T23:59:59.999Z");
    }

    #[test]
    fn the_commit_is_stamped_or_unknown() {
        assert!(
            SOURCE_COMMIT == "unknown"
                || (SOURCE_COMMIT.len() == 40
                    && SOURCE_COMMIT.bytes().all(|b| b.is_ascii_hexdigit())),
            "{SOURCE_COMMIT}"
        );
    }
}
