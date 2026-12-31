//! `instance.transfer`: moves a development Instance's container to another app-dev node (Orbit's `instance:transfer`
//! chart, with Swamp replaced by the bulk lane or NATS; ported from `gw:families/instance/transfer.rs`'s step order).
//!
//! 0. The Hub chooses what carries the export ([`crate::bulk::peer_carrier`]) before anything stops: the bulk lane when
//!    both nodes are ready for it, else NATS. A node that pinned another Hub's key fails the transfer here.
//!    Then every node with something the Instance attaches admits the destination, and the destination's web ports open to
//!    everyone when the source serves a public Route of the Instance itself ([`open_paths`]). A node with strict access that
//!    does not confirm it fails the transfer as `firewall.path_not_open`. The source keeps its own ways until the transfer
//!    ends. While one of those nodes, or the destination, is about to get strict access, the transfer waits for the end of that
//!    here, where nothing stopped yet. The same goes for the Router that has to reach the destination for a private Route, and for its
//!    Cluster. From here until the destination and that Router serve the Routes, also over a Hub restart, none of them gets strict
//!    access: no firewall separates the move of a Route from its publication, or refuses what the import already made there.
//! 1. `instance.transfer_export` on the source: the container stops and its export is staged there, immutable. The
//!    destination reads it from the source with the Hub's ticket ([`crate::bulk::deliver`]) and the source drops its
//!    copy, so the bytes never pass through the Hub. Over NATS the export goes into the source's out-bucket instead: the
//!    Hub checks it and copies it into the destination's in-bucket ([`crate::objects`]), as no node reads another node's
//!    objects. The source's copy goes only once the copy is recorded; a resumed copy keeps a destination object whose
//!    size and digest match the export.
//! 2. `instance.transfer_import` on the destination: the export becomes a started container there.
//! 3. `instance.connection_environment` on the destination: re-renders `.env` and network access (ACL and `/etc/hosts`)
//!    for the destination node (`php:NativeInstanceTransferIntent.php:33-52`).
//! 4. `instance.wake` on the destination: waits until the Instance serves.
//! 5. Cutover: the records move (Instance, stored `.env`, the Conn record onto the port admission held on the
//!    destination) in one transaction that records `forward.cutover`.
//! 6. After cutover: `route.caddy_converge` on the destination, then on the source, the cluster routing, the Conn
//!    revocations and publication on the destination, then `instance.destroy` on the source.
//!
//! A failure before cutover moves nothing: the Hub deletes the destination's container when the import made one and
//! runs `instance.transfer_restore` on the source, which wakes or starts the container again through the node's power
//! path; then it waits until it serves, renders stale Process units again, and records the Instance `awake`.
//!
//! After cutover the destination may serve visits and take writes, so the transfer never destroys it and never goes back
//! to the source: each remaining step records itself and is tried again with fresh order ids; when every attempt fails,
//! the transfer fails as `instance.transfer_incomplete` and leaves the Instance on the destination.
//!
//! A single-node production Instance (no `worker_node`) moves with the same orders, each with `"flavor": "production"`:
//!
//! 1. `instance.transfer_export` drains the live release on the source (its Schedule timers, then its Processes; its
//!    upstream answers 503) and exports the live release container, `instance-<id>-shared` and the release state as
//!    one object of at most 16 GiB. The source keeps all of it.
//! 2. `instance.transfer_import` carries what the destination renders: its `.env` and access for the destination node,
//!    the Routes, Processes and Schedules, the recorded live commit and artifact. The destination checks readiness, then
//!    points its upstream at the release and starts the work, so no `instance.connection_environment` or
//!    `instance.wake` follows.
//! 3. Cutover also records the release on the destination: its container and address, `live`, no `old`, the artifact.
//! 4. After cutover the Routes converge as for a development Instance, then `instance.destroy` removes the source's
//!    release containers, shared volume and folder.
//!
//! A failure before cutover destroys what the destination made and runs `instance.transfer_restore` on the source,
//! which starts the live release again at its recorded address, checks readiness, points the upstream back and restarts
//! the drained work.
//!
//! A split production Instance (with a `worker_node`) moves only its web release; its worker release, worker Processes
//! and Schedules stay on `worker_node` ([`idb::move_to`] moves only the web half). Its orders add `"split_web": true`:
//!
//! 1. Before the export, the worker's `instance.release_read` must answer the recorded live commit, the worker and the
//!    destination converge Incus peer trust (the next deploy pushes its workspace volume there), and
//!    `instance.split_worker_cutover` `quiesce_previous` with the `transfer` journals the worker's work once and stops
//!    its timers and non-exposed Processes (SSR and Nightwatch keep serving).
//! 2. The export carries the web release's workspace volume too. Before the import, a second `quiesce_previous` rebinds
//!    the worker's exposed services to the destination's peer addresses, keeping their ports, so the worker's proxy
//!    devices and LAN firewall rules admit the new web host.
//! 3. The import installs only the web server, with the web `.env` and access (worker host, SSR and Nightwatch
//!    endpoints) rendered for the destination: no Processes, no Schedules.
//! 4. After cutover, `restore_quiesced` restarts once the worker work the quiesce stopped. Before cutover, a rollback
//!    restores the source web release first, then rebinds the worker's services to the source and restores its work.
//!
//! The cutover clears the recorded `old` release for both halves: the next paired rollback finds none until a deploy
//! retains one on both nodes again.
//!
//! The Conn ports stay held (`conn_port_reservations`) until the transfer settles: the destination's from admission
//! until cutover, the source's from cutover until its old container is gone or the rollback finished. Every forward
//! step, the rollback start, and every rollback step are recorded in `operation_steps` with distinct step keys
//! (`forward.*`, `rollback.*`), so a Hub restart mid-rollback always finishes the rollback and a restart after
//! cutover always goes forward.
//!
//! Every step key and order step goes through the job's step scope ([`super::in_step_scope`]): an `app-dev` role
//! relocation runs one transfer per Instance in turn, each in its own scope, so their steps, order ids and order counts
//! never meet.

use crate::operations::JobError;

use chrono::Utc;
use orbit_proto::action;
use serde_json::{Map, Value, json};

use orbit_proto::production::{ExposedService, ReleaseRole, SplitCutoverPhase};

use crate::bulk::{Carrier, Kind, PeerArtifact};

use super::{
    JobResult, attach, conn, current_operation, db_err, instances, load_step, power, record_step,
    require_online, scoped_step, send_step,
};
use crate::split_services::{self, SplitPeers};
use crate::{
    AppState,
    db::{
        self, conn as cdb,
        instances::{self as idb, Instance},
    },
    firewall::paths,
};

pub use orbit_hub_core::operations::kinds::INSTANCE_TRANSFER as TRANSFER;

/// The `flavor` of a production Instance's transfer orders and Operation input.
const PRODUCTION_FLAVOR: &str = "production";

// Operation step keys recorded in `operation_steps`.
/// Everything that the Instance uses from the destination is open, and the destination's web ports to everyone when it serves a public
/// Route. The Operation holds that open, also over a Hub restart.
const STEP_PATHS_OPEN: &str = "forward.paths_open";
const STEP_EXPORT: &str = "forward.export";
const STEP_COPY: &str = "forward.copy";
/// Recorded before sending `instance.transfer_import` to the destination so a timeout, lost reply,
/// or failure before `STEP_IMPORT` is written always rolls back with an idempotent destination
/// `instance.destroy` before waking the source.
const STEP_IMPORT_STARTED: &str = "forward.import_started";
const STEP_IMPORT: &str = "forward.import";
const STEP_ENVIRONMENT: &str = "forward.environment";
const STEP_WAKE: &str = "forward.wake";
const STEP_MOVE_INSTANCE: &str = "forward.move_instance";
const STEP_CONN_REVOCATIONS: &str = "forward.conn_revocations";
/// Recorded in the records' move transaction: from here on the transfer only goes forward.
const STEP_CUTOVER: &str = "forward.cutover";
const STEP_CONN_REVOKE_DEST: &str = "forward.conn_revoke.destination";
const STEP_PUBLISH_CONN: &str = "forward.publish_conn";
const STEP_CONVERGE_DEST: &str = "forward.converge.destination";
const STEP_CONVERGE_SOURCE: &str = "forward.converge.source";
/// Both nodes, the Router and the private DNS have the moved Routes.
const STEP_ROUTES: &str = "forward.routes";
const STEP_ROLLBACK_START: &str = "rollback.start";
const STEP_ROLLBACK_RECORDS: &str = "rollback.records";
const STEP_ROLLBACK_CONVERGE_DEST: &str = "rollback.converge.destination";
const STEP_ROLLBACK_CONVERGE_SOURCE: &str = "rollback.converge.source";
const STEP_ROLLBACK_DESTROY: &str = "rollback.destroy";
const STEP_ROLLBACK_RESTORE: &str = "rollback.restore";
const STEP_ROLLBACK_WAKE: &str = "rollback.wake";
/// A split transfer's retained worker: recorded before its quiesce is sent, so a rollback restores its work.
const STEP_WORKER_QUIESCE_STARTED: &str = "forward.worker_quiesce_started";
const STEP_WORKER_QUIESCE: &str = "forward.worker_quiesce";
/// The worker's exposed services rebound to the destination, as sent.
const STEP_WORKER_REBIND: &str = "forward.worker_rebind";
const STEP_WORKER_RESTORE: &str = "forward.worker_restore";
const STEP_ROLLBACK_WORKER_RESTORE: &str = "rollback.worker_restore";

/// Where the transfer moves the Instance from and to, as its Operation records it.
#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
    pub instance_id: i64,
    pub source: String,
    pub destination: String,
    /// The export's name on the nodes and in their buckets: the Operation id.
    pub transfer: String,
    /// The container and address on the source, to record again after a failure.
    pub container: String,
    pub address: String,
    /// The Instance's Conn Server port on the source, and the one reserved on the destination; none for an Instance
    /// without a Conn Server.
    pub conn_from: Option<u16>,
    pub conn_to: Option<u16>,
    /// The live release a production Instance moves with; none for a development Instance. Its `container` and `address`
    /// are the live release's.
    pub production: Option<Production>,
}

/// What admission recorded of a production Instance's live release: the export must carry it.
#[derive(Debug, Clone, PartialEq)]
pub struct Production {
    pub commit: String,
    pub artifact: String,
    /// The `worker_node` a split production Instance keeps: only its web release moves. None for a single-node one,
    /// and for an Operation an earlier Hub release recorded.
    pub worker_node: Option<String>,
}

impl Plan {
    /// The `flavor` the node's transfer orders take, added to `params` for a production Instance.
    fn flavored(&self, mut params: Value) -> Value {
        if self.production.is_some() {
            params["flavor"] = json!(PRODUCTION_FLAVOR);
        }
        params
    }

    /// The retained worker node of a split production transfer.
    fn worker_node(&self) -> Option<&str> {
        self.production.as_ref()?.worker_node.as_deref()
    }

    /// `params` with `"split_web": true` for a split production transfer's export and import.
    fn split_web(&self, mut params: Value) -> Value {
        if self.worker_node().is_some() {
            params["split_web"] = json!(true);
        }
        params
    }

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
        let input = json!({
            "instance_id": self.instance_id, "source": self.source, "destination": self.destination,
            "transfer": self.transfer, "container": self.container, "address": self.address,
            "conn_from": self.conn_from, "conn_to": self.conn_to,
        });
        match &self.production {
            Some(p) => {
                let mut input = self.flavored(input);
                input["commit"] = json!(p.commit);
                input["artifact"] = json!(p.artifact);
                if let Some(worker) = &p.worker_node {
                    input["worker_node"] = json!(worker);
                }
                input
            }
            None => input,
        }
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
            production: match input["flavor"].as_str() {
                None => None,
                Some(PRODUCTION_FLAVOR) => Some(Production {
                    commit: s("commit")?,
                    artifact: s("artifact")?,
                    worker_node: match &input["worker_node"] {
                        Value::Null => None,
                        Value::String(worker) => Some(worker.clone()),
                        _ => return None,
                    },
                }),
                Some(_) => return None,
            },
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

/// Why the work after cutover stopped: a step to try again, or a failed cleanup of the old source container, which
/// leaves the moved Instance as it is.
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

#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct Rollback {
    #[serde(flatten)]
    error: JobError,
    imported: bool,
    moved: bool,
}

/// How many times the work after cutover runs before the transfer fails, leaving the Instance on the destination.
const AFTER_CUTOVER_ATTEMPTS: u32 = 5;

/// The wait before attempt `attempt` (1 or later) of the work after cutover.
fn retry_delay(attempt: u32) -> std::time::Duration {
    #[cfg(any(test, feature = "test-fixtures"))]
    let base = std::time::Duration::from_millis(5);
    #[cfg(not(any(test, feature = "test-fixtures")))]
    let base = std::time::Duration::from_secs(2);
    base * 2u32.pow(attempt.saturating_sub(1).min(4))
}

/// The step name of an order the work after cutover sends on attempt `attempt`. The agent answers an order id it already
/// ran with its journaled answer, a failure included, so each later attempt sends a fresh id.
fn attempt_step(step: &str, attempt: u32) -> String {
    if attempt == 0 {
        return step.to_owned();
    }
    let nonce = uuid::Uuid::new_v4().simple().to_string();
    format!("{step}-r{attempt}-{}", &nonce[..6])
}

/// Whether the records moved to the destination: the point of no return. `STEP_MOVE_INSTANCE` alone marks a transfer an
/// earlier Hub release ran, which recorded no `STEP_CUTOVER`.
async fn cut_over() -> Result<bool, String> {
    Ok(load_step(STEP_CUTOVER).await?.is_some() || load_step(STEP_MOVE_INSTANCE).await?.is_some())
}

/// Each stage has a future of its own on the heap: a relocation awaits this one deep in others, and each of them would
/// hold the largest stage on the stack.
pub async fn transfer(state: AppState, plan: Plan) -> JobResult {
    if let Some(rollback) = load_step(STEP_ROLLBACK_START).await? {
        let rollback = serde_json::from_value(rollback)
            .map_err(|e| format!("read the recorded transfer failure: {e}"))?;
        return finish_rollback(&state, &plan, rollback).await;
    }
    let mut cluster = None;
    if !cut_over().await? {
        match Box::pin(before_cutover(&state, &plan)).await {
            Ok(held) => cluster = Some(held),
            // Before cutover no visit reached the destination: the source comes back as it was.
            Err(e) if !cut_over().await? => {
                let rollback = Rollback {
                    error: e.map_message(|text| orbit_redact::redact_credentials(&text)),
                    imported: load_step(STEP_IMPORT).await?.is_some()
                        || load_step(STEP_IMPORT_STARTED).await?.is_some(),
                    moved: false,
                };
                record_step(STEP_ROLLBACK_START, &json!(rollback)).await?;
                return finish_rollback(&state, &plan, rollback).await;
            }
            Err(e) => {
                tracing::warn!(error = %e, "transfer: the cutover committed; the move goes on")
            }
        }
    }
    // After cutover the destination may already serve visits and take writes: never destroy it and never wake the stale
    // source again. The remaining work goes forward, also when the caller cancels.
    super::cancel::settling(Box::pin(after_cutover(&state, &plan, cluster))).await
}

async fn finish_rollback(state: &AppState, plan: &Plan, rollback: Rollback) -> JobResult {
    let Rollback {
        error,
        imported,
        moved,
    } = rollback;
    let rolled_back = super::cancel::settling(Box::pin(roll_back(state, plan, imported, moved)));
    let rolled_back = rolled_back.await;
    // A retained worker lets the source in again and has its work back: no switch comes to its node, or another one, before that.
    paths::end_lasting(state).await;
    match rolled_back {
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

/// The destination's private address, where its Conn Server publishes. Checked before anything moves.
async fn require_private_destination(plan: &Plan) -> Result<(), JobError> {
    let node = crate::db::get_node(&plan.destination)
        .await
        .map_err(db_err)?
        .ok_or_else(|| format!("node {} was removed", plan.destination))?;
    crate::api::instances::conn_address(&node)
        .map(drop)
        .map_err(|e| JobError::coded("instance.transfer_destination_address", e.message))
}

/// Every reversible step: the paths, the export, its copy, the import, the destination's environment and wake, the Conn port on
/// the destination; then the records move in one transaction that also records `STEP_CUTOVER`. Answers the held
/// cluster routing, so the destination's Routes publish before any other change reads the moved records.
async fn before_cutover<'a>(
    state: &'a AppState,
    plan: &'a Plan,
) -> Result<super::cluster_routes::RouteChanges<'a>, JobError> {
    let receipt = load_step(STEP_EXPORT).await?;
    // Only a job that ran before can have sent the export, and a split one only after the worker's quiesce.
    let under_way = super::resumed()
        && (plan.worker_node().is_none() || load_step(STEP_WORKER_QUIESCE).await?.is_some());
    let asked = crate::bulk::peer_carrier(
        state,
        &plan.source,
        &plan.destination,
        receipt.as_ref(),
        under_way,
    )
    .await?;
    let (i, p) = instances::load(plan.instance_id).await?;
    if let Some(port) = plan.conn_to {
        require_private_destination(plan).await?;
        // Admission held the port; an Operation an earlier release admitted holds it now.
        let now = Utc::now();
        let held = db::transaction(async |_| {
            cdb::hold_port(plan.instance_id, &plan.destination, port, now).await
        })
        .await
        .map_err(db_err)?;
        if !held {
            return Err(JobError::coded(
                "conn.port_unavailable",
                format_args!("port {port} on {}", plan.destination),
            ));
        }
    }
    // `.env` and network access (ACL and `/etc/hosts`) rendered for the destination node
    // (`php:NativeInstanceTransferIntent.php:33-52`): a production import installs them, a development Instance takes
    // them after its import.
    let (dest_env, dest_access) = attach::for_node(&i, &plan.destination, &state.domain_suffix)
        .await
        .map_err(attach::NodeRenderError::into_op_error)?;
    // A development container moves with its `.env`, and so does what an unfinished change left in it. A production import writes the
    // whole file, so there nothing is left of that.
    let own_access = dest_access.clone();
    let (dest_access, leftovers) = if plan.production.is_some() {
        (dest_access, attach::Leftovers::default())
    } else {
        let to = plan.destination.as_str();
        Box::pin(attach::take_along(state, &i, to, &dest_env, dest_access)).await?
    };
    if load_step(STEP_IMPORT_STARTED).await?.is_none() {
        // What an earlier change of the Cluster owes comes before anything stops, not in the middle of the move.
        drop(plan.lock_routes(state).await?);
    }
    // A retained worker is about to let the destination in, and to stop for it.
    let split = match plan.worker_node() {
        Some(worker) => Some(Retained::load(state, plan, worker).await?),
        None => None,
    };
    let given = (&dest_env, &own_access, &leftovers);
    let admission = open_paths(state, plan, &i, given, split.as_ref());
    // It lasts until the destination serves the Routes and its Conn Server, and a retained worker is at work again ([`finish_move`]):
    // nothing that stopped for the move, or was made for it, waits for a switch to strict access or falls to one.
    Box::pin(admission).await?.lasts().await?;
    let given = (&dest_env, &dest_access, &leftovers);
    let moved = move_container(state, plan, (&i, &p), given, split, (receipt, asked));
    let (container, address) = Box::pin(moved).await?;
    if plan.production.is_some() {
        // The import installed the destination's `.env` and access and checked readiness before it pointed the
        // upstream at the release.
        let cluster = plan.lock_routes(state).await?;
        move_records(plan, &container, &address, given).await?;
        return Ok(cluster);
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
    if let Some(port) = plan.conn_to {
        // Checked before cutover, so the Conn publication after it cannot fail on its params.
        super::instances::conn_publication(&i, &plan.destination, port).await?;
    }
    let cluster = plan.lock_routes(state).await?;
    move_records(plan, &container, &address, given).await?;
    Ok(cluster)
}

/// The export, its copy, the import and the destination's environment, with a split Instance's worker quiesced for it. Answers the container
/// and its address on the destination.
async fn move_container(
    state: &AppState,
    plan: &Plan,
    (i, p): (&Instance, &crate::db::projects::Project),
    (dest_env, dest_access, leftovers): (&Map<String, Value>, &Value, &attach::Leftovers),
    split: Option<Retained<'_>>,
    (receipt, asked): (Option<Value>, crate::bulk::Ask),
) -> Result<(String, String), JobError> {
    let id = json!(plan.instance_id);
    if let (Some(retained), Some(release)) = (&split, &plan.production) {
        quiesce_worker(state, plan, release, retained).await?;
    }
    let exported = match receipt {
        Some(done) => done,
        None => {
            require_online(state, &plan.source).await?;
            require_online(state, &plan.destination).await?;
            let mut export = json!({"instance_id": id, "transfer": plan.transfer});
            // The order names the bucket, so the source stays who it is until it answered.
            let source = orbit_hub_core::node_wire::hold(state, &plan.source).await?;
            match asked.carrier {
                Carrier::Nats => {
                    crate::objects::ensure_out_bucket(state, &plan.source).await?;
                    let bucket =
                        orbit_proto::object::out_bucket(&state.subject_prefix, &source.token);
                    export["bucket"] = json!(bucket);
                }
                Carrier::Bulk => asked.name_lane(&mut export),
            }
            let out = send_step(
                state,
                &plan.source,
                action::INSTANCE_TRANSFER_EXPORT,
                "export",
                plan.split_web(plan.flavored(export)),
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
        let expected = crate::objects::Expected { bytes, sha256 };
        // The export stays in the source's out-bucket until the copy is recorded: a restart in between finds it, and
        // accepts a copy already in the destination's in-bucket once its size and digest match.
        crate::objects::copy_export(
            state,
            &plan.source,
            &plan.destination,
            &plan.transfer,
            expected,
        )
        .await
        .map_err(|e| JobError::coded("instance.transfer_send_failed", format_args!("{e}")))?;
        record_step(STEP_COPY, &json!({})).await?;
    }
    let imported = match load_step(STEP_IMPORT).await? {
        Some(done) => done,
        None => {
            let ticket = match carrier {
                Carrier::Nats => {
                    // The copy is recorded: the export leaves the source's out-bucket.
                    let copied = crate::objects::Place::Out(&plan.source);
                    crate::objects::delete(state, copied, &plan.transfer).await;
                    None
                }
                Carrier::Bulk => {
                    let artifact = PeerArtifact {
                        kind: Kind::InstanceExport,
                        name: &plan.transfer,
                        sha256,
                        bytes,
                        source: &plan.source,
                        dest: &plan.destination,
                    };
                    Some(crate::bulk::deliver(state, artifact, "instance.transfer").await?)
                }
            };
            // The destination writes its own bridge gateway into the container's egress, web and mail files, so it
            // needs the web server's folders.
            // `web` goes only for a Project that serves web: admission refused an agent that does not take it.
            let mut import = json!({"instance_id": id, "transfer": plan.transfer,
                "sha256": sha256, "bytes": bytes});
            if let Some(ticket) = ticket {
                import[Carrier::PARAM] = json!(carrier);
                import["ticket"] = json!(ticket);
            }
            let web = super::instances::web(i, p);
            if let Some(release) = &plan.production {
                import = plan.split_web(plan.flavored(import));
                let split_web = match split {
                    Some(retained) => {
                        rebind_worker(state, plan, release, &retained).await?;
                        Some(SplitWeb {
                            services: retained.services,
                            worker_peer: retained.peers.worker_peer_v4,
                            domain_suffix: &state.domain_suffix,
                        })
                    }
                    None => None,
                };
                production_import(
                    &mut import,
                    i,
                    p,
                    release,
                    web,
                    dest_env,
                    dest_access.clone(),
                    split_web.as_ref(),
                )
                .await?;
            } else if !web.is_null() {
                import["web"] = web;
            }
            if let Some(port) = plan.conn_to {
                import["conn"] =
                    super::instances::conn_publication(i, &plan.destination, port).await?;
            }
            // The destination serves the Instance's PHP and Bun minors before its container starts there. An import that began
            // before the Hub restarted found them, and gets a cancellation before anything else is sent.
            if load_step(STEP_IMPORT_STARTED).await?.is_none() {
                let selection = super::instances::runtime_selection(i).await?;
                crate::operations::ensure_runtimes_for(state, &plan.destination, Some(&selection))
                    .await?;
                record_step(STEP_IMPORT_STARTED, &json!({})).await?;
            }
            let out = send_step(
                state,
                &plan.destination,
                action::INSTANCE_TRANSFER_IMPORT,
                "import",
                import,
            )
            .await?;
            record_step(STEP_IMPORT, &out).await?;
            // The destination dropped what the lane brought. A copy leaves its in-bucket.
            if carrier == Carrier::Nats {
                let imported = crate::objects::Place::In(&plan.destination);
                crate::objects::delete(state, imported, &plan.transfer).await;
            }
            out
        }
    };
    let (container, address) = imported_container(&imported)?;
    if plan.production.is_some() {
        return Ok((container, address));
    }
    // Re-render `.env` and network access for the destination node before waking and cutting over traffic.
    if load_step(STEP_ENVIRONMENT).await?.is_none() {
        let written = dest_env
            .iter()
            .filter(|(k, _)| !leftovers.kept.contains(*k));
        let mut set: Vec<Value> = written
            .map(|(k, v)| json!({"key": k, "value": instances::render_value(v)}))
            .collect();
        set.extend(leftovers.set.iter().cloned());
        send_step(
            state,
            &plan.destination,
            action::INSTANCE_CONNECTION_ENVIRONMENT,
            "environment",
            json!({
                "instance_id": plan.instance_id,
                "application": instances::application(i, p),
                "environment": {"set": set, "remove": leftovers.remove},
                "access": dest_access,
            }),
        )
        .await?;
        record_step(STEP_ENVIRONMENT, &json!({})).await?;
    }
    Ok((container, address))
}

/// Opens what the move needs before the first order that stops anything: from the destination to everything the Instance attaches,
/// with its `environment` and `access` there, to what the `leftovers` of an unfinished change lead to and to the `retained` worker, which
/// gets to the destination as well, and, when the source serves an
/// active public Route of it itself, from everywhere to the destination's web ports. The source keeps the same until the transfer ends. A
/// public Route that failed is on no Caddy, before and after.
async fn open_paths(
    state: &AppState,
    plan: &Plan,
    i: &Instance,
    (environment, access, leftovers): (&Map<String, Value>, &Value, &attach::Leftovers),
    retained: Option<&Retained<'_>>,
) -> Result<paths::Admission, JobError> {
    let source = attach::web_side(i, &state.domain_suffix)
        .await
        .map_err(db_err)?;
    let there = Instance {
        node: plan.destination.clone(),
        environment: environment.clone(),
        ..i.clone()
    };
    let known = attach::endpoint_nodes(&there, &there.node);
    let mut known = known.await.map_err(db_err)?;
    let listener = attach::listener_node(&there.node, access);
    known.extend(listener.await.map_err(db_err)?);
    let ways = retained.map(|retained| retained.ways(&plan.destination));
    let access = match retained {
        Some(retained) => &split_services::merge_web_access(
            access.clone(),
            i.id,
            &state.domain_suffix,
            retained.peers.worker_peer_v4,
            &retained.services,
        ),
        None => access,
    };
    known.extend(ways.iter().flat_map(|ways| ways.to_worker()));
    let push = ways.and_then(|ways| ways.to_web());
    let pushed = push
        .as_ref()
        .map(|to| json!({"endpoints": [{"address": to.address, "port": to.port}]}));
    let beside: Vec<paths::Side<'_>> = retained
        .zip(push)
        .zip(pushed.as_ref())
        .map(|((retained, push), access)| paths::Side {
            consumer: retained.node,
            access,
            known: vec![push],
            untold: Vec::new(),
        })
        .into_iter()
        .collect();
    let routes = db::routes::for_instance(i.id).await.map_err(db_err)?;
    let serves = |publication: &str| {
        let mut routes = routes.iter();
        routes.any(|route| {
            route.publication == publication
                && route.status == "active"
                && route.node == plan.source
        })
    };
    let moving = paths::Moving {
        instance: i.id,
        from: &plan.source,
        has: &source.access,
        known: &source.nodes,
        listener: source.listener.as_deref(),
        to: paths::Side {
            consumer: &plan.destination,
            access,
            known,
            untold: Vec::new(),
        },
        leftovers: &leftovers.openings,
        beside: &beside,
        is_public: serves("public"),
        is_private: serves("private"),
    };
    // From the import on the destination has something that a refusal would have to delete.
    let began = load_step(STEP_IMPORT_STARTED).await?.is_some();
    paths::open_moving_instance(state, STEP_PATHS_OPEN, &moving, began).await
}

/// The worker that a split Instance keeps, and how it and the destination's web node reach each other.
struct Retained<'a> {
    node: &'a str,
    peers: SplitPeers,
    /// Its exposed services, bound to the destination.
    services: Vec<ExposedService>,
}

impl<'a> Retained<'a> {
    async fn load(state: &AppState, plan: &Plan, node: &'a str) -> Result<Self, JobError> {
        let peers = split_services::resolve_split_peers(&plan.destination, node).await?;
        let services = match load_step(STEP_WORKER_REBIND).await? {
            Some(done) => recorded_services(&done)?,
            None => {
                if load_step(STEP_WORKER_QUIESCE).await?.is_none() {
                    require_online(state, node).await?;
                }
                let step = Some("worker-services");
                let id = plan.instance_id;
                let current = split_services::read_worker_exposed_services(state, id, node, step);
                rebind_services(&current.await?, &peers)
            }
        };
        Ok(Self {
            node,
            peers,
            services,
        })
    }

    fn ways<'w>(&'w self, web_node: &'w str) -> split_services::PeerWays<'w> {
        split_services::PeerWays {
            web_node,
            worker_node: self.node,
            peers: &self.peers,
            services: &self.services,
            untold: &[],
            // The next deploy pushes there: the transfer already has the two trust each other.
            pushes: true,
        }
    }
}

/// What a split transfer's destination web release reaches on the retained worker.
struct SplitWeb<'a> {
    /// The worker's exposed services, rebound to the destination.
    services: Vec<ExposedService>,
    /// The worker's address as the destination sees it.
    worker_peer: std::net::Ipv4Addr,
    domain_suffix: &'a str,
}

/// The worker's exposed services, as split deploys plan them, with the peer addresses of `peers`: the worker listens
/// on its address toward the web node and admits only that web node. Ports stay, so no other Instance's port moves.
fn rebind_services(services: &[ExposedService], peers: &SplitPeers) -> Vec<ExposedService> {
    services
        .iter()
        .map(|svc| ExposedService {
            listen_ip: peers.worker_peer_v4,
            web_peer_ip: Some(peers.web_peer_v4),
            ..svc.clone()
        })
        .collect()
}

/// The `instance.split_worker_cutover` params of a split transfer's `phase` on the retained worker.
fn worker_cutover(
    plan: &Plan,
    release: &Production,
    phase: SplitCutoverPhase,
    services: &[ExposedService],
) -> Value {
    let mut params = json!({
        "phase": phase,
        "instance_id": plan.instance_id,
        "commit": release.commit,
        "transfer": plan.transfer,
    });
    if phase == SplitCutoverPhase::QuiescePrevious {
        params["previous"] = json!(release.commit);
    }
    if !services.is_empty() {
        params["exposed_services"] = json!(services);
    }
    params
}

/// A split transfer's first step on the retained worker: its live release must be the recorded one; the worker and
/// the destination trust each other for the next deploy's push; then its work is journaled once and quiesced.
async fn quiesce_worker(
    state: &AppState,
    plan: &Plan,
    release: &Production,
    retained: &Retained<'_>,
) -> Result<(), JobError> {
    let worker = retained.node;
    if load_step(STEP_WORKER_QUIESCE).await?.is_some() {
        return Ok(());
    }
    require_online(state, worker).await?;
    let read = send_step(
        state,
        worker,
        action::INSTANCE_RELEASE_READ,
        "worker-read",
        json!({"instance_id": plan.instance_id, "role": ReleaseRole::Worker}),
    )
    .await?;
    if read["live"].as_str() != Some(release.commit.as_str()) {
        return Err(JobError::coded(
            "deployment.selection_invalid",
            format_args!(
                "the worker node {worker} serves {}, not the recorded live release {}",
                read["live"], release.commit
            ),
        ));
    }
    super::production::converge_peer_trust(
        state,
        worker,
        &plan.destination,
        &retained.peers,
        ("peer-identity", "peer-trust"),
    )
    .await?;
    record_step(STEP_WORKER_QUIESCE_STARTED, &json!({})).await?;
    send_step(
        state,
        worker,
        action::INSTANCE_SPLIT_WORKER_CUTOVER,
        "worker-quiesce",
        worker_cutover(plan, release, SplitCutoverPhase::QuiescePrevious, &[]),
    )
    .await?;
    record_step(STEP_WORKER_QUIESCE, &json!({})).await?;
    Ok(())
}

/// Rebinds the quiesced worker's exposed services to the destination (a repeated `quiesce_previous` of the same
/// transfer keeps the journaled work). The import's web `.env` and access name them.
async fn rebind_worker(
    state: &AppState,
    plan: &Plan,
    release: &Production,
    retained: &Retained<'_>,
) -> Result<(), JobError> {
    if load_step(STEP_WORKER_REBIND).await?.is_some() {
        return Ok(());
    }
    let services = &retained.services;
    if !services.is_empty() {
        send_step(
            state,
            retained.node,
            action::INSTANCE_SPLIT_WORKER_CUTOVER,
            "worker-rebind",
            worker_cutover(plan, release, SplitCutoverPhase::QuiescePrevious, services),
        )
        .await?;
    }
    let done = json!({"exposed_services": services});
    Ok(record_step(STEP_WORKER_REBIND, &done).await?)
}

fn recorded_services(step: &Value) -> Result<Vec<ExposedService>, JobError> {
    serde_json::from_value(step["exposed_services"].clone())
        .map_err(|e| JobError::from(format!("read the recorded worker services: {e}")))
}

/// The rest of a production `instance.transfer_import`: what the destination installs and checks before its release
/// serves. `environment` holds the rendered `.env`: a secret, sealed in the order and never recorded. A split web
/// release takes no Processes or Schedules, and its `.env` and access reach the worker's services.
#[expect(
    clippy::too_many_arguments,
    reason = "the import's fields come from the plan, the Instance and the destination's rendering"
)]
async fn production_import(
    import: &mut Value,
    i: &Instance,
    p: &crate::db::projects::Project,
    release: &Production,
    web: Value,
    environment: &Map<String, Value>,
    access: Value,
    split: Option<&SplitWeb<'_>>,
) -> Result<(), JobError> {
    if web.is_null() {
        return Err(JobError::coded(
            "deployment.not_ready",
            "a production Instance serves web pages",
        ));
    }
    if let Some(split) = split {
        let fields = json!({
            "commit": release.commit,
            "artifact": release.artifact,
            "application": instances::application(i, p),
            "web": web,
            "routes": super::production::release_routes(i).await?,
            "health_path": orbit_proto::production::HEALTH_PATH,
            "environment": instances::render_env(&split_services::web_environment(
                environment,
                i.id,
                split.domain_suffix,
                split.worker_peer,
                &split.services,
            )),
            "processes": [],
            "schedules": [],
            "access": split_services::merge_web_access(
                access,
                i.id,
                split.domain_suffix,
                split.worker_peer,
                &split.services,
            ),
        });
        if let (Some(import), Value::Object(fields)) = (import.as_object_mut(), fields) {
            import.extend(fields);
        }
        return Ok(());
    }
    // The Instance's Processes as they are recorded: the destination installs them and starts the running ones.
    let processes: Vec<_> =
        db::processes::list_processes(&db::processes::Owner::Instance(i.id), None, usize::MAX >> 1)
            .await
            .map_err(db_err)?
            .into_iter()
            .filter(|p| p.status != "removing")
            .collect();
    let fields = json!({
        "commit": release.commit,
        "artifact": release.artifact,
        "application": instances::application(i, p),
        "web": web,
        "routes": super::production::release_routes(i).await?,
        "health_path": orbit_proto::production::HEALTH_PATH,
        "environment": instances::render_env(environment),
        "processes": super::processes::instance_params(&processes),
        "schedules": super::schedules::release_definitions(i, p).await?,
        "access": access,
    });
    if let (Some(import), Value::Object(fields)) = (import.as_object_mut(), fields) {
        import.extend(fields);
    }
    Ok(())
}

/// The container and address the import answered.
fn imported_container(imported: &Value) -> Result<(String, String), String> {
    let field = |k: &str| {
        imported[k]
            .as_str()
            .map(str::to_owned)
            .ok_or(format!("import: the answer has no {k}"))
    };
    Ok((field("container")?, field("address")?))
}

/// The work after cutover, tried [`AFTER_CUTOVER_ATTEMPTS`] times. When every attempt fails, the transfer fails as
/// `instance.transfer_incomplete` and leaves the Instance on the destination with whatever already moved.
async fn after_cutover(
    state: &AppState,
    plan: &Plan,
    mut cluster: Option<super::cluster_routes::RouteChanges<'_>>,
) -> JobResult {
    let mut last = None;
    for attempt in 0..AFTER_CUTOVER_ATTEMPTS {
        if attempt > 0 {
            tokio::time::sleep(retry_delay(attempt)).await;
        }
        match finish_move(state, plan, attempt, cluster.take()).await {
            Ok(out) => return Ok(out),
            Err(StepError::Cleanup(e)) => return Err(e),
            Err(StepError::Retry(e)) => {
                tracing::warn!(attempt, error = %e, "transfer: work after cutover failed; trying again");
                last = Some(e);
            }
        }
    }
    let error = last.map_or_else(|| "no attempt ran".to_owned(), |e| e.to_string());
    Err(JobError::coded(
        "instance.transfer_incomplete",
        format_args!(
            "the Instance runs on {} since the cutover and its old container on {} stays stopped; finishing the move \
             failed: {}",
            plan.destination,
            plan.source,
            orbit_redact::redact_credentials(&error)
        ),
    ))
}

/// Has the destination serve the moved Routes, and then the source let go of them.
async fn move_routes(state: &AppState, plan: &Plan, attempt: u32) -> Result<(), StepError> {
    if load_step(STEP_CONVERGE_DEST).await?.is_none() {
        let step = attempt_step("forward-dest", attempt);
        crate::api::routes::converge_step(state, &plan.destination, &step)
            .await
            .map_err(|e| format!("route on {}: {e}", plan.destination))?;
        record_step(STEP_CONVERGE_DEST, &json!({})).await?;
    }
    if load_step(STEP_CONVERGE_SOURCE).await?.is_none() {
        let step = attempt_step("forward-source", attempt);
        crate::api::routes::converge_step(state, &plan.source, &step)
            .await
            .map_err(|e| format!("route on {}: {e}", plan.source))?;
        record_step(STEP_CONVERGE_SOURCE, &json!({})).await?;
    }
    Ok(())
}

/// One attempt at the work after cutover. Each step records itself, so a later attempt or a resumed Operation goes on
/// from the first step not done.
async fn finish_move(
    state: &AppState,
    plan: &Plan,
    attempt: u32,
    cluster: Option<super::cluster_routes::RouteChanges<'_>>,
) -> Result<Value, StepError> {
    let i = load(plan.instance_id).await?;
    let id = json!(plan.instance_id);
    let exported = load_step(STEP_EXPORT)
        .await?
        .ok_or_else(|| "the transfer recorded no export".to_owned())?;
    let imported = load_step(STEP_IMPORT)
        .await?
        .ok_or_else(|| "the transfer recorded no import".to_owned())?;
    let (container, address) = imported_container(&imported)?;
    let revocations = load_conn_revocations().await?.unwrap_or_default();
    // The admission of the whole move lasts, so this waits for nothing. Only a transfer that an earlier release began has to ask for it
    // now, before it holds a Cluster.
    let admission = paths::admit_again(state, &[&plan.destination]).await?;
    // Once the Routes are where they belong, a later attempt needs no Cluster and changes no Caddy: a worker may be waiting for it.
    if load_step(STEP_ROUTES).await?.is_none() {
        let cluster = match cluster {
            Some(held) => held,
            None => plan.lock_routes(state).await?,
        };
        move_routes(state, plan, attempt).await?;
        cluster.refresh().await?;
        record_step(STEP_ROUTES, &json!({})).await?;
    }
    if let (Some(worker), Some(release)) = (plan.worker_node(), &plan.production)
        && load_step(STEP_WORKER_RESTORE).await?.is_none()
    {
        // The worker restarts, once, the work its quiesce stopped, serving the destination.
        let services = match load_step(STEP_WORKER_REBIND).await? {
            Some(done) => recorded_services(&done)?,
            None => Vec::new(),
        };
        send_step(
            state,
            worker,
            action::INSTANCE_SPLIT_WORKER_CUTOVER,
            &attempt_step("worker-restore", attempt),
            worker_cutover(plan, release, SplitCutoverPhase::RestoreQuiesced, &services),
        )
        .await?;
        // The destination serves: the source needs the worker's services no more.
        let step = attempt_step("worker-grants", attempt);
        let (id, web) = (plan.instance_id, &plan.destination);
        super::production::settle_rebind(state, id, web, worker, &step).await;
        record_step(STEP_WORKER_RESTORE, &json!({})).await?;
    }
    if let Some(port) = plan.conn_to {
        if load_step(STEP_CONN_REVOKE_DEST).await?.is_none() {
            conn::revoke_transfer(
                state,
                plan.instance_id,
                &plan.destination,
                &attempt_step("destination", attempt),
                &revocations,
            )
            .await?;
            record_step(STEP_CONN_REVOKE_DEST, &json!({})).await?;
        }
        if load_step(STEP_PUBLISH_CONN).await?.is_none() {
            send_step(
                state,
                &plan.destination,
                action::INSTANCE_TRANSFER_PUBLISH_CONN,
                &attempt_step("publish-conn", attempt),
                json!({
                    "instance_id": id,
                    "conn": instances::conn_publication(&i, &plan.destination, port).await?,
                }),
            )
            .await?;
            record_step(STEP_PUBLISH_CONN, &json!({})).await?;
        }
    }
    // Everything that uses a way of the move is written, and what stopped for it is at work.
    drop(admission);
    paths::end_lasting(state).await;
    // The Instance has moved: a failed cleanup no longer rolls it back.
    super::cancel::settling(send_step(
        state,
        &plan.source,
        action::INSTANCE_DESTROY,
        "cleanup",
        plan.flavored(json!({"instance_id": id})),
    ))
    .await
    .map_err(|e| {
        StepError::Cleanup(JobError::coded(
            "instance.transfer_cleanup_failed",
            format_args!(
                "the Instance runs on {}, but its old container or release on {} stays: {e}",
                plan.destination, plan.source
            ),
        ))
    })?;
    // The old container is gone: the transfer settles and lets go of the ports it held.
    forget_revoked(&revocations)
        .await
        .map_err(|error| StepError::Cleanup(error.into()))?;
    release_ports(plan.instance_id)
        .await
        .map_err(|error| StepError::Cleanup(error.into()))?;
    let mut out = json!({
        "instance_id": plan.instance_id,
        "source": plan.source,
        "destination": plan.destination,
        "container": container,
        "address": address,
        "bytes": exported["bytes"],
    });
    if let Some(release) = &plan.production {
        out["flavor"] = json!(PRODUCTION_FLAVOR);
        out["live"] = json!(release.commit);
        out["artifact"] = json!(release.artifact);
        if let Some(worker) = &release.worker_node {
            out["worker_node"] = json!(worker);
        }
    }
    Ok(out)
}

async fn release_port(instance_id: i64, node: &str, port: u16) -> Result<(), String> {
    db::transaction(async |_| cdb::release_port(instance_id, node, port).await)
        .await
        .map_err(db_err)
}

async fn release_ports(instance_id: i64) -> Result<(), String> {
    db::transaction(async |_| cdb::release_ports(instance_id).await)
        .await
        .map_err(db_err)
}

/// The cutover: moves the authority and records a stable batch of HTTP revocations before publication on the
/// destination, in one transaction that also records `STEP_CUTOVER`. The Conn record takes the port held on the
/// destination, and the source's port stays held until the transfer settles.
async fn move_records(
    plan: &Plan,
    container: &str,
    address: &str,
    (environment, access, leftovers): (&Map<String, Value>, &Value, &attach::Leftovers),
) -> Result<(), JobError> {
    let conn_target = match plan.conn_to {
        Some(port) => Some((instances::conn_host(&plan.destination).await?, port)),
        None => None,
    };
    let now = Utc::now();
    let mut unavailable_port = None;
    let moved = db::transaction(async |_| {
        idb::move_to(plan.instance_id, &plan.destination, container, address, now).await?;
        idb::set_environment(plan.instance_id, environment, now).await?;
        db::held_paths::move_web(plan.instance_id, &plan.source, &leftovers.carried).await?;
        let web = db::websockets::Side::Web;
        attach::bind_listener(plan.instance_id, web, &plan.destination, access).await?;
        // Only the live release moved: the destination keeps no `old` until its next deploy. For a split Instance this
        // clears `old` for both halves, so a paired rollback never selects a worker release whose web half stayed on
        // the source.
        if let Some(release) = &plan.production {
            idb::set_release(
                plan.instance_id,
                &idb::Release {
                    container: Some(container),
                    address: Some(address),
                    live: Some(&release.commit),
                    old: None,
                    artifact: Some(&release.artifact),
                },
                now,
            )
            .await?;
        }
        let revocations = match conn_target {
            Some((ref host, port)) => {
                cdb::relocate(plan.instance_id, &plan.destination, host, port, now)
                    .await
                    .inspect_err(|_| unavailable_port = Some(port))?;
                cdb::release_port(plan.instance_id, &plan.destination, port).await?;
                if let Some(from) = plan.conn_from {
                    cdb::hold_port(plan.instance_id, &plan.source, from, now).await?;
                }
                conn::transfer_removed(plan.instance_id, &plan.destination).await?
            }
            None => Vec::new(),
        };
        if let Some(op) = current_operation() {
            let step = |key| scoped_step(key);
            db::put_operation_step(op, &step(STEP_MOVE_INSTANCE), &json!({}), now).await?;
            if conn_target.is_some() {
                let revocations = json!(&revocations);
                db::put_operation_step(op, &step(STEP_CONN_REVOCATIONS), &revocations, now).await?;
            }
            db::put_operation_step(op, &step(STEP_CUTOVER), &json!({}), now).await?;
        }
        Ok(())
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
    db::transaction(async |_| cdb::delete_revocations(revocations).await)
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
                Some(_) => Some(instances::conn_host(&plan.source).await?),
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
            crate::api::routes::converge_step(state, &plan.destination, "rollback-dest").await?;
            record_step(STEP_ROLLBACK_CONVERGE_DEST, &json!({})).await?;
        }
        if load_step(STEP_ROLLBACK_CONVERGE_SOURCE).await?.is_none() {
            crate::api::routes::converge_step(state, &plan.source, "rollback-source").await?;
            record_step(STEP_ROLLBACK_CONVERGE_SOURCE, &json!({})).await?;
        }
        cluster.refresh().await?;
    }
    // The export leaves both nodes, or their buckets.
    let receipt = load_step(STEP_EXPORT).await?;
    crate::bulk::withdraw(
        state,
        &plan.source,
        &plan.destination,
        &plan.transfer,
        receipt.as_ref(),
    )
    .await?;
    if imported && load_step(STEP_ROLLBACK_DESTROY).await?.is_none() {
        send_step(
            state,
            &plan.destination,
            action::INSTANCE_DESTROY,
            "rollback-destroy",
            plan.flavored(json!({"instance_id": plan.instance_id})),
        )
        .await?;
        record_step(STEP_ROLLBACK_DESTROY, &json!({})).await?;
    }
    // Once cutover never happened and the destination container is absent (never imported or just
    // destroyed), release the destination's held Conn port immediately so a later failure restoring
    // or waking the source cannot leak it permanently.
    if !moved && let Some(port) = plan.conn_to {
        release_port(plan.instance_id, &plan.destination, port).await?;
    }
    if load_step(STEP_ROLLBACK_RESTORE).await?.is_none() {
        // The export dropped the source NIC's reservation: the restore reserves the recorded address again.
        let mut restore = json!({"instance_id": plan.instance_id, "transfer": plan.transfer, "address": plan.address});
        if plan.production.is_some() {
            // The source's live release serves again: readiness, the upstream, then the work its drain stopped.
            let (i, p) = instances::load(plan.instance_id).await?;
            restore = plan.flavored(restore);
            restore["application"] = json!(instances::application(&i, &p));
            restore["routes"] = json!(super::production::release_routes(&i).await?);
            restore["health_path"] = json!(orbit_proto::production::HEALTH_PATH);
        }
        send_step(
            state,
            &plan.source,
            action::INSTANCE_TRANSFER_RESTORE,
            "rollback-restore",
            restore,
        )
        .await?;
        record_step(STEP_ROLLBACK_RESTORE, &json!({})).await?;
    }
    if let (Some(worker), Some(release)) = (plan.worker_node(), &plan.production)
        && load_step(STEP_WORKER_QUIESCE_STARTED).await?.is_some()
        && load_step(STEP_ROLLBACK_WORKER_RESTORE).await?.is_none()
    {
        // The source web release serves again: the worker's services admit it again, then its work restarts once.
        // A rebind sent before its record was written moved them, so they are always bound to the source again.
        let peers = split_services::resolve_split_peers(&plan.source, worker).await?;
        let current = split_services::read_worker_exposed_services(
            state,
            plan.instance_id,
            worker,
            Some("rollback-worker-services"),
        )
        .await?;
        let services = rebind_services(&current, &peers);
        send_step(
            state,
            worker,
            action::INSTANCE_SPLIT_WORKER_CUTOVER,
            "rollback-worker-restore",
            worker_cutover(plan, release, SplitCutoverPhase::RestoreQuiesced, &services),
        )
        .await?;
        let (id, step) = (plan.instance_id, "rollback-worker-grants");
        super::production::settle_rebind(state, id, &plan.source, worker, step).await;
        record_step(STEP_ROLLBACK_WORKER_RESTORE, &json!({})).await?;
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
    // A production restore checked readiness and pointed the upstream back itself.
    if plan.production.is_none() && load_step(STEP_ROLLBACK_WAKE).await?.is_none() {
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
    power::record_awake(state, &i).await?;
    // The source serves again: the ports the transfer held go.
    release_ports(plan.instance_id).await.map_err(Into::into)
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
            production: None,
        };
        assert_eq!(Plan::from_input(&plan.input()), Some(plan.clone()));
        assert!(plan.input().get("flavor").is_none());
        let production = Plan {
            conn_from: None,
            conn_to: None,
            production: Some(Production {
                commit: "1".repeat(40),
                artifact: format!("sha256:{}", "a".repeat(64)),
                worker_node: None,
            }),
            ..plan.clone()
        };
        assert!(production.input().get("worker_node").is_none());
        assert_eq!(production.input()["flavor"], "production");
        assert_eq!(
            Plan::from_input(&production.input()),
            Some(production.clone())
        );
        // A split transfer records the worker it keeps; an input without one is a single-node transfer.
        let split = Plan {
            production: Some(Production {
                worker_node: Some("w".into()),
                ..production.production.clone().unwrap()
            }),
            ..production.clone()
        };
        assert_eq!(split.input()["worker_node"], "w");
        assert_eq!(Plan::from_input(&split.input()), Some(split.clone()));
        let mut bad_worker = split.input();
        bad_worker["worker_node"] = json!(7);
        assert_eq!(Plan::from_input(&bad_worker), None);
        let mut unknown = production.input();
        unknown["flavor"] = json!("staging");
        assert_eq!(Plan::from_input(&unknown), None);
        let mut partial = production.input();
        partial["artifact"] = Value::Null;
        assert_eq!(Plan::from_input(&partial), None);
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

    /// A rebound service keeps its kind, unit and ports, and takes the peer addresses toward the new web node.
    #[test]
    fn rebinding_keeps_the_worker_ports() {
        use orbit_proto::production::ExposedServiceKind;
        use std::net::{IpAddr, Ipv4Addr};

        let svc = ExposedService {
            kind: ExposedServiceKind::Nightwatch,
            unit_name: "orbit-process-4-nightwatch.service".into(),
            listen_ip: Ipv4Addr::new(10, 0, 0, 5),
            host_port: 24_001,
            container_port: 2_407,
            web_peer_ip: Some(Ipv4Addr::new(10, 0, 0, 6)),
        };
        let addr = |ip: Ipv4Addr| orbit_hub_core::lan::PeerAddress {
            ip: IpAddr::V4(ip),
            is_lan: true,
        };
        let peers = SplitPeers {
            web_peer: addr(Ipv4Addr::new(10, 0, 0, 7)),
            web_peer_v4: Ipv4Addr::new(10, 0, 0, 7),
            web_incus_port: 8_444,
            worker_peer: addr(Ipv4Addr::new(10, 0, 0, 8)),
            worker_peer_v4: Ipv4Addr::new(10, 0, 0, 8),
        };
        let rebound = rebind_services(std::slice::from_ref(&svc), &peers);
        assert_eq!(
            rebound,
            [ExposedService {
                listen_ip: Ipv4Addr::new(10, 0, 0, 8),
                web_peer_ip: Some(Ipv4Addr::new(10, 0, 0, 7)),
                ..svc
            }]
        );
    }
}
