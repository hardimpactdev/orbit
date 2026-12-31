//! `database:server:transfer`: moves one database server, cold, with its data volume `<prefix>-<slug>-data`, to
//! another database node (the `database/server-transfer` chart).
//!
//! Before anything stops, the destination admits every node that runs an attached Instance or its workers
//! ([`paths::open_moving_server`]), or the transfer fails as `firewall.path_not_open`. The source keeps admitting them
//! until the transfer ends.
//!
//! 1. `database_server.transfer_export` on the source: the server leaves the node's active servers file and its
//!    container stops, the write boundary for PostgreSQL, MySQL and Valkey alike. The archive of the stopped volume is
//!    staged there, and the destination reads it from the source with the Hub's ticket ([`crate::bulk::deliver`]). While
//!    one of the two nodes is not ready for the bulk lane, it goes into the source's out-bucket instead: the Hub checks
//!    its size and digest and copies it into the destination's in-bucket ([`crate::objects::copy_export`]), and the
//!    source's copy goes once the copy is recorded. A node that pinned another Hub's key fails the transfer before the
//!    server stops.
//! 2. `database_server.transfer_import` on the destination: the verified archive becomes the data volume and the server
//!    runs there as `database_server.create` runs it, admin login and version verified.
//! 3. The ownership switch: the server records the destination's node and addresses and its previous status, in one
//!    transaction that records `forward.switch`.
//! 4. `instance.connection_environment` for each Instance attached at admission
//!    ([`crate::operations::attach::rerender`]): its `.env` and container access point at the new address.
//! 5. `database_server.transfer_retire` on the source: the stopped container and the old volume go.
//!
//! A failure before the switch moves nothing: the archive leaves both nodes, the destination retires what the import
//! made, and `database_server.transfer_restore` starts the source again on its untouched volume. After the switch the
//! destination takes writes, so the transfer never goes back: each remaining step records itself and is tried again
//! with fresh order ids, and fails as `database.server_transfer_incomplete` when every attempt fails.
//!
//! The Operation holds the server and every attached Instance ([`crate::operations::kinds::server_transfer_keys`]) and
//! resumes after a Hub restart ([`resume`]): every step it finished is recorded in `operation_steps`, so a restart
//! before the switch finishes the rollback or the move, and one after it always goes forward.

use axum::{
    Json,
    extract::{Path, rejection::JsonRejection},
    response::Response,
};
use chrono::Utc;
use futures::future::BoxFuture;
use laravel::container::Inject;
use orbit_proto::action;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use std::net::Ipv4Addr;

use super::{
    ApiError, ApiResult, accepted, claim_server, database_node, db_err,
    ensure_no_running_server_op, find_server, kind, private_address, refuse_during_relocation,
    require_database_online, require_database_role, server_params_on,
};
use crate::{
    AppState,
    bulk::{Carrier, Kind, PeerArtifact},
    db::{self, databases as ddb},
    firewall::paths::{self, Write},
    operations::{self, JobError, JobResult, attach, load_step, record_step, send_step},
};

// Operation step keys recorded in `operation_steps`.
/// The destination admits every node with an attached Instance. The Operation holds that open, also over a Hub restart.
const STEP_PATHS_OPEN: &str = "forward.paths_open";
/// Recorded before the export is sent: from here on a rollback starts the source again.
const STEP_EXPORT_STARTED: &str = "forward.export_started";
const STEP_EXPORT: &str = "forward.export";
const STEP_COPY: &str = "forward.copy";
/// Recorded before the import is sent, so a lost answer still retires whatever the destination made.
const STEP_IMPORT_STARTED: &str = "forward.import_started";
const STEP_IMPORT: &str = "forward.import";
/// Recorded in the ownership switch's transaction: from here on the transfer only goes forward.
const STEP_SWITCH: &str = "forward.switch";
const STEP_ROLLBACK_START: &str = "rollback.start";
const STEP_ROLLBACK_RETIRE: &str = "rollback.retire";
const STEP_ROLLBACK_RESTORE: &str = "rollback.restore";

/// How many times the work after the switch runs before the transfer fails, leaving the server on the destination.
const AFTER_SWITCH_ATTEMPTS: u32 = 5;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Body {
    node: String,
}

/// What the transfer moves, from where to where, as its Operation records it. No secrets.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Plan {
    pub server_id: i64,
    pub slug: String,
    pub driver: String,
    pub source: String,
    pub destination: String,
    /// The destination's private address, which the server publishes on there.
    pub address: String,
    /// The archive's name on the nodes and in their buckets.
    pub transfer: String,
    /// The server's status before admission, which it gets back.
    pub previous: String,
    /// The Instances attached to the server at admission, which the transfer holds and rebinds.
    pub instance_ids: Vec<i64>,
}

impl Plan {
    pub fn input(&self) -> Value {
        json!(self)
    }

    pub fn from_input(input: &Value) -> Option<Self> {
        serde_json::from_value(input.clone()).ok()
    }

    fn named(&self) -> Value {
        json!({"driver": self.driver, "slug": self.slug})
    }
}

/// Admission: the server is active and free, both nodes are online database nodes, the destination publishes on a
/// private address and not on the server's port yet, and no attached Instance runs an Operation. In one transaction the
/// server turns `transferring` and the Operation is recorded.
pub(super) async fn start(
    state: Inject<AppState>,
    Path(slug): Path<String>,
    body: Result<Json<Body>, JsonRejection>,
) -> ApiResult<Response> {
    let Json(body) = body?;
    let server = find_server(&slug).await?;
    if server.node == body.node {
        return Err(ApiError::conflict(
            "database.same_node",
            format!("database server {slug} already runs on node {}", body.node),
        ));
    }
    if server.status != "active" {
        return Err(ApiError::conflict(
            "database.server_inactive",
            format!("database server {} is {}", server.slug, server.status),
        ));
    }
    database_node(&state, &server.node).await?;
    let Some(destination) = db::get_node(&body.node).await? else {
        return Err(ApiError::validation(
            "node",
            format!("node {} not found", body.node),
        ));
    };
    require_database_role(&destination)?;
    let address = eligible_destination(&state, &destination)?;
    let (plan, op, claim) = crate::api::transaction(async || {
        let claim = claim_server(&state, server.id)?;
        ensure_no_running_server_op(server.id).await?;
        refuse_during_relocation(&server.node).await?;
        refuse_during_relocation(&body.node).await?;
        check_port_free(&body.node, &server).await?;
        let instance_ids = ddb::attached_instances(server.id).await?;
        check_attached_free(&server.slug, &instance_ids).await?;
        let previous = ddb::begin_server_transfer(server.id, Utc::now())
            .await?
            .ok_or_else(|| {
                ApiError::conflict(
                    "database.server_inactive",
                    format!("database server {slug} is no longer active"),
                )
            })?;
        let plan = Plan {
            server_id: server.id,
            slug: server.slug.clone(),
            driver: server.driver.clone(),
            source: server.node.clone(),
            destination: body.node.clone(),
            address: address.to_string(),
            // The archive's object name, recorded with the Operation so a resumed job uses the same one.
            transfer: uuid::Uuid::new_v4().simple().to_string(),
            previous,
            instance_ids,
        };
        let op = operations::record(&server.node, kind::SERVER_TRANSFER, plan.input()).await?;
        Ok((plan, op, claim))
    })
    .await?;
    operations::run_held(&state, op.clone(), claim, move |s| async move {
        transfer(s, plan).await
    });
    Ok(accepted(op))
}

/// What a destination needs apart from its `database` role: it is online and has a private address, which it answers.
/// A role relocation admits a target before it holds the role and checks the role ([`require_database_role`]) once the
/// target prepared it.
pub fn eligible_destination(state: &AppState, destination: &db::Node) -> ApiResult<Ipv4Addr> {
    require_database_online(state, destination)?;
    private_address(destination)
}

/// `409 database.server_port_in_use` when anything on `node` but `server` itself publishes the server's port.
pub async fn check_port_free(node: &str, server: &ddb::Server) -> ApiResult<()> {
    let Some(taken) = ddb::port_taken(node, server.port, server.id).await? else {
        return Ok(());
    };
    let owner = match taken {
        ddb::ServerTaken::ServerPort(other) => format!("Database server [{other}]"),
        ddb::ServerTaken::Port(process) => format!("Process [{process}]"),
        ddb::ServerTaken::Slug => "Another server".to_owned(),
    };
    Err(ApiError::conflict(
        "database.server_port_in_use",
        format!(
            "{owner} on Node [{node}] already publishes port {}.",
            server.port
        ),
    ))
}

/// `409 instance.lifecycle_busy` when an Instance attached to server `slug` runs an Operation.
pub async fn check_attached_free(slug: &str, instance_ids: &[i64]) -> ApiResult<()> {
    let busy = operations::instances::busy_kinds();
    for id in instance_ids {
        if operations::instances::busy(*id, &busy).await {
            return Err(ApiError::conflict(
                "instance.lifecycle_busy",
                format!("Instance {id}, attached to database server {slug}, runs an Operation."),
            ));
        }
    }
    Ok(())
}

/// The job of a running `database_server.transfer` after a Hub restart; none for a malformed input. The Operation's
/// holds come back from its input.
pub fn resume(state: &AppState, op: &db::Operation) -> Option<operations::Job> {
    let plan = Plan::from_input(&op.input)?;
    let state = state.clone();
    Some(Box::pin(async move { transfer(state, plan).await }))
}

#[derive(Debug, Serialize, Deserialize)]
struct Rollback {
    #[serde(flatten)]
    error: JobError,
    exported: bool,
    imported: bool,
}

async fn switched() -> Result<bool, String> {
    Ok(load_step(STEP_SWITCH).await?.is_some())
}

pub async fn transfer(state: AppState, plan: Plan) -> JobResult {
    if let Some(rollback) = load_step(STEP_ROLLBACK_START).await? {
        let rollback = serde_json::from_value(rollback)
            .map_err(|e| format!("read the recorded transfer failure: {e}"))?;
        return finish_rollback(&state, &plan, rollback).await;
    }
    if !switched().await? {
        match before_switch(&state, &plan).await {
            Ok(()) => {}
            // Before the switch nothing served from the destination: the source comes back as it was.
            Err(e) if !switched().await? => {
                // An import the destination refused made nothing there: its rollback retire would remove the node's own
                // container or volume of the slug, such as the volume `database:server:destroy` keeps.
                let imported =
                    !import_refused(&e) && load_step(STEP_IMPORT_STARTED).await?.is_some();
                let rollback = Rollback {
                    error: e.map_message(|text| crate::redact::redact_credentials(&text)),
                    exported: load_step(STEP_EXPORT_STARTED).await?.is_some(),
                    imported,
                };
                record_step(STEP_ROLLBACK_START, &json!(rollback)).await?;
                return finish_rollback(&state, &plan, rollback).await;
            }
            Err(e) => {
                tracing::warn!(error = %e, "database server transfer: the switch committed; the move goes on");
            }
        }
    }
    // From the switch on the destination takes writes: never retire it and never start the source again, also when the
    // caller cancels.
    operations::cancel::settling(after_switch(&state, &plan)).await
}

/// The admin password and `database_server.create` params of the server on `node`, published on `address`.
async fn server_params(plan: &Plan, node: &str, address: &str) -> Result<Value, JobError> {
    let server = ddb::get_server_by_id(plan.server_id)
        .await
        .map_err(db_err)?
        .ok_or_else(|| format!("database server {} was removed", plan.slug))?;
    let password = ddb::admin_password(server.id)
        .await
        .map_err(db_err)?
        .ok_or_else(|| format!("database server {} has no admin password", plan.slug))?;
    server_params_on(&server, node, address, password.as_str()).await
}

/// The way to the destination, the export, its verified copy and the import, then the switch.
async fn before_switch(state: &AppState, plan: &Plan) -> Result<(), JobError> {
    let receipt = load_step(STEP_EXPORT).await?;
    // Every release records this step before it sends the export.
    let under_way = load_step(STEP_EXPORT_STARTED).await?.is_some();
    let asked = crate::bulk::peer_carrier(
        state,
        &plan.source,
        &plan.destination,
        receipt.as_ref(),
        under_way,
    )
    .await?;
    if load_step(STEP_PATHS_OPEN).await?.is_none() {
        let (server, to) = (plan.server_id, &plan.destination);
        Box::pin(paths::open_moving_server(state, server, to, &plan.address)).await?;
        record_step(STEP_PATHS_OPEN, &json!({})).await?;
    }
    let exported = match receipt {
        Some(done) => done,
        None => {
            operations::require_online(state, &plan.source).await?;
            operations::require_online(state, &plan.destination).await?;
            let mut params = plan.named();
            params["transfer"] = json!(plan.transfer);
            // The order names the bucket, so the source stays who it is until it answered.
            let source = orbit_hub_core::node_wire::hold(state, &plan.source).await?;
            match asked.carrier {
                Carrier::Nats => {
                    crate::objects::ensure_out_bucket(state, &plan.source).await?;
                    let bucket =
                        orbit_proto::object::out_bucket(&state.subject_prefix, &source.token);
                    params["bucket"] = json!(bucket);
                }
                Carrier::Bulk => asked.name_lane(&mut params),
            }
            let export = Write {
                last: false,
                ..Write::only("export")
            };
            paths::begin(state, export).await?;
            record_step(STEP_EXPORT_STARTED, &json!({})).await?;
            let out = send_step(
                state,
                &plan.source,
                action::DATABASE_SERVER_TRANSFER_EXPORT,
                "0",
                params,
            )
            .await?;
            record_step(STEP_EXPORT, &out).await?;
            out
        }
    };
    // The answer decides: the export may be one that an earlier Hub release asked for, over NATS.
    let carrier = crate::bulk::exported_over(&exported);
    let bytes = exported["bytes"]
        .as_u64()
        .ok_or("export: the answer has no bytes")?;
    let sha256 = exported["sha256"]
        .as_str()
        .ok_or("export: the answer has no sha256")?;
    if carrier == Carrier::Nats && load_step(STEP_COPY).await?.is_none() {
        // The archive stays in the source's out-bucket until the copy is recorded: a restart in between finds it, and
        // accepts a copy already in the destination's in-bucket once its size and digest match.
        let expected = crate::objects::Expected { bytes, sha256 };
        crate::objects::copy_export(
            state,
            &plan.source,
            &plan.destination,
            &plan.transfer,
            expected,
        )
        .await
        .map_err(|e| {
            JobError::coded("database.server_transfer_send_failed", format_args!("{e}"))
        })?;
        record_step(STEP_COPY, &json!({})).await?;
    }
    let imported = match load_step(STEP_IMPORT).await? {
        Some(done) => done,
        None => {
            let ticket = match carrier {
                Carrier::Nats => {
                    // The copy is recorded: the archive leaves the source's out-bucket.
                    let copied = crate::objects::Place::Out(&plan.source);
                    crate::objects::delete(state, copied, &plan.transfer).await;
                    None
                }
                Carrier::Bulk => {
                    operations::require_online(state, &plan.destination).await?;
                    let artifact = PeerArtifact {
                        kind: Kind::DatabaseServerArchive,
                        name: &plan.transfer,
                        sha256,
                        bytes,
                        source: &plan.source,
                        dest: &plan.destination,
                    };
                    Some(crate::bulk::deliver(state, artifact, "database.server_transfer").await?)
                }
            };
            operations::require_online(state, &plan.destination).await?;
            let mut params = server_params(plan, &plan.destination, &plan.address).await?;
            params["transfer"] = json!(plan.transfer);
            params["sha256"] = json!(sha256);
            params["bytes"] = json!(bytes);
            if let Some(ticket) = ticket {
                params[Carrier::PARAM] = json!(carrier);
                params["ticket"] = json!(ticket);
            }
            record_step(STEP_IMPORT_STARTED, &json!({})).await?;
            let out = send_step(
                state,
                &plan.destination,
                action::DATABASE_SERVER_TRANSFER_IMPORT,
                "0",
                params,
            )
            .await?;
            record_step(STEP_IMPORT, &out).await?;
            // The destination dropped what the lane brought. A copy leaves its in-bucket.
            if carrier == Carrier::Nats {
                let copied = crate::objects::Place::In(&plan.destination);
                crate::objects::delete(state, copied, &plan.transfer).await;
            }
            out
        }
    };
    switch(state, plan, &imported).await
}

/// The destination refused the import because it already holds a container or volume for the slug, which is not this
/// transfer's: the import made nothing there, so the rollback leaves the destination alone.
const DESTINATION_EXISTS: &str = "database.server_transfer_destination_exists";

/// Whether the import made nothing on the destination: it refused a slug the node already holds.
fn import_refused(error: &JobError) -> bool {
    error.code() == DESTINATION_EXISTS
}

/// The ownership switch: the server records the destination's node and the addresses the import bound, and its previous
/// status, in one transaction that also records [`STEP_SWITCH`]. The archive took its time, so that transaction looks at the paths
/// again: nobody has used the destination yet, and until then the source comes back as it was.
async fn switch(state: &AppState, plan: &Plan, imported: &Value) -> Result<(), JobError> {
    let address = imported["addresses"][0]
        .as_str()
        .unwrap_or(&plan.address)
        .to_owned();
    let bridge_address = imported["bridge_address"].as_str().map(str::to_owned);
    let lan_address = imported["lan_address"].as_str().map(str::to_owned);
    let now = Utc::now();
    let placed = Write {
        name: "switch",
        stopped: true,
        last: true,
    };
    let place = || -> BoxFuture<'_, db::Result<()>> {
        Box::pin(async {
            let placement = ddb::Placement {
                node: &plan.destination,
                address: &address,
                bridge_address: bridge_address.as_deref(),
                lan_address: lan_address.as_deref(),
                status: &plan.previous,
            };
            ddb::move_server(plan.server_id, &placement, now).await?;
            // Scoped like every other step, so a relocation that moves several servers in one Operation finds each
            // server's own switch when it resumes.
            if let Some(op) = operations::current_operation() {
                let step = operations::scoped_step(STEP_SWITCH);
                db::put_operation_step(op, &step, &json!({"address": address}), now).await?;
            }
            Ok(())
        })
    };
    paths::begin_with(state, placed, place).await
}

/// The step name of an order the work after the switch sends on attempt `attempt`. The agent answers an order id it
/// already ran with its journaled answer, a failure included, so each later attempt sends a fresh id.
fn attempt_step(step: &str, attempt: u32) -> String {
    if attempt == 0 {
        return step.to_owned();
    }
    let nonce = uuid::Uuid::new_v4().simple().to_string();
    format!("{step}-r{attempt}-{}", &nonce[..6])
}

/// The wait before attempt `attempt` (1 or later) of the work after the switch.
fn retry_delay(attempt: u32) -> std::time::Duration {
    #[cfg(any(test, feature = "test-fixtures"))]
    let base = std::time::Duration::from_millis(5);
    #[cfg(not(any(test, feature = "test-fixtures")))]
    let base = std::time::Duration::from_secs(2);
    base * 2u32.pow(attempt.saturating_sub(1).min(4))
}

/// Why the work after the switch stopped: a step to try again, or a failed retire of the source, which leaves the moved
/// server as it is.
enum StepError {
    Retry(JobError),
    Cleanup(JobError),
}

impl From<String> for StepError {
    fn from(e: String) -> Self {
        Self::Retry(e.into())
    }
}

impl From<JobError> for StepError {
    fn from(e: JobError) -> Self {
        Self::Retry(e)
    }
}

/// The work after the switch, tried [`AFTER_SWITCH_ATTEMPTS`] times.
async fn after_switch(state: &AppState, plan: &Plan) -> JobResult {
    let mut last = None;
    for attempt in 0..AFTER_SWITCH_ATTEMPTS {
        if attempt > 0 {
            tokio::time::sleep(retry_delay(attempt)).await;
        }
        match finish_move(state, plan, attempt).await {
            Ok(out) => return Ok(out),
            Err(StepError::Cleanup(e)) => return Err(e),
            Err(StepError::Retry(e)) => {
                tracing::warn!(attempt, error = %e, "database server transfer: work after the switch failed; trying again");
                last = Some(e);
            }
        }
    }
    let error = last.map_or_else(|| "no attempt ran".to_owned(), |e| e.to_string());
    Err(JobError::coded(
        "database.server_transfer_incomplete",
        format_args!(
            "database server {} runs on {} since the switch and stays stopped on {}; finishing the move failed: {}",
            plan.slug,
            plan.destination,
            plan.source,
            crate::redact::redact_credentials(&error)
        ),
    ))
}

/// One attempt at the work after the switch: each attached Instance is rebound, then the source retires the server.
async fn finish_move(state: &AppState, plan: &Plan, attempt: u32) -> Result<Value, StepError> {
    for id in &plan.instance_ids {
        let step = format!("forward.instance-{id}");
        if load_step(&step).await?.is_some() {
            continue;
        }
        // An Instance removed since admission has nothing left to rebind.
        if crate::db::instances::get(*id)
            .await
            .map_err(db_err)?
            .is_some()
        {
            let order = attempt_step(&format!("instance-{id}"), attempt);
            attach::rerender(state, *id, &order)
                .await
                .map_err(|e| e.map_message(|text| format!("Instance {id}: {text}")))?;
        }
        record_step(&step, &json!({})).await?;
    }
    // The server moved: a failed retire no longer rolls it back.
    let retired = operations::cancel::settling(send_step(
        state,
        &plan.source,
        action::DATABASE_SERVER_TRANSFER_RETIRE,
        "0",
        plan.named(),
    ))
    .await
    .map_err(|e| {
        StepError::Cleanup(JobError::coded(
            "database.server_transfer_cleanup_failed",
            format_args!(
                "database server {} runs on {}, but its stopped container and volume on {} stay: {e}",
                plan.slug, plan.destination, plan.source
            ),
        ))
    })?;
    let switched = load_step(STEP_SWITCH).await?.unwrap_or_default();
    Ok(json!({
        "slug": plan.slug,
        "source": plan.source,
        "destination": plan.destination,
        "address": switched["address"],
        "instances": plan.instance_ids.len(),
        "retired": retired,
    }))
}

async fn finish_rollback(state: &AppState, plan: &Plan, rollback: Rollback) -> JobResult {
    let Rollback {
        error,
        exported,
        imported,
    } = rollback;
    match operations::cancel::settling(roll_back(state, plan, exported, imported)).await {
        Ok(()) => Err(error),
        Err(r) => {
            // The server may not run anywhere: it records `failed`, and `database:server:create` with the same slug,
            // node, driver, tag and port starts it again on its kept volume.
            ddb::set_server_status(plan.server_id, "failed", None, Utc::now())
                .await
                .map_err(db_err)?;
            let code = if error.code() == orbit_proto::rpc::CANCELLED {
                r.code()
            } else {
                error.code()
            }
            .to_owned();
            Err(error
                .map_message(|text| {
                    format!(
                        "{text}; the rollback failed too, the database server needs a person: {r}"
                    )
                })
                .with_code(code))
        }
    }
}

/// Puts the server back on the source: the archive leaves both nodes, the destination retires what the import made,
/// and the source starts the server again on its untouched volume. The server gets back its previous status.
async fn roll_back(
    state: &AppState,
    plan: &Plan,
    exported: bool,
    imported: bool,
) -> Result<(), JobError> {
    let receipt = load_step(STEP_EXPORT).await?;
    crate::bulk::withdraw(
        state,
        &plan.source,
        &plan.destination,
        &plan.transfer,
        receipt.as_ref(),
    )
    .await?;
    if imported && load_step(STEP_ROLLBACK_RETIRE).await?.is_none() {
        send_step(
            state,
            &plan.destination,
            action::DATABASE_SERVER_TRANSFER_RETIRE,
            "rollback",
            // The destination removes only what this transfer's import made.
            json!({"driver": plan.driver, "slug": plan.slug, "transfer": plan.transfer}),
        )
        .await?;
        record_step(STEP_ROLLBACK_RETIRE, &json!({})).await?;
    }
    let now = Utc::now();
    if !exported {
        // The source was never asked to stop: its server runs as it did.
        return ddb::set_server_status(plan.server_id, &plan.previous, None, now)
            .await
            .map_err(|e| db_err(e).into());
    }
    let restored = match load_step(STEP_ROLLBACK_RESTORE).await? {
        Some(done) => done,
        None => {
            let server = ddb::get_server_by_id(plan.server_id)
                .await
                .map_err(db_err)?
                .ok_or_else(|| format!("database server {} was removed", plan.slug))?;
            let address = server
                .address
                .clone()
                .ok_or_else(|| format!("database server {} records no address", plan.slug))?;
            let mut params = server_params(plan, &plan.source, &address).await?;
            params["transfer"] = json!(plan.transfer);
            let out = send_step(
                state,
                &plan.source,
                action::DATABASE_SERVER_TRANSFER_RESTORE,
                "0",
                params,
            )
            .await?;
            record_step(STEP_ROLLBACK_RESTORE, &out).await?;
            out
        }
    };
    let server = ddb::get_server_by_id(plan.server_id)
        .await
        .map_err(db_err)?
        .ok_or_else(|| format!("database server {} was removed", plan.slug))?;
    let address = restored["addresses"][0]
        .as_str()
        .or(server.address.as_deref())
        .unwrap_or_default()
        .to_owned();
    let placement = ddb::Placement {
        node: &plan.source,
        address: &address,
        bridge_address: restored["bridge_address"].as_str(),
        lan_address: restored["lan_address"].as_str(),
        status: &plan.previous,
    };
    ddb::move_server(plan.server_id, &placement, now)
        .await
        .map_err(|e| db_err(e).into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_plan_round_trips_through_the_operation_input() {
        let plan = Plan {
            server_id: 3,
            slug: "pg".into(),
            driver: "pgsql".into(),
            source: "db".into(),
            destination: "db2".into(),
            address: "10.0.0.6".into(),
            transfer: "0b7c0d9e111122223333444455556666".into(),
            previous: "active".into(),
            instance_ids: vec![7, 9],
        };
        assert_eq!(Plan::from_input(&plan.input()), Some(plan.clone()));
        let mut input = plan.input();
        input["destination"] = Value::Null;
        assert_eq!(Plan::from_input(&input), None);
    }
}
