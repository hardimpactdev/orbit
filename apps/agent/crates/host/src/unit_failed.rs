use serde::{Deserialize, Serialize};

use crate::{invalid, parse, strings, Failure, System};

const MAX_STDOUT: usize = 64 * 1024;
const MAX_UNITS: usize = 128;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    timeout_seconds: u32,
}

/// The failed unit names in the manager's listing order.
#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct FailedUnits {
    /// The full, unellipsized names of the failed units.
    pub units: Vec<String>,
}

/// List the units currently failed in the local system manager.
///
/// # Errors
///
/// Refuses invalid budgets and fails on timeout, command failure, malformed output or an oversized listing.
pub fn unit_failed_list(
    system: &impl System,
    input: &serde_json::Value,
) -> Result<FailedUnits, Failure> {
    let Input { timeout_seconds } = parse(input)?;
    if !(1..=10).contains(&timeout_seconds) {
        return Err(invalid("timeout_seconds: 1 to 10"));
    }
    let argv = strings(&[
        "/usr/bin/systemctl",
        "--system",
        "list-units",
        "--state=failed",
        "--plain",
        "--full",
        "--no-legend",
        "--no-pager",
    ]);
    let failed = || {
        Failure::new(
            "systemd.unit_failed_list_failed",
            "cannot read a complete failed-unit listing",
        )
    };
    let exit = system
        .unit_bus()
        .systemctl(&argv, std::time::Duration::from_secs(u64::from(timeout_seconds)))
        .map_err(|_| failed())?;
    if crate::systemd_bus::unreachable(&exit) {
        return Err(Failure::new("systemd.unit_failed_list_failed", crate::systemd_bus::UNREACHABLE));
    }
    if exit.code != Some(0) || exit.stdout.len() > MAX_STDOUT {
        return Err(failed());
    }
    parse_list(&exit.stdout).ok_or_else(failed)
}

fn parse_list(stdout: &[u8]) -> Option<FailedUnits> {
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
        if active != "failed"
            || units.len() == MAX_UNITS
            || name.len() > 255
            || !name.contains('.')
            || !name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b":_.@-\\".contains(&byte))
        {
            return None;
        }
        units.push(name.to_owned());
    }
    Some(FailedUnits { units })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_complete_names_in_manager_order() {
        let listing = b"fixture@two.service loaded failed failed description\n            device\\x2dname.device loaded failed failed something else\n";
        assert_eq!(
            parse_list(listing).unwrap().units,
            ["fixture@two.service", "device\\x2dname.device"]
        );
        assert_eq!(parse_list(b"\n").unwrap().units.len(), 0);
    }

    #[test]
    fn refuses_incomplete_malformed_and_oversized_listings() {
        assert!(parse_list(b"fixture.service loaded failed").is_none());
        assert!(parse_list(b"fixture.service loaded active running").is_none());
        assert!(parse_list(
            b"fixture.service loaded failed failed\n"
                .repeat(MAX_UNITS + 1)
                .as_slice()
        )
        .is_none());
    }
}
