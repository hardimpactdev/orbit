//! `instance.transfer`: moves a development Instance's container to another app-dev node (Orbit's `instance:transfer`
//! chart, with Swamp replaced by NATS; ported from `gw:families/instance/transfer.rs`'s step order).
//!
//! 1. `instance.transfer_export` on the source: the container stops and its export goes into the source's out-bucket.
//!    The Gateway checks it, copies it into the destination's in-bucket and deletes the source's copy
//!    ([`crate::objects`]): no node reads another node's objects.
//! 2. `instance.transfer_import` on the destination: the export becomes a started container there.
//! 3. `instance.connection_environment` on the destination: re-renders `.env` and network access (ACL and `/etc/hosts`)
//!    for the destination node (`php:NativeInstanceTransferIntent.php:33-52`).
//! 4. `instance.wake` on the destination: waits until the Instance serves.
//! 5. The records move (Instance, stored `.env`, Processes, Routes); each Process unit rendered for another
//!    projection renders again on the destination; `route.caddy_converge` on the destination, then on the source.
//! 6. `instance.destroy` on the source.
//!
//! A failure in steps 1 to 5 moves the records back, renders both nodes' Routes again, deletes the destination's
//! container when the import made one, and runs `instance.transfer_restore` on the source, which wakes or starts the
//! container again through the node's power path; then the Gateway waits until it serves, renders stale Process units
//! again, and records the Instance `awake`. Every forward step, the rollback start, and every rollback step are
//! recorded in `operation_steps` with distinct step keys (`forward.*`, `rollback.*`) and distinct order steps, so a
//! Gateway restart mid-rollback always finishes the rollback and never replays the forward path.

use crate::operations::JobError;

use chrono::Utc;
use orbit_proto::action;
use serde_json::{Map, Value, json};

use super::{
    JobResult, attach, conn, current_operation, db_err, instances, load_step, power, record_step,
    require_online, send_step,
};
use crate::{
    AppState,
    db::{
        self, conn as cdb,
        instances::{self as idb, Instance},
    },
};

pub use orbit_gateway_core::operations::kinds::INSTANCE_TRANSFER as TRANSFER;

// Operation step keys recorded in `operation_steps`.
const STEP_EXPORT: &str = "forward.export";
const STEP_COPY: &str = "forward.copy";
const STEP_IMPORT: &str = "forward.import";
const STEP_ENVIRONMENT: &str = "forward.environment";
const STEP_WAKE: &str = "forward.wake";
const STEP_MOVE_INSTANCE: &str = "forward.move_instance";
const STEP_CONN_REVOCATIONS: &str = "forward.conn_revocations";
const STEP_CONVERGE_DEST: &str = "forward.converge.destination";
const STEP_CONVERGE_SOURCE: &str = "forward.converge.source";
const STEP_ROLLBACK_START: &str = "rollback.start";
const STEP_ROLLBACK_RECORDS: &str = "rollback.records";
const STEP_ROLLBACK_CONVERGE_DEST: &str = "rollback.converge.destination";
const STEP_ROLLBACK_CONVERGE_SOURCE: &str = "rollback.converge.source";
const STEP_ROLLBACK_DESTROY: &str = "rollback.destroy";
const STEP_ROLLBACK_RESTORE: &str = "rollback.restore";
const STEP_ROLLBACK_WAKE: &str = "rollback.wake";

/// Where the transfer moves the Instance from and to, as its Operation records it.
#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
    pub instance_id: i64,
    pub source: String,
    pub destination: String,
    /// The export's object name in the nodes' buckets: the Operation id.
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
    async fn lock_routes<'a>(
        &'a self,
        state: &'a AppState,
    ) -> Result<super::cluster_routes::RouteChanges<'a>, JobError> {
        let private = db::routes::for_instance(self.instance_id)
            .await
            .map_err(db_err)?
            .iter()
            .any(|route| route.publication == "private" && route.status == "active");
        let members = private.then_some([self.source.as_str(), self.destination.as_str()]);
        super::cluster_routes::RouteChanges::lock(state, members.into_iter().flatten()).await
    }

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

/// Why the forward path stopped: a failure before cutover triggers rollback, while a failure
/// cleaning up the old source container after cutover does not roll the Instance back.
enum StepError {
    Rollback(JobError),
    Cleanup(JobError),
}

impl From<String> for StepError {
    fn from(e: String) -> Self {
        Self::Rollback(e.into())
    }
}

impl From<JobError> for StepError {
    fn from(e: JobError) -> Self {
        Self::Rollback(e)
    }
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct Rollback {
    #[serde(flatten)]
    error: JobError,
    imported: bool,
    moved: bool,
}

pub async fn transfer(state: AppState, plan: Plan) -> JobResult {
    if let Some(rollback) = load_step(STEP_ROLLBACK_START).await? {
        let rollback = serde_json::from_value(rollback)
            .map_err(|e| format!("read the recorded transfer failure: {e}"))?;
        return finish_rollback(&state, &plan, rollback).await;
    }
    match steps(&state, &plan).await {
        Ok(out) => Ok(out),
        Err(StepError::Cleanup(e)) => Err(e),
        Err(StepError::Rollback(e)) => {
            let rollback = Rollback {
                error: e.map_message(|text| orbit_redact::redact_credentials(&text)),
                imported: load_step(STEP_IMPORT).await?.is_some(),
                moved: load_step(STEP_MOVE_INSTANCE).await?.is_some(),
            };
            record_step(STEP_ROLLBACK_START, &json!(rollback)).await?;
            finish_rollback(&state, &plan, rollback).await
        }
    }
}

async fn finish_rollback(state: &AppState, plan: &Plan, rollback: Rollback) -> JobResult {
    let Rollback {
        error,
        imported,
        moved,
    } = rollback;
    match super::cancel::settling(roll_back(state, plan, imported, moved)).await {
        Ok(()) => Err(error),
        Err(r) => {
            let code = if error.code() == orbit_proto::rpc::CANCELLED {
                r.code()
            } else {
                error.code()
            }
            .to_owned();
            Err(error
                .map_message(|text| {
                    format!("{text}; the rollback failed too, the Instance needs a person: {r}")
                })
                .with_code(code))
        }
    }
}

async fn steps(state: &AppState, plan: &Plan) -> Result<Value, StepError> {
    let (i, p) = instances::load(plan.instance_id).await?;
    let id = json!(plan.instance_id);
    let exported = match load_step(STEP_EXPORT).await? {
        Some(done) => done,
        None => {
            require_online(state, &plan.source).await?;
            require_online(state, &plan.destination).await?;
            crate::objects::ensure_out_bucket(state, &plan.source).await?;
            let out = send_step(
                state,
                &plan.source,
                action::INSTANCE_TRANSFER_EXPORT,
                "export",
                json!({"instance_id": id, "transfer": plan.transfer,
                    "bucket": orbit_proto::object::out_bucket(&state.subject_prefix, &plan.source)}),
            )
            .await?;
            record_step(STEP_EXPORT, &out).await?;
            out
        }
    };
    if load_step(STEP_COPY).await?.is_none() {
        let from = crate::objects::Source::Out(&plan.source);
        crate::objects::hand_over(state, from, &plan.destination, &plan.transfer)
            .await
            .map_err(|e| JobError::coded("instance.transfer_send_failed", format_args!("{e}")))?;
        record_step(STEP_COPY, &json!({})).await?;
    }
    let imported = match load_step(STEP_IMPORT).await? {
        Some(done) => done,
        None => {
            // The destination writes its own bridge gateway into the container's egress, web and mail files, so it
            // needs the web server's folders.
            // `web` goes only for a Project that serves web: admission refused an agent that does not take it.
            let mut import = json!({"instance_id": id, "transfer": plan.transfer,
                "sha256": exported["sha256"], "bytes": exported["bytes"]});
            let web = super::instances::web(&i, &p);
            if !web.is_null() {
                import["web"] = web;
            }
            if let Some(port) = plan.conn_to {
                import["conn"] =
                    super::instances::conn_publication(&i, &plan.destination, port).await?;
            }
            // The destination serves the Instance's PHP and Bun minors before its container starts there.
            let selection = super::instances::runtime_selection(&i).await?;
            crate::operations::ensure_runtimes_for(state, &plan.destination, Some(&selection))
                .await?;
            let out = send_step(
                state,
                &plan.destination,
                action::INSTANCE_TRANSFER_IMPORT,
                "import",
                import,
            )
            .await?;
            record_step(STEP_IMPORT, &out).await?;
            // The destination imported the export: it leaves the destination's in-bucket.
            let imported = crate::objects::Place::In(&plan.destination);
            crate::objects::delete(state, imported, &plan.transfer).await;
            out
        }
    };
    let field = |k: &str| {
        imported[k]
            .as_str()
            .map(str::to_owned)
            .ok_or(format!("import: the answer has no {k}"))
    };
    let (container, address) = (field("container")?, field("address")?);
    // Re-render `.env` and network access (ACL and `/etc/hosts`) for the destination node
    // (`php:NativeInstanceTransferIntent.php:33-52`) before waking and cutting over traffic.
    let (dest_env, dest_access) = attach::for_node(&i, &plan.destination, &state.domain_suffix)
        .await
        .map_err(attach::NodeRenderError::into_op_error)?;
    if load_step(STEP_ENVIRONMENT).await?.is_none() {
        let set: Vec<Value> = dest_env
            .iter()
            .map(|(k, v)| json!({"key": k, "value": instances::render_value(v)}))
            .collect();
        send_step(
            state,
            &plan.destination,
            action::INSTANCE_CONNECTION_ENVIRONMENT,
            "environment",
            json!({
                "instance_id": plan.instance_id,
                "application": instances::application(&i, &p),
                "environment": {"set": set, "remove": []},
                "access": dest_access,
            }),
        )
        .await?;
        record_step(STEP_ENVIRONMENT, &json!({})).await?;
    }
    // Ready: the imported container serves before any visit goes to it.
    if load_step(STEP_WAKE).await?.is_none() {
        send_step(
            state,
            &plan.destination,
            action::INSTANCE_WAKE,
            "wake",
            // The address the import reported, which the Instance records once it moved.
            power::wake_params(
                &i,
                &state.domain_suffix,
                power::READY_SECONDS * 4,
                Some(&address),
            )
            .await?,
        )
        .await?;
        record_step(STEP_WAKE, &json!({})).await?;
    }
    let cluster = plan.lock_routes(state).await?;
    let revocations = move_records(plan, &container, &address, &dest_env).await?;
    if load_step(STEP_CONVERGE_DEST).await?.is_none() {
        crate::api::routes::converge_step(state, &plan.destination, &[], None, "forward-dest")
            .await
            .map_err(|e| format!("route on {}: {e}", plan.destination))?;
        record_step(STEP_CONVERGE_DEST, &json!({})).await?;
    }
    if load_step(STEP_CONVERGE_SOURCE).await?.is_none() {
        crate::api::routes::converge_step(state, &plan.source, &[], None, "forward-source")
            .await
            .map_err(|e| format!("route on {}: {e}", plan.source))?;
        record_step(STEP_CONVERGE_SOURCE, &json!({})).await?;
    }
    cluster.refresh().await?;
    drop(cluster);
    if let Some(port) = plan.conn_to {
        conn::revoke_transfer(
            state,
            plan.instance_id,
            &plan.destination,
            "destination",
            &revocations,
        )
        .await?;
        send_step(
            state,
            &plan.destination,
            action::INSTANCE_TRANSFER_PUBLISH_CONN,
            "publish-conn",
            json!({
                "instance_id": id,
                "conn": instances::conn_publication(&i, &plan.destination, port).await?,
            }),
        )
        .await?;
    }
    // The Instance has moved: a failed cleanup no longer rolls it back.
    super::cancel::settling(send_step(
        state,
        &plan.source,
        action::INSTANCE_DESTROY,
        "cleanup",
        json!({"instance_id": id}),
    ))
    .await
    .map_err(|e| {
        StepError::Cleanup(JobError::coded(
            "instance.transfer_cleanup_failed",
            format_args!(
                "the Instance runs on {}, but its old container on {} stays: {e}",
                plan.destination, plan.source
            ),
        ))
    })?;
    forget_revoked(&revocations)
        .await
        .map_err(|error| StepError::Cleanup(error.into()))?;
    Ok(json!({
        "instance_id": plan.instance_id,
        "source": plan.source,
        "destination": plan.destination,
        "container": container,
        "address": address,
        "bytes": exported["bytes"],
    }))
}

/// Moves the authority and records a stable batch of HTTP revocations before publication on the destination.
async fn move_records(
    plan: &Plan,
    container: &str,
    address: &str,
    environment: &Map<String, Value>,
) -> Result<Vec<cdb::Revocation>, JobError> {
    let move_instance = load_step(STEP_MOVE_INSTANCE).await?.is_none();
    let revocations = load_conn_revocations().await?;
    if !move_instance && (plan.conn_to.is_none() || revocations.is_some()) {
        return Ok(revocations.unwrap_or_default());
    }
    let conn_target = match plan.conn_to {
        Some(port) => Some((host(&plan.destination).await?, port)),
        None => None,
    };
    let now = Utc::now();
    let mut unavailable_port = None;
    let moved = db::transaction(async |_| {
        if move_instance {
            idb::move_to(plan.instance_id, &plan.destination, container, address, now).await?;
            idb::set_environment(plan.instance_id, environment, now).await?;
            if let Some(op) = current_operation() {
                db::put_operation_step(op, STEP_MOVE_INSTANCE, &json!({}), now).await?;
            }
        }
        let Some((host, port)) = conn_target else {
            return Ok(Vec::new());
        };
        cdb::relocate(plan.instance_id, &plan.destination, &host, port, now)
            .await
            .inspect_err(|_| unavailable_port = Some(port))?;
        let revocations = conn::transfer_removed(plan.instance_id, &plan.destination).await?;
        if let Some(op) = current_operation() {
            db::put_operation_step(op, STEP_CONN_REVOCATIONS, &json!(&revocations), now).await?;
        }
        Ok(revocations)
    })
    .await;
    moved.map_err(|error| {
        let database_error = db_err(error);
        match unavailable_port {
            Some(port) => JobError::coded(
                "conn.port_unavailable",
                format_args!("port {port} on {}", plan.destination),
            ),
            None => database_error.into(),
        }
    })
}

async fn load_conn_revocations() -> Result<Option<Vec<cdb::Revocation>>, String> {
    load_step(STEP_CONN_REVOCATIONS)
        .await?
        .map(serde_json::from_value)
        .transpose()
        .map_err(|e| format!("invalid recorded Conn revocations: {e}"))
}

async fn forget_revoked(revocations: &[cdb::Revocation]) -> Result<(), String> {
    let ids: Vec<_> = revocations.iter().map(|r| r.id).collect();
    db::transaction(async |_| cdb::delete_held(&ids).await)
        .await
        .map_err(db_err)
}

async fn roll_back(
    state: &AppState,
    plan: &Plan,
    imported: bool,
    moved: bool,
) -> Result<(), crate::operations::JobError> {
    if moved {
        let cluster = plan.lock_routes(state).await?;
        if load_step(STEP_ROLLBACK_RECORDS).await?.is_none() {
            let i = load(plan.instance_id).await?;
            let (source_env, _) = attach::for_node(&i, &plan.source, &state.domain_suffix)
                .await
                .map_err(attach::NodeRenderError::into_op_error)?;
            let source_host = match plan.conn_from {
                Some(_) => Some(host(&plan.source).await?),
                None => None,
            };
            let now = Utc::now();
            crate::db::transaction(async |_| {
                idb::move_to(
                    plan.instance_id,
                    &plan.source,
                    &plan.container,
                    &plan.address,
                    now,
                )
                .await?;
                idb::set_environment(plan.instance_id, &source_env, now).await?;
                if let (Some(port), Some(host)) = (plan.conn_from, source_host.as_deref()) {
                    crate::db::conn::relocate(plan.instance_id, &plan.source, host, port, now)
                        .await?;
                }
                Ok(())
            })
            .await
            .map_err(db_err)?;
            record_step(STEP_ROLLBACK_RECORDS, &json!({})).await?;
        }
        if load_step(STEP_ROLLBACK_CONVERGE_DEST).await?.is_none() {
            crate::api::routes::converge_step(state, &plan.destination, &[], None, "rollback-dest")
                .await?;
            record_step(STEP_ROLLBACK_CONVERGE_DEST, &json!({})).await?;
        }
        if load_step(STEP_ROLLBACK_CONVERGE_SOURCE).await?.is_none() {
            crate::api::routes::converge_step(state, &plan.source, &[], None, "rollback-source")
                .await?;
            record_step(STEP_ROLLBACK_CONVERGE_SOURCE, &json!({})).await?;
        }
        cluster.refresh().await?;
    }
    // The export leaves both nodes' buckets.
    let (destination, source) = (
        crate::objects::Place::In(&plan.destination),
        crate::objects::Place::Out(&plan.source),
    );
    crate::objects::delete(state, destination, &plan.transfer).await;
    crate::objects::delete(state, source, &plan.transfer).await;
    if imported && load_step(STEP_ROLLBACK_DESTROY).await?.is_none() {
        send_step(
            state,
            &plan.destination,
            action::INSTANCE_DESTROY,
            "rollback-destroy",
            json!({"instance_id": plan.instance_id}),
        )
        .await?;
        record_step(STEP_ROLLBACK_DESTROY, &json!({})).await?;
    }
    if load_step(STEP_ROLLBACK_RESTORE).await?.is_none() {
        send_step(
            state,
            &plan.source,
            action::INSTANCE_TRANSFER_RESTORE,
            "rollback-restore",
            // The export dropped the source NIC's reservation: the restore reserves the recorded address again.
            json!({"instance_id": plan.instance_id, "transfer": plan.transfer, "address": plan.address}),
        )
        .await?;
        record_step(STEP_ROLLBACK_RESTORE, &json!({})).await?;
    }
    // The exported source still held these subjects, including any whose node was removed during the move.
    if let Some(revocations) = load_conn_revocations().await? {
        conn::revoke_transfer(
            state,
            plan.instance_id,
            &plan.source,
            "source",
            &revocations,
        )
        .await?;
        forget_revoked(&revocations).await?;
    }
    // Restore answers once the container has an address; the Instance is back once it serves again. The source
    // container runs again, also when the Instance slept before the transfer: the wake writes its instance.env before
    // it releases visitors, then the Instance records what it is now.
    let i = load(plan.instance_id).await?;
    if load_step(STEP_ROLLBACK_WAKE).await?.is_none() {
        let params = power::wake_params(
            &i,
            &state.domain_suffix,
            power::READY_SECONDS * 4,
            i.address.as_deref(),
        )
        .await?;
        send_step(
            state,
            &plan.source,
            action::INSTANCE_WAKE,
            "rollback-wake",
            params,
        )
        .await?;
        record_step(STEP_ROLLBACK_WAKE, &json!({})).await?;
    }
    power::record_awake(state, &i).await.map_err(Into::into)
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
