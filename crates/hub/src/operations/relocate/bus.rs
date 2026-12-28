//! The `bus` playbook: moves the fleet's message bus (`orbit-bus`) to another managed Linux node.
//!
//! The bus keeps nothing, so nothing is copied:
//! 1. `role.add bus` on the target starts a second bus there. It answers only once the server listens on its port, with a
//!    certificate for the target's own address.
//! 2. The cutover moves the role's one row to the target ([`Playbook::moves_row`]): SQLite keeps `bus` on one node
//!    (`node_roles_single_bus`), so there is never a second holder, not even a `pending` one.
//! 3. `role.remove bus` on the source stops the old server. When the source is the Hub's own node and has no Orbit Agent, the
//!    Hub stops and disables the unit itself ([`stop_command`]).
//!
//! A failure before the cutover stops the target's server and leaves the source as it was. One after it leaves the target in
//! charge, and the same request goes on from step 3 ([`Playbook::continues`]).

use futures::future::BoxFuture;
use orbit_hub_core::bus_role;
use orbit_proto::{BUS_ROLE, action, server_binary::Server};
use serde_json::{Map, Value, json};

use super::{Admission, Movement, Playbook, REMOVED};
use crate::api::{ApiError, ApiResult};
use crate::operations::{
    JobError, JobResult, load_step, record_step, require_online, role_remove_params, send_step,
};

pub(super) struct Bus;

impl Playbook for Bus {
    fn role(&self) -> &'static str {
        BUS_ROLE
    }

    fn continues(&self) -> bool {
        true
    }

    fn moves_row(&self) -> bool {
        true
    }

    fn local_agentless_source(&self) -> bool {
        true
    }

    fn admit<'a>(&'a self, a: Admission<'a>) -> BoxFuture<'a, ApiResult<Map<String, Value>>> {
        Box::pin(admit(a))
    }

    fn retire<'a>(&'a self, m: &'a Movement) -> BoxFuture<'a, JobResult> {
        Box::pin(retire(m))
    }
}

async fn admit(a: Admission<'_>) -> ApiResult<Map<String, Value>> {
    let target = a.target;
    bus_role::address(&target.name, target.wireguard_ip.as_deref())
        .map_err(|error| ApiError::validation("role", error))?;
    // A continued relocation installs nothing: its target runs the bus.
    if !target.roles.iter().any(|held| held.role == BUS_ROLE) {
        if !a
            .state
            .node_states
            .known_roles(&target.name)
            .knows(BUS_ROLE)
        {
            return Err(ApiError::conflict(
                "bus.agent_unsupported",
                format!(
                    "The Orbit Agent on {} does not know the bus role yet; update it first.",
                    target.name
                ),
            ));
        }
        let pin = match a.state.hooks.server_pin {
            Some(pin) => pin(a.state, Server::Bus, &target.name).await,
            None => None,
        };
        if pin.is_none() {
            return Err(ApiError::conflict(
                "bus.pin_missing",
                "The Hub holds no verified orbit-bus build for the target.",
            ));
        }
    }
    Ok(Map::from_iter([(
        "local_source".into(),
        json!(!a.source.agent),
    )]))
}

/// Stops the source's bus. The role's row is at the target already, so the source has no status to keep: a failure leaves the
/// Operation `failed`, and the next request comes back here.
async fn retire(m: &Movement) -> JobResult {
    if let Some(done) = load_step(REMOVED).await? {
        return Ok(done);
    }
    let out = if m.local_source {
        stop_local(m).await?;
        json!({"role": BUS_ROLE, "stopped": true})
    } else {
        require_online(&m.state, &m.from).await?;
        let mut out = send_step(
            &m.state,
            &m.from,
            action::ROLE_REMOVE,
            "retire-source",
            role_remove_params(BUS_ROLE, false),
        )
        .await?;
        orbit_redact::redact_command_output(action::ROLE_REMOVE, &mut out);
        out
    };
    record_step(REMOVED, &out).await?;
    Ok(out)
}

/// What stops the bus beside the Hub and keeps it from starting again. The Hub does not run as root: its host allows its user
/// exactly this command, and none for another unit.
fn stop_command(unit: &str) -> [&str; 5] {
    ["-n", "/usr/bin/systemctl", "disable", "--now", unit]
}

/// Stops the bus that ran beside a Hub whose own node has no agent.
async fn stop_local(m: &Movement) -> Result<(), JobError> {
    let unit = format!("{}-bus.service", m.state.name_prefix);
    let failed = |why: String| {
        JobError::coded(
            "bus.source_not_stopped",
            format!("{unit} on the Hub's host still runs: {why}"),
        )
    };
    run_sudo(&m.state, &stop_command(&unit))
        .await
        .map_err(failed)
}

#[cfg(not(test))]
async fn run_sudo(_state: &crate::AppState, args: &[&str]) -> Result<(), String> {
    let out = tokio::process::Command::new("sudo")
        .args(args)
        .output()
        .await
        .map_err(|error| error.to_string())?;
    if out.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_owned())
    }
}

/// Tests run nothing on their host: each says what `sudo` answers and reads what it was given.
#[cfg(test)]
async fn run_sudo(state: &crate::AppState, args: &[&str]) -> Result<(), String> {
    tests::sudo(state, args)
}

#[cfg(test)]
#[path = "bus_tests.rs"]
mod tests;
