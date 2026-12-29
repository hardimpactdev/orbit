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
//! A source that is on nothing but its own bus is the exception ([`stop_own_bus`]): it gets `role.remove` over the bus that it
//! stops, so no answer can come back there. The role moves for a trial once that bus itself said that it stops and stays away. A lost
//! network says nothing, so the Hub waits for it then. On the target's bus the source gets the same order again, and its journal
//! answers. That answer makes the move final. Without it the role goes back to the source, as its bus may run again, and the Hub
//! looks there: one node holds the role at any time, and the Hub follows it.

use std::time::Duration;

use chrono::Utc;
use futures::future::BoxFuture;
use orbit_hub_core::{bus_link, bus_role};
use orbit_proto::{ActionResult, BUS_ROLE, action, server_binary::Server};
use serde_json::{Map, Value, json};
use tokio::time::{Instant, timeout};

use super::{Admission, Movement, Playbook};
use crate::api::{ApiError, ApiResult};
use crate::db;
use crate::operations::{
    self, JobError, JobResult, cancel, install_role_step, load_step, record_step, require_online,
    role_remove_params, send_step, step_order_id,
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
/// Recorded with a number each time the source's bus said that it stops, and each time it was back after that.
const SHUT: &str = "bus.source_shut";
const BACK: &str = "bus.source_back";
/// How long the source has to come to the target's bus and answer there.
const TRIAL: Duration = Duration::from_secs(if cfg!(test) { 6 } else { 120 });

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

    /// The source stopped before the cutover. This reports it, or why it could not finish.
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

/// Stops the source's bus. A resumed job does it again only when the source did not confirm it before.
async fn stop_source(m: &Movement) -> Result<(), JobError> {
    if load_step(STOPPED).await?.is_some() {
        return Ok(());
    }
    if m.local_source {
        stop_local(m).await?;
        return stopped(m, &json!({"role": BUS_ROLE, "stopped": true})).await;
    }
    if operations::stops_its_own_bus(&m.state, &m.from, RETIRE).await? {
        record_step(STOPPING, &json!({})).await?;
        return stop_own_bus(m).await;
    }
    require_online(&m.state, &m.from).await?;
    record_step(STOPPING, &json!({})).await?;
    let params = role_remove_params(BUS_ROLE, false);
    let mut out = send_step(&m.state, &m.from, action::ROLE_REMOVE, RETIRE, params).await?;
    orbit_redact::redact_command_output(action::ROLE_REMOVE, &mut out);
    stopped(m, &out).await
}

/// Sends the source its one order to stop its bus, again if need be, over the bus that holds the role now. An error is no answer.
async fn tell_source(m: &Movement) -> Result<ActionResult, JobError> {
    let id = step_order_id(action::ROLE_REMOVE, RETIRE);
    let params = role_remove_params(BUS_ROLE, false);
    operations::send_order_receipt(&m.state, &m.from, action::ROLE_REMOVE, params, id).await
}

async fn note_stopped(m: &Movement, receipt: ActionResult) -> Result<(), JobError> {
    let mut out = receipt.into_result()?;
    orbit_redact::redact_command_output(action::ROLE_REMOVE, &mut out);
    stopped(m, &out).await
}

/// Stops the bus of a source that is on nothing else. Only the source's own answer ends it well. Whatever happens before that, the
/// role is where the Hub looks for the source, and it is the source's again when this fails.
async fn stop_own_bus(m: &Movement) -> Result<(), JobError> {
    let give_up = Instant::now() + operations::action_timeout(action::ROLE_REMOVE);
    loop {
        if holds_role(&m.from).await? {
            if let Some(receipt) = answered_before_it_went(m).await? {
                return note_stopped(m, receipt).await;
            }
            tracing::info!(node = %m.from, to = %m.to, "the source's message bus stopped; the role moves for a trial");
            move_role(&m.from, &m.to).await?;
        }
        match timeout(TRIAL, tell_source(m)).await {
            Ok(Ok(receipt)) if receipt.ok => return note_stopped(m, receipt).await,
            // It is on the target's bus now, whatever it says about its own. [`confirm_source`] reports it.
            Ok(Ok(_)) => return Ok(()),
            Ok(Err(error)) => {
                tracing::warn!(node = %m.from, %error, "the source does not confirm that its message bus stopped");
            }
            Err(_) => {
                tracing::warn!(node = %m.from, "the source did not come to the target's message bus; looking on its own");
            }
        }
        move_role(&m.to, &m.from).await?;
        if Instant::now() >= give_up {
            return Err(JobError::coded(
                "bus.source_unconfirmed",
                format_args!(
                    "{} did not confirm that its message bus stopped, so it keeps the role",
                    m.from
                ),
            ));
        }
    }
}

/// Waits on the source's own bus. The source's answer, or none once the bus said that it stops and stayed away. Without that word
/// from the bus it waits on, also while nobody is reached there, as the source's bus may run all along.
async fn answered_before_it_went(m: &Movement) -> Result<Option<ActionResult>, JobError> {
    let mut shut = m.state.bus_link.shut();
    let mut round = 0;
    while load_step(&format!("{BACK}.{round}")).await?.is_some() {
        round += 1;
    }
    let mut told = std::pin::pin!(tell_source(m));
    loop {
        let said = format!("{SHUT}.{round}");
        if load_step(&said).await?.is_none() {
            tokio::select! {
                biased;
                receipt = &mut told => return receipt.map(Some),
                changed = shut.changed() => changed.map_err(|_| "the Hub stops")?,
            }
            record_step(&said, &json!({})).await?;
        }
        let away = tokio::select! {
            biased;
            receipt = &mut told => return receipt.map(Some),
            away = bus_link::stays_away(&m.state) => away,
        };
        if away {
            return Ok(None);
        }
        record_step(&format!("{BACK}.{round}"), &json!({})).await?;
        round += 1;
    }
}

async fn holds_role(node: &str) -> Result<bool, JobError> {
    let role = db::get_role(node, BUS_ROLE).await;
    Ok(role.map_err(operations::db_err)?.is_some())
}

/// Moves the role's one row. The Hub and the nodes follow it to the bus there.
async fn move_role(from: &str, to: &str) -> Result<(), JobError> {
    let moved = db::transaction(async |_| {
        db::delete_role(from, BUS_ROLE).await?;
        db::set_role(to, BUS_ROLE, "active", Utc::now()).await
    });
    Ok(moved.await.map_err(operations::db_err)?)
}

/// Gets the source's answer again, which said over the target's bus that it could not finish. The target holds the role by now.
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
    if !holds_role(&m.from).await? {
        move_role(&m.to, &m.from).await?;
    }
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
