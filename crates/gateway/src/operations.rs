//! Operations: recorded, async units of work. A start records the Operation as `running`,
//! spawns its job and returns at once; the job's outcome finishes it.

pub mod attach;
pub mod auto_deploy;
pub mod conn;
pub mod converge;
pub mod deployments;
pub mod environment;
pub mod firewall;
pub mod ingress_watch;
pub mod instances;
pub mod power;
pub mod production;
pub mod progress;
pub mod relocate;
pub mod schedules;
pub mod tools;
pub mod transfer;

use std::{collections::HashMap, future::Future, pin::Pin, sync::Mutex, time::Duration};

use chrono::{DateTime, Utc};
use orbit_proto::{Order, ROLES, action};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    AppState,
    bootstrap::Target,
    db::{self, Operation, Status},
    heartbeats::Liveness,
};

/// How long the Gateway waits for an agent to answer an action.
pub const ACTION_TIMEOUT: Duration = Duration::from_secs(30);

/// How long the Gateway waits for `role.add` and `role.remove`, which download and install software.
pub const ROLE_ACTION_TIMEOUT: Duration = Duration::from_secs(30 * 60);

/// How long the Gateway waits for a whole Instance action: a container copy or image start, a checkout, the setup steps
/// (at most 540 s together, as Orbit bounds them), the Processes and the seed.
pub const INSTANCE_ACTION_TIMEOUT: Duration = Duration::from_secs(30 * 60);
/// How long the Gateway waits for `instance.deploy`: its dev deploy steps alone may take an hour together.
pub const DEPLOY_ACTION_TIMEOUT: Duration = Duration::from_secs(90 * 60);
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

/// How long the Gateway waits for `database.read`, `database.write` and `database.import`: a login,
/// a statement at its 25 s limit with its session setup, prepare and rollback, or an import's 20 s
/// start.
pub const DATABASE_SQL_ACTION_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// How long the Gateway waits for `database_user.create`: three logins and the role, grant and
/// check statements, each at its 30 s limit.
pub const DATABASE_USER_ACTION_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// How long the Gateway waits for `database_server.destroy` and `database_server.close`: Docker
/// removals or a restart, the server's readiness wait and the Valkey ACL checks.
pub const DATABASE_SERVER_CHANGE_ACTION_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// The part of a `database.create`, `database.register`, `database.test_clean` or
/// `database.destroy` budget that does not grow with the databases and logins it touches.
pub const DATABASE_POOL_ACTION_BASE: Duration = Duration::from_secs(15 * 60);

/// What each database or login a `database.create`, `database.register`, `database.test_clean`
/// or `database.destroy` touches adds to its budget: a login and its statements, each at its 30 s
/// limit.
pub const DATABASE_POOL_ACTION_PER_NAME: Duration = Duration::from_secs(5 * 60);

/// How long the Gateway waits for `websocket.registry_apply`: Reverb's 25 s check, and Caddy's reload of the listener
/// for Instances with its local authority.
pub const REGISTRY_ACTION_TIMEOUT: Duration = Duration::from_secs(90);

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
        | action::CADDY_ADOPT
        | action::CADDY_ADOPT_RESTORE => ROLE_ACTION_TIMEOUT,
        action::INSTANCE_DEPLOY => DEPLOY_ACTION_TIMEOUT,
        action::INSTANCE_CREATE
        | action::INSTANCE_SETUP
        | action::PROJECT_SOURCE
        | action::INSTANCE_DESTROY
        | action::PROCESS_INSTALL_INSTANCE_DEFINITIONS
        | action::INSTANCE_ROLLBACK
        | action::INSTANCE_TRANSFER_RESTORE => INSTANCE_ACTION_TIMEOUT,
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
        action::INSTANCE_CONNECTION_ENVIRONMENT | action::INSTANCE_SYNC_ENVIRONMENT => {
            ATTACH_ACTION_TIMEOUT
        }
        action::DATABASE_SERVER_CREATE => DATABASE_SERVER_ACTION_TIMEOUT,
        action::DATABASE_READ | action::DATABASE_WRITE | action::DATABASE_IMPORT => {
            DATABASE_SQL_ACTION_TIMEOUT
        }
        action::DATABASE_USER_CREATE => DATABASE_USER_ACTION_TIMEOUT,
        action::DATABASE_SERVER_DESTROY | action::DATABASE_SERVER_CLOSE => {
            DATABASE_SERVER_CHANGE_ACTION_TIMEOUT
        }
        action::DATABASE_CREATE
        | action::DATABASE_REGISTER
        | action::DATABASE_TEST_CLEAN
        | action::DATABASE_DESTROY => database_pool_timeout(1),
        action::WEBSOCKET_REGISTRY_APPLY => REGISTRY_ACTION_TIMEOUT,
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

/// How often node.add checks for the first heartbeat, and a liveness check for the next one.
const HEARTBEAT_POLL: Duration = Duration::from_secs(1);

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

pub type JobResult = Result<Value, String>;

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

pub mod process_environment;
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
    let op = Operation {
        id: Uuid::new_v4(),
        node: node.into(),
        kind: kind.into(),
        input,
        status: Status::Running,
        result: None,
        error: None,
        created_at: Utc::now(),
        finished_at: None,
    };
    db::insert_operation(&op).await?;
    Ok(op)
}

/// Records a running Operation with the secret its job needs and no record holds, then spawns `job` with the
/// Operation's id; the job reads the secret back with [`secret`], on its first run and after a Gateway restart alike.
pub async fn start_with_secret<Fut>(
    state: &AppState,
    node: &str,
    kind: &str,
    input: Value,
    payload: &Value,
    job: impl FnOnce(AppState, Uuid) -> Fut,
) -> crate::db::Result<Operation>
where
    Fut: Future<Output = JobResult> + Send + 'static,
{
    let op = laravel::db::transaction(async |_| {
        let op = record(node, kind, input).await?;
        db::put_operation_secret(op.id, payload).await?;
        Ok(op)
    })
    .await?;
    let id = op.id;
    run(state, op.clone(), move |s| job(s, id));
    Ok(op)
}

/// The secret [`start_with_secret`] kept for a running Operation.
pub(crate) async fn secret(operation: Uuid) -> Result<Value, String> {
    db::operation_secret(operation)
        .await
        .map_err(db_err)?
        .ok_or_else(|| format!("operation {operation} holds no secret"))
}

/// Spawns the job of an Operation [`record`] stored.
pub fn run<Fut>(state: &AppState, op: Operation, job: impl FnOnce(AppState) -> Fut)
where
    Fut: Future<Output = JobResult> + Send + 'static,
{
    spawn(op, job(state.clone()));
}

fn spawn(mut op: Operation, job: impl Future<Output = JobResult> + Send + 'static) {
    let steps = Steps {
        operation: op.id,
        sent: Mutex::default(),
    };
    // laravel's task carries the application context, so the job's queries reach the database.
    // A stop does not wait for the job: the next start resumes it from the orders it sent.
    laravel::task::spawn(STEPS.scope(steps, async move {
        conclude(&mut op, job.await);
        if let Err(err) = db::finish_operation(&op).await {
            tracing::error!(%err, id = %op.id, "store operation outcome");
        }
    }));
}

/// Ends `op` with its job's outcome and logs it. Failure text and the named command-output fields in
/// `Ok` results ([`orbit_redact::COMMAND_OUTPUT_FIELDS`]) are redacted with
/// [`orbit_redact::redact_credentials`], so a secret in a failed step's output (an agent's stderr,
/// an SSH bootstrap error, or a converge step error) reaches neither the log, the store, nor
/// `operation:show`. Data results (such as `database.read` rows and `caddy.adopt` site text) stay
/// intact.
fn conclude(op: &mut Operation, outcome: JobResult) {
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
        }
        Err(error) => {
            op.status = Status::Failed;
            op.error = Some(orbit_redact::redact_credentials(&error));
        }
    }
    op.finished_at = Some(Utc::now());
    tracing::info!(id = %op.id, kind = %op.kind, node = %op.node, status = op.status.as_str(), error = ?op.error, "operation finished");
}

/// The job of a running Operation, rebuilt from what the Operation stored. None for a kind whose
/// job needs more than its input holds.
fn resumable(state: &AppState, op: &Operation) -> Option<Job> {
    let s = state.clone();
    let int = |key: &str| op.input[key].as_i64();
    Some(match op.kind.as_str() {
        kind::NODE_ADD => {
            let target: Target = serde_json::from_value(op.input.clone()).ok()?;
            let claim = state
                .node_locks
                .claim(std::slice::from_ref(&op.node))
                .ok()?;
            let started = op.created_at;
            let deadline = started + state.node_add_timeout;
            Box::pin(async move {
                let res = node_add(s, target, started, deadline).await;
                drop(claim);
                res
            })
        }
        kind::NODE_REMOVE => {
            let offline = op.input["offline"].as_bool()?;
            let claim = state
                .node_locks
                .claim(std::slice::from_ref(&op.node))
                .ok()?;
            let node = op.node.clone();
            Box::pin(async move {
                let res = node_remove(s, node, offline).await;
                drop(claim);
                res
            })
        }
        kind::ACTION => Box::pin(node_action(
            s,
            op.node.clone(),
            op.input["kind"].as_str()?.to_owned(),
            op.input["params"].clone(),
        )),
        kind::ROLE_ADD => {
            let role = op.input["role"].as_str()?.to_owned();
            let claim = state
                .node_locks
                .claim(std::slice::from_ref(&op.node))
                .ok()?;
            let node = op.node.clone();
            Box::pin(async move {
                let res = role_add(s, node, role).await;
                drop(claim);
                res
            })
        }
        kind::ROLE_REMOVE => {
            let role = op.input["role"].as_str()?.to_owned();
            let purge = op.input["purge_data"].as_bool()?;
            let previous = op.input["previous"].as_str()?.to_owned();
            let claim = state
                .node_locks
                .claim(std::slice::from_ref(&op.node))
                .ok()?;
            let node = op.node.clone();
            Box::pin(async move {
                let res = role_remove(s, node, role, purge, previous).await;
                drop(claim);
                res
            })
        }
        instances::CREATE => {
            let databases: Vec<instances::AttachDatabase> = match op.input.get("databases") {
                None | Some(Value::Null) => Vec::new(),
                Some(v) => serde_json::from_value(v.clone()).ok()?,
            };
            Box::pin(instances::create(
                s,
                int("instance_id")?,
                op.input
                    .get("seed_archive")
                    .filter(|v| !v.is_null())
                    .cloned(),
                databases,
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
        instances::DESTROY => Box::pin(instances::destroy(s, int("instance_id")?)),
        conn::HOLD => Box::pin(conn::hold(s, op.id, int("held_id")?)),
        conn::REVOKE => Box::pin(conn::pairing_revoke(
            s,
            op.input["consumer"].as_str()?.to_owned(),
            op.input["serving"].as_str()?.to_owned(),
        )),
        production::CLONE => {
            let id = int("instance_id")?;
            let claim = state
                .route_locks
                .claim(std::slice::from_ref(&op.node))
                .ok()?;
            Box::pin(async move {
                let res = production::clone(s, id).await;
                drop(claim);
                res
            })
        }
        production::ROLLBACK => Box::pin(production::rollback(s, int("instance_id")?)),
        production::ENV_SYNC => Box::pin(production::sync_environment(s, int("instance_id")?)),
        power::SLEEP => Box::pin(power::sleep(s, int("instance_id")?)),
        power::WAKE => Box::pin(power::wake(s, int("instance_id")?)),
        transfer::TRANSFER => {
            let plan = transfer::Plan::from_input(&op.input)?;
            let claim = state
                .route_locks
                .claim(&[plan.source.clone(), plan.destination.clone()])
                .ok()?;
            Box::pin(async move {
                let res = transfer::transfer(s, plan).await;
                drop(claim);
                res
            })
        }
        kind::PROCESS_CREATE => Box::pin(processes::create(
            s,
            int("process")?,
            op.input["start"].as_bool()?,
        )),
        kind::PROCESS_UPDATE => Box::pin(processes::update(s, op.id, int("process")?)),
        kind::PROCESS_START => Box::pin(processes::control(
            s,
            int("process")?,
            action::PROCESS_START,
        )),
        kind::PROCESS_STOP => {
            Box::pin(processes::control(s, int("process")?, action::PROCESS_STOP))
        }
        kind::PROCESS_RESTART => Box::pin(processes::control(
            s,
            int("process")?,
            action::PROCESS_RESTART,
        )),
        kind::PROCESS_DESTROY => Box::pin(processes::destroy(s, int("process")?)),
        firewall::ALLOW | firewall::DENY | firewall::REMOVE => Box::pin(firewall::job(
            s,
            op.kind.clone(),
            op.node.clone(),
            int("rule_id")?,
        )),
        relocate::KIND => {
            let role = op.input["role"].as_str()?.to_owned();
            let from = op.input["from"].as_str()?.to_owned();
            let to = op.node.clone();
            let claim = state.node_locks.claim(&[from.clone(), to.clone()]).ok()?;
            Box::pin(async move {
                let res = relocate::job(s, role, from, to).await;
                drop(claim);
                res
            })
        }
        environment::KIND if op.input["operation"] == "update" => {
            Box::pin(environment::update(s, int("instance_id")?, op.id))
        }
        environment::KIND => {
            let keys = serde_json::from_value(op.input["keys"].clone()).ok()?;
            Box::pin(environment::job(
                s,
                int("instance_id")?,
                op.input["operation"].as_str()?.to_owned(),
                keys,
                op.input["force"].as_bool()?,
            ))
        }
        k if k.starts_with("schedule.") => {
            schedules::job(s, k, op.input["schedule_id"].as_str()?.to_owned())?
        }
        kind::NODE_CONVERGE => return converge::resume(state, op),
        k if k.starts_with("tool.") => return tools::resume(state, op),
        _ => {
            return crate::api::databases::resume(state, op)
                .or_else(|| crate::api::websockets::resume(state, op))
                .or_else(|| crate::api::routes::resume(state, op))
                .or_else(|| crate::api::instances::attachments::resume(state, op))
                .or_else(|| crate::api::projects::source::resume(state, op))
                .or_else(|| crate::api::instances::setup::resume(state, op));
        }
    })
}

/// Rebuilds a running Operation's job on Gateway start, reclaiming any per-node Route publication
/// hold that depends on the Instance's stored Routes (`instance.create` with a Route,
/// `instance.destroy` with a pending/active/removing Route).
async fn resume_job(state: &AppState, op: &Operation) -> crate::db::Result<Option<Job>> {
    let holds_route = match op.kind.as_str() {
        instances::CREATE => match op.input["instance_id"].as_i64() {
            Some(id) => !db::routes::for_instance(id).await?.is_empty(),
            None => return Ok(None),
        },
        instances::DESTROY => match op.input["instance_id"].as_i64() {
            Some(id) => db::routes::for_instance(id)
                .await?
                .iter()
                .any(|r| matches!(r.status.as_str(), "pending" | "active" | "removing")),
            None => return Ok(None),
        },
        _ => false,
    };
    if holds_route {
        let Some(claim) = state.route_locks.claim(std::slice::from_ref(&op.node)).ok() else {
            return Ok(None);
        };
        let Some(job) = resumable(state, op) else {
            return Ok(None);
        };
        return Ok(Some(Box::pin(async move {
            let res = job.await;
            drop(claim);
            res
        })));
    }
    Ok(resumable(state, op))
}

/// After a Gateway restart: every running Operation whose job can be rebuilt runs again and waits
/// for the orders it already sent; every other one fails.
pub async fn resume(state: &AppState) -> crate::db::Result<()> {
    let running = db::running_operations().await?;
    for mut op in running {
        if let Some(job) = resume_job(state, &op).await? {
            tracing::info!(id = %op.id, kind = %op.kind, node = %op.node, "resuming operation");
            spawn(op, job);
        } else {
            op.status = Status::Failed;
            op.error = Some("interrupted: the Gateway restarted".into());
            op.finished_at = Some(Utc::now());
            db::finish_operation(&op).await?;
            instances::interrupted(&op).await?;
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
    Ok(load_node(node)
        .await?
        .map(|n| state.agents.liveness(n.last_seen, Utc::now())))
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
/// marked `failed`, as Orbit marks the roles of a failed enrollment: a failed role takes `role add` again or `role
/// remove`, a pending one neither. When it fails before check-in (e.g. heartbeat timeout), it also revokes the node's
/// NATS key and clears any racing pre-join check-in fields so the bootstrapped agent cannot check in later.
pub async fn node_add(
    state: AppState,
    target: Target,
    started: DateTime<Utc>,
    deadline: DateTime<Utc>,
) -> JobResult {
    let name = target.name.clone();
    let roles = target.roles.clone();
    let mut joined = false;
    let res = add_node(&state, target, started, deadline, &mut joined).await;
    if res.is_err() {
        laravel::db::transaction(async |_| {
            db::fail_pending_roles(&name, &roles).await?;
            if !joined {
                db::revoke_unjoined_node(&name).await?;
            }
            Ok(())
        })
        .await
        .map_err(db_err)?;
        if !joined {
            state.agents.forget(&name);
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
    deadline: DateTime<Utc>,
    joined: &mut bool,
) -> JobResult {
    let name = target.name.clone();
    let operation = current_operation().ok_or("node.add runs inside an Operation")?;
    let bootstrap = match db::operation_step(operation, BOOTSTRAP_STEP)
        .await
        .map_err(db_err)?
    {
        Some(done) => done,
        None => bootstrap_node(state, &target, operation).await?,
    };
    let keyed_at = bootstrap.result["keyed_at"]
        .as_str()
        .and_then(|t| t.parse::<DateTime<Utc>>().ok())
        .ok_or("node.add: the recorded bootstrap has no key time")?;
    // The agent counts as joined at its first heartbeat after it got this node.add's key: that heartbeat records the
    // seal key every order needs.
    let node = loop {
        match load_node(&name).await? {
            None => return Err(format!("node {name} was removed")),
            Some(n) if n.seal_key.is_some() && n.last_seen.is_some_and(|t| t >= keyed_at) => {
                break n;
            }
            Some(_) => {}
        }
        if Utc::now() >= deadline {
            return Err(format!(
                "no heartbeat from node {name} within {}s",
                state.node_add_timeout.num_seconds()
            ));
        }
        tokio::time::sleep(HEARTBEAT_POLL).await;
    };
    *joined = true;
    let heartbeat = Utc::now();
    let setup = match db::operation_step(operation, SETUP_STEP)
        .await
        .map_err(db_err)?
    {
        Some(done) => done.result,
        None => {
            let params = node_setup_params(
                &target.login_user,
                state.bootstrap.login_key(),
                target.harden_ssh,
            );
            let out = send_action(state, &name, action::NODE_SETUP, params)
                .await
                .map_err(|e| format!("node.setup: {e}"))?;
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
        apply_role(state, &name, role).await?;
    }
    let ms = |at: DateTime<Utc>| (at - started).num_milliseconds();
    Ok(json!({
        "version": node.version,
        "bootstrap": bootstrap.result["output"],
        "setup": setup,
        "roles_added": target.roles,
        "timings_ms": {"bootstrap": ms(bootstrap.done_at), "first_heartbeat": ms(heartbeat)},
    }))
}

/// The SSH step: issues the node's NATS key (the seed lives only in this call and the node's file) and runs the
/// bootstrap. Only a bootstrap that finished stores the key, in one transaction with the step's record: a refused
/// bootstrap leaves the key the node's agent runs with, and a recorded bootstrap is never run again, so the key never
/// changes after it. Until the key is stored, NATS refuses the new agent, which systemd starts again every 2 s.
async fn bootstrap_node(
    state: &AppState,
    target: &Target,
    operation: Uuid,
) -> Result<db::OperationStep, String> {
    let (nats_key, nats_seed) = crate::nats_auth::issue_node_key();
    let output = state
        .bootstrap
        .run(target, &nats_seed)
        .await
        .map_err(|e| format!("bootstrap over SSH: {e}"))?;
    let keyed_at = Utc::now();
    let done = db::OperationStep {
        result: json!({"output": output, "keyed_at": keyed_at.to_rfc3339()}),
        done_at: keyed_at,
    };
    laravel::db::transaction(async |_| {
        db::set_nats_key(&target.name, &nats_key).await?;
        db::put_operation_step(operation, BOOTSTRAP_STEP, &done.result, done.done_at).await
    })
    .await
    .map_err(db_err)?;
    Ok(done)
}

/// The `node.setup` params: the login user must still hold the Gateway's key before root login closes.
pub(crate) fn node_setup_params(login_user: &str, login_key: &str, harden_ssh: bool) -> Value {
    json!({"login_user": login_user, "public_key": login_key, "harden_ssh": harden_ssh})
}

/// node.role_add: the agent acknowledges `role.add`; the role becomes active, or failed.
pub async fn role_add(state: AppState, node: String, role: String) -> JobResult {
    apply_role(&state, &node, &role).await
}

/// Sends `role.add` (always with the node's full [`orbit_proto::RoleSettings`], `{}` when empty;
/// for `websocket`, also applies the current app registry so Reverb serves existing apps at once;
/// for a role that makes the Instance bridge, also binds the node's services to it ([`rebind_bridge`])),
/// then records the role `active` on success or `failed` if any step fails.
async fn apply_role(state: &AppState, node: &str, role: &str) -> JobResult {
    let outcome = async {
        require_online(state, node)
            .await
            .map_err(|e| format!("role {role}: {e}"))?;
        let settings = load_node(node)
            .await?
            .map(|n| n.settings)
            .unwrap_or_default();
        let params = json!({"role": role, "settings": settings});
        let mut out = send_step(state, node, action::ROLE_ADD, role, params)
            .await
            .map_err(|e| format!("role {role}: {e}"))?;
        if role == "websocket" {
            let registry = crate::api::websockets::apply_on(state.clone(), node.to_owned())
                .await
                .map_err(|e| format!("websocket registry on {node}: {e}"))?;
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
        Ok(out)
    }
    .await;
    let status = if outcome.is_ok() { "active" } else { "failed" };
    db::set_role(node, role, status, Utc::now())
        .await
        .map_err(db_err)?;
    outcome
}

/// The roles whose install makes the node's Instance bridge.
const BRIDGE_ROLES: [&str; 2] = ["app-dev", "app-prod"];

/// Binds the node's bridge-reachable services to its Instance bridge as it is now, after a role that makes the
/// bridge was added or removed: Reverb's listener for Instances (the app registry again, when the node's `websocket`
/// role is active) and each active database server (`database_server.create` again). Each records the bridge address
/// it binds, so an Instance on the node reaches it over the bridge. The agent reads the bridge itself; nothing that
/// already binds it changes.
pub(crate) async fn rebind_bridge(state: &AppState, node: &str) -> Result<Value, String> {
    let mut out = serde_json::Map::new();
    let websocket = db::get_role(node, "websocket")
        .await
        .map_err(db_err)?
        .is_some_and(|r| r.status == "active");
    if websocket {
        let order = step_order_id(action::WEBSOCKET_REGISTRY_APPLY, "role-bridge");
        let registry =
            crate::api::websockets::apply_on_order(state.clone(), node.to_owned(), order)
                .await
                .map_err(|e| format!("websocket registry on {node}: {e}"))?;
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
    const CODES: &[&str] = &["instance.host_busy", "host.lock_busy"];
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
        .map(|r| format!("{}: {}", r.code, r.message));
    let ready = match refused {
        Some(refused) => Err(refused),
        None => match require_online(&state, &node).await {
            Ok(()) => match db::node_seal_key(&node).await.map_err(db_err)? {
                None => Err(format!("node {node} not found")),
                Some(None) => Err(format!(
                    "node {node} has no seal key yet: its agent sends one with its first heartbeat"
                )),
                Some(Some(_)) => Ok(()),
            },
            Err(e) => Err(e),
        },
    };
    let (res, unchanged) = match ready {
        Ok(()) => {
            let params = role_remove_params(&role, purge);
            let res = send_action(&state, &node, action::ROLE_REMOVE, params).await;
            let unchanged = matches!(&res, Err(err) if role_remove_unchanged_refusal(err));
            (res, unchanged)
        }
        Err(e) => (Err(e), true),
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
        return Err(format!("node {node} not found"));
    };
    if let Some(refused) = db::node_removal::claim(&node, offline, Utc::now())
        .await
        .map_err(db_err)?
    {
        return Err(format!("{}: {}", refused.code, refused.message));
    }
    let (agent, roles_removed) = if offline {
        (None, Vec::new())
    } else {
        let roles_to_remove = removal_roles(&record.roles);
        match remove_online_node(&state, &node, &roles_to_remove).await {
            Ok((agent, roles_removed)) => (Some(agent), roles_removed),
            Err(e) => {
                laravel::db::transaction(async |_| {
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
) -> Result<(Value, Vec<String>), String> {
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
        laravel::db::transaction(async |_| {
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
        laravel::db::transaction(async |_| {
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

async fn require_node_remove_online(state: &AppState, node: &str) -> Result<(), String> {
    match online(state, node).await? {
        Some(true) => Ok(()),
        _ => Err(
            "node.unreachable: The Node does not answer. Remove it with offline and force."
                .to_owned(),
        ),
    }
}

/// node.action (debugging): sends any other action kind and returns its output.
pub async fn node_action(state: AppState, node: String, kind: String, params: Value) -> JobResult {
    send_action(&state, &node, &kind, params).await
}

/// Whether the node is online, by the heartbeats this Gateway takes; None when it is not known.
/// While liveness is [`Liveness::Unknown`] (before the 15 s window settles after start/recovery,
/// or while the heartbeat subscriber is stale or disconnected), the check waits rather than
/// judging the node offline.
pub(crate) async fn online(state: &AppState, node: &str) -> Result<Option<bool>, String> {
    loop {
        match node_liveness(state, node).await? {
            None => return Ok(None),
            Some(Liveness::Online) => return Ok(Some(true)),
            Some(Liveness::Offline { .. } | Liveness::NotSeen) => return Ok(Some(false)),
            Some(Liveness::Unknown) => tokio::time::sleep(HEARTBEAT_POLL).await,
        }
    }
}

pub(crate) async fn require_online(state: &AppState, node: &str) -> Result<(), String> {
    match online(state, node).await? {
        None => Err(format!("node {node} not found")),
        Some(false) => Err(format!("node {node} is offline")),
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

/// Sends one action of `kind` to each node at once and answers in the same order. Each target gets
/// a named step (`node-<i>`) in the list's order before anything is sent, so a job that runs again
/// after a Gateway restart gives each node the order id it had before.
pub async fn send_actions(
    state: &AppState,
    kind: &str,
    sends: Vec<(String, Value)>,
) -> Vec<JobResult> {
    let orders: Vec<_> = sends
        .into_iter()
        .enumerate()
        .map(|(i, (node, params))| (node, params, order_id(kind, Some(&format!("node-{i}")))))
        .collect();
    futures::future::join_all(
        orders.into_iter().map(|(node, params, id)| async move {
            send_order(state, &node, kind, params, id).await
        }),
    )
    .await
}

/// Sends one action as order `id` ([`step_order_id`]) and returns its output.
pub(crate) async fn send_order(
    state: &AppState,
    node: &str,
    kind: &str,
    params: Value,
    id: String,
) -> JobResult {
    // The agent drops an order whose id it cannot journal without a receipt; refuse it here instead of waiting it out.
    if !orbit_proto::is_order_id(&id) {
        return Err(format!(
            "operation.order_id_invalid: order id {id} is not 1 to 100 letters, digits, '-' or '.'"
        ));
    }
    let timeout = order_timeout(kind, &params);
    // Every order's params are sealed to the node's key: no secret is ever plain text on NATS.
    let recipient = match db::node_seal_key(node).await.map_err(db_err)? {
        None => return Err(format!("node {node} not found")),
        Some(None) => {
            return Err(format!(
                "node {node} has no seal key yet: its agent sends one with its first heartbeat"
            ));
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
    let res = state.bus.send(node, &order, timeout).await?;
    if res.ok {
        Ok(res.output)
    } else {
        Err(res.error.unwrap_or_else(|| "action failed".into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The agent's worst case for a database action touching `names` databases and logins: the sum
    /// of the bounded waits on its longest path, each at its limit
    /// (`orbit_proto::database_limits`). Logins and statements are counted from the agent's
    /// `executor/database*` code and rounded up; the Valkey path of create and destroy (ACL
    /// socket I/O, a restart, the readiness wait and the ACL settle) is counted where it is longer.
    fn database_worst_case(kind: &str, names: u32) -> Duration {
        use orbit_proto::database_limits as l;
        let sql = |connects: u32, statements: u32, limit: Duration| {
            l::CONNECT * connects + limit * statements
        };
        let valkey_change =
            l::VALKEY_IO * 14 + l::CONTAINER_COMMAND + l::SERVER_READY + l::VALKEY_ACL_SETTLE;
        match kind {
            // Session setup, BEGIN, prepare, the statement and the rollback.
            action::DATABASE_READ | action::DATABASE_WRITE => sql(1, 5, l::SQL_STATEMENT),
            action::DATABASE_IMPORT => l::IMPORT_START,
            // Admin login, wrong-password probe and the user's own login; role, grants, checks.
            action::DATABASE_USER_CREATE => sql(3, 16, l::ADMIN_STATEMENT),
            // The container, the legacy PostgreSQL container's inspect and removal, the firewall.
            action::DATABASE_SERVER_DESTROY => l::CONTAINER_REMOVE * 2 + l::CONTAINER_COMMAND * 2,
            action::DATABASE_SERVER_CLOSE => valkey_change,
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
            action::DATABASE_READ,
            action::DATABASE_WRITE,
            action::DATABASE_IMPORT,
            action::DATABASE_USER_CREATE,
            action::DATABASE_SERVER_DESTROY,
            action::DATABASE_SERVER_CLOSE,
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
            created_at: Utc::now(),
            finished_at: None,
        };
        let stderr = crate::api::tests::SECRET_SHAPES
            .map(|(line, _)| line)
            .join("\n");
        tracing::subscriber::with_default(subscriber, || conclude(&mut op, Err(stderr)));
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
            created_at: Utc::now(),
            finished_at: None,
        };
        let stderr =
            format!("{pem_body}\n-----END PRIVATE KEY-----\nremote: \x1b[31m{token}\x1b[0m denied");
        tracing::subscriber::with_default(subscriber, || conclude(&mut op, Err(stderr)));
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
    fn conclude_preserves_database_read_tokens_and_caddy_adopt_data() {
        let sanctum_hash = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
        let mut db_op = Operation {
            id: Uuid::new_v4(),
            kind: "database.read".into(),
            node: "db".into(),
            input: json!({"slug": "shop", "database": "shop", "mode": "query"}),
            status: Status::Running,
            result: None,
            error: None,
            created_at: Utc::now(),
            finished_at: None,
        };
        conclude(
            &mut db_op,
            Ok(json!({
                "columns": ["token"],
                "rows": [{"token": sanctum_hash}],
                "row_count": 1,
                "truncated": false
            })),
        );
        assert_eq!(db_op.status, Status::Succeeded);
        assert_eq!(
            db_op.result.as_ref().unwrap()["rows"][0]["token"],
            sanctum_hash
        );

        let site_text = "api.example.com {\n    reverse_proxy https://backend {\n        header_up Authorization \"Bearer upstream-secret-token-12345\"\n    }\n}\n";
        let mut caddy_op = Operation {
            id: Uuid::new_v4(),
            kind: "caddy.adopt".into(),
            node: "edge".into(),
            input: json!({"unit": "caddy.service"}),
            status: Status::Running,
            result: None,
            error: None,
            created_at: Utc::now(),
            finished_at: None,
        };
        conclude(
            &mut caddy_op,
            Ok(json!({
                "sha256": sanctum_hash,
                "served": {"api.example.com": sanctum_hash},
                "sites": [{"name": "api", "text": site_text}]
            })),
        );
        assert_eq!(caddy_op.status, Status::Succeeded);
        let result = caddy_op.result.as_ref().unwrap();
        assert_eq!(result["sha256"], sanctum_hash);
        assert_eq!(result["served"]["api.example.com"], sanctum_hash);
        assert_eq!(result["sites"][0]["text"], site_text);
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
        assert_eq!(
            action_timeout(action::INSTANCE_DEPLOY),
            DEPLOY_ACTION_TIMEOUT
        );
        assert_eq!(
            action_timeout(action::SCHEDULE_CREATE),
            PROCESS_ACTION_TIMEOUT
        );
        assert_eq!(action_timeout(action::SCHEDULE_LOGS), ACTION_TIMEOUT);
        assert_eq!(
            action_timeout(action::PROCESS_RESTART),
            PROCESS_ACTION_TIMEOUT
        );
        assert_eq!(action_timeout(action::PROCESS_LOGS), ACTION_TIMEOUT);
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
            action_timeout(action::WEBSOCKET_REGISTRY_APPLY),
            REGISTRY_ACTION_TIMEOUT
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
            assert!(err.starts_with("operation.order_id_invalid:"), "{err}");
        }
    }

    /// The longest attach step of `instance:create` still makes an order id the agent accepts.
    #[tokio::test]
    async fn every_attach_step_makes_a_valid_order_id() {
        let operation = Uuid::new_v4();
        STEPS
            .scope(
                Steps {
                    operation,
                    sent: Mutex::default(),
                },
                async move {
                    let id = step_order_id(
                        action::INSTANCE_CONNECTION_ENVIRONMENT,
                        &format!("attach-db-{}", usize::MAX),
                    );
                    assert!(orbit_proto::is_order_id(&id), "{id}");
                },
            )
            .await;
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

    #[tokio::test]
    async fn long_running_kinds_resume_and_the_rest_do_not() {
        let state = AppState::offline().await;
        for (kind, input) in [
            (
                kind::NODE_ADD,
                json!({"name": "n", "host": "h", "ssh_port": 22, "ssh_user": "root", "ssh_key": "gateway",
                    "ssh_host_fingerprint": "SHA256:x", "login_user": "orbit", "http_port": 80, "https_port": 443,
                    "harden_ssh": true, "roles": []}),
            ),
            (kind::NODE_REMOVE, json!({"offline": false, "force": false})),
            (kind::ACTION, json!({"kind": "ping", "params": null})),
            (kind::ROLE_ADD, json!({"role": "database"})),
            (instances::CREATE, json!({"instance_id": 4})),
            (instances::DEPLOY, json!({"instance_id": 4, "commit": null})),
            (instances::DESTROY, json!({"instance_id": 4})),
            (production::CLONE, json!({"instance_id": 4})),
            (production::ROLLBACK, json!({"instance_id": 4})),
            (kind::PROCESS_CREATE, json!({"process": 2, "start": true})),
            (kind::PROCESS_UPDATE, json!({"process": 2})),
            (kind::PROCESS_START, json!({"process": 2})),
            (kind::PROCESS_STOP, json!({"process": 2})),
            (kind::PROCESS_RESTART, json!({"process": 2})),
            (kind::PROCESS_DESTROY, json!({"process": 2})),
            (firewall::ALLOW, json!({"rule_id": 3})),
            (firewall::DENY, json!({"rule_id": 3})),
            (firewall::REMOVE, json!({"rule_id": 3})),
            (relocate::KIND, json!({"role": "websocket", "from": "a"})),
            (
                kind::ROLE_REMOVE,
                json!({"role": "vpn", "purge_data": false, "previous": "active"}),
            ),
            (
                "database_server.create",
                json!({"server_id": 1, "slug": "pg", "address": "10.0.0.7"}),
            ),
            ("database.create", json!({"server_id": 1, "slug": "shop"})),
            (
                "database.destroy",
                json!({"server_id": 1, "slug": "shop", "previous": "active"}),
            ),
            (
                "database_user.create",
                json!({"server_id": 1, "database": "shop", "username": "r", "read_only": false, "replication": false, "attempt": "a"}),
            ),
            (
                "websocket.app_create",
                json!({"name": "chat", "nodes": ["n1"]}),
            ),
            (
                "websocket.app_destroy",
                json!({"app_id": "a", "nodes": ["n1"]}),
            ),
            (
                "websocket.app_rotate",
                json!({"name": "chat", "nodes": ["n1"]}),
            ),
            (
                "database_server.destroy",
                json!({"server_id": 1, "slug": "pg", "previous": "active"}),
            ),
            ("route.create", json!({"route_id": 1})),
            (
                "route.destroy",
                json!({"route_id": 1, "previous": "active", "contact": true}),
            ),
            (
                "route.target_set",
                json!({"route_id": 1, "instance_id": 2, "changed": true}),
            ),
            ("route.caddy_converge", json!({"node": "n1"})),
            (
                "route.update",
                json!({"route_id": 1, "domain": "b.orbit", "publication": "private",
                       "previous": {"domain": "a.orbit", "publication": "private"}}),
            ),
            ("instance.sleep", json!({"instance_id": 4})),
            ("instance.wake", json!({"instance_id": 4})),
            (
                "instance.transfer",
                json!({"instance_id": 4, "source": "a", "destination": "b",
                       "transfer": "0123456789abcdef", "container": "instance-4", "address": "10.0.0.4"}),
            ),
            (
                "instance.database_add",
                json!({"instance_id": 4, "slug": "shop", "prefix": "DB"}),
            ),
            (
                "instance.database_remove",
                json!({"instance_id": 4, "slug": "shop", "prefix": "DB"}),
            ),
            (
                "instance.websocket_add",
                json!({"instance_id": 4, "name": "chat"}),
            ),
            (
                "instance.websocket_remove",
                json!({"instance_id": 4, "name": "chat"}),
            ),
        ] {
            assert!(resumable(&state, &op(kind, input)).is_some(), "{kind}");
        }
        // Without the input fields their job needs, as an Operation an older Gateway recorded.
        assert!(resumable(&state, &op(kind::ROLE_ADD, json!({}))).is_none());
        // A node.add from before the SSH step stored no target: it cannot run again.
        assert!(resumable(&state, &op(kind::NODE_ADD, json!({}))).is_none());
        assert!(resumable(&state, &op("database.create", json!({}))).is_none());
        assert!(
            resumable(
                &state,
                &op(
                    kind::ROLE_REMOVE,
                    json!({"role": "vpn", "purge_data": false})
                )
            )
            .is_none()
        );
        // As in Orbit, a read, a write or an import is the caller's to run again.
        for kind in ["database.read", "database.write", "database.import"] {
            let input = json!({"slug": "shop", "database": "shop", "mode": "query"});
            assert!(resumable(&state, &op(kind, input)).is_none(), "{kind}");
        }
        // A node lifecycle, converge, role change and Tool write hold their node; a held node cannot resume beside them.
        let held = state.node_locks.claim(&["n1".into()]).unwrap();
        assert!(
            resumable(
                &state,
                &op(
                    kind::NODE_ADD,
                    json!({"name": "n1", "host": "h", "ssh_port": 22, "ssh_user": "root", "ssh_key": "gateway",
                        "ssh_host_fingerprint": "SHA256:x", "login_user": "orbit", "http_port": 80, "https_port": 443,
                        "harden_ssh": true, "roles": []})
                )
            )
            .is_none()
        );
        assert!(
            resumable(
                &state,
                &op(kind::NODE_REMOVE, json!({"offline": false, "force": true}))
            )
            .is_none()
        );
        assert!(
            resumable(
                &state,
                &op(kind::NODE_CONVERGE, json!({"roles": null, "full": false}))
            )
            .is_none()
        );
        assert!(resumable(&state, &op(kind::ROLE_ADD, json!({"role": "database"}))).is_none());
        assert!(
            resumable(
                &state,
                &op(
                    kind::ROLE_REMOVE,
                    json!({"role": "database", "purge_data": false, "previous": "active"})
                )
            )
            .is_none()
        );
        assert!(
            resumable(
                &state,
                &op(relocate::KIND, json!({"role": "gateway", "from": "n0"}))
            )
            .is_none()
        );
        assert!(resumable(&state, &op(tools::REMOVE, json!({"tool_id": 1}))).is_none());
        drop(held);
        let held_source = state.node_locks.claim(&["n0".into()]).unwrap();
        assert!(
            resumable(
                &state,
                &op(relocate::KIND, json!({"role": "gateway", "from": "n0"}))
            )
            .is_none()
        );
        drop(held_source);
        for (kind, input) in [
            (kind::NODE_CONVERGE, json!({"roles": null, "full": false})),
            (
                kind::NODE_CONVERGE,
                json!({"roles": ["websocket"], "full": true}),
            ),
            (
                tools::INSTALL,
                json!({"tool_id": 1, "previous": {"desired_version": "1.0", "apt_repository_id": null,
                    "release": null, "installed_version": "1.0"}}),
            ),
            (tools::UPDATE, json!({"tool_id": 1, "previous": null})),
            (tools::REMOVE, json!({"tool_id": 1})),
            (tools::CONVERGE, json!({"tool_ids": [1, 2]})),
            (tools::APT_REPOSITORY_ADD, json!({"repository_id": 1})),
            (tools::APT_REPOSITORY_REMOVE, json!({"repository_id": 1})),
        ] {
            // Each resumed job holds its node until it ends.
            let job = resumable(&state, &op(kind, input));
            assert!(job.is_some(), "{kind}");
            drop(job);
        }
        assert!(resumable(&state, &op(tools::REMOVE, json!({}))).is_none());

        // Route publication Operations hold their node(s) on resume too.
        let held_route = state.route_locks.claim(&["n1".into()]).unwrap();
        for (kind, input) in [
            ("route.create", json!({"route_id": 1})),
            (
                "route.destroy",
                json!({"route_id": 1, "previous": "active", "contact": true}),
            ),
            (
                "route.target_set",
                json!({"route_id": 1, "instance_id": 2, "changed": true}),
            ),
            ("route.caddy_converge", json!({"node": "n1"})),
            (
                "route.update",
                json!({"route_id": 1, "domain": "b.orbit", "publication": "private",
                       "previous": {"domain": "a.orbit", "publication": "private"}}),
            ),
            (production::CLONE, json!({"instance_id": 4})),
            (
                transfer::TRANSFER,
                json!({"instance_id": 4, "source": "n1", "destination": "b",
                       "transfer": "0123456789abcdef", "container": "instance-4", "address": "10.0.0.4"}),
            ),
            (
                transfer::TRANSFER,
                json!({"instance_id": 4, "source": "a", "destination": "n1",
                       "transfer": "0123456789abcdef", "container": "instance-4", "address": "10.0.0.4"}),
            ),
        ] {
            assert!(resumable(&state, &op(kind, input)).is_none(), "{kind}");
        }
        drop(held_route);
    }
}
