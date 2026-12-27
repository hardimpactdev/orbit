//! The `bus` playbook: moves the fleet's message bus (`orbit-bus`) to another managed Linux node.
//!
//! The bus keeps nothing, so nothing is copied:
//! 1. `role.add bus` on the target starts a second bus there. It lets in only the Hub.
//! 2. The Hub dials it, which proves that it runs and that the fleet's network reaches it.
//! 3. The cutover makes the target the one `active` holder. That row is where the Hub looks for the bus.
//! 4. The Hub leaves the source's bus for the target's and gives it the list of who may connect. The nodes and people's
//!    apps see the Hub go, ask it over HTTP where the bus is, and follow. Nothing restarts, on a Mac neither.
//! 5. `role.remove bus` on the source, sent over the target's bus, stops the old server.
//!
//! An order that runs meanwhile goes on at its node, and the Hub calls it again over the new bus. A failure before the
//! cutover stops the target's server and leaves the source as it was. One after it leaves the target in charge, and the same
//! request goes on from step 4 ([`Playbook::continues`]).
//!
//! `node:role:add` and `node:role:remove` refuse the role ([`orbit_proto::IMMUTABLE_ROLES`]): the fleet always has one bus.

use std::net::IpAddr;
use std::time::Duration;

use chrono::{DateTime, Utc};
use futures::future::BoxFuture;
use orbit_hub_core::{bus_link, bus_role};
use orbit_proto::BUS_ROLE;
use serde_json::{Map, Value, json};
use tokio::time::timeout;

use super::{Admission, Movement, Playbook, REMOVED};
use crate::api::{ApiError, ApiResult};
use crate::db;
use crate::operations::{JobError, JobResult, load_step, record_step};

pub(super) struct Bus;

/// How long the target's bus may take to answer the Hub.
const REACHED: Duration = Duration::from_secs(30);
/// How long the Hub and both nodes may take to meet on the target's bus. The other nodes come in their own time.
const JOINED: Duration = Duration::from_secs(120);

impl Playbook for Bus {
    fn role(&self) -> &'static str {
        BUS_ROLE
    }

    fn continues(&self) -> bool {
        true
    }

    fn overrides_immutability(&self) -> bool {
        true
    }

    fn local_agentless_source(&self) -> bool {
        true
    }

    fn exclusive(&self) -> bool {
        true
    }

    fn admit<'a>(&'a self, a: Admission<'a>) -> BoxFuture<'a, ApiResult<Map<String, Value>>> {
        Box::pin(async move {
            address(a.target).map_err(|error| ApiError::validation("role", error))?;
            Ok(Map::from_iter([(
                "local_source".into(),
                json!(!a.source.agent),
            )]))
        })
    }

    fn verify<'a>(&'a self, m: &'a Movement) -> BoxFuture<'a, JobResult> {
        Box::pin(async move {
            let target = db::get_node(&m.to)
                .await
                .map_err(|error| error.to_string())?;
            let target = target.ok_or("the target was removed")?;
            reach(m, address(&target)?).await?;
            Ok(Value::Null)
        })
    }

    fn cutover<'a>(
        &'a self,
        m: &'a Movement,
        now: DateTime<Utc>,
    ) -> BoxFuture<'a, laravel::Result<()>> {
        Box::pin(db::set_role(&m.from, BUS_ROLE, "removing", now))
    }

    fn fence<'a>(&'a self, m: &'a Movement) -> BoxFuture<'a, Result<(), JobError>> {
        Box::pin(follow(m))
    }

    fn retire<'a>(&'a self, m: &'a Movement) -> BoxFuture<'a, JobResult> {
        Box::pin(async move {
            if !m.local_source {
                return m.retire_source().await;
            }
            if let Some(done) = load_step(REMOVED).await? {
                return Ok(done);
            }
            follow(m).await?;
            stop_local(m).await?;
            let out = json!({"role": BUS_ROLE, "stopped": true});
            db::transaction(async |_| {
                db::delete_role(&m.from, BUS_ROLE).await?;
                record_step(REMOVED, &out)
                    .await
                    .map_err(laravel::Error::msg)
            })
            .await
            .map_err(|error| error.to_string())?;
            Ok(out)
        })
    }
}

fn address(node: &db::Node) -> Result<IpAddr, String> {
    bus_role::address(&node.name, node.wireguard_ip.as_deref())
}

/// Dials the target's bus as the Hub and leaves again.
async fn reach(m: &Movement, address: IpAddr) -> Result<(), JobError> {
    #[cfg(test)]
    if m.state.bus.agent().is_some() {
        return Ok(());
    }
    let endpoint = orbit_bus_proto::Endpoint {
        host: address.to_string(),
        port: orbit_bus_proto::PORT,
    };
    let unreachable = |why: String| {
        JobError::coded(
            "bus.target_unreachable",
            format!("The Hub does not reach the message bus at {}: {why}", m.to),
        )
    };
    let client = bus_link::connect(&m.state, endpoint, Utc::now())
        .await
        .map_err(|error| unreachable(format!("{error:#}")))?;
    let reached = timeout(REACHED, client.connected()).await;
    let last = client.status().borrow().last_error.clone();
    client.close().await;
    reached
        .map(|_| ())
        .map_err(|_| unreachable(last.map_or_else(|| "no answer".into(), |e| e.to_string())))
}

/// Leaves the source's bus for the one the records name now, and waits until both nodes are there.
async fn follow(m: &Movement) -> Result<(), JobError> {
    m.state.bus_moved.send_replace(());
    let mut changes = m.state.presence.changes();
    let nodes: Vec<&str> = [&m.to, &m.from]
        .into_iter()
        .filter(|node| **node != m.from || !m.local_source)
        .map(String::as_str)
        .collect();
    let joined = async {
        loop {
            changes.borrow_and_update();
            // The source may stop only while these nodes are on the target's bus. That they still count as online, from
            // the source's or for the time a node has to come back, says nothing.
            if bus_link::met(&m.state, &nodes).await {
                return;
            }
            // A new connection need not change who is online.
            let _ = timeout(Duration::from_secs(1), changes.changed()).await;
        }
    };
    timeout(JOINED, joined).await.map_err(|_| {
        JobError::coded(
            "bus.not_followed",
            format!(
                "The message bus runs at {}, but {} did not both connect to it within {}s. Send the request again to go on.",
                m.to,
                nodes.join(" and "),
                JOINED.as_secs()
            ),
        )
    })
}

/// What stops the bus beside the Hub and keeps it from starting again. The Hub does not run as root: its host allows its user
/// exactly this command (`dev/fanout/orbit-runtime-refresh`), and none for another unit.
fn stop_command(unit: &str) -> [&str; 4] {
    ["/usr/bin/systemctl", "disable", "--now", unit]
}

/// Stops the bus that ran beside a Hub whose own node has no agent.
async fn stop_local(m: &Movement) -> Result<(), JobError> {
    #[cfg(test)]
    if m.state.bus.agent().is_some() {
        return Ok(());
    }
    let unit = format!("{}-bus.service", m.state.name_prefix);
    let failed = |why: String| {
        JobError::coded(
            "bus.source_not_stopped",
            format!("{unit} on the Hub's host still runs: {why}"),
        )
    };
    let out = tokio::process::Command::new("sudo")
        .arg("-n")
        .args(stop_command(&unit))
        .output()
        .await
        .map_err(|error| failed(error.to_string()))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(failed(
            String::from_utf8_lossy(&out.stderr).trim().to_owned(),
        ))
    }
}

#[cfg(test)]
#[path = "bus_tests.rs"]
mod tests;
