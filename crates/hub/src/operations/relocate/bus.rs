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
//! A relocation that fails before the cutover leaves the source as the one holder: it takes the bus off the target again, but only
//! once the source is known to run its own ([`restore_source`]). Otherwise the target keeps the role, as its bus is the one that
//! surely runs, and a new request for the same nodes goes on from there ([`confirm_source`]).
//!
//! A source that is on nothing but its own bus gets `role.remove` over the bus that it stops ([`stop_own_bus`]), so no answer can
//! come back there. It answers on the target's bus, from its journal, once the role is there and it came along. Until it does, the
//! role goes to and fro, and the Hub follows it: to the target once the source's bus said that it stops, or nobody was reached there
//! for a while, and back for a look whether it runs after all, as when only the network was gone. So one node holds the role at any
//! time, and neither a lost network nor a source that was cut off decides anything for good. When the time is up, the target keeps
//! the role: its bus is reached, and the source's was not in all that time.

use std::time::Duration;

use chrono::Utc;
use futures::future::BoxFuture;
use orbit_hub_core::firewall::paths;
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
/// And how long nobody is reached at a source whose bus did not say that it stops, before the Hub looks for it on the target's.
const TRIAL: Duration = Duration::from_secs(if cfg!(test) { 6 } else { 120 });
/// How long the Hub looks for the source on both.
const SEARCH: Duration = Duration::from_secs(if cfg!(test) { 14 } else { 30 * 60 });
/// Recorded when the source did not answer in that time. The target has the role then.
const UNCONFIRMED: &str = "bus.source_unconfirmed";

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

    /// The target has the role, and only the source's word is missing that its own bus stopped.
    fn continues(&self) -> bool {
        true
    }

    fn admit<'a>(&'a self, a: Admission<'a>) -> BoxFuture<'a, ApiResult<Map<String, Value>>> {
        Box::pin(admit(a))
    }

    fn open<'a>(
        &'a self,
        m: &'a Movement,
    ) -> BoxFuture<'a, Result<Option<paths::Admission>, JobError>> {
        Box::pin(async move {
            // The source's bus may be down by then, and a switch of either node could need it.
            if load_step(STOPPING).await?.is_some() {
                return Ok(None);
            }
            m.open_role(&[]).await
        })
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

    /// The source stopped before the cutover. This reports it, or why it could not finish. For a new request it asks the source.
    fn retire<'a>(&'a self, m: &'a Movement) -> BoxFuture<'a, JobResult> {
        Box::pin(async move {
            if let Some(done) = load_step(STOPPED).await? {
                return Ok(done);
            }
            if load_step(UNCONFIRMED).await?.is_some() {
                return Err(unconfirmed(m));
            }
            confirm_source(m).await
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

/// Stops the bus of a source that is on nothing else. Only the source's own answer ends it well. The role is always where the Hub
/// looks for the source.
async fn stop_own_bus(m: &Movement) -> Result<(), JobError> {
    let give_up = Instant::now() + SEARCH;
    let mut again = false;
    loop {
        if holds_role(&m.from).await? {
            if let Some(receipt) = answered_at_home(m, again).await? {
                return note_stopped(m, receipt).await;
            }
            tracing::info!(node = %m.from, to = %m.to, "nobody is at the source's message bus; the role moves for a trial");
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
                tracing::warn!(node = %m.from, "the source did not come to the target's message bus");
            }
        }
        if Instant::now() >= give_up {
            record_step(UNCONFIRMED, &json!({})).await?;
            return Ok(());
        }
        // Its bus may run after all, and nobody else can say so.
        move_role(&m.to, &m.from).await?;
        again = true;
    }
}

fn unconfirmed(m: &Movement) -> JobError {
    JobError::coded(
        UNCONFIRMED,
        format_args!(
            "{} has the message bus now, but {} did not confirm that its own stopped; send the request again once it is back",
            m.to, m.from
        ),
    )
}

/// Waits on the source's own bus. The source's answer, or none when it is time to look for the source on the target's: the bus said
/// that it stops and stayed away, or nobody was reached there for [`TRIAL`], as when it said so while no Hub listened. `again`: the
/// Hub was here before, so it only looks whether the bus is back.
async fn answered_at_home(m: &Movement, mut again: bool) -> Result<Option<ActionResult>, JobError> {
    let mut shut = m.state.bus_link.shut();
    let mut round = 0;
    while load_step(&format!("{BACK}.{round}")).await?.is_some() {
        round += 1;
    }
    let mut told = std::pin::pin!(tell_source(m));
    loop {
        let said = format!("{SHUT}.{round}");
        let mut stops = load_step(&said).await?.is_some();
        if !stops && !again {
            tokio::select! {
                biased;
                receipt = &mut told => return receipt.map(Some),
                changed = shut.changed() => changed.map_err(|_| "the Hub stops")?,
                () = bus_link::unreached(&m.state, TRIAL) => return Ok(None),
            }
            record_step(&said, &json!({})).await?;
            stops = true;
        }
        let away = tokio::select! {
            biased;
            receipt = &mut told => return receipt.map(Some),
            away = bus_link::stays_away(&m.state) => away,
        };
        if away {
            return Ok(None);
        }
        again = false;
        if stops {
            record_step(&format!("{BACK}.{round}"), &json!({})).await?;
            round += 1;
        }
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

/// Asks the source, which is where the role is by now, whether its own bus stopped. A new request asks about the order of the
/// relocation it continues first: what ran is answered from the source's journal, also when no answer to it ever arrived. An order
/// that the source could not carry out is over, so it gets one of its own then.
async fn confirm_source(m: &Movement) -> JobResult {
    let params = || role_remove_params(BUS_ROLE, false);
    let mut receipt = None;
    if load_step(super::CONTINUED).await?.is_some() {
        require_online(&m.state, &m.from).await?;
        let first = db::continued_role_relocation(&m.from, &m.to, BUS_ROLE, m.id).await;
        if let Some(first) = first.map_err(operations::db_err)? {
            let id = format!("{first}.role.remove.{RETIRE}");
            let sent = db::order_transports::pinned(&id, &m.from).await;
            if sent.map_err(operations::db_err)?.is_some() {
                let kind = action::ROLE_REMOVE;
                let answer = operations::send_order_receipt(&m.state, &m.from, kind, params(), id);
                receipt = Some(answer.await?).filter(|receipt| receipt.ok);
            }
        }
    }
    let mut out = match receipt {
        Some(receipt) => receipt.into_result()?,
        None => send_step(&m.state, &m.from, action::ROLE_REMOVE, RETIRE, params()).await?,
    };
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

/// Before the target's bus goes: a source that was told to stop runs its own again, whether it refused, stopped halfway or never
/// answered. Its install changes nothing on a source whose bus still runs as ordered.
///
/// # Errors
/// Nobody knows that it does. The target's bus may be the last one then, so it stays and gets the role.
async fn restore_source(m: &Movement) -> Result<(), JobError> {
    let restored = if m.local_source {
        // Its host lets the Hub stop the unit, not start it.
        load_step(STOPPED).await?.is_none()
    } else if load_step(STOPPING).await?.is_none() {
        true
    } else if !holds_role(&m.from).await?
        || operations::online(&m.state, &m.from).await? != Some(true)
    {
        false
    } else {
        match install_role_step(&m.state, &m.from, BUS_ROLE, "restore-source").await {
            Ok(_) => true,
            Err(error) => {
                tracing::error!(node = %m.from, %error, "the source's message bus is not back");
                false
            }
        }
    };
    if restored {
        return Ok(());
    }
    if holds_role(&m.from).await? {
        move_role(&m.from, &m.to).await?;
    }
    Err(JobError::coded(
        "bus.source_not_restored",
        format_args!(
            "nobody knows that the message bus on {} runs again, so {} keeps its own and the role",
            m.from, m.to
        ),
    ))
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
