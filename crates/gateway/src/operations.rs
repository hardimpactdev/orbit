//! Operations: recorded, async units of work. A start records the Operation as `running`,
//! spawns its job and returns at once; the job's outcome finishes it.

pub mod attach;
pub mod auto_deploy;
pub(crate) mod cancel;
pub mod clusters;
pub mod conn;
pub mod converge;
pub mod deployments;
pub mod environment;
pub mod firewall;
pub mod instances;
pub mod interrupt;
pub mod power;
pub mod production;
pub mod progress;
pub mod relocate;
pub mod schedules;
pub mod tools;
pub mod transfer;

use std::{collections::HashMap, future::Future, pin::Pin, sync::Mutex, time::Duration};

use chrono::{DateTime, Utc};
use orbit_proto::{Order, ROLES, action, rpc};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    AppState,
    bootstrap::Target,
    db::{self, Operation, Status},
    presence::Liveness,
};

/// How long the Gateway waits for an agent to answer an action.
pub const ACTION_TIMEOUT: Duration = Duration::from_secs(30);

/// How long the Gateway waits for `role.add` and `role.remove`, which download and install software.
pub const ROLE_ACTION_TIMEOUT: Duration = Duration::from_secs(30 * 60);

/// How long the Gateway waits for a whole Instance action that runs no step list: a rollback, a transfer's restore, the
/// Process definitions.
pub const INSTANCE_ACTION_TIMEOUT: Duration = Duration::from_secs(30 * 60);
/// How long the Gateway waits for an Instance action that runs a step list (`instance.create`, `instance.setup`,
/// `instance.deploy`, `instance.destroy`): its steps alone may take an hour together
/// ([`orbit_proto::step_limits::MAX_TOTAL_SECONDS`]), besides the container, checkout, Processes and seed.
pub const STEPS_ACTION_TIMEOUT: Duration = Duration::from_secs(90 * 60);
/// How long the Gateway waits for `instance.transfer_export` and `instance.transfer_import`: the agent gives the Incus
/// export or import and the object store copy up to an hour each.
pub const TRANSFER_ACTION_TIMEOUT: Duration = Duration::from_secs(2 * 60 * 60);
/// How long the Gateway waits for a Process unit change: systemd may wait out a unit's stop
/// timeout before it starts it again.
pub const PROCESS_ACTION_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// How long the Gateway waits for a Docker Process create or update: up to 600 s image pull,
/// 180 s container change, 155 s readiness and health check, and on a failed update up to 180 s
/// rollback plus 155 s restored-container check (1300 s worst case).
pub const DOCKER_PROCESS_ACTION_TIMEOUT: Duration = Duration::from_secs(25 * 60);

/// How long the Gateway waits for `instance.connection_environment`: a device change, a `.env` edit and unit restarts.
pub const ATTACH_ACTION_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// The room a production `instance.release_environment` gets above its agent's command waits
/// ([`orbit_proto::release_limits::environment_worst_case`]): the release inventory, the `.env` write and the
/// configuration-cache check.
pub const RELEASE_ENVIRONMENT_MARGIN: Duration = Duration::from_secs(2 * 60);

/// How long the Gateway waits for `database_server.create`: an image pull, the first start, a login and the restart
/// without the password.
pub const DATABASE_SERVER_ACTION_TIMEOUT: Duration = Duration::from_secs(15 * 60);

/// The longest node RPC: a database login and up to five 25-second statements, plus time to deliver the reply.
/// The node's reply permission uses the same budget, and the HTTP routes allow extra time around the RPC.
pub const DATABASE_READ_TIMEOUT: Duration = Duration::from_secs(150);

/// How long the Gateway waits for a `database.write` order.
pub const DATABASE_SQL_ACTION_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// How long the Gateway waits for a `database.import` order: the load's hard limit
/// ([`orbit_proto::database_limits::IMPORT_LOAD`], its rollback and recount included) and two minutes to pull the
/// order and send the receipt.
pub const DATABASE_IMPORT_ACTION_TIMEOUT: Duration =
    orbit_proto::database_limits::IMPORT_LOAD.saturating_add(Duration::from_secs(120));

/// How long the Gateway waits for `database_user.create`: three logins and the role, grant and
/// check statements, each at its 30 s limit.
pub const DATABASE_USER_ACTION_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// How long the Gateway waits for `database_server.destroy` to remove its Docker containers.
pub const DATABASE_SERVER_DESTROY_ACTION_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// The part of a `database.create`, `database.register`, `database.test_clean` or
/// `database.destroy` budget that does not grow with the databases and logins it touches.
pub const DATABASE_POOL_ACTION_BASE: Duration = Duration::from_secs(15 * 60);

/// What each database or login a `database.create`, `database.register`, `database.test_clean`
/// or `database.destroy` touches adds to its budget: a login and its statements, each at its 30 s
/// limit.
pub const DATABASE_POOL_ACTION_PER_NAME: Duration = Duration::from_secs(5 * 60);

/// How long the Gateway waits for the agent to bind the Instance listener through Caddy.
pub const WEBSOCKET_LISTENER_TIMEOUT: Duration = Duration::from_secs(90);

/// How long instance.sleep or instance.wake may take: a sleep reclaims the container's memory, and a wake waits up to
/// 300 s for the web to answer.
pub const POWER_ACTION_TIMEOUT: Duration = Duration::from_secs(6 * 60);

/// The answer timeout for an action kind.
pub fn action_timeout(kind: &str) -> Duration {
    match kind {
        // node.setup waits for its locks, apt's dpkg lock (up to 300 s) and the package update and install.
        action::NODE_SETUP
        | action::ROLE_ADD
        | action::ROLE_REMOVE
        | action::NODE_CONVERGE
        | action::TOOL_CONVERGE
        | action::TOOL_INSTALL
        | action::TOOL_UPDATE
        | action::TOOL_REMOVE
        | action::TOOL_APT_REPOSITORY_ADD
        | action::CLUSTER_ROUTER_PREPARE
        | action::VPN_CONVERGE
        | action::NODE_WIREGUARD_CONVERGE => ROLE_ACTION_TIMEOUT,
        action::INSTANCE_DEPLOY
        | action::INSTANCE_CREATE
        | action::INSTANCE_SETUP
        | action::INSTANCE_DESTROY => STEPS_ACTION_TIMEOUT,
        action::INSTANCE_CHECK => orbit_proto::instance_check::TIMEOUT + ACTION_TIMEOUT,
        action::PROJECT_SOURCE
        | action::PROCESS_INSTALL_INSTANCE_DEFINITIONS
        | action::INSTANCE_ROLLBACK
        | action::INSTANCE_TRANSFER_RESTORE => INSTANCE_ACTION_TIMEOUT,
        action::INSTANCE_TASK_EXPORT => orbit_proto::instance_publish::EXPORT_TIMEOUT,
        action::INSTANCE_TASK_MERGE_BASE => Duration::from_mins(5),
        action::INSTANCE_TRANSFER_EXPORT | action::INSTANCE_TRANSFER_IMPORT => {
            TRANSFER_ACTION_TIMEOUT
        }
        action::PROCESS_CREATE
        | action::PROCESS_START
        | action::PROCESS_STOP
        | action::PROCESS_RESTART
        | action::PROCESS_DESTROY
        | action::SCHEDULE_CREATE
        | action::SCHEDULE_ENABLE
        | action::SCHEDULE_DISABLE
        | action::SCHEDULE_DESTROY
        | action::SCHEDULE_INSTALL_INSTANCE_DEFINITIONS => PROCESS_ACTION_TIMEOUT,
        action::PROCESS_UPDATE => DOCKER_PROCESS_ACTION_TIMEOUT,
        action::INSTANCE_SLEEP | action::INSTANCE_WAKE => POWER_ACTION_TIMEOUT,
        // Restarting the Instance's units may take up to 2 minutes.
        action::INSTANCE_CONNECTION_ENVIRONMENT
        | action::INSTANCE_SYNC_ENVIRONMENT
        | action::INSTANCE_MAILPIT_SETUP => ATTACH_ACTION_TIMEOUT,
        action::DATABASE_SERVER_CREATE => DATABASE_SERVER_ACTION_TIMEOUT,
        action::DATABASE_WRITE => DATABASE_SQL_ACTION_TIMEOUT,
        action::DATABASE_IMPORT => DATABASE_IMPORT_ACTION_TIMEOUT,
        action::DATABASE_USER_CREATE => DATABASE_USER_ACTION_TIMEOUT,
        action::DATABASE_SERVER_DESTROY => DATABASE_SERVER_DESTROY_ACTION_TIMEOUT,
        action::DATABASE_CREATE
        | action::DATABASE_REGISTER
        | action::DATABASE_TEST_CLEAN
        | action::DATABASE_DESTROY => database_pool_timeout(1),
        action::WEBSOCKET_LISTENER => WEBSOCKET_LISTENER_TIMEOUT,
        _ => ACTION_TIMEOUT,
    }
}

/// How long the Gateway waits for the answer to a call ([`orbit_proto::rpc`]).
pub fn call_timeout(kind: &str) -> Duration {
    match kind {
        rpc::kind::WEBSOCKET_HEALTH | rpc::kind::DOCKER_PROCESS_STATE => Duration::from_secs(4),
        rpc::kind::NODE_METRICS => Duration::from_millis(800),
        rpc::kind::WEB_METRICS => Duration::from_secs(8),
        <rpc::DependencyScan as rpc::Call>::KIND => Duration::from_secs(10),
        rpc::kind::DATABASE_TABLES | rpc::kind::DATABASE_SCHEMA | rpc::kind::DATABASE_QUERY => {
            DATABASE_READ_TIMEOUT
        }
        _ => ACTION_TIMEOUT,
    }
}

/// The budget of a `database.create`, `database.register`, `database.test_clean` or
/// `database.destroy` that touches `names` databases and logins.
fn database_pool_timeout(names: usize) -> Duration {
    let names = u32::try_from(names.max(1)).unwrap_or(u32::MAX);
    DATABASE_POOL_ACTION_BASE + DATABASE_POOL_ACTION_PER_NAME * names
}

/// The databases and extra logins a database order touches: its `databases` list (at least the
/// one database) and its `users` list.
fn database_names(params: &Value) -> usize {
    let len = |key: &str| {
        params
            .get(key)
            .and_then(Value::as_array)
            .map_or(0, Vec::len)
    };
    len("databases").max(1) + len("users")
}

/// The answer timeout for an order of `kind` with `params`. Docker `process.create` pulls an image
/// and creates the container on the agent, so it uses [`DOCKER_PROCESS_ACTION_TIMEOUT`] while
/// systemd `process.create` keeps [`PROCESS_ACTION_TIMEOUT`]. A database create, register, test
/// clean or destroy grows with the databases and logins it touches.
pub fn order_timeout(kind: &str, params: &Value) -> Duration {
    match kind {
        action::INSTANCE_CREATE
            if params
                .get("seed_archive")
                .is_some_and(|archive| !archive.is_null()) =>
        {
            STEPS_ACTION_TIMEOUT + TRANSFER_ACTION_TIMEOUT
        }
        action::PROCESS_CREATE
            if params.get("runtime").and_then(Value::as_str) == Some("docker") =>
        {
            DOCKER_PROCESS_ACTION_TIMEOUT
        }
        action::DATABASE_CREATE
        | action::DATABASE_REGISTER
        | action::DATABASE_TEST_CLEAN
        | action::DATABASE_DESTROY => database_pool_timeout(database_names(params)),
        action::INSTANCE_RELEASE_ENVIRONMENT => release_environment_timeout(params),
        action::ROUTE_INGRESS_WATCH => orbit_proto::INGRESS_CUTOVER_TIMEOUT + ACTION_TIMEOUT,
        _ => action_timeout(kind),
    }
}

/// The budget of a production `instance.release_environment`: the agent's longest wait for the Processes in its
/// `restart` list, plus [`RELEASE_ENVIRONMENT_MARGIN`].
fn release_environment_timeout(params: &Value) -> Duration {
    let units = params
        .get("restart")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    orbit_proto::release_limits::environment_worst_case(units) + RELEASE_ENVIRONMENT_MARGIN
}

/// Operation kinds.
pub mod kind {
    pub const NODE_ADD: &str = "node.add";
    pub const NODE_REMOVE: &str = "node.remove";
    pub const ROLE_ADD: &str = "node.role_add";
    pub const ROLE_REMOVE: &str = "node.role_remove";
    pub const ACTION: &str = "node.action";
    pub const NODE_CONVERGE: &str = "node.converge";
    pub const PROCESS_CREATE: &str = "process.create";
    pub const PROCESS_START: &str = "process.start";
    pub const PROCESS_STOP: &str = "process.stop";
    pub const PROCESS_RESTART: &str = "process.restart";
    pub const PROCESS_DESTROY: &str = "process.destroy";
    pub const PROCESS_UPDATE: &str = "process.update";
    /// Every kind that changes a Process. An Instance's Process names its Instance as `instance_id` in the input.
    pub const PROCESS: [&str; 6] = [
        PROCESS_CREATE,
        PROCESS_UPDATE,
        PROCESS_START,
        PROCESS_STOP,
        PROCESS_RESTART,
        PROCESS_DESTROY,
    ];
}

pub use orbit_proto::ActionError as JobError;

pub type JobResult = Result<Value, JobError>;

/// A job, boxed so a resumed Operation can pick its kind's job at run time.
pub type Job = Pin<Box<dyn Future<Output = JobResult> + Send>>;

/// The orders of the Operation a job runs for. Each order's id names its Operation, its action kind and its step:
/// `<operation>.<kind>.<step>`. A job that sends one kind more than once in a varying set names each send's step
/// ([`send_step`]); otherwise the step is the count of that kind's earlier sends in the run ([`send_action`]). A job
/// that runs again after a Gateway restart sends the same ids, so the agent's journal answers what already ran, the
/// action in flight is waited for, not run twice, and a journal answer is never another action's result.
struct Steps {
    operation: Uuid,
    sent: Mutex<HashMap<String, u32>>,
    run: std::sync::Arc<cancel::Run>,
}

tokio::task_local! {
    static STEPS: Steps;
}

/// The Operation the current job runs for; none outside an Operation.
pub fn current_operation() -> Option<Uuid> {
    STEPS.try_with(|s| s.operation).ok()
}

/// The result of `step` previously recorded for the current Operation, if it already finished.
pub(crate) async fn load_step(step: &str) -> Result<Option<Value>, String> {
    let Some(op) = current_operation() else {
        return Ok(None);
    };
    Ok(db::operation_step(op, step)
        .await
        .map_err(db_err)?
        .map(|done| done.result))
}

/// Records that the current Operation finished `step` with `result`, so a resumed job skips it
/// or continues an already-started rollback. Never pass secrets in `result`.
pub(crate) async fn record_step(step: &str, result: &Value) -> Result<(), String> {
    if let Some(op) = current_operation() {
        db::put_operation_step(op, step, result, Utc::now())
            .await
            .map_err(db_err)?;
    }
    Ok(())
}

/// The order id of `kind`'s send named `step`, or of its next counted send; a random one outside an Operation.
fn order_id(kind: &str, step: Option<&str>) -> String {
    STEPS
        .try_with(|s| {
            let step = step.map_or_else(
                || {
                    let mut sent = s.sent.lock().expect("sent orders");
                    let n = sent.entry(kind.to_owned()).or_default();
                    *n += 1;
                    (*n - 1).to_string()
                },
                str::to_owned,
            );
            let id = format!("{}.{}.{step}", s.operation, kind.replace('_', "-"));
            debug_assert!(orbit_proto::is_order_id(&id), "invalid order id {id}");
            id
        })
        .unwrap_or_else(|_| Uuid::new_v4().to_string())
}

/// The id of the order of `kind` the current job sends as its step `step`, taken now: for a job that takes its ids before
/// it knows which orders it sends, or sends them concurrently. `step` names the order (letters, digits and `-`, not a
/// number, which [`send_action`]'s count uses), so a resumed job gives each order the id it had before a restart.
pub(crate) fn step_order_id(kind: &str, step: &str) -> String {
    order_id(kind, Some(step))
}

pub mod processes;

/// Records a running Operation and spawns `job` for it.
pub async fn start<Fut>(
    state: &AppState,
    node: &str,
    kind: &str,
    input: Value,
    job: impl FnOnce(AppState) -> Fut,
) -> crate::db::Result<Operation>
where
    Fut: Future<Output = JobResult> + Send + 'static,
{
    let op = record(node, kind, input).await?;
    run(state, op.clone(), job);
    Ok(op)
}

/// Records a running Operation, so a caller can check and record in one transaction. [`run`]
/// then starts its job, after the transaction commits.
pub async fn record(node: &str, kind: &str, input: Value) -> crate::db::Result<Operation> {
    record_with_status(node, kind, input, Status::Running).await
}

/// Holds the Instance as soon as its deploy is admitted, leaving it open to supersession until claimed.
pub(crate) async fn record_queued_deploy(node: &str, input: Value) -> crate::db::Result<Operation> {
    record_with_status(node, instances::DEPLOY, input, Status::Queued).await
}

async fn record_with_status(
    node: &str,
    kind: &str,
    input: Value,
    status: Status,
) -> crate::db::Result<Operation> {
    let op = Operation {
        id: Uuid::new_v4(),
        node: node.into(),
        kind: kind.into(),
        input,
        status,
        result: None,
        error: None,
        error_code: None,
        created_at: Utc::now(),
        finished_at: None,
    };
    db::insert_operation(&op).await?;
    Ok(op)
}

/// The resources a running Operation holds. The input also supplies the keys when durable jobs resume.
pub(crate) fn held_keys(kind: &str, input: &Value) -> Vec<crate::locks::Key> {
    use crate::locks::{Key, ResourceKind};

    let mut keys = instances::held_instances(kind, input);
    keys.extend(crate::api::routes::held_route(kind, input));
    if kind::PROCESS.contains(&kind) || kind == crate::api::instances::node_services::ATTACH {
        keys.extend(input["process"].as_i64().map(processes::key));
    }
    if schedules::ALL.contains(&kind) {
        keys.extend(input["schedule_id"].as_str().map(schedules::key));
    }
    let database_key = |slug: &str| Key::new(ResourceKind::DatabaseConnection, slug);
    match kind {
        relocate::KIND => keys.extend(relocate::held_keys(input)),
        attach::kind::DATABASE_ADD => {
            keys.extend(input["slug"].as_str().map(database_key));
        }
        instances::CREATE => {
            if let Some(databases) = input["databases"].as_array() {
                keys.extend(
                    databases
                        .iter()
                        .filter_map(|d| d["slug"].as_str())
                        .map(database_key),
                );
            }
        }
        _ => {}
    }
    keys
}

/// Registers what running `op` holds ([`held_keys`]) in the lock map, right away so the next
/// admission sees them. A rollback of the transaction that records `op` drops them; its end releases them
/// ([`db::finish_operation`]).
pub(crate) async fn hold(op: &Operation) -> crate::db::Result<()> {
    if !op.status.is_open() {
        return Ok(());
    }
    let keys = held_keys(&op.kind, &op.input);
    if keys.is_empty() {
        return Ok(());
    }
    // A tool run of the Gateway binary has no state and runs no Operation.
    let Ok(state) = laravel::container::resolve::<AppState>().await else {
        return Ok(());
    };
    state.locks.hold(op.id, &op.kind, &keys);
    let pending = PendingHold {
        locks: state.locks.clone(),
        id: op.id,
        kept: false,
    };
    laravel::db::after_commit(move || {
        let mut pending = pending;
        pending.kept = true;
        std::future::ready(Ok(()))
    })
    .await
}

/// The holds of an Operation whose record has not committed yet: dropped unkept (the transaction rolled back and
/// discarded the after-commit work holding it), it releases them.
struct PendingHold {
    locks: crate::locks::Locks,
    id: Uuid,
    kept: bool,
}

impl Drop for PendingHold {
    fn drop(&mut self) {
        if !self.kept {
            self.locks.release(self.id);
        }
    }
}

/// Spawns the job of an Operation [`record`] stored.
pub fn run<Fut>(state: &AppState, op: Operation, job: impl FnOnce(AppState) -> Fut)
where
    Fut: Future<Output = JobResult> + Send + 'static,
{
    drop(spawn(state, op, job(state.clone())));
}

/// Runs a recorded short Operation for a request that returns its completed result.
pub(crate) async fn run_and_wait<Fut>(
    state: &AppState,
    op: Operation,
    job: impl FnOnce(AppState) -> Fut,
) -> Result<Operation, tokio::task::JoinError>
where
    Fut: Future<Output = JobResult> + Send + 'static,
{
    spawn(state, op, job(state.clone())).await
}

/// Runs a local job whose external effects must finish before the lock can be released.
/// It has no cancellable agent orders or steps to resume.
pub(crate) fn run_local(
    mut op: Operation,
    job: impl Future<Output = JobResult> + Send + 'static,
    lock: orbit_extension::HostLock,
) {
    laravel::task::spawn(async move {
        let _lock = lock;
        finish(&mut op, job.await).await;
    });
}

/// Runs an internal job with the normal order and cancellation context.
pub(crate) fn run_internal(
    state: &AppState,
    mut op: Operation,
    job: impl Future<Output = JobResult> + Send + 'static,
    lock: orbit_extension::HostLock,
) {
    spawn_job(state, op.id, async move {
        let _lock = lock;
        finish(&mut op, job.await).await;
    });
}

fn spawn(
    state: &AppState,
    mut op: Operation,
    job: impl Future<Output = JobResult> + Send + 'static,
) -> tokio::task::JoinHandle<Operation> {
    let id = op.id;
    spawn_job(state, id, async move {
        if op.status == Status::Queued {
            match db::claim_operation(id).await {
                Ok(true) => op.status = Status::Running,
                Ok(false) => return op,
                Err(err) => {
                    finish(&mut op, Err(db_err(err).into())).await;
                    return op;
                }
            }
        }
        finish(&mut op, job.await).await;
        op
    })
}

/// Runs node work first, then commits the candidate records and the Operation's success together.
pub(crate) fn run_committing<T, Job, Commit>(
    state: &AppState,
    mut op: Operation,
    job: impl FnOnce(AppState) -> Job,
    commit: impl FnOnce(T) -> Commit + Send + 'static,
) where
    T: Send + 'static,
    Job: Future<Output = Result<T, JobError>> + Send + 'static,
    Commit: Future<Output = db::Result<Value>> + Send + 'static,
{
    let job = job(state.clone());
    drop(spawn_job(state, op.id, async move {
        let error = match job.await {
            Ok(candidate) => {
                let result = db::transaction(async |_| {
                    let result = commit(candidate).await?;
                    conclude(&mut op, Ok(result));
                    db::finish_operation_in_tx(&op).await
                })
                .await;
                match result {
                    Ok(()) => return,
                    Err(error) => {
                        if let Err(release) = interrupt::release(&op).await {
                            tracing::error!(%release, id = %op.id, "release records after commit failed");
                        }
                        db_err(error).into()
                    }
                }
            }
            Err(error) => error,
        };
        finish(&mut op, Err(error)).await;
    }));
}

fn spawn_job<T: Send + 'static>(
    state: &AppState,
    operation: Uuid,
    job: impl Future<Output = T> + Send + 'static,
) -> tokio::task::JoinHandle<T> {
    let guard = state.operation_runs.register(operation);
    let steps = Steps {
        operation,
        sent: Mutex::default(),
        run: std::sync::Arc::clone(&guard.run),
    };
    // laravel's task carries the application context, so the job's queries reach the database.
    laravel::task::spawn(STEPS.scope(steps, async move {
        let _guard = guard;
        job.await
    }))
}

async fn finish(op: &mut Operation, outcome: JobResult) {
    if op.kind == crate::gateway_release::KIND {
        if let Err(err) = finish_gateway_release(op, outcome).await {
            tracing::error!(%err, id = %op.id, "store Gateway release outcome");
        }
        return;
    }
    conclude(op, outcome);
    if let Err(err) = db::finish_operation(op).await {
        tracing::error!(%err, id = %op.id, "store operation outcome");
    }
}

/// The release and its Operation settle together, including the swap outcome when it failed.
async fn finish_gateway_release(op: &mut Operation, outcome: JobResult) -> db::Result<()> {
    use crate::gateway_release::{Outcome, ResultRecord, automation, records};

    let (result, job_error) = match outcome {
        Ok(value) => (
            serde_json::from_value::<ResultRecord>(value)
                .map_err(|err| laravel::Error::msg(err.to_string()))?,
            None,
        ),
        Err(err) => (
            ResultRecord::failed(err.code(), err.message().to_owned()),
            Some(err),
        ),
    };
    let value = json!(result);
    if result.outcome == Outcome::Verified {
        conclude(op, Ok(value));
    } else {
        let error = job_error.unwrap_or_else(|| {
            let code = result
                .error_code
                .as_deref()
                .unwrap_or(crate::gateway_release::FAILED);
            let message = result
                .message
                .as_deref()
                .unwrap_or("Gateway release failed.");
            JobError::coded(code, message)
        });
        conclude(op, Err(error));
        op.result = Some(value);
    }
    let finished = op.finished_at.unwrap_or_else(Utc::now);
    db::transaction(async |_| {
        records::finish(op.id, &result, finished).await?;
        if let Some(record) = records::by_operation(op.id).await? {
            automation::settled(&op.node, &record).await?;
        }
        db::finish_operation_in_tx(op).await
    })
    .await
}

/// Ends `op` with its job's outcome and logs it. Failure text and the named command-output fields in
/// `Ok` results ([`orbit_redact::COMMAND_OUTPUT_FIELDS`]) are redacted with
/// [`orbit_redact::redact_credentials`], so a secret in a failed step's output (an agent's stderr,
/// an SSH bootstrap error, or a converge step error) reaches neither the log, the store, nor
/// `operation:show`. Data results (such as `database.read` rows) stay intact.
fn conclude(op: &mut Operation, outcome: JobResult) {
    let outcome = if outcome.is_ok() && cancel::stopped() {
        Err(rpc::cancelled())
    } else {
        outcome
    };
    match outcome {
        Ok(mut result) => {
            let kind = if op.kind == kind::ACTION {
                op.input["kind"].as_str().unwrap_or(&op.kind)
            } else {
                &op.kind
            };
            orbit_redact::redact_command_output(kind, &mut result);
            op.status = Status::Succeeded;
            op.result = (!result.is_null()).then_some(result);
            op.error = None;
            op.error_code = None;
        }
        Err(error) => {
            op.status = if error.code() == rpc::CANCELLED {
                Status::Cancelled
            } else {
                Status::Failed
            };
            op.result = None;
            op.error = Some(orbit_redact::redact_credentials(error.message()));
            op.error_code = Some(error.code().into());
        }
    }
    op.finished_at = Some(Utc::now());
    tracing::info!(id = %op.id, kind = %op.kind, node = %op.node, status = op.status.as_str(), error = ?op.error, "operation finished");
}

/// The Operation kinds a Gateway restart resumes. Agent jobs resend under the same order IDs and
/// read the agent's journal. The Gateway release job reads the transient swap unit's journal.
/// Every other kind ends at restart as `failed` ([`interrupt`]).
pub const DURABLE: [&str; 7] = [
    kind::NODE_ADD,
    instances::CREATE,
    instances::DEPLOY,
    transfer::TRANSFER,
    kind::NODE_CONVERGE,
    relocate::KIND,
    crate::gateway_release::KIND,
];

/// The job of a running durable Operation ([`DURABLE`]), rebuilt from what the Operation stored. None for a short
/// kind, a malformed input, or nodes another job holds.
fn resumable(state: &AppState, op: &Operation) -> Option<Job> {
    let s = state.clone();
    let int = |key: &str| op.input[key].as_i64();
    Some(match op.kind.as_str() {
        kind::NODE_ADD => {
            let target: Target = serde_json::from_value(op.input.clone()).ok()?;
            let claim = state
                .locks
                .try_claim_all(
                    crate::locks::ResourceKind::Node,
                    std::slice::from_ref(&op.node),
                )
                .ok()?;
            let started = op.created_at;
            let check_in_deadline = started + state.node_add_timeout;
            Box::pin(async move {
                let res = node_add(s, target, started, check_in_deadline).await;
                drop(claim);
                res
            })
        }
        instances::CREATE => {
            let databases: Vec<instances::AttachDatabase> = match op.input.get("databases") {
                None | Some(Value::Null) => Vec::new(),
                Some(v) => serde_json::from_value(v.clone()).ok()?,
            };
            let files = match op.input.get("agent_home_files") {
                None | Some(Value::Null) => None,
                Some(v) => Some(serde_json::from_value(v.clone()).ok()?),
            };
            Box::pin(instances::create(
                s,
                int("instance_id")?,
                op.input
                    .get("seed_archive")
                    .filter(|v| !v.is_null())
                    .cloned(),
                databases,
                files,
            ))
        }
        instances::DEPLOY => Box::pin(instances::deploy(
            s,
            int("instance_id")?,
            op.input["commit"].as_str().map(str::to_owned),
            op.input["origin"]
                .as_str()
                .unwrap_or(crate::db::deployments::origin::MANUAL)
                .to_owned(),
        )),
        transfer::TRANSFER => {
            let plan = transfer::Plan::from_input(&op.input)?;
            Box::pin(async move { transfer::transfer(s, plan).await })
        }
        kind::NODE_CONVERGE => return converge::resume(state, op),
        relocate::KIND => return relocate::resume(state, op),
        crate::gateway_release::KIND => crate::gateway_release::job(&s, op),
        _ => return None,
    })
}

/// Rebuilds a running durable Operation's job on Gateway start.
async fn resume_job(state: &AppState, op: &Operation) -> crate::db::Result<Option<Job>> {
    Ok(resumable(state, op))
}

/// After a Gateway restart: every running durable Operation runs again and waits for the orders it already sent;
/// every other one ends `failed` with [`interrupt::ERROR`], and its records take the state its failure path leaves
/// ([`interrupt::release`]), so its caller runs it again.
pub async fn resume(state: &AppState) -> crate::db::Result<()> {
    let running = db::running_operations().await?;
    // Every running Operation holds its resources again before any job starts; one that cannot resume releases them
    // when it is marked failed.
    for op in &running {
        state
            .locks
            .hold(op.id, &op.kind, &held_keys(&op.kind, &op.input));
    }
    for mut op in running {
        let job = if DURABLE.contains(&op.kind.as_str()) {
            resume_job(state, &op).await?
        } else {
            None
        };
        if let Some(job) = job {
            tracing::info!(id = %op.id, kind = %op.kind, node = %op.node, "resuming operation");
            drop(spawn(state, op, job));
        } else {
            tracing::info!(id = %op.id, kind = %op.kind, node = %op.node, "operation interrupted by the restart");
            op.status = Status::Failed;
            op.error = Some(interrupt::ERROR.into());
            op.error_code = Some(interrupt::CODE.into());
            op.finished_at = Some(Utc::now());
            // Keep the Operation eligible for recovery until its records are out of their in-progress states.
            interrupt::release(&op).await?;
            db::finish_operation(&op).await?;
        }
    }
    db::processes::fail_unfinished(Utc::now()).await?;
    Ok(())
}

/// Point-in-time liveness of `node` from the Gateway's single liveness rule; `None` when no node
/// has that name.
pub(crate) async fn node_liveness(
    state: &AppState,
    node: &str,
) -> Result<Option<Liveness>, String> {
    Ok(load_node(node).await?.map(|n| state.presence.of(&n)))
}

pub(crate) fn db_err(err: laravel::Error) -> String {
    tracing::error!(%err, "database error in operation");
    "database error".into()
}

async fn load_node(name: &str) -> Result<Option<db::Node>, String> {
    db::get_node(name).await.map_err(db_err)
}

/// node.add: bootstraps the node over SSH (NATS key, login user, agent unit), waits for the agent's first heartbeat
/// with its seal key, sends `node.setup`, then `role.add` for each role not yet active. It is one whole action in
/// steps, as Orbit's enrollment: the bootstrap and `node.setup` are recorded when they finish, and a node.add that
/// runs again after a Gateway restart skips them. So it never logs in over SSH again once the bootstrap finished (after
/// `node.setup` with `harden_ssh` root may no longer log in), never replaces the NATS key the agent runs with, and
/// waits for the role install in flight under the order id it had. When it fails, every role it did not install is
/// marked `failed`. A failure before check-in also revokes the node's NATS key. The recorded seal key or a finished
/// setup proves check-in across restarts, so the first heartbeat deadline does not apply after either is recorded.
pub async fn node_add(
    state: AppState,
    target: Target,
    started: DateTime<Utc>,
    check_in_deadline: DateTime<Utc>,
) -> JobResult {
    let name = target.name.clone();
    let roles = target.roles.clone();
    let mut joined = false;
    let res = add_node(&state, target, started, check_in_deadline, &mut joined).await;
    if res.is_err() {
        let revoked = crate::db::transaction(async |_| {
            db::fail_pending_roles(&name, &roles).await?;
            // Presence intake can commit a check-in as the wait expires. Check under the same transaction as
            // revocation so only one of the two writes can win.
            if joined || db::node_seal_key(&name).await?.flatten().is_some() {
                return Ok(false);
            }
            db::revoke_unjoined_node(&name).await
        })
        .await
        .map_err(db_err)?;
        if revoked {
            state.presence.forget(&name);
            state.node_states.forget(&name);
        }
    }
    res
}

/// The node.add steps a resumed node.add skips.
const BOOTSTRAP_STEP: &str = "bootstrap";
const SETUP_STEP: &str = "setup";

async fn add_node(
    state: &AppState,
    target: Target,
    started: DateTime<Utc>,
    check_in_deadline: DateTime<Utc>,
    joined: &mut bool,
) -> JobResult {
    let name = target.name.clone();
    let operation = current_operation().ok_or("node.add runs inside an Operation")?;
    let saved_setup = db::operation_step(operation, SETUP_STEP)
        .await
        .map_err(db_err)?;
    *joined = saved_setup.is_some();
    let mut node = load_node(&name)
        .await?
        .ok_or_else(|| format!("node {name} was removed"))?;
    *joined |= node.seal_key.is_some();
    let dispatch = if *joined {
        RoleDispatch::Resume
    } else {
        RoleDispatch::RequireOnline
    };
    let bootstrap = match db::operation_step(operation, BOOTSTRAP_STEP)
        .await
        .map_err(db_err)?
    {
        Some(done) => done,
        None if *joined => {
            return Err(JobError::coded(
                "node.add",
                "check-in recorded without SSH bootstrap",
            ));
        }
        None => bootstrap_node(state, &target, operation).await?,
    };
    if !*joined {
        let keyed_at = bootstrap.result["keyed_at"]
            .as_str()
            .and_then(|t| t.parse::<DateTime<Utc>>().ok())
            .ok_or_else(|| JobError::coded("node.add", "the recorded bootstrap has no key time"))?;
        node = cancel::wait(async {
            Ok(wait_for_first_heartbeat(state, &name, keyed_at, check_in_deadline).await?)
        })
        .await?;
        *joined = true;
    }
    let heartbeat = Utc::now();
    let setup = match saved_setup {
        Some(done) => done.result,
        None => {
            let params = node_setup_params(
                &target.login_user,
                state.bootstrap.login_key(),
                target.harden_ssh,
            );
            let out = send_action(state, &name, action::NODE_SETUP, params)
                .await
                .map_err(|e| e.map_message(|text| format!("node.setup: {text}")))?;
            db::put_operation_step(operation, SETUP_STEP, &out, Utc::now())
                .await
                .map_err(db_err)?;
            out
        }
    };
    // An active role finished before a restart; each other requested role is sent under its own step, so a role
    // install still in flight is waited for and never answered with another role's result. Only this node.add's
    // own target roles are touched.
    for role in target.roles.iter().filter(|role| {
        !node
            .roles
            .iter()
            .any(|r| r.role == **role && r.status == "active")
    }) {
        apply_role(state, &name, role, dispatch).await?;
    }
    db::transaction(async |_| crate::vpn::adopt_peer(&name).await)
        .await
        .map_err(db_err)?;
    let vpn = crate::vpn::converge_node(state, &name, crate::vpn::PeerConverge::Full).await?;
    let ms = |at: DateTime<Utc>| (at - started).num_milliseconds();
    Ok(json!({
        "version": node.version,
        "bootstrap": bootstrap.result["output"],
        "setup": setup,
        "roles_added": target.roles,
        "vpn": vpn,
        "timings_ms": {"bootstrap": ms(bootstrap.done_at), "first_heartbeat": ms(heartbeat)},
    }))
}

/// Waits for the presence put that admits the node under the key this bootstrap issued.
async fn wait_for_first_heartbeat(
    state: &AppState,
    node: &str,
    keyed_at: DateTime<Utc>,
    deadline: DateTime<Utc>,
) -> Result<db::Node, String> {
    let mut changes = state.presence.changes();
    let until = tokio::time::Instant::now() + (deadline - Utc::now()).to_std().unwrap_or_default();
    loop {
        changes.mark_unchanged();
        let record = load_node(node)
            .await?
            .ok_or_else(|| format!("node {node} was removed"))?;
        if record.seal_key.is_some()
            && state.presence.is_online(node)
            && state
                .presence
                .last_seen(node)
                .is_some_and(|at| at >= keyed_at)
        {
            return Ok(record);
        }
        if tokio::time::timeout_at(until, changes.changed())
            .await
            .is_err()
        {
            return Err(format!(
                "no heartbeat from node {node} within {}s",
                state.node_add_timeout.num_seconds()
            ));
        }
    }
}

/// The SSH step: issues the node's NATS key (the seed lives only in this call and the node's file) and runs the
/// bootstrap. Only a bootstrap that finished stores the key, in one transaction with the step's record: a refused
/// bootstrap leaves the key the node's agent runs with, and a recorded bootstrap is never run again, so the key never
/// changes after it. Until the key is stored, NATS refuses the new agent, which systemd starts again every 2 s.
async fn bootstrap_node(
    state: &AppState,
    target: &Target,
    operation: Uuid,
) -> Result<db::OperationStep, crate::operations::JobError> {
    let (nats_key, nats_seed) = crate::nats_auth::issue_node_key();
    let output = state
        .bootstrap
        .run(target, &nats_seed)
        .await
        .map_err(|error| {
            JobError::from(format!("bootstrap over SSH: {error}"))
                .with_code("node.bootstrap_failed")
        })?;
    let keyed_at = Utc::now();
    let done = db::OperationStep {
        result: json!({"output": output, "keyed_at": keyed_at.to_rfc3339()}),
        done_at: keyed_at,
    };
    crate::db::transaction(async |_| {
        db::set_nats_key(&target.name, &nats_key).await?;
        db::put_operation_step(operation, BOOTSTRAP_STEP, &done.result, done.done_at).await
    })
    .await
    .map_err(db_err)?;
    // The node's seal key is gone; its next presence put records the one its agent holds now.
    state.presence.forget(&target.name);
    Ok(done)
}

/// The `node.setup` params: the login user must still hold the Gateway's key before root login closes.
pub(crate) fn node_setup_params(login_user: &str, login_key: &str, harden_ssh: bool) -> Value {
    json!({"login_user": login_user, "public_key": login_key, "harden_ssh": harden_ssh})
}

/// node.role_add: the agent acknowledges `role.add`; the role becomes active, or failed.
pub async fn role_add(state: AppState, node: String, role: String) -> JobResult {
    apply_role(&state, &node, &role, RoleDispatch::RequireOnline).await
}

#[derive(Clone, Copy)]
enum RoleDispatch {
    RequireOnline,
    /// JetStream can deliver a resumed enrollment order even if the live presence view is empty.
    Resume,
}

/// Sends `role.add` (always with the node's full [`orbit_proto::RoleSettings`], `{}` when empty, and the node's PKI
/// when it serves sites, [`crate::pki::for_roles`];
/// for `websocket`, also configures the Instance listener;
/// for a role that makes the Instance bridge, also binds the node's services to it ([`rebind_bridge`])),
/// then records the role `active` on success or `failed` if any step fails.
async fn apply_role(state: &AppState, node: &str, role: &str, dispatch: RoleDispatch) -> JobResult {
    let outcome: JobResult = async {
        if matches!(dispatch, RoleDispatch::RequireOnline) {
            require_online(state, node)
                .await
                .map_err(|e| e.map_message(|text| format!("role {role}: {text}")))?;
        }
        let mut out = install_role(state, node, role).await?;
        if role == "websocket" {
            let registry = crate::api::websockets::apply_on(state.clone(), node.to_owned())
                .await
                .map_err(|e| {
                    e.map_message(|text| format!("websocket listener on {node}: {text}"))
                })?;
            match out.as_object_mut() {
                Some(map) => {
                    map.insert("registry".into(), registry);
                }
                None => out = json!({"role": out, "registry": registry}),
            }
        }
        if BRIDGE_ROLES.contains(&role) {
            let rebound = rebind_bridge(state, node).await?;
            match out.as_object_mut() {
                Some(map) => {
                    map.insert("bridge".into(), rebound);
                }
                None => out = json!({"role": out, "bridge": rebound}),
            }
        }
        if role == "app-dev" {
            let record = load_node(node).await?.ok_or("node was removed")?;
            crate::api::routes::mailpit::Desired::new(state, &record)?
                .publish(state, "mailpit-publish")
                .await?;
        }
        Ok(out)
    }
    .await;
    let status = if outcome.is_ok() { "active" } else { "failed" };
    db::set_role(node, role, status, Utc::now())
        .await
        .map_err(db_err)?;
    outcome
}

/// Installs the role with the destination node's settings and PKI.
async fn install_role(state: &AppState, node: &str, role: &str) -> JobResult {
    let Some(record) = load_node(node).await? else {
        return Err(format!("role {role}: node was removed").into());
    };
    let mut params = json!({"role": role, "settings": record.settings});
    // The role being added counts: its Caddy needs the PKI from its first install.
    let roles = record
        .roles
        .iter()
        .filter(|r| r.status != "removing")
        .map(|r| r.role.as_str())
        .chain([role]);
    if let Some(pki) = crate::pki::for_roles(node, roles, &state.domain_suffix)
        .await
        .map_err(|e| format!("role {role}: {e}"))?
    {
        params["pki"] = json!(pki);
    }
    send_step(state, node, action::ROLE_ADD, role, params)
        .await
        .map_err(|e| e.map_message(|text| format!("role {role}: {text}")))
}

/// The roles whose install makes the node's Instance bridge.
const BRIDGE_ROLES: [&str; 2] = ["app-dev", "app-prod"];

/// Binds the node's bridge-reachable services to its Instance bridge as it is now, after a role that makes the
/// bridge was added or removed: Reverb's listener for Instances (when the node's `websocket`
/// role is active) and each active database server (`database_server.create` again). Each records the bridge address
/// it binds, so an Instance on the node reaches it over the bridge. The agent reads the bridge itself; nothing that
/// already binds it changes.
pub(crate) async fn rebind_bridge(state: &AppState, node: &str) -> JobResult {
    let mut out = serde_json::Map::new();
    let websocket = db::get_role(node, "websocket")
        .await
        .map_err(db_err)?
        .is_some_and(|r| r.status == "active");
    if websocket {
        let order = step_order_id(action::WEBSOCKET_LISTENER, "role-bridge");
        let registry =
            crate::api::websockets::apply_on_order(state.clone(), node.to_owned(), order)
                .await
                .map_err(|e| {
                    e.map_message(|text| format!("websocket listener on {node}: {text}"))
                })?;
        out.insert("registry".into(), registry);
    }
    let mut servers = Vec::new();
    for server in db::databases::list_servers_on_node(node)
        .await
        .map_err(db_err)?
        .into_iter()
        .filter(|s| s.status == "active")
    {
        servers.push(crate::api::databases::rebind_server(state, &server).await?);
    }
    if !servers.is_empty() {
        out.insert("database_servers".into(), Value::Array(servers));
    }
    Ok(Value::Object(out))
}

/// The `role.remove` params: with `purge`, the agent also deletes the data the role keeps.
pub(crate) fn role_remove_params(role: &str, purge: bool) -> Value {
    json!({"role": role, "purge": purge})
}

/// Whether an error from `send_action(ROLE_REMOVE)` is a refusal before the agent changed anything
/// on the host, so restoring the role's previous status is safe. Any other failure (a mid-removal
/// step failure such as `caddy-reload`, or a send timeout / bus error where the agent may have
/// stopped services or deleted files) leaves the host partially removed and must mark the role
/// `failed` and drop its routing record.
fn role_remove_unchanged_refusal(error: &str) -> bool {
    const CODES: &[&str] = &[
        "instance.host_busy",
        "host.lock_busy",
        "websocket.removal_refused",
    ];
    const PHRASES: &[&str] = &[
        "seal the order for node ",
        "order expired before the node ran it",
        "the order's params do not open with this node's seal key",
        "unknown action kind:",
        "params.role is required",
        "unknown role:",
        "params.purge must be a boolean",
    ];
    CODES.iter().any(|code| {
        error.starts_with(code)
            || error.contains(&format!(": {code}:"))
            || error.contains(&format!(" {code}:"))
            || error.contains(&format!("\n{code}:"))
    }) || PHRASES.iter().any(|phrase| error.contains(phrase))
}

/// node.role_remove: the agent acknowledges `role.remove`; then the role is deleted. Refusals
/// before contact (`role_refusal`, `require_online`, missing seal key) and agent refusals before
/// any host change (`instance.host_busy`, `host.lock_busy`, expired/unopened orders, invalid
/// params) restore the role's `previous` status. Any other failure marks the role `failed` and
/// deletes its routing record (`websocket_nodes` for `websocket`), matching Orbit's
/// `NodeRoleRemovalProjection`. Removing a role that makes the Instance bridge then binds the node's services to the
/// bridge as it is now ([`rebind_bridge`]).
pub async fn role_remove(
    state: AppState,
    node: String,
    role: String,
    purge: bool,
    previous: String,
) -> JobResult {
    let refused = db::node_removal::role_refusal(&node, &role)
        .await
        .map_err(db_err)?
        .map(|r| JobError::coded(r.code, r.message));
    let ready = match refused {
        Some(refused) => Err(refused),
        None => match require_online(&state, &node).await {
            Ok(()) => match db::node_seal_key(&node).await.map_err(db_err)? {
                None => Err(format!("node {node} not found").into()),
                Some(None) => Err(format!(
                    "node {node} has no seal key yet: its agent sends one with its first heartbeat"
                )
                .into()),
                Some(Some(_)) => Ok(()),
            },
            Err(e) => Err(e),
        },
    };
    let (res, unchanged) = match ready {
        Ok(()) => {
            let params = role_remove_params(&role, purge);
            let res = send_action(&state, &node, action::ROLE_REMOVE, params).await;
            let unchanged =
                matches!(&res, Err(err) if role_remove_unchanged_refusal(err.message()));
            (res, unchanged)
        }
        Err(e) => (Err(e), true),
    };
    let res = match res {
        Ok(out) if role == "app-dev" => crate::api::routes::mailpit::withdraw(&state, &node, &out)
            .await
            .map(|()| out),
        res => res,
    };
    match &res {
        Ok(_) => db::delete_role(&node, &role).await.map_err(db_err)?,
        Err(_) if unchanged => db::set_role(&node, &role, &previous, Utc::now())
            .await
            .map_err(db_err)?,
        Err(_) => db::fail_role_removal(&node, &role, Utc::now())
            .await
            .map_err(db_err)?,
    }
    let mut out = res?;
    // The bridge may be gone: the node's services stop binding an address that no longer exists.
    if BRIDGE_ROLES.contains(&role.as_str()) {
        let rebound = rebind_bridge(&state, &node).await?;
        match out.as_object_mut() {
            Some(map) => {
                map.insert("bridge".into(), rebound);
            }
            None => out = json!({"role": out, "bridge": rebound}),
        }
    }
    Ok(out)
}

/// The `node.remove` step a resumed `node.remove` skips once the agent has answered.
const NODE_REMOVE_STEP: &str = "node.remove";

/// Roles protected from node removal on checked-in nodes (`gateway`, `vpn`).
const PROTECTED_NODE_ROLES: &[&str] = &["gateway", "vpn"];

fn role_remove_step(role: &str) -> String {
    format!("role.remove.{role}")
}

/// Every non-protected role assigned to a node (in any status, including `failed`, matching
/// Orbit's `NodeRemovalPlan::build`) to remove on the host before `node.remove`, in Orbit's
/// canonical role order (matching [`crate::converge::plan`]).
fn removal_roles(roles: &[db::Role]) -> Vec<String> {
    ROLES
        .iter()
        .filter(|role| {
            !PROTECTED_NODE_ROLES.contains(*role)
                && roles.iter().any(|assigned| assigned.role == **role)
        })
        .map(|role| (*role).to_owned())
        .collect()
}

/// node.remove: checks Orbit's removal guards again and claims the node in one transaction, so no record can be placed
/// on it from then on. Without `offline`, it claims every non-protected assigned role (`removing`), removes each on
/// the online agent in Orbit's role order (each under its own resumable step and stable order id
/// `<op>.role.remove.<role>`, deleting the role and its `websocket_nodes` row in one transaction with its step
/// record once `role.remove` succeeds), and then sends `node.remove` (which stops the agent itself). An offline node
/// refuses with `node.unreachable`; a failure after claiming leaves already-removed roles deleted, marks every
/// remaining claimed role `failed` (matching Orbit's `NodeRemovalRecords::fail`), frees the claim, and keeps the node.
/// On success, the node is deleted with its own configuration.
pub async fn node_remove(state: AppState, node: String, offline: bool) -> JobResult {
    let Some(record) = load_node(&node).await? else {
        return Err(format!("node {node} not found").into());
    };
    if let Some(refused) = db::node_removal::claim(&node, offline, Utc::now())
        .await
        .map_err(db_err)?
    {
        return Err(JobError::coded(refused.code, refused.message));
    }
    let (agent, roles_removed) = if offline {
        (None, Vec::new())
    } else {
        let roles_to_remove = removal_roles(&record.roles);
        match remove_online_node(&state, &node, &roles_to_remove).await {
            Ok((agent, roles_removed)) => (Some(agent), roles_removed),
            Err(e) => {
                crate::db::transaction(async |_| {
                    db::fail_removing_roles(&node, &roles_to_remove).await?;
                    db::node_removal::release(&node).await
                })
                .await
                .map_err(db_err)?;
                return Err(e);
            }
        }
    };
    db::node_removal::delete(&node, offline)
        .await
        .map_err(db_err)?;
    state.presence.forget(&node);
    state.node_states.forget(&node);
    crate::vpn::refresh(&state).await;
    Ok(json!({
        "contacted": agent.is_some(),
        "agent": agent,
        "roles_removed": roles_removed,
    }))
}

async fn remove_online_node(
    state: &AppState,
    node: &str,
    roles_to_remove: &[String],
) -> Result<(Value, Vec<String>), JobError> {
    let operation = current_operation();
    let mut pending_roles = Vec::with_capacity(roles_to_remove.len());
    for role in roles_to_remove {
        let step = role_remove_step(role);
        let already_done = match operation {
            Some(op) => db::operation_step(op, &step)
                .await
                .map_err(db_err)?
                .is_some(),
            None => false,
        };
        if !already_done {
            pending_roles.push(role.clone());
        }
    }
    if !pending_roles.is_empty() {
        require_node_remove_online(state, node).await?;
        let now = Utc::now();
        crate::db::transaction(async |_| {
            for role in &pending_roles {
                db::set_role(node, role, "removing", now).await?;
            }
            Ok(())
        })
        .await
        .map_err(db_err)?;
    }
    for role in &pending_roles {
        let step = role_remove_step(role);
        require_node_remove_online(state, node).await?;
        let out = send_step(
            state,
            node,
            action::ROLE_REMOVE,
            role,
            role_remove_params(role, false),
        )
        .await?;
        if role == "app-dev" {
            crate::api::routes::mailpit::withdraw(state, node, &out).await?;
        }
        crate::db::transaction(async |_| {
            db::delete_role(node, role).await?;
            if let Some(op) = operation {
                db::put_operation_step(op, &step, &out, Utc::now()).await?;
            }
            Ok(())
        })
        .await
        .map_err(db_err)?;
    }
    let done_agent = match operation {
        Some(op) => db::operation_step(op, NODE_REMOVE_STEP)
            .await
            .map_err(db_err)?
            .map(|done| done.result),
        None => None,
    };
    let agent = match done_agent {
        Some(done) => done,
        None => {
            require_node_remove_online(state, node).await?;
            let out = send_action(state, node, action::NODE_REMOVE, json!({})).await?;
            if let Some(op) = operation {
                db::put_operation_step(op, NODE_REMOVE_STEP, &out, Utc::now())
                    .await
                    .map_err(db_err)?;
            }
            out
        }
    };
    // Roles deleted before a Gateway restart are no longer in `node_roles`, so include any role
    // whose `role.remove.<role>` step is recorded on this Operation.
    let roles_removed = match operation {
        Some(op) => {
            let mut removed = Vec::new();
            for role in ROLES {
                if PROTECTED_NODE_ROLES.contains(role) {
                    continue;
                }
                if roles_to_remove.iter().any(|r| r == role)
                    || db::operation_step(op, &role_remove_step(role))
                        .await
                        .map_err(db_err)?
                        .is_some()
                {
                    removed.push((*role).to_owned());
                }
            }
            removed
        }
        None => roles_to_remove.to_vec(),
    };
    Ok((agent, roles_removed))
}

async fn require_node_remove_online(state: &AppState, node: &str) -> Result<(), JobError> {
    match online(state, node).await? {
        Some(true) => Ok(()),
        _ => Err(JobError::coded(
            "node.unreachable",
            "The Node does not answer. Remove it with offline and force.",
        )),
    }
}

/// node.action (debugging): sends any other action kind and returns its output.
pub async fn node_action(state: AppState, node: String, kind: String, params: Value) -> JobResult {
    send_action(&state, &node, &kind, params).await
}

/// Whether the node is online by the presence view; None when it is not known.
pub(crate) async fn online(state: &AppState, node: &str) -> Result<Option<bool>, String> {
    Ok(node_liveness(state, node).await?.map(Liveness::is_online))
}

pub(crate) async fn require_online(
    state: &AppState,
    node: &str,
) -> Result<(), crate::operations::JobError> {
    match online(state, node).await? {
        None => Err(JobError::from(format!("node {node} not found")).with_code("node.not_found")),
        Some(false) => {
            Err(JobError::from(format!("node {node} is offline")).with_code("node.offline"))
        }
        Some(true) => Ok(()),
    }
}

/// Sends one action to a node over NATS and returns its output.
pub async fn send_action(state: &AppState, node: &str, kind: &str, params: Value) -> JobResult {
    send_order(state, node, kind, params, order_id(kind, None)).await
}

/// Sends one action as the job's step `step` (letters, digits and `-`): its order id stays the same however many sends
/// of `kind` the job skips on a later run.
pub async fn send_step(
    state: &AppState,
    node: &str,
    kind: &str,
    step: &str,
    params: Value,
) -> JobResult {
    send_order(state, node, kind, params, order_id(kind, Some(step))).await
}

/// Asks `node` one call ([`orbit_proto::rpc`]) and returns its reply, within [`call_timeout`]. The call is sealed to the
/// node's key, as an order is.
pub async fn call<C: rpc::Call>(
    state: &AppState,
    node: &str,
    call: &C,
) -> Result<C::Reply, String> {
    let recipient = match db::node_seal_key(node).await.map_err(db_err)? {
        None => return Err(format!("node {node} not found")),
        Some(None) => {
            return Err(format!(
                "node {node} has no seal key yet: its agent sends one with its first heartbeat"
            ));
        }
        Some(Some(key)) => key,
    };
    state
        .bus
        .call(node, &recipient, call, call_timeout(C::KIND))
        .await
}

/// Sends one action as order `id` ([`step_order_id`]) and returns its output.
pub(crate) async fn send_order(
    state: &AppState,
    node: &str,
    kind: &str,
    mut params: Value,
    id: String,
) -> JobResult {
    // The agent drops an order whose id it cannot journal without a receipt; refuse it here instead of waiting it out.
    if !orbit_proto::is_order_id(&id) {
        return Err(JobError::coded(
            "operation.order_id_invalid",
            format_args!("order id {id} is not 1 to 100 letters, digits, '-' or '.'"),
        ));
    }
    state.firewall_ports.configure_order(kind, &mut params)?;
    let timeout = order_timeout(kind, &params);
    // Every order's params are sealed to the node's key: no secret is ever plain text on NATS.
    let recipient = match db::node_seal_key(node).await.map_err(db_err)? {
        None => return Err(format!("node {node} not found").into()),
        Some(None) => {
            return Err(format!(
                "node {node} has no seal key yet: its agent sends one with its first heartbeat"
            )
            .into());
        }
        Some(Some(key)) => key,
    };
    let order = Order::sealed(
        id,
        kind.into(),
        node,
        &params,
        Utc::now() + timeout,
        &recipient,
    )
    .map_err(|err| format!("seal the order for node {node}: {err}"))?;
    // Keep the order and cancellation RPC futures off the stack of multi-step jobs.
    Box::pin(cancel::send(&state.bus, node, &recipient, &order, timeout))
        .await?
        .into_result()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The agent's worst case for a database action touching `names` databases and logins: the sum
    /// of the bounded waits on its longest path, each at its limit
    /// (`orbit_proto::database_limits`). Logins and statements are counted from the agent's
    /// `executor/database*` code and rounded up. Valkey changes use native ACL commands.
    fn database_worst_case(kind: &str, names: u32) -> Duration {
        use orbit_proto::database_limits as l;
        let sql = |connects: u32, statements: u32, limit: Duration| {
            l::CONNECT * connects + limit * statements
        };
        // Valkey user creation is the longest ACL change: two connects, two AUTHs, CONFIG GET,
        // ACL SETUSER, ACL SAVE and, on save failure, ACL LOAD. Each command reads and writes.
        let valkey_change = l::VALKEY_IO * 14;
        match kind {
            // Session setup, BEGIN, prepare, the statement and the rollback.
            rpc::kind::DATABASE_TABLES
            | rpc::kind::DATABASE_SCHEMA
            | rpc::kind::DATABASE_QUERY
            | action::DATABASE_WRITE => sql(1, 5, l::SQL_STATEMENT),
            action::DATABASE_IMPORT => l::IMPORT_LOAD,
            // Admin login, wrong-password probe and the user's own login; role, grants, checks.
            action::DATABASE_USER_CREATE => sql(3, 16, l::ADMIN_STATEMENT),
            // One Docker deadline covers both the server and its init container.
            action::DATABASE_SERVER_DESTROY => l::CONTAINER_REMOVE,
            // Owner phase (logins, lock, role, verifier, commit, probe, owner login), then per
            // database its ownership check, create or drop, grants, its own login and checks.
            action::DATABASE_CREATE
            | action::DATABASE_REGISTER
            | action::DATABASE_TEST_CLEAN
            | action::DATABASE_DESTROY => (sql(3, 16, l::ADMIN_STATEMENT)
                + sql(1, 8, l::ADMIN_STATEMENT) * names)
                .max(valkey_change),
            _ => unreachable!("{kind} is no database action"),
        }
    }

    #[test]
    fn every_database_action_waits_longer_than_the_agent_can_take() {
        for kind in [
            rpc::kind::DATABASE_TABLES,
            rpc::kind::DATABASE_SCHEMA,
            rpc::kind::DATABASE_QUERY,
        ] {
            assert!(call_timeout(kind) > database_worst_case(kind, 1), "{kind}");
        }
        for kind in [
            action::DATABASE_WRITE,
            action::DATABASE_IMPORT,
            action::DATABASE_USER_CREATE,
            action::DATABASE_SERVER_DESTROY,
        ] {
            let budget = order_timeout(kind, &serde_json::json!({}));
            assert!(budget > database_worst_case(kind, 1), "{kind}");
        }
        for kind in [
            action::DATABASE_CREATE,
            action::DATABASE_REGISTER,
            action::DATABASE_TEST_CLEAN,
            action::DATABASE_DESTROY,
        ] {
            // Up to 34 databases (the database, its test database and 32 workers) and its logins.
            for databases in 1..=34_u32 {
                for users in [0_u32, 3] {
                    let params = serde_json::json!({
                        "databases": vec!["db"; databases as usize],
                        "users": vec![serde_json::json!({"name": "u"}); users as usize],
                    });
                    let budget = order_timeout(kind, &params);
                    let worst = database_worst_case(kind, databases + users);
                    assert!(
                        budget > worst,
                        "{kind} {databases} {users}: {budget:?} {worst:?}"
                    );
                }
            }
            assert!(order_timeout(kind, &serde_json::json!({})) > database_worst_case(kind, 1));
        }
    }

    /// A writer the log test reads back.
    #[derive(Clone, Default)]
    struct Captured(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for Captured {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_failed_operation_is_logged_and_kept_redacted() {
        let log = Captured::default();
        let writer = log.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .with_ansi(false)
            .finish();
        let mut op = Operation {
            id: Uuid::new_v4(),
            kind: kind::ACTION.into(),
            node: "n".into(),
            input: json!({}),
            status: Status::Running,
            result: None,
            error: None,
            error_code: None,
            created_at: Utc::now(),
            finished_at: None,
        };
        let stderr = crate::api::tests::SECRET_SHAPES
            .map(|(line, _)| line)
            .join("\n");
        tracing::subscriber::with_default(subscriber, || conclude(&mut op, Err(stderr.into())));
        let log = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
        let error = op.error.unwrap();
        assert!(log.contains("operation finished"), "{log}");
        assert_eq!(op.status, Status::Failed);
        for (_, secret) in crate::api::tests::SECRET_SHAPES {
            assert!(!log.contains(secret), "{log}");
            assert!(!error.contains(secret), "{error}");
        }
        assert!(log.contains(orbit_redact::REDACTED), "{log}");
    }

    #[test]
    fn conclude_redacts_colored_tokens_pem_tails_and_ok_results() {
        let log = Captured::default();
        let writer = log.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .with_ansi(false)
            .finish();
        let token = "ghp_0123456789abcdefghijABCDEFGHIJ";
        let pem_body = "MIIEvQIBADANBgkqhkiG9w0BAQEFAASC";
        let mut op = Operation {
            id: Uuid::new_v4(),
            kind: kind::ACTION.into(),
            node: "n".into(),
            input: json!({}),
            status: Status::Running,
            result: None,
            error: None,
            error_code: None,
            created_at: Utc::now(),
            finished_at: None,
        };
        let stderr =
            format!("{pem_body}\n-----END PRIVATE KEY-----\nremote: \x1b[31m{token}\x1b[0m denied");
        tracing::subscriber::with_default(subscriber, || conclude(&mut op, Err(stderr.into())));
        let log = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
        let error = op.error.unwrap();
        assert!(!log.contains(token), "{log}");
        assert!(!log.contains(pem_body), "{log}");
        assert!(!error.contains(token), "{error}");
        assert!(!error.contains(pem_body), "{error}");
        assert!(error.contains(orbit_redact::REDACTED), "{error}");

        let mut ok_op = Operation {
            id: Uuid::new_v4(),
            kind: kind::NODE_CONVERGE.into(),
            node: "n".into(),
            input: json!({}),
            status: Status::Running,
            result: None,
            error: None,
            error_code: None,
            created_at: Utc::now(),
            finished_at: None,
        };
        let url_secret = "s3cr3t-converge-url";
        conclude(
            &mut ok_op,
            Ok(json!({
                "nodes": {
                    "n": {
                        "roles": {
                            "app-dev": {
                                "status": "failed",
                                "error": format!("https://x-access-token:{url_secret}@github.com/o/r.git \x1b[31m{token}\x1b[0m")
                            }
                        }
                    }
                }
            })),
        );
        let stored = serde_json::to_string(&ok_op.result).unwrap();
        assert!(!stored.contains(url_secret), "{stored}");
        assert!(!stored.contains(token), "{stored}");
        assert!(
            stored.contains("https://[REDACTED]@github.com/o/r.git"),
            "{stored}"
        );
    }

    #[test]
    fn node_setup_names_the_login_user_and_the_gateways_key() {
        assert_eq!(
            node_setup_params("nckrtl", "ssh-ed25519 AAAA", false),
            json!({"login_user": "nckrtl", "public_key": "ssh-ed25519 AAAA", "harden_ssh": false})
        );
    }

    #[test]
    fn role_remove_sends_purge_to_the_agent() {
        assert_eq!(
            role_remove_params("database", true),
            json!({"role": "database", "purge": true})
        );
        assert_eq!(
            role_remove_params("database", false),
            json!({"role": "database", "purge": false})
        );
    }

    #[test]
    fn role_actions_wait_longer() {
        assert_eq!(action_timeout(action::ROLE_ADD), ROLE_ACTION_TIMEOUT);
        // The agent's own waits in node.setup: its locks, apt's dpkg lock and the package update and install.
        assert_eq!(action_timeout(action::NODE_SETUP), ROLE_ACTION_TIMEOUT);
        assert!(action_timeout(action::NODE_SETUP) > Duration::from_secs(60 + 300 + 300 + 60));
        assert_eq!(action_timeout(action::ROLE_REMOVE), ROLE_ACTION_TIMEOUT);
        assert_eq!(action_timeout(action::NODE_CONVERGE), ROLE_ACTION_TIMEOUT);
        assert_eq!(action_timeout(action::TOOL_CONVERGE), ROLE_ACTION_TIMEOUT);
        for kind in [
            action::TOOL_INSTALL,
            action::TOOL_UPDATE,
            action::TOOL_REMOVE,
            action::TOOL_APT_REPOSITORY_ADD,
        ] {
            assert_eq!(action_timeout(kind), ROLE_ACTION_TIMEOUT, "{kind}");
        }
        assert_eq!(action_timeout(action::PING), ACTION_TIMEOUT);
        assert_eq!(action_timeout(action::NODE_REMOVE), ACTION_TIMEOUT);
        // An action that runs a step list waits out an hour of steps and more.
        for kind in [
            action::INSTANCE_DEPLOY,
            action::INSTANCE_CREATE,
            action::INSTANCE_SETUP,
            action::INSTANCE_DESTROY,
        ] {
            assert_eq!(action_timeout(kind), STEPS_ACTION_TIMEOUT, "{kind}");
            assert!(
                action_timeout(kind).as_secs() > orbit_proto::step_limits::MAX_TOTAL_SECONDS,
                "{kind}"
            );
        }
        assert_eq!(
            action_timeout(action::SCHEDULE_CREATE),
            PROCESS_ACTION_TIMEOUT
        );
        assert_eq!(call_timeout(rpc::kind::SCHEDULE_LOGS), ACTION_TIMEOUT);
        assert_eq!(
            action_timeout(action::PROCESS_RESTART),
            PROCESS_ACTION_TIMEOUT
        );
        assert_eq!(call_timeout(rpc::kind::PROCESS_LOGS), ACTION_TIMEOUT);
        assert_eq!(
            action_timeout(action::PROCESS_UPDATE),
            DOCKER_PROCESS_ACTION_TIMEOUT
        );
        assert_eq!(action_timeout(action::INSTANCE_WAKE), POWER_ACTION_TIMEOUT);
        assert_eq!(action_timeout(action::INSTANCE_SLEEP), POWER_ACTION_TIMEOUT);
        for kind in [
            action::INSTANCE_TRANSFER_EXPORT,
            action::INSTANCE_TRANSFER_IMPORT,
        ] {
            assert_eq!(action_timeout(kind), TRANSFER_ACTION_TIMEOUT, "{kind}");
        }
        assert_eq!(
            action_timeout(action::INSTANCE_TRANSFER_RESTORE),
            INSTANCE_ACTION_TIMEOUT
        );
        assert_eq!(
            action_timeout(action::DATABASE_SERVER_CREATE),
            DATABASE_SERVER_ACTION_TIMEOUT
        );
        assert_eq!(
            action_timeout(action::WEBSOCKET_LISTENER),
            WEBSOCKET_LISTENER_TIMEOUT
        );
    }

    /// A production `env:update` or `env:sync` waits for the agent's config cache, web reload and every Process
    /// restart under the release lock; its budget grows with the Processes it restarts.
    #[test]
    fn release_environment_waits_longer_than_agent_worst_case() {
        for units in [0, 1, 4, 40] {
            let restart: Vec<Value> = (0..units)
                .map(|i| json!({"process_id": i + 1, "name": format!("worker-{i}")}))
                .collect();
            let budget = order_timeout(
                action::INSTANCE_RELEASE_ENVIRONMENT,
                &json!({"flavor": "production", "restart": restart}),
            );
            let worst = orbit_proto::release_limits::environment_worst_case(units);
            assert!(
                budget > worst,
                "{units} restarts: budget {budget:?} must exceed agent worst case {worst:?}"
            );
        }
        // One restart costs at least the agent's unit check and restart wait.
        assert!(
            orbit_proto::release_limits::environment_worst_case(1)
                >= Duration::from_secs(60 + 120 + 60 + 30 + 120)
        );
    }

    #[test]
    fn docker_process_actions_wait_longer_than_agent_worst_case() {
        // Agent worst case for Docker update: read (30 s) + pull (600 s) + apply (180 s)
        // + forward check (30 + 5 + 120 = 155 s) + restore (180 s) + rollback check (155 s).
        let worst_case = Duration::from_secs(30 + 600 + 180 + 155 + 180 + 155);
        assert!(
            action_timeout(action::PROCESS_UPDATE) > worst_case,
            "process.update timeout {:?} must exceed agent worst case {:?}",
            action_timeout(action::PROCESS_UPDATE),
            worst_case
        );
        assert_eq!(
            order_timeout(action::PROCESS_CREATE, &json!({"runtime": "docker"})),
            DOCKER_PROCESS_ACTION_TIMEOUT
        );
        assert!(order_timeout(action::PROCESS_CREATE, &json!({"runtime": "docker"})) > worst_case);
        // Systemd process.create keeps PROCESS_ACTION_TIMEOUT (5 min).
        assert_eq!(
            order_timeout(action::PROCESS_CREATE, &json!({"command": ["/bin/true"]})),
            PROCESS_ACTION_TIMEOUT
        );
        assert_eq!(
            action_timeout(action::PROCESS_CREATE),
            PROCESS_ACTION_TIMEOUT
        );
    }
}

#[cfg(test)]
mod resume_tests {
    use super::*;

    /// An id the agent cannot journal fails the send at once instead of waiting out the order's timeout.
    #[laravel::test(app = crate::app::testing)]
    async fn an_order_id_the_agent_would_drop_is_refused_before_sending(app: laravel::Application) {
        let s = crate::api::tests::state(&app).await;
        let operation = Uuid::new_v4();
        for id in [
            format!("{operation}.instance-connection-environment.attach-db-ANALYTICS_DB"),
            format!("{operation}.{}", "x".repeat(100)),
        ] {
            let err = send_order(
                &s,
                "n1",
                action::INSTANCE_CONNECTION_ENVIRONMENT,
                json!({}),
                id,
            )
            .await
            .unwrap_err();
            assert!(err.code() == "operation.order_id_invalid", "{err}");
        }
    }

    fn op(kind: &str, input: Value) -> Operation {
        Operation {
            id: Uuid::new_v4(),
            node: "n1".into(),
            kind: kind.into(),
            input,
            status: Status::Running,
            result: None,
            error: None,
            error_code: None,
            created_at: Utc::now(),
            finished_at: None,
        }
    }

    #[tokio::test]
    async fn a_job_sends_the_same_order_ids_each_time_it_runs() {
        let operation = Uuid::new_v4();
        let run = |skip_first_role: bool| async move {
            STEPS
                .scope(
                    Steps {
                        operation,
                        sent: Mutex::default(),
                        run: Default::default(),
                    },
                    async move {
                        let mut ids = vec![order_id(action::NODE_SETUP, None)];
                        if !skip_first_role {
                            ids.push(order_id(action::ROLE_ADD, Some("app-dev")));
                        }
                        ids.push(order_id(action::ROLE_ADD, Some("database")));
                        ids.push(order_id(action::PROCESS_INSTALL_INSTANCE_DEFINITIONS, None));
                        ids.push(order_id(action::PROCESS_INSTALL_INSTANCE_DEFINITIONS, None));
                        ids
                    },
                )
                .await
        };
        let first = run(false).await;
        assert_eq!(
            first,
            [
                format!("{operation}.node.setup.0"),
                format!("{operation}.role.add.app-dev"),
                format!("{operation}.role.add.database"),
                format!("{operation}.process.install-instance-definitions.0"),
                format!("{operation}.process.install-instance-definitions.1"),
            ]
        );
        assert!(first.iter().all(|id| orbit_proto::is_order_id(id)));
        assert_eq!(run(false).await, first);
        // A run that skips a step it finished gives every later step the id it had before.
        let mut resumed = first.clone();
        resumed.remove(1);
        assert_eq!(run(true).await, resumed);
        // Outside an Operation every order is new.
        assert_ne!(order_id("ping", None), order_id("ping", None));
    }

    #[laravel::test(app = crate::app::testing)]
    async fn gateway_release_failure_settles_the_record_operation_and_pause_together(
        app: laravel::Application,
    ) {
        use crate::gateway_release::{KIND, Outcome, ResultRecord, automation, records};
        let gateway = crate::api::tests::state(&app).await;
        let commit = "b".repeat(40);
        let previous = "a".repeat(40);
        for (outcome, code) in [
            (Outcome::Failed, "gateway.release_prepare_failed"),
            (Outcome::SwitchedBack, "gateway.release_switched_back"),
        ] {
            let (mut op, _) = records::admit(
                "gateway",
                records::Admission {
                    commit: &commit,
                    previous: &previous,
                    trigger: records::Trigger::Auto,
                    restore_from: None,
                },
            )
            .await
            .unwrap();
            let result = ResultRecord {
                outcome,
                error_code: Some(code.into()),
                message: Some("The release failed".into()),
                snapshot: None,
            };
            finish_gateway_release(&mut op, Ok(json!(result)))
                .await
                .unwrap();

            let record = records::by_operation(op.id).await.unwrap().unwrap();
            let operation = db::get_operation(op.id).await.unwrap().unwrap();
            assert_eq!(operation.kind, KIND);
            assert_eq!(record.outcome, outcome);
            assert_eq!(operation.status, Status::Failed);
            assert_eq!(record.error_code.as_deref(), Some(code));
            assert_eq!(operation.error_code, record.error_code);
            assert_eq!(operation.result.unwrap()["outcome"], outcome.as_str());
            assert_eq!(Some(record.updated_at), operation.finished_at);
            let status = json!(automation::state().await.unwrap().status(&gateway));
            assert_eq!(status["paused"], true);
            assert_eq!(status["pause"]["reason"], "release_failed");
            assert_eq!(status["pause"]["record"], record.id);
            assert_eq!(status["pause"]["error_code"], code);
            automation::change(automation::Change::Resume)
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn only_the_long_jobs_resume() {
        let state = AppState::offline().await;
        let node_add = json!({"name": "n", "host": "h", "ssh_port": 22, "ssh_user": "root", "ssh_key": "gateway",
            "ssh_host_fingerprint": "SHA256:x", "login_user": "orbit", "http_port": 80, "https_port": 443,
            "harden_ssh": true, "roles": []});
        let transfer_from = |source: &str, destination: &str| {
            json!({"instance_id": 4, "source": source, "destination": destination,
                   "transfer": "0123456789abcdef", "container": "instance-4", "address": "10.0.0.4"})
        };
        let durable = [
            (kind::NODE_ADD, node_add.clone()),
            (
                crate::gateway_release::KIND,
                json!({"commit": "0000000000000000000000000000000000000000"}),
            ),
            (instances::CREATE, json!({"instance_id": 4})),
            (instances::DEPLOY, json!({"instance_id": 4, "commit": null})),
            (transfer::TRANSFER, transfer_from("a", "b")),
            (kind::NODE_CONVERGE, json!({"roles": null, "full": false})),
            (
                kind::NODE_CONVERGE,
                json!({"roles": ["websocket"], "full": true}),
            ),
            (relocate::KIND, json!({"role": "websocket", "from": "a"})),
        ];
        for (kind, input) in &durable {
            assert!(DURABLE.contains(kind), "{kind}");
            // Each resumed job holds its nodes until it ends.
            let job = resumable(&state, &op(kind, input.clone()));
            assert!(job.is_some(), "{kind}");
            drop(job);
        }
        // Every other kind is short: a restart fails it, whatever its input holds.
        for (kind, input) in [
            (kind::NODE_REMOVE, json!({"offline": false, "force": false})),
            (kind::ACTION, json!({"kind": "ping", "params": null})),
            (kind::ROLE_ADD, json!({"role": "database"})),
            (
                kind::ROLE_REMOVE,
                json!({"role": "vpn", "purge_data": false, "previous": "active"}),
            ),
            (instances::DESTROY, json!({"instance_id": 4})),
            (production::CLONE, json!({"instance_id": 4})),
            (production::ROLLBACK, json!({"instance_id": 4})),
            (production::ENV_SYNC, json!({"instance_id": 4})),
            (power::SLEEP, json!({"instance_id": 4})),
            (power::WAKE, json!({"instance_id": 4})),
            (kind::PROCESS_CREATE, json!({"process": 2, "start": true})),
            (kind::PROCESS_UPDATE, json!({"process": 2})),
            (kind::PROCESS_START, json!({"process": 2})),
            (kind::PROCESS_DESTROY, json!({"process": 2})),
            (firewall::ALLOW, json!({"rule_id": 3})),
            (tools::INSTALL, json!({"tool_id": 1, "previous": null})),
            (tools::CONVERGE, json!({"tool_ids": [1, 2]})),
            (
                "database_user.create",
                json!({"server_id": 1, "database": "shop", "username": "r", "read_only": false,
                       "replication": false, "attempt": "a"}),
            ),
            ("database.create", json!({"server_id": 1, "slug": "shop"})),
            ("route.create", json!({"route_id": 1})),
            (
                "websocket.app_rotate",
                json!({"name": "chat", "nodes": ["n1"]}),
            ),
            (
                "instance.database_add",
                json!({"instance_id": 4, "slug": "shop", "prefix": "DB"}),
            ),
            ("instance.setup", json!({"instance_id": 4})),
            (conn::HOLD, json!({"held_id": 1})),
        ] {
            assert!(!DURABLE.contains(&kind), "{kind}");
            assert!(resumable(&state, &op(kind, input)).is_none(), "{kind}");
        }
        // Without the input fields their job needs.
        assert!(resumable(&state, &op(kind::NODE_ADD, json!({}))).is_none());
        assert!(resumable(&state, &op(instances::CREATE, json!({}))).is_none());
        assert!(resumable(&state, &op(transfer::TRANSFER, json!({}))).is_none());
        // node.add and node.converge hold their node; a held node cannot resume beside another job.
        let held = state
            .locks
            .try_claim_all(crate::locks::ResourceKind::Node, &["n1".into()])
            .unwrap();
        let mut on_n1 = node_add.clone();
        on_n1["name"] = json!("n1");
        assert!(resumable(&state, &op(kind::NODE_ADD, on_n1)).is_none());
        assert!(
            resumable(
                &state,
                &op(kind::NODE_CONVERGE, json!({"roles": null, "full": false}))
            )
            .is_none()
        );
        drop(held);
    }
}
