//! The `bus` playbook: moves the fleet's message bus (`orbit-bus`) to another managed Linux node.
//!
//! The bus keeps nothing, so nothing is copied:
//! 1. `role.add bus` on the target starts a second bus there. It answers only once the server listens on its port, with a
//!    certificate for the target's own address.
//! 2. `role.remove bus` on the source stops the old server, while the source still holds the role. When the source is the
//!    Hub's own node and has no Orbit Agent, the Hub stops and disables the unit itself ([`stop_command`]).
//! 3. Only then the cutover moves the role's one row to the target ([`Playbook::moves_row`]): SQLite keeps `bus` on one node
//!    (`node_roles_single_bus`), so there is never a second holder, not even a `pending` one.
//!
//! Everything that can fail comes before the cutover, so a failed relocation leaves the source as the one holder. It takes the
//! bus off the target again, and a source with an agent that was told to stop gets its bus back ([`restore_source`]). A new
//! request starts from the beginning.
//!
//! A source that is on nothing but its own bus is the exception: it gets `role.remove` over the bus that it stops, so no answer
//! can come back there. Once that bus is gone the role moves, the Hub and the source go to the target's bus, and the same order
//! sent again there is answered from the source's journal ([`confirm_source`]). Only then the relocation succeeds. If the source
//! does not confirm it, the target keeps the role, as its bus is the one that runs.

use futures::future::BoxFuture;
use orbit_hub_core::{bus_link, bus_role};
use orbit_proto::{BUS_ROLE, action, server_binary::Server};
use serde_json::{Map, Value, json};

use super::{Admission, Movement, Playbook};
use crate::api::{ApiError, ApiResult};
use crate::operations::{
    BusStop, JobError, JobResult, cancel, install_role_step, load_step, record_step,
    require_online, role_remove_params, send_step, stop_bus, went_over_bus,
};

pub(super) struct Bus;

/// Recorded once the target's bus listens. The target may have answered over the source's bus, which is gone when a resumed job
/// would ask again.
const INSTALLED: &str = "bus.target_installed";
/// Recorded before the source is told to stop: from then on its bus may be down.
const STOPPING: &str = "bus.source_stopping";
/// The step that tells the source to stop its bus.
const RETIRE: &str = "retire-source";
/// Recorded once the source confirmed that its bus is stopped.
const STOPPED: &str = "bus.source_stopped";

impl Playbook for Bus {
    fn role(&self) -> &'static str {
        BUS_ROLE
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

    fn install<'a>(&'a self, m: &'a Movement) -> BoxFuture<'a, JobResult> {
        Box::pin(async move {
            if let Some(done) = load_step(INSTALLED).await? {
                return Ok(done);
            }
            let done = m.add_role().await?;
            record_step(INSTALLED, &done).await?;
            Ok(done)
        })
    }

    /// The target listens already: its `role.add` answered. The source stops here, before it loses the role.
    fn verify<'a>(&'a self, m: &'a Movement) -> BoxFuture<'a, JobResult> {
        // A cancellation cannot leave the fleet between the two servers.
        Box::pin(cancel::settling(async move {
            stop_source(m).await?;
            Ok(Value::Null)
        }))
    }

    /// The source stopped before the cutover. This reports it, or asks the source for it when its answer had no way back.
    fn retire<'a>(&'a self, m: &'a Movement) -> BoxFuture<'a, JobResult> {
        Box::pin(async move {
            match load_step(STOPPED).await? {
                Some(done) => Ok(done),
                None => confirm_source(m).await,
            }
        })
    }

    fn rollback<'a>(&'a self, m: &'a Movement) -> BoxFuture<'a, Result<(), JobError>> {
        Box::pin(restore_source(m))
    }
}

async fn admit(a: Admission<'_>) -> ApiResult<Map<String, Value>> {
    let target = a.target;
    bus_role::address(&target.name, target.wireguard_ip.as_deref())
        .map_err(|error| ApiError::validation("role", error))?;
    let known = a.state.node_states.known_roles(&target.name);
    if !known.knows(BUS_ROLE) {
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
    Ok(Map::from_iter([(
        "local_source".into(),
        json!(!a.source.agent),
    )]))
}

/// Stops the source's bus. A resumed job does it again only when the source did not confirm it before. Without an answer, as the
/// bus went away under it, [`confirm_source`] gets it after the cutover.
async fn stop_source(m: &Movement) -> Result<(), JobError> {
    if load_step(STOPPED).await?.is_some() {
        return Ok(());
    }
    if m.local_source {
        stop_local(m).await?;
        return stopped(m, &json!({"role": BUS_ROLE, "stopped": true})).await;
    }
    // A source that got the order over its own bus is gone with that until the role moved.
    if !went_over_bus(&m.from, action::ROLE_REMOVE, RETIRE).await? {
        require_online(&m.state, &m.from).await?;
    }
    record_step(STOPPING, &json!({})).await?;
    let params = role_remove_params(BUS_ROLE, false);
    match stop_bus(&m.state, &m.from, RETIRE, params).await? {
        BusStop::Answered(mut out) => {
            orbit_redact::redact_command_output(action::ROLE_REMOVE, &mut out);
            stopped(m, &out).await
        }
        BusStop::Gone => {
            tracing::info!(node = %m.from, "the source's message bus is gone; the source confirms it on the target's");
            Ok(())
        }
    }
}

/// Gets the source's answer over the target's bus, which holds the role by now. The order is the one the source got before, so
/// nothing runs twice.
async fn confirm_source(m: &Movement) -> JobResult {
    let params = role_remove_params(BUS_ROLE, false);
    let mut out = send_step(&m.state, &m.from, action::ROLE_REMOVE, RETIRE, params).await?;
    orbit_redact::redact_command_output(action::ROLE_REMOVE, &mut out);
    stopped(m, &out).await?;
    Ok(out)
}

/// Notes that the source's bus stopped, as the source itself or its host said.
async fn stopped(m: &Movement, out: &Value) -> Result<(), JobError> {
    bus_link::stopped(&m.from)
        .await
        .map_err(|error| error.to_string())?;
    record_step(STOPPED, out).await?;
    Ok(())
}

/// Before the target's bus goes: a source that was told to stop runs its own again, whether it refused, stopped halfway or
/// never answered. Its install changes nothing on a source whose bus still runs as ordered. A source that cannot take it now
/// still holds the role, so its next converge installs it; the target is cleaned up either way.
async fn restore_source(m: &Movement) -> Result<(), JobError> {
    if load_step(STOPPING).await?.is_some()
        && let Err(err) = install_role_step(&m.state, &m.from, BUS_ROLE, "restore-source").await
    {
        tracing::error!(node = %m.from, %err, "the source's message bus is not back; converge the node");
    }
    if m.local_source && load_step(STOPPED).await?.is_some() {
        // Its host lets the Hub stop the unit, not start it.
        tracing::error!(node = %m.from, "the message bus beside the Hub is stopped; start its unit again");
    }
    Ok(())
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
