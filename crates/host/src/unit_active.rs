//! Read-only listing of active systemd units matching bounded globs.
//!
//! Ported from Orbit's `apps/agent/crates/host/src/unit_active.rs` (`feat/gateway-rust-migration`).

use serde::{Deserialize, Serialize};

use crate::{invalid, parse, Failure, System};

const MAX_STDOUT: usize = 64 * 1024;
const MAX_UNITS: usize = 128;
const MAX_PATTERNS: usize = 8;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    patterns: Vec<String>,
    timeout_seconds: u32,
}

/// The active services that match the order's patterns, sorted by name.
#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct ActiveUnits {
    /// The full, unellipsized names of the active services.
    pub units: Vec<String>,
}

/// One service glob as `systemctl list-units` takes it: a name of letters, digits and `:_.@-`, at most one `*` per
/// position, ending in `.service`. No `?`, `[` or `\`, so a pattern never names an escaped or bracketed unit.
fn pattern(value: &str) -> bool {
    value.len() <= 96
        && value.ends_with(".service")
        && value.len() > ".service".len()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b":_.@-*".contains(&byte))
}

/// List the active services of the local system manager that match one to eight service globs.
///
/// # Errors
///
/// Refuses invalid patterns or budgets and fails on timeout, command failure, malformed output or an oversized listing.
pub fn unit_active_list(
    system: &impl System,
    input: &serde_json::Value,
) -> Result<ActiveUnits, Failure> {
    let Input {
        patterns,
        timeout_seconds,
    } = parse(input)?;
    if !(1..=10).contains(&timeout_seconds) {
        return Err(invalid("timeout_seconds: 1 to 10"));
    }
    if patterns.is_empty()
        || patterns.len() > MAX_PATTERNS
        || !patterns.iter().all(|value| pattern(value))
    {
        return Err(invalid("patterns: one to eight service globs"));
    }
    let mut argv: Vec<String> = [
        "/usr/bin/systemctl",
        "--system",
        "list-units",
        "--state=active",
        "--type=service",
        "--plain",
        "--full",
        "--no-legend",
        "--no-pager",
        "--",
    ]
    .iter()
    .map(|word| (*word).to_owned())
    .collect();
    argv.extend(patterns);
    let failed = || {
        Failure::new(
            "systemd.unit_active_list_failed",
            "cannot read a complete active-unit listing",
        )
    };
    let exit = system
        .exec(timeout_seconds, &argv, None)
        .map_err(|_| failed())?;
    if exit.code != Some(0) || exit.stdout.len() > MAX_STDOUT {
        return Err(failed());
    }
    parse_list(&exit.stdout).ok_or_else(failed)
}

fn parse_list(stdout: &[u8]) -> Option<ActiveUnits> {
    let mut units = Vec::new();
    for line in std::str::from_utf8(stdout).ok()?.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let mut columns = line.split_ascii_whitespace();
        let name = columns.next()?;
        columns.next()?; // LOAD
        let active = columns.next()?;
        columns.next()?; // SUB
        if active != "active"
            || units.len() == MAX_UNITS
            || name.len() > 255
            || !name.ends_with(".service")
            || !name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b":_.@-\\".contains(&byte))
        {
            return None;
        }
        units.push(name.to_owned());
    }
    units.sort();
    units.dedup();
    Some(ActiveUnits { units })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_complete_sorted_service_names() {
        let listing = b"postgresql@16-main.service loaded active running PostgreSQL\nmysql.service loaded active running MySQL\n";
        assert_eq!(
            parse_list(listing).expect("parse").units,
            ["mysql.service", "postgresql@16-main.service"]
        );
        assert_eq!(parse_list(b"\n").expect("empty").units.len(), 0);
    }

    #[test]
    fn refuses_incomplete_malformed_and_oversized_listings() {
        assert!(parse_list(b"mysql.service loaded active").is_none());
        assert!(parse_list(b"mysql.service loaded failed failed").is_none());
        assert!(parse_list(b"dev-sda.device loaded active plugged").is_none());
        assert!(parse_list(
            b"a.service loaded active running\n"
                .repeat(MAX_UNITS + 1)
                .as_slice()
        )
        .is_none());
    }

    #[test]
    fn takes_only_bounded_service_globs() {
        for good in [
            "postgresql*.service",
            "orbit-process-*.service",
            "clickhouse-server.service",
        ] {
            assert!(pattern(good), "{good}");
        }
        for bad in [
            "*.socket",
            "a?.service",
            "[ab].service",
            "a\\x2d.service",
            ".service",
            "--all.service x",
        ] {
            assert!(!pattern(bad), "{bad}");
        }
    }
}
