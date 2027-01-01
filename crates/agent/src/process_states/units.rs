//! What systemd says of the Process units of one place, the machine or an Instance, in one answer.

use std::collections::BTreeMap;

use chrono::DateTime;
use orbit_proto::process_states::{Observed, State};

use super::Seen;
use crate::executor::processes::{UNITS, process_of};

/// Says which units of Processes are enabled, and then what systemd has of every one. A unit that is disabled is one that Orbit
/// stopped. systemd itself may still say otherwise, as Orbit disables units in Instances without a reload.
const SCRIPT: &str = r#"cd "$1" 2>/dev/null || exit 0
set -- "$2"-process-*.service
[ -e "$1" ] || exit 0
for unit; do [ -L "multi-user.target.wants/$unit" ] && echo "Enabled=$unit"; done
echo
exec systemctl show --timestamp=unix --property=Id,LoadState,ActiveState,SubState,NRestarts,ExecMainCode,ExecMainStatus,StateChangeTimestamp,ActiveEnterTimestamp -- "$@""#;

/// The command that [`read`] reads the output of.
pub fn command(prefix: &str) -> [String; 6] {
    ["sh", "-c", SCRIPT, "sh", UNITS, prefix].map(str::to_owned)
}

/// The Processes in `text`, which are in `instance` or on the machine itself. A guest wrote its text: what has another form is
/// left out.
pub fn read<'a>(
    prefix: &'a str,
    instance: Option<u64>,
    life: &'a str,
    text: &'a str,
) -> impl Iterator<Item = Seen> + 'a {
    // Without an enabled unit the first part is an empty line, and no part of its own.
    let enabled: Vec<&str> = text
        .lines()
        .filter_map(|line| line.strip_prefix("Enabled="))
        .collect();
    text.split("\n\n").filter_map(move |block| {
        let fields: BTreeMap<&str, &str> = block
            .lines()
            .filter_map(|line| line.split_once('='))
            .collect();
        let field = |name: &str| fields.get(name).copied().unwrap_or_default();
        let unit = field("Id");
        let process = process_of(prefix, unit.strip_suffix(".service")?)?;
        if field("LoadState") != "loaded" {
            return None;
        }
        let state = state(
            field("ActiveState"),
            field("SubState"),
            enabled.contains(&unit),
        )?;
        let time = |name: &str| {
            let seconds = field(name).strip_prefix('@')?.parse().ok()?;
            DateTime::from_timestamp(seconds, 0)
        };
        let changed = time("StateChangeTimestamp");
        let status = field("ExecMainStatus").parse::<i32>().ok();
        Some(Seen {
            observed: Observed {
                process,
                instance,
                state,
                since: match state {
                    // A reload changes the state and ends no run.
                    State::Running => time("ActiveEnterTimestamp").or(changed),
                    _ => changed,
                },
                restarts: field("NRestarts").parse().ok()?,
                exit_code: match (state, field("ExecMainCode")) {
                    (State::Running | State::Starting, _) => None,
                    // `CLD_EXITED`, and `CLD_KILLED` and `CLD_DUMPED` with the signal.
                    (_, "1") => status,
                    (_, "2" | "3") => status.and_then(|signal| signal.checked_add(128)),
                    _ => None,
                },
                cpu_millis: None,
                memory_bytes: None,
            },
            life: life.to_owned(),
        })
    })
}

fn state(active: &str, sub: &str, enabled: bool) -> Option<State> {
    Some(match active {
        "active" | "reloading" | "refreshing" => State::Running,
        "activating" if sub.starts_with("auto-restart") => State::Restarting,
        "activating" => State::Starting,
        // Told to end: for good, or to start again.
        "deactivating" if enabled => State::Restarting,
        "failed" if enabled => State::Failed,
        "deactivating" | "failed" | "inactive" => State::Stopped,
        _ => return None,
    })
}
