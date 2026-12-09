//! The one "restart, check, roll back" step of an upgrade. A Process is upgraded where its version lives: a Tool update
//! moves the Tool's binary or package under every Process that uses it, and a docker `process.update` moves the
//! container to a new image. Both then run [`verify`]: restart each Process, check it, and on a failure switch back to
//! what ran before and check again.
//!
//! The check of one Process ([`check`]): it is up within [`Timing::up_within`], still up [`Timing::settle`] later with
//! the same start (a unit's main process start and restart count, a container's start time), and then its own health
//! check, when it has one, passes within its timeout.
//!
//! Ported from Orbit's `swamp/ansible/operation-process-upgrade.yml` (ADR 0273, hardimpactdev/orbit `main`): its
//! `restart`, `verify` and `rollback` phases and `tasks/process-upgrade-verify.yml` (active, and still active with the
//! same `NRestarts` after the wait). The switch itself (a link, a package, a container) stays with its owner.

use std::time::Duration;

use super::unit::{Control, Files, Node, Programs, control};
pub use orbit_agent_tools::check::{
    Checked, Clock, Dependent, Failure, Revert, Run, Timing, Wait, check, verify,
};
pub use orbit_proto::{DEFAULT_HEALTH_SECONDS, HealthCheck};

fn health_within(check: &HealthCheck) -> Duration {
    Duration::from_secs(check.timeout_seconds.unwrap_or(DEFAULT_HEALTH_SECONDS))
}

/// Runs `command` with a time limit through `programs`: on the node, or in the container they reach.
pub fn run_health<P: Programs>(programs: &mut P, command: &[String]) -> Result<(), String> {
    let mut arguments = vec!["10", "--"];
    arguments.extend(command.iter().map(String::as_str));
    let out = programs.run("timeout", &arguments);
    if out.exit_code == 0 {
        Ok(())
    } else {
        Err(format!("exit {}", out.exit_code))
    }
}

/// A systemd Process: restarted with `process.restart`'s own control, read with `systemctl show`.
pub struct Unit<P, F> {
    pub node: Node<P, F>,
    pub process_id: u64,
    pub unit: String,
    pub health_check: Option<HealthCheck>,
}

impl<P: Programs, F: Files> Checked for Unit<P, F> {
    fn label(&self) -> String {
        self.unit.clone()
    }

    fn restart(&mut self) -> Result<(), String> {
        control(
            &mut self.node,
            Control::Restart,
            self.process_id,
            &self.unit,
        )
        .map_err(|e| e.to_string())
    }

    fn read(&mut self) -> Result<Run, String> {
        let out = self.node.programs.run(
            "systemctl",
            &[
                "show",
                "--property=ActiveState,NRestarts,ExecMainStartTimestampMonotonic",
                "--",
                &self.unit,
            ],
        );
        if out.exit_code != 0 {
            return Err(format!("systemctl show exited with {}", out.exit_code));
        }
        Ok(parse_show(&out.stdout))
    }

    fn health(&mut self) -> Option<Result<(), String>> {
        let command = self.health_check.as_ref()?.command.clone();
        Some(run_health(&mut self.node.programs, &command))
    }

    fn health_within(&self) -> Duration {
        self.health_check
            .as_ref()
            .map_or(Duration::ZERO, health_within)
    }
}

/// `ActiveState=active` is up; the restart count and the main process's start make the start.
fn parse_show(text: &str) -> Run {
    let field = |name: &str| {
        text.lines()
            .find_map(|l| l.strip_prefix(name)?.strip_prefix('='))
            .unwrap_or("")
            .trim()
            .to_owned()
    };
    Run {
        up: field("ActiveState") == "active",
        start: format!(
            "{}/{}",
            field("NRestarts"),
            field("ExecMainStartTimestampMonotonic")
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_unit_reads_its_state_and_start_from_systemctl_show() {
        let run =
            parse_show("ActiveState=active\nNRestarts=2\nExecMainStartTimestampMonotonic=123\n");
        assert_eq!(
            run,
            Run {
                up: true,
                start: "2/123".into()
            }
        );
        assert!(!parse_show("ActiveState=activating\n").up);
    }
}
