//! `instance.transfer`: moves a development Instance's container to another app-dev node (Orbit's `instance:transfer`
//! chart, with Swamp replaced by NATS; ported from `gw:families/instance/transfer.rs`'s step order).
//!
//! 1. `instance.transfer_export` on the source: the container stops and its export goes into the transfer bucket.
//! 2. `instance.transfer_import` on the destination: the export becomes a started container there.
//! 3. `instance.wake` on the destination: waits until the Instance serves.
//! 4. The records move (Instance, Processes, Routes); `route.caddy_converge` on the destination, then on the source.
//! 5. `instance.destroy` on the source.
//!
//! A failure in steps 1 to 4 moves the records back, renders both nodes' Routes again, deletes the destination's
//! container when the import made one, and runs `instance.transfer_restore` on the source, which starts the container
//! again; then the Gateway waits until it serves. Every step's input comes from the Operation, so a Gateway restart runs
//! the job again and the agent's journal answers the steps that already ran.

use chrono::Utc;
use orbit_proto::action;
use serde_json::{Value, json};

use super::{JobResult, db_err, power, require_online, send_action};
use crate::{
    AppState,
    db::instances::{self as idb, Instance},
};

pub const TRANSFER: &str = "instance.transfer";

/// Where the transfer moves the Instance from and to, as its Operation records it.
#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
    pub instance_id: i64,
    pub source: String,
    pub destination: String,
    /// The transfer bucket's object name: the Operation id.
    pub transfer: String,
    /// The container and address on the source, to record again after a failure.
    pub container: String,
    pub address: String,
    /// The Instance's Conn Server port on the source, and the one reserved on the destination; none for an Instance
    /// without a Conn Server.
    pub conn_from: Option<u16>,
    pub conn_to: Option<u16>,
}

impl Plan {
    /// The Operation input: the plan without secrets.
    pub fn input(&self) -> Value {
        json!({
            "instance_id": self.instance_id, "source": self.source, "destination": self.destination,
            "transfer": self.transfer, "container": self.container, "address": self.address,
            "conn_from": self.conn_from, "conn_to": self.conn_to,
        })
    }

    pub fn from_input(input: &Value) -> Option<Self> {
        let s = |k: &str| input[k].as_str().map(str::to_owned);
        Some(Self {
            instance_id: input["instance_id"].as_i64()?,
            source: s("source")?,
            destination: s("destination")?,
            transfer: s("transfer")?,
            container: s("container")?,
            address: s("address")?,
            conn_from: port(&input["conn_from"])?,
            conn_to: port(&input["conn_to"])?,
        })
    }
}

/// An optional port: absent or null is none; anything else must be a port.
fn port(v: &Value) -> Option<Option<u16>> {
    match v {
        Value::Null => Some(None),
        v => v.as_u64().and_then(|p| u16::try_from(p).ok()).map(Some),
    }
}

async fn load(id: i64) -> Result<Instance, String> {
    idb::get(id)
        .await
        .map_err(db_err)?
        .ok_or_else(|| format!("instance {id} was removed"))
}

/// What the move reached before it failed, so the rollback undoes only that.
#[derive(Default)]
struct Reached {
    imported: bool,
    moved: bool,
}

pub async fn transfer(state: AppState, plan: Plan) -> JobResult {
    let mut reached = Reached::default();
    match steps(&state, &plan, &mut reached).await {
        Ok(out) => Ok(out),
        Err(e) => match roll_back(&state, &plan, &reached).await {
            Ok(()) => Err(e),
            Err(r) => Err(format!(
                "{e}; the rollback failed too, the Instance needs a person: {r}"
            )),
        },
    }
}

async fn steps(state: &AppState, plan: &Plan, reached: &mut Reached) -> JobResult {
    let i = load(plan.instance_id).await?;
    require_online(state, &plan.source).await?;
    require_online(state, &plan.destination).await?;
    let id = json!(plan.instance_id);
    let exported = send_action(
        state,
        &plan.source,
        action::INSTANCE_TRANSFER_EXPORT,
        json!({"instance_id": id, "transfer": plan.transfer}),
    )
    .await?;
    let mut import = json!({"instance_id": id, "transfer": plan.transfer,
        "sha256": exported["sha256"], "bytes": exported["bytes"]});
    if let Some(port) = plan.conn_to {
        import["conn"] = super::instances::conn_publication(&i, &plan.destination, port).await?;
    }
    let imported = send_action(
        state,
        &plan.destination,
        action::INSTANCE_TRANSFER_IMPORT,
        import,
    )
    .await?;
    reached.imported = true;
    let field = |k: &str| {
        imported[k]
            .as_str()
            .map(str::to_owned)
            .ok_or(format!("import: the answer has no {k}"))
    };
    let (container, address) = (field("container")?, field("address")?);
    // Ready: the imported container serves before any visit goes to it.
    send_action(
        state,
        &plan.destination,
        action::INSTANCE_WAKE,
        power::wake_params(&i, power::READY_SECONDS * 4).await?,
    )
    .await?;
    idb::move_to(
        plan.instance_id,
        &plan.destination,
        &container,
        &address,
        Utc::now(),
    )
    .await
    .map_err(db_err)?;
    reached.moved = true;
    if let Some(port) = plan.conn_to {
        let host = host(&plan.destination).await?;
        crate::db::conn::relocate(plan.instance_id, &plan.destination, &host, port, Utc::now())
            .await
            .map_err(|e| {
                format!(
                    "conn.port_unavailable: port {port} on {}: {e}",
                    plan.destination
                )
            })?;
    }
    crate::api::routes::converge(state, &plan.destination, &[], None)
        .await
        .map_err(|e| format!("route on {}: {e}", plan.destination))?;
    crate::api::routes::converge(state, &plan.source, &[], None)
        .await
        .map_err(|e| format!("route on {}: {e}", plan.source))?;
    let cleaned = send_action(
        state,
        &plan.source,
        action::INSTANCE_DESTROY,
        json!({"instance_id": id}),
    )
    .await
    .map_err(|e| {
        format!(
            "instance.transfer_cleanup_failed: the Instance runs on {}, but its old container on {} stays: {e}",
            plan.destination, plan.source
        )
    });
    // The Instance has moved: a failed cleanup no longer rolls it back.
    reached.imported = false;
    reached.moved = false;
    cleaned?;
    Ok(json!({
        "instance_id": plan.instance_id,
        "source": plan.source,
        "destination": plan.destination,
        "container": container,
        "address": address,
        "bytes": exported["bytes"],
    }))
}

async fn roll_back(state: &AppState, plan: &Plan, reached: &Reached) -> Result<(), String> {
    if reached.moved {
        idb::move_to(
            plan.instance_id,
            &plan.source,
            &plan.container,
            &plan.address,
            Utc::now(),
        )
        .await
        .map_err(db_err)?;
        if let Some(port) = plan.conn_from {
            let host = host(&plan.source).await?;
            crate::db::conn::relocate(plan.instance_id, &plan.source, &host, port, Utc::now())
                .await
                .map_err(db_err)?;
        }
        crate::api::routes::converge(state, &plan.destination, &[], None).await?;
        crate::api::routes::converge(state, &plan.source, &[], None).await?;
    }
    if reached.imported {
        send_action(
            state,
            &plan.destination,
            action::INSTANCE_DESTROY,
            json!({"instance_id": plan.instance_id}),
        )
        .await?;
    }
    send_action(
        state,
        &plan.source,
        action::INSTANCE_TRANSFER_RESTORE,
        json!({"instance_id": plan.instance_id, "transfer": plan.transfer}),
    )
    .await?;
    // Restore answers once the container has an address; the Instance is back once it serves again.
    let i = load(plan.instance_id).await?;
    send_action(
        state,
        &plan.source,
        action::INSTANCE_WAKE,
        power::wake_params(&i, power::READY_SECONDS * 4).await?,
    )
    .await?;
    Ok(())
}

async fn host(node: &str) -> Result<String, String> {
    Ok(crate::db::get_node(node)
        .await
        .map_err(db_err)?
        .ok_or_else(|| format!("node {node} was removed"))?
        .host)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_plan_round_trips_through_the_operation_input() {
        let plan = Plan {
            instance_id: 7,
            source: "a".into(),
            destination: "b".into(),
            transfer: "0b7c0d9e-1111-2222-3333-444455556666".into(),
            container: "orbit-instance-7".into(),
            address: "10.253.0.20".into(),
            conn_from: Some(3800),
            conn_to: Some(3801),
        };
        assert_eq!(Plan::from_input(&plan.input()), Some(plan.clone()));
        let without = Plan {
            conn_from: None,
            conn_to: None,
            ..plan.clone()
        };
        assert_eq!(Plan::from_input(&without.input()), Some(without));
        let mut input = plan.input();
        input["destination"] = Value::Null;
        assert_eq!(Plan::from_input(&input), None);
    }
}
