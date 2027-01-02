//! Operations: recorded, async units of work.

pub mod instances {
    pub use super::kinds::instances::*;
    pub use crate::validation::instance::*;
}
pub mod attach;
pub mod cancel;
pub mod conn;
pub mod interrupt;
pub mod kinds;
pub mod power;
pub mod progress;

/// The member name a stored nested fleet keeps for its inner Hub's guest (`db::nested_fleets::set`). No order uses it.
pub(crate) mod former_names {
    use serde_json::Value;

    pub(crate) fn fleet(fleet: &mut Value) {
        if let Some(members) = fleet.as_object_mut()
            && let Some(guest) = members.remove("hub")
        {
            members.insert("gateway".to_owned(), guest);
        }
    }
}

use std::{collections::HashMap, future::Future, pin::Pin, sync::Mutex, time::Duration};

use chrono::Utc;
use futures::future::BoxFuture;
use orbit_proto::firewall::confirm;
use orbit_proto::{Order, action, instance_exec::Exec, rpc};
use serde_json::Value;
use uuid::Uuid;

use crate::bus::Callee;
use crate::{
    AppState, bus_orders,
    db::{self, Operation, Status},
    node_id::NodeId,
    presence::{Liveness, Transport},
};

/// How long the Hub waits for an agent to answer an action.
pub const ACTION_TIMEOUT: Duration = Duration::from_secs(30);

/// How long the Hub waits for `conn.session_issue` and `conn.session_revoke`: covers one full
/// JetStream [`orbit_proto::jetstream::ACK_WAIT`] redelivery (30 s) if `orbit-agent` restarts right after
/// pulling the order during a swap, plus normal execution margin.
pub const CONN_SESSION_ACTION_TIMEOUT: Duration = Duration::from_secs(60);

/// How long the Hub waits for `role.add` and `role.remove`, which download and install software.
pub const ROLE_ACTION_TIMEOUT: Duration = Duration::from_secs(30 * 60);

/// How long the Hub waits for a whole Instance action that runs no step list: a rollback, a transfer's restore, the
/// Process definitions.
pub const INSTANCE_ACTION_TIMEOUT: Duration = Duration::from_secs(30 * 60);
/// How long the Hub waits for an Instance action that runs a step list (`instance.create`, `instance.setup`,
/// `instance.deploy`, `instance.destroy`): its steps alone may take an hour together
/// ([`orbit_proto::step_limits::MAX_TOTAL_SECONDS`]), besides the container, checkout, Processes and seed.
pub const STEPS_ACTION_TIMEOUT: Duration = Duration::from_secs(90 * 60);
/// How long the Hub waits for `instance.transfer_export` and `instance.transfer_import`: the agent gives the Incus
/// export or import and the object store copy up to an hour each.
pub const TRANSFER_ACTION_TIMEOUT: Duration = Duration::from_secs(2 * 60 * 60);
/// How long the Hub waits for a Process unit change: systemd may wait out a unit's stop
/// timeout before it starts it again.
pub const PROCESS_ACTION_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// How long the Hub waits for a Docker Process create or update: up to 600 s image pull,
/// 180 s container change, 155 s readiness and health check, and on a failed update up to 180 s
/// rollback plus 155 s restored-container check (1300 s worst case).
pub const DOCKER_PROCESS_ACTION_TIMEOUT: Duration = Duration::from_secs(25 * 60);

/// How long the Hub waits for `instance.connection_environment`: a device change, a `.env` edit and unit restarts.
pub const ATTACH_ACTION_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// The room a production `instance.release_environment` gets above its agent's command waits
/// ([`orbit_proto::release_limits::environment_worst_case`]): the release inventory, the `.env` write and the
/// configuration-cache check.
pub const RELEASE_ENVIRONMENT_MARGIN: Duration = Duration::from_secs(2 * 60);

/// How long the Hub waits for `database_server.create`: an image pull, the first start, a login and the restart
/// without the password.
pub const DATABASE_SERVER_ACTION_TIMEOUT: Duration = Duration::from_secs(15 * 60);

/// The longest node RPC: a database login and up to five 25-second statements, plus time to deliver the reply.
/// The node's reply permission uses the same budget, and the HTTP routes allow extra time around the RPC.
pub const DATABASE_READ_TIMEOUT: Duration = Duration::from_secs(150);

/// How long the Hub waits for a `database.write` order.
pub const DATABASE_SQL_ACTION_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// How long the Hub waits for a `database.import` order: the load's hard limit
/// ([`orbit_proto::database_limits::IMPORT_LOAD`], its rollback and recount included) and two minutes to pull the
/// order and send the receipt.
pub const DATABASE_IMPORT_ACTION_TIMEOUT: Duration =
    orbit_proto::database_limits::IMPORT_LOAD.saturating_add(Duration::from_secs(120));

/// How long the Hub waits for `database_user.create`: three logins and the role, grant and
/// check statements, each at its 30 s limit.
pub const DATABASE_USER_ACTION_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// How long the Hub waits for `database_server.destroy` to remove its Docker containers.
pub const DATABASE_SERVER_DESTROY_ACTION_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// The part of a `database.create`, `database.register`, `database.test_clean` or
/// `database.destroy` budget that does not grow with the databases and logins it touches.
pub const DATABASE_POOL_ACTION_BASE: Duration = Duration::from_secs(15 * 60);

/// What each database or login a `database.create`, `database.register`, `database.test_clean`
/// or `database.destroy` touches adds to its budget: a login and its statements, each at its 30 s
/// limit.
pub const DATABASE_POOL_ACTION_PER_NAME: Duration = Duration::from_secs(5 * 60);

/// How long the Hub waits for the agent to bind the Instance listener through Caddy.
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
        | action::METRICS_EXPORTER_CONVERGE
        | action::METRICS_CADVISOR_CONVERGE
        | action::NODE_APT_UPGRADE
        | action::NODE_CONVERGE
        | action::DEVICES_CONVERGE
        | action::TOOL_CONVERGE
        | action::TOOL_INSTALL
        | action::TOOL_UPDATE
        | action::TOOL_REMOVE
        | action::TOOL_APT_REPOSITORY_ADD
        | action::CLUSTER_ROUTER_PREPARE
        | action::VPN_CONVERGE
        | action::NODE_WIREGUARD_CONVERGE => ROLE_ACTION_TIMEOUT,
        // Two sequential clone/boot cycles, Darwin artifact downloads and
        // checks, then stopped promotion. Cleanup may need two VM stops.
        action::PROVIDER_TEMPLATE_REFRESH => Duration::from_mins(120),
        action::PROVIDER_TEMPLATE_RECONCILE => Duration::from_mins(15),
        action::CONN_MESSAGE => orbit_proto::conn::MESSAGE_TIMEOUT + ACTION_TIMEOUT,
        action::INSTANCE_DEPLOY
        | action::INSTANCE_SPLIT_WORKER_PREPARE
        | action::INSTANCE_SPLIT_WEB_DEPLOY
        | action::INSTANCE_CREATE
        | action::INSTANCE_SETUP
        | action::INSTANCE_DESTROY => STEPS_ACTION_TIMEOUT,
        action::INSTANCE_CHECK => orbit_proto::instance_check::CHECK_BUDGET,
        action::INSTANCE_EXEC => {
            Exec::budget(orbit_proto::instance_exec::MAX_TIMEOUT_SECONDS) + ACTION_TIMEOUT
        }
        // mini downloads the input ZIP (TRANSFER_TIMEOUT), signs and verifies (ACTION_TIMEOUT),
        // and uploads the signed ZIP (TRANSFER_TIMEOUT), plus Hub delivery margin.
        action::MACOS_APP_SIGN => {
            orbit_proto::macos_signing::ACTION_TIMEOUT
                + orbit_proto::macos_signing::TRANSFER_TIMEOUT * 2
                + ACTION_TIMEOUT
        }
        // Managed macOS node streams the signed .app ZIP from presigned S3, verifies deep
        // codesign + helpers, and swaps atomically, plus Hub delivery margin.
        action::MACOS_APP_INSTALL => {
            orbit_proto::macos_app_install::ACTION_TIMEOUT + ACTION_TIMEOUT
        }
        // Delivery Mac prepares CI-built unsigned iOS app (prepare: 10m) or signs & installs on
        // the configured device (deliver: 15m), plus cleanup margin and Hub delivery margin.
        action::MACOS_IOS_DELIVERY => {
            orbit_proto::ios_delivery::DELIVER_TIMEOUT
                + orbit_proto::ios_delivery::CLEANUP_MARGIN
                + ACTION_TIMEOUT
        }
        action::PROJECT_SOURCE
        | action::PROCESS_INSTALL_INSTANCE_DEFINITIONS
        | action::INSTANCE_ROLLBACK
        | action::INSTANCE_SPLIT_WORKER_CUTOVER
        | action::INSTANCE_TRANSFER_RESTORE => INSTANCE_ACTION_TIMEOUT,
        action::INSTANCE_TASK_EXPORT => orbit_proto::instance_publish::EXPORT_TIMEOUT,
        action::INSTANCE_TASK_MERGE_BASE | action::INSTANCE_TASK_SYNC => Duration::from_mins(5),
        action::INSTANCE_REPLICA
        | action::BULK_FETCH
        | action::INSTANCE_TRANSFER_EXPORT
        | action::INSTANCE_TRANSFER_IMPORT => TRANSFER_ACTION_TIMEOUT,
        action::PROCESS_CREATE
        | action::PROCESS_START
        | action::PROCESS_STOP
        | action::PROCESS_RESTART
        | action::PROCESS_DESTROY
        | action::SCHEDULE_CREATE
        | action::SCHEDULE_ENABLE
        | action::SCHEDULE_DISABLE
        | action::SCHEDULE_DESTROY
        | action::SCHEDULE_INSTALL_INSTANCE_DEFINITIONS
        | action::NODE_POOL_EXPAND
        // It starts or stops one service, after the order ahead of it.
        | action::REMOTE_CONTROL_TERMINAL_CONVERGE => PROCESS_ACTION_TIMEOUT,
        action::PROCESS_UPDATE => DOCKER_PROCESS_ACTION_TIMEOUT,
        action::INSTANCE_SLEEP
        | action::INSTANCE_SLEEP_FROZEN
        | action::INSTANCE_WAKE
        | action::INSTANCE_WAKE_TASK => POWER_ACTION_TIMEOUT,
        // Restarting the Instance's units may take up to 2 minutes.
        action::INSTANCE_CONNECTION_ENVIRONMENT
        | action::INSTANCE_SYNC_ENVIRONMENT
        | action::INSTANCE_MAILPIT_SETUP => ATTACH_ACTION_TIMEOUT,
        action::DATABASE_SERVER_CREATE | action::DATABASE_SERVER_RESTART => {
            DATABASE_SERVER_ACTION_TIMEOUT
        }
        action::DATABASE_WRITE => DATABASE_SQL_ACTION_TIMEOUT,
        action::DATABASE_IMPORT => DATABASE_IMPORT_ACTION_TIMEOUT,
        action::DATABASE_USER_CREATE => DATABASE_USER_ACTION_TIMEOUT,
        action::DATABASE_SERVER_DESTROY | action::DATABASE_SERVER_TRANSFER_RETIRE => {
            DATABASE_SERVER_DESTROY_ACTION_TIMEOUT
        }
        action::DATABASE_SERVER_TRANSFER_RESTORE => DATABASE_SERVER_ACTION_TIMEOUT,
        // The archive, its upload or download, and the restore each take up to their limit.
        action::DATABASE_SERVER_TRANSFER_EXPORT | action::DATABASE_SERVER_TRANSFER_IMPORT => {
            orbit_proto::database_limits::SERVER_TRANSFER * 2 + DATABASE_SERVER_ACTION_TIMEOUT
        }
        action::DATABASE_CREATE
        | action::DATABASE_REGISTER
        | action::DATABASE_TEST_CLEAN
        | action::DATABASE_DESTROY => database_pool_timeout(1),
        action::CONN_SESSION_ISSUE
        | action::CONN_HOST_SESSION_ISSUE
        | action::CONN_SESSION_REVOKE => CONN_SESSION_ACTION_TIMEOUT,
        action::WEBSOCKET_LISTENER
        | action::METRICS_EXPORTER_REMOVE
        | action::METRICS_CADVISOR_REMOVE
        | action::INCUS_PEER_CLIENT_IDENTITY => WEBSOCKET_LISTENER_TIMEOUT,
        action::INCUS_PEER_TRUST_ENSURE => WEBSOCKET_LISTENER_TIMEOUT + confirm::TURN,
        // The node keeps the changed table only once it reached this Hub over a new connection.
        action::FIREWALL_APPLY | action::DNS_CONVERGE => {
            ACTION_TIMEOUT + confirm::TURN + confirm::LIMIT
        }
        // The node asks this Hub twice, and `ufw` can take its time to stop and to come back.
        action::FIREWALL_UFW_RETIRE => {
            ACTION_TIMEOUT + orbit_proto::firewall::ufw::RETIRE_LIMIT
        }
        // They change the firewall without a confirmation, after the change ahead of them.
        action::HUB_SWITCH_CONFIRM
        | action::HUB_SWITCH_ROLLBACK
        | action::VPN_HUB_FENCE
        | action::VPN_HUB_RETIRE
        | action::BULK_OFFER
        | action::BULK_RELEASE => ACTION_TIMEOUT + confirm::TURN,
        // A switch that cannot be applied changes it again on its way back.
        action::HUB_SWITCH_EXECUTE => ACTION_TIMEOUT + confirm::TURN * 2,
        _ => ACTION_TIMEOUT,
    }
}

/// How long the Hub waits for the answer to a call ([`orbit_proto::rpc`]).
pub fn call_timeout(kind: &str) -> Duration {
    match kind {
        rpc::kind::WEBSOCKET_HEALTH
        | rpc::kind::DOCKER_PROCESS_STATE
        | rpc::kind::CADDY_METRICS_DISCOVERY => Duration::from_secs(4),
        // The agent stops by itself before that, and then says so.
        rpc::kind::METRICS_DASHBOARD
        | rpc::kind::METRICS_ROUTES
        | rpc::kind::METRICS_RUNS
        | rpc::kind::METRICS_DATABASES
        | rpc::kind::METRICS_PROCESSES => orbit_proto::dashboard::BUDGET + Duration::from_secs(5),
        rpc::kind::METRICS_TASK_FACTS
        | rpc::kind::METRICS_TASK_REPORT
        | rpc::kind::METRICS_TASK_ROLLING => orbit_proto::task_insights::TIMEOUT,
        rpc::kind::METRICS_ADVISORIES
        | rpc::kind::METRICS_ADVISORIES_ASSESS
        | rpc::kind::METRICS_ADVISORIES_REFRESH => orbit_proto::advisories::TIMEOUT,
        // The agent asks Docker for up to three seconds.
        rpc::kind::DOCKER_AVAILABLE | <rpc::DependencyScan as rpc::Call>::KIND => {
            Duration::from_secs(10)
        }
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
    // A nested Instance's create or deploy also runs its fleet phase and stops and starts its inner guests around the
    // paired seed: the Hub waits for that too, so a copy's hold on the default's seed lasts as long as the agent
    // may still be working.
    let nested = matches!(kind, action::INSTANCE_CREATE | action::INSTANCE_DEPLOY)
        && params.get("nested").is_some_and(|n| !n.is_null());
    let extra = if nested {
        Duration::from_secs(orbit_proto::nested_fleet::ORDER_EXTRA_SECONDS)
    } else {
        Duration::ZERO
    };
    plain_order_timeout(kind, params) + extra
}

fn plain_order_timeout(kind: &str, params: &Value) -> Duration {
    match kind {
        action::INSTANCE_CREATE
            if params
                .get("seed_archive")
                .is_some_and(|archive| !archive.is_null()) =>
        {
            STEPS_ACTION_TIMEOUT + TRANSFER_ACTION_TIMEOUT
        }
        action::PROCESS_CREATE
            if matches!(
                params.get("runtime").and_then(Value::as_str),
                Some("docker" | orbit_proto::docker::CONFINED_RUNTIME)
            ) =>
        {
            DOCKER_PROCESS_ACTION_TIMEOUT
        }
        action::DATABASE_CREATE
        | action::DATABASE_REGISTER
        | action::DATABASE_TEST_CLEAN
        | action::DATABASE_DESTROY => database_pool_timeout(database_names(params)),
        action::INSTANCE_RELEASE_ENVIRONMENT => release_environment_timeout(params),
        action::ROUTE_INGRESS_WATCH => orbit_proto::INGRESS_CUTOVER_TIMEOUT + ACTION_TIMEOUT,
        action::CI_SCALESET_RUN => ci_scaleset_run_timeout(params),
        action::MACOS_IOS_DELIVERY => ios_delivery_timeout(params),
        action::INSTANCE_EXEC => {
            let seconds = params.get("timeout_seconds").and_then(Value::as_u64);
            let seconds = seconds.and_then(|seconds| u32::try_from(seconds).ok());
            Exec::budget(seconds.unwrap_or(orbit_proto::instance_exec::MAX_TIMEOUT_SECONDS))
                + ACTION_TIMEOUT
        }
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

/// The budget of a bounded `ci.scaleset_run` order: execution budget + cleanup budget + margin.
fn ci_scaleset_run_timeout(params: &Value) -> Duration {
    use orbit_proto::scaleset as ss;
    let exec = params
        .get("timeout_seconds")
        .and_then(Value::as_u64)
        .unwrap_or(ss::DEFAULT_JOB_TIMEOUT_SECONDS)
        .clamp(ss::MIN_JOB_TIMEOUT_SECONDS, ss::MAX_JOB_TIMEOUT_SECONDS);
    let cleanup = params
        .get("cleanup_timeout_seconds")
        .and_then(Value::as_u64)
        .unwrap_or(ss::DEFAULT_CLEANUP_TIMEOUT_SECONDS)
        .clamp(
            ss::MIN_CLEANUP_TIMEOUT_SECONDS,
            ss::MAX_CLEANUP_TIMEOUT_SECONDS,
        );
    Duration::from_secs(
        exec.saturating_add(cleanup)
            .saturating_add(ss::ORDER_TIMEOUT_MARGIN_SECONDS),
    )
}

/// The budget of a `macos.ios_delivery` order: phase timeout (10m prepare / 15m deliver) plus
/// cleanup margin and Hub delivery margin.
fn ios_delivery_timeout(params: &Value) -> Duration {
    use orbit_proto::ios_delivery as id;
    let phase = match params.get("phase").and_then(Value::as_str) {
        Some("deliver") => id::DELIVER_TIMEOUT,
        _ => id::PREPARE_TIMEOUT,
    };
    phase + id::CLEANUP_MARGIN + ACTION_TIMEOUT
}

/// Operation kinds.
pub mod kind {
    pub const NODE_ADD: &str = "node.add";
    pub const NODE_REMOVE: &str = "node.remove";
    pub const NODE_AGENT_REMOVE: &str = "node.agent_remove";
    pub const ROLE_ADD: &str = "node.role_add";
    pub const ROLE_REMOVE: &str = "node.role_remove";
    pub const ACTION: &str = "node.action";
    pub const NODE_CONVERGE: &str = "node.converge";
    pub const NODE_POOL_EXPAND: &str = "node.pool_expand";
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
/// that runs again after a Hub restart sends the same ids, so the agent's journal answers what already ran, the
/// action in flight is waited for, not run twice, and a journal answer is never another action's result.
struct Steps {
    operation: Uuid,
    sent: Mutex<HashMap<String, u32>>,
    run: std::sync::Arc<cancel::Run>,
}

tokio::task_local! {
    static STEPS: Steps;
    /// Whether the job ran before the Hub restarted ([`resumed`]).
    pub(crate) static RESUMED: bool;
    /// The step scope of the sub-job the current job runs ([`in_step_scope`]).
    static STEP_SCOPE: String;
    /// The Operation of a job that sends no orders of its own ([`run_local`]).
    static LOCAL: Uuid;
}

/// Runs `job` in the step scope `scope` (letters, digits and `-`): its recorded steps ([`load_step`], [`record_step`])
/// take the key `<scope>.<step>`, and its orders ([`step_order_id`], [`send_step`], [`send_action`]) the step
/// `<scope>-<step>`, with a count of its own for each kind. A job that runs the same sub-job once per item, one after
/// the other, gives each item its own scope: no item reads another's steps, and a resumed job sends each item's orders
/// under the ids they had before a restart. A scope inside a scope joins both with `-`.
pub async fn in_step_scope<F: Future>(scope: &str, job: F) -> F::Output {
    debug_assert!(
        !scope.is_empty()
            && scope
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-'),
        "invalid step scope {scope}"
    );
    let scope = STEP_SCOPE
        .try_with(|outer| format!("{outer}-{scope}"))
        .unwrap_or_else(|_| scope.to_owned());
    STEP_SCOPE.scope(scope, job).await
}

/// The key `step` takes in the current step scope: `step` itself outside any scope.
pub fn scoped_step(step: &str) -> String {
    scoped_with('.', step)
}

/// Whether the current job ran before the Hub restarted: the Hub that ran it, of this or an earlier release, may have
/// sent an order whose answer it never recorded. An Operation that still waited in the queue had no job yet.
pub fn resumed() -> bool {
    RESUMED.try_with(|ran| *ran).unwrap_or(false)
}

/// Runs `part` of the current job, which is [`resumed`] only when that part `began` before the Hub restarted. The part is
/// boxed: a job inside a job is too large for the stack.
pub async fn run_part<F: Future>(began: bool, part: F) -> F::Output {
    RESUMED.scope(began && resumed(), Box::pin(part)).await
}

/// The Operation the current job runs for; none outside an Operation.
pub fn current_operation() -> Option<Uuid> {
    STEPS.try_with(|s| s.operation).ok()
}

/// [`current_operation`], or the one a job of [`run_local`] runs for.
pub fn running_operation() -> Option<Uuid> {
    current_operation().or_else(|| LOCAL.try_with(|id| *id).ok())
}

/// The result of `step` previously recorded for the current Operation, if it already finished.
pub async fn load_step(step: &str) -> Result<Option<Value>, String> {
    let Some(op) = current_operation() else {
        return Ok(None);
    };
    Ok(db::operation_step(op, &scoped_step(step))
        .await
        .map_err(db_err)?
        .map(|done| done.result))
}

/// Records that the current Operation finished `step` with `result`, so a resumed job skips it
/// or continues an already-started rollback. Never pass secrets in `result`.
pub async fn record_step(step: &str, result: &Value) -> Result<(), String> {
    if let Some(op) = current_operation() {
        db::put_operation_step(op, &scoped_step(step), result, Utc::now())
            .await
            .map_err(db_err)?;
    }
    Ok(())
}

/// The order id of `kind`'s send named `step`, or of its next counted send; a random one outside an Operation.
/// In a step scope both take the scope as a prefix, and the count is the scope's own.
fn order_id(kind: &str, step: Option<&str>) -> String {
    step.map_or_else(
        || counted_order_id(kind, 1),
        |step| job_order_id(kind, step),
    )
}

/// The id that the job's next [`send_action`] of `kind` takes. Unlike the send itself this does not count.
pub fn next_order_id(kind: &str) -> String {
    counted_order_id(kind, 0)
}

/// The id of `kind`'s next counted send, of which `sends` are made now.
fn counted_order_id(kind: &str, sends: u32) -> String {
    let counter = scoped_with(' ', kind);
    let n = STEPS.try_with(|s| {
        let mut sent = s.sent.lock().expect("sent orders");
        let n = sent.entry(counter).or_default();
        *n += sends;
        *n - sends
    });
    job_order_id(kind, &n.unwrap_or_default().to_string())
}

fn job_order_id(kind: &str, step: &str) -> String {
    let Some(operation) = current_operation() else {
        return Uuid::new_v4().to_string();
    };
    let step = scoped_with('-', step);
    let id = format!("{operation}.{}.{step}", kind.replace('_', "-"));
    debug_assert!(orbit_proto::is_order_id(&id), "invalid order id {id}");
    id
}

/// `name` after the current step scope and `separator`; `name` itself outside any scope.
fn scoped_with(separator: char, name: &str) -> String {
    STEP_SCOPE
        .try_with(|scope| format!("{scope}{separator}{name}"))
        .unwrap_or_else(|_| name.to_owned())
}

/// The id of the first order of `kind` that Operation `operation` sends with [`send_action`] outside a step scope: the
/// order a job resumed under another Operation sends again, so the node's journal answers it instead of running it twice.
pub fn first_order_id(operation: Uuid, kind: &str) -> String {
    format!("{operation}.{}.0", kind.replace('_', "-"))
}

/// The id of the order of `kind` the current job sends as its step `step`, taken now: for a job that takes its ids before
/// it knows which orders it sends, or sends them concurrently. `step` names the order (letters, digits and `-`, not a
/// number, which [`send_action`]'s count uses), so a resumed job gives each order the id it had before a restart.
pub fn step_order_id(kind: &str, step: &str) -> String {
    order_id(kind, Some(step))
}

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

/// Records an Operation that waits, holding nothing, until its own job claims it ([`run_claiming`]).
pub async fn record_waiting(node: &str, kind: &str, input: Value) -> crate::db::Result<Operation> {
    record_with_status(node, kind, input, Status::Queued).await
}

/// Holds the Instance as soon as its deploy is admitted, leaving it open to supersession until claimed.
pub async fn record_queued_deploy(node: &str, input: Value) -> crate::db::Result<Operation> {
    record_with_status(node, kinds::instances::DEPLOY, input, Status::Queued).await
}

async fn record_with_status(
    node: &str,
    kind: &str,
    input: Value,
    status: Status,
) -> crate::db::Result<Operation> {
    let mut op = Operation {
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
    db::insert_operation_admitted(&mut op).await?;
    Ok(op)
}

/// Whether `op` is a Mac template refresh that still waits, for its turn in the Mac FIFO or for its Mac's tasks to end.
/// It has sent nothing and holds nothing, so its Mac is free for other node work.
pub async fn waits_for_mac(op: &Operation) -> crate::db::Result<bool> {
    Ok(op.kind == kind::NODE_CONVERGE
        && op.input["provider_template"].is_object()
        && db::operation_step(op.id, kinds::PROVIDER_TEMPLATE_DISPATCH)
            .await?
            .is_none())
}

/// The Hub FIFO keys of `op`: the lock of each node it owns ([`node_ownership`]), by the node's identity.
async fn node_keys(
    op: &Operation,
) -> crate::db::Result<Option<(crate::locks::Mode, Vec<crate::locks::Key>)>> {
    let Some((mode, nodes)) = node_ownership(op) else {
        return Ok(None);
    };
    let nodes = db::node_ids::locked(&nodes).await?;
    Ok(Some((
        mode,
        nodes.into_iter().map(crate::locks::Key::node).collect(),
    )))
}

/// The Hub FIFO node ownership `(mode, target_nodes)` of `op`, if any.
///
/// Exclusive operations (agent updates, node converge/add/remove, role mutations, pool expansion,
/// Tool writes) run alone on every target node. Shared operations (ordinary instance lifecycle,
/// split worker deploys, replicas on both source and destination, instance/database transfers,
/// database imports and mutations) may run concurrently with other shared readers at the front of
/// each target node's FIFO queue, but never concurrently with an exclusive operation and never
/// overtaking a waiting exclusive.
pub fn node_ownership(op: &Operation) -> Option<(crate::locks::Mode, Vec<String>)> {
    use crate::locks::Mode;

    let push_opt = |nodes: &mut Vec<String>, value: Option<&str>| {
        if let Some(name) = value
            && !name.is_empty()
            && name != kinds::CONVERGE_MANY
            && !nodes.iter().any(|existing| existing == name)
        {
            nodes.push(name.to_owned());
        }
    };

    let (mode, mut nodes) = match op.kind.as_str() {
        // A Mac template refresh waits in the Mac FIFO and for running task VMs, which need the node
        // shared. Its job holds the node itself just before it sends anything ([`hold_node`]).
        kind::NODE_CONVERGE if op.input["provider_template"].is_object() => return None,
        kind::NODE_CONVERGE if op.node == kinds::CONVERGE_MANY => {
            let mut nodes = Vec::new();
            for item in op.input["nodes"].as_array().into_iter().flatten() {
                push_opt(&mut nodes, item.as_str());
            }
            (Mode::Exclusive, nodes)
        }
        kinds::ROLE_RELOCATE => {
            let mut nodes = Vec::new();
            push_opt(&mut nodes, op.input["from"].as_str());
            push_opt(&mut nodes, Some(op.node.as_str()));
            (Mode::Exclusive, nodes)
        }
        kind::NODE_ADD
        | kind::NODE_REMOVE
        | kind::NODE_AGENT_REMOVE
        | kind::ROLE_ADD
        | kind::ROLE_REMOVE
        | kind::NODE_CONVERGE
        | kind::NODE_POOL_EXPAND
        | kinds::tools::INSTALL
        | kinds::tools::UPDATE
        | kinds::tools::REMOVE
        | kinds::tools::CONVERGE
        | kinds::tools::APT_REPOSITORY_ADD
        | kinds::tools::APT_REPOSITORY_REMOVE => {
            let mut nodes = Vec::new();
            push_opt(&mut nodes, Some(op.node.as_str()));
            (Mode::Exclusive, nodes)
        }
        action::INSTANCE_REPLICA => {
            let mut nodes = Vec::new();
            if op.input["enabled"] != Value::Bool(false) {
                push_opt(&mut nodes, op.input["source"].as_str());
            }
            push_opt(
                &mut nodes,
                op.input["destination"].as_str().or(Some(op.node.as_str())),
            );
            (Mode::Shared, nodes)
        }
        kinds::INSTANCE_TRANSFER | kinds::databases::SERVER_TRANSFER => {
            let mut nodes = Vec::new();
            push_opt(&mut nodes, op.input["source"].as_str());
            push_opt(&mut nodes, op.input["destination"].as_str());
            if nodes.is_empty() {
                push_opt(&mut nodes, Some(op.node.as_str()));
            }
            (Mode::Shared, nodes)
        }
        kinds::INSTANCE_CLONE => {
            let mut nodes = Vec::new();
            push_opt(&mut nodes, Some(op.node.as_str()));
            push_opt(&mut nodes, op.input["candidate_node"].as_str());
            push_opt(&mut nodes, op.input["worker_node"].as_str());
            (Mode::Shared, nodes)
        }
        kinds::instances::CREATE
        | kinds::instances::DEPLOY
        | kinds::instances::DESTROY
        | kinds::INSTANCE_ROLLBACK
        | kinds::ENV_SYNC
        | kinds::INSTANCE_SETUP
        | kinds::INSTANCE_EXEC
        | kinds::INSTANCE_SLEEP
        | kinds::INSTANCE_WAKE
        | kinds::INSTANCE_ENVIRONMENT
        | action::INSTANCE_MAILPIT_SETUP
        | kinds::NODE_SERVICE_ATTACH
        | kinds::NODE_SERVICE_DETACH
        | attach::kind::DATABASE_ADD
        | attach::kind::DATABASE_REMOVE
        | attach::kind::WEBSOCKET_ADD
        | attach::kind::WEBSOCKET_REMOVE
        | kinds::databases::IMPORT
        | kinds::databases::SERVER_CREATE
        | kinds::databases::SERVER_DESTROY
        | kinds::databases::SERVER_RESTART
        | kinds::databases::CREATE
        | kinds::databases::REGISTER
        | kinds::databases::DESTROY
        | kinds::databases::USER_CREATE
        | kinds::databases::WRITE
        | kinds::databases::TEST_POOL_RELEASE
        | kinds::databases::TEST_POOL_CLEANUP => {
            let mut nodes = Vec::new();
            push_opt(&mut nodes, Some(op.node.as_str()));
            push_opt(&mut nodes, op.input["worker_node"].as_str());
            (Mode::Shared, nodes)
        }
        _ => return None,
    };
    nodes.sort();
    nodes.dedup();
    (!nodes.is_empty()).then_some((mode, nodes))
}

/// The resources a running Operation holds. The input also supplies the keys when durable jobs resume.
pub fn held_keys(kind: &str, input: &Value) -> Vec<crate::locks::Key> {
    use crate::locks::{Key, ResourceKind};

    let mut keys = kinds::instances::held_instances(kind, input);
    keys.extend(kinds::instances::seed_instance(kind, input).map(kinds::instances::seed_key));
    keys.extend(kinds::routes::held_route(kind, input));
    if kind::PROCESS.contains(&kind) || kind == kinds::NODE_SERVICE_ATTACH {
        keys.extend(input["process"].as_i64().map(kinds::process_key));
    }
    if kinds::schedules::ALL.contains(&kind) {
        keys.extend(input["schedule_id"].as_str().map(kinds::schedules::key));
    }
    let database_key = |slug: &str| Key::new(ResourceKind::DatabaseConnection, slug);
    match kind {
        kinds::ROLE_RELOCATE => keys.extend(kinds::relocate_keys(input)),
        kinds::WEBSOCKET_APP_ROTATE => keys.extend(kinds::websocket_rotate_keys(input)),
        kinds::databases::SERVER_TRANSFER => keys.extend(kinds::server_transfer_keys(input)),
        attach::kind::DATABASE_ADD => {
            keys.extend(input["slug"].as_str().map(database_key));
        }
        kinds::instances::CREATE => {
            if let Some(databases) = input["databases"].as_array() {
                keys.extend(
                    databases
                        .iter()
                        .filter_map(|d| d["slug"].as_str())
                        .map(database_key),
                );
            }
        }
        kinds::CI_SCALESET_PROOF | kinds::CI_SCALESET_PROOF_CLEANUP => {
            keys.push(Key::new(ResourceKind::CiScaleSet, "global"));
            if let Some(node) = input["node"].as_str() {
                keys.push(Key::new(ResourceKind::CiScaleSet, format!("node:{node}")));
            }
        }
        kinds::CI_SCALESET_MACOS_NATIVE => {
            if let Some(run_id) = input["run_id"].as_str() {
                keys.push(Key::new(
                    ResourceKind::CiScaleSet,
                    format!("macos:run:{run_id}"),
                ));
            }
        }
        _ => {}
    }
    keys
}

/// Registers what open `op` holds ([`held_keys`] and [`node_ownership`]) in the lock map at its
/// persisted acceptance sequence `rowid`, inside the transaction that records `op`. A rollback of
/// that transaction drops every hold and FIFO entry; its end releases them ([`db::finish_operation`]).
///
/// Returns `Ok(true)` when all FIFO node keys are immediately granted (or `op` has none), and
/// `Ok(false)` when `op` must wait in FIFO order.
pub(crate) async fn hold_at(op: &Operation, rowid: i64) -> crate::db::Result<bool> {
    if !op.status.is_open() {
        return Ok(true);
    }
    let resource_keys = held_keys(&op.kind, &op.input);
    let node_plan = node_keys(op).await?;
    if resource_keys.is_empty() && node_plan.is_none() {
        return Ok(true);
    }
    // A tool run of the Hub binary has no state and runs no Operation.
    let Ok(state) = laravel::container::resolve::<AppState>().await else {
        return Ok(true);
    };
    let seq = u64::try_from(rowid).ok();
    let granted = match node_plan {
        Some((mode, fifo_keys)) => {
            state
                .locks
                .enqueue_operation(op.id, &op.kind, seq, mode, &fifo_keys, &resource_keys)
        }
        None => {
            state.locks.hold(op.id, &op.kind, &resource_keys);
            true
        }
    };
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
    .await?;
    Ok(granted)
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
    drop(spawn(state, op, job(state.clone()), (), true));
}

/// Spawns the job of an Operation [`record_waiting`] stored. The job claims it itself
/// ([`db::claim_operation_in_tx`]); a cancel while it waits ends it cancelled.
pub fn run_claiming<Fut>(state: &AppState, op: Operation, job: impl FnOnce(AppState) -> Fut)
where
    Fut: Future<Output = JobResult> + Send + 'static,
{
    drop(spawn(state, op, job(state.clone()), (), false));
}

/// Takes exclusive ownership of `node` for the current Operation `id` in the Hub FIFO, waiting
/// for earlier holders. The Operation keeps it until its outcome is stored.
pub async fn hold_node(state: &AppState, id: Uuid, kind: &str, node: &str) -> Result<(), JobError> {
    let key = crate::locks::Key::node(db::node_ids::require(node).await.map_err(db_err)?);
    if !state
        .locks
        .enqueue_operation(id, kind, None, crate::locks::Mode::Exclusive, &[key], &[])
    {
        cancel::wait(async {
            state.locks.acquire_operation(id).await;
            Ok(())
        })
        .await?;
    }
    Ok(())
}

/// Spawns the job of an Operation [`record`] stored, holding `guard` (a lock claim, a host lock) until the
/// Operation's outcome is stored. Another request that waits on the guard then reads the settled Operation,
/// never the running one. Its claims are released with the commit of that outcome ([`OperationGuard`]).
pub fn run_held<G, Fut>(
    state: &AppState,
    op: Operation,
    guard: G,
    job: impl FnOnce(AppState) -> Fut,
) where
    G: OperationGuard,
    Fut: Future<Output = JobResult> + Send + 'static,
{
    drop(spawn(state, op, job(state.clone()), guard, true));
}

/// The job of a durable Operation a Hub restart resumes, and the guard it holds until its outcome is stored
/// ([`run_held`]).
pub struct Resumed {
    job: Job,
    guard: Box<dyn OperationGuard>,
    claim: bool,
}

impl Resumed {
    pub fn held<G: OperationGuard>(guard: G, job: Job) -> Self {
        Self {
            job,
            guard: Box::new(guard),
            claim: true,
        }
    }

    /// The job of an Operation that claims itself ([`run_claiming`]).
    pub fn claiming(job: Job) -> Self {
        Self {
            claim: false,
            ..Self::held((), job)
        }
    }
}

impl From<Job> for Resumed {
    fn from(job: Job) -> Self {
        Self::held((), job)
    }
}

/// Runs a recorded short Operation for a request that returns its completed result.
pub async fn run_and_wait<Fut>(
    state: &AppState,
    op: Operation,
    job: impl FnOnce(AppState) -> Fut,
) -> Result<Operation, tokio::task::JoinError>
where
    Fut: Future<Output = JobResult> + Send + 'static,
{
    spawn(state, op, job(state.clone()), (), true).await
}

/// Runs a recorded Operation for a caller waiting on its outcome while keeping `guard` alive
/// inside the spawned task until the Operation settles, even if the caller drops its future early.
pub async fn run_held_and_wait<G, Fut>(
    state: &AppState,
    op: Operation,
    guard: G,
    job: impl FnOnce(AppState) -> Fut,
) -> Result<Operation, tokio::task::JoinError>
where
    G: OperationGuard,
    Fut: Future<Output = JobResult> + Send + 'static,
{
    spawn(state, op, job(state.clone()), guard, true).await
}

/// What a held Operation keeps until its outcome is stored ([`run_held`]).
///
/// Every [`crate::locks::Claim`] in it moves into the Operation's hold set, so `db::finish_operation`'s `after_commit`
/// hook releases it together with the terminal status. Everything else stays on the spawned task until `finish`
/// returned.
///
/// There is deliberately no blanket implementation: a guard of a new shape compiles only once its type says which of its
/// parts are claims. Implement it for a guard without claims by returning `self`. A guard with claims hands each of them
/// to its own `adopt`.
pub trait OperationGuard: Send + 'static {
    /// Attaches every claim in this guard to Operation `op_id` and returns what the task still has to keep.
    fn adopt(self: Box<Self>, locks: &crate::locks::Locks, op_id: Uuid) -> Box<dyn Send>;
}

impl OperationGuard for () {
    fn adopt(self: Box<Self>, _: &crate::locks::Locks, _: Uuid) -> Box<dyn Send> {
        self
    }
}

impl OperationGuard for crate::locks::Claim {
    fn adopt(self: Box<Self>, locks: &crate::locks::Locks, op_id: Uuid) -> Box<dyn Send> {
        locks.attach_claim_to_operation(op_id, *self);
        Box::new(())
    }
}

/// Keeps its [`Drop`] for after the stored outcome: the timer must look only once another node can answer.
impl OperationGuard for db::certificates::Follow {
    fn adopt(self: Box<Self>, _: &crate::locks::Locks, _: Uuid) -> Box<dyn Send> {
        self
    }
}

/// An extension cannot name a claim, so its lock hides what it holds: one claim ([`orbit_extension::Host::lock`]), or the
/// locks of a group.
impl OperationGuard for orbit_extension::HostLock {
    fn adopt(self: Box<Self>, locks: &crate::locks::Locks, op_id: Uuid) -> Box<dyn Send> {
        let lock = match self.into_inner::<crate::locks::Claim>() {
            Ok(claim) => return Box::new(claim).adopt(locks, op_id),
            Err(lock) => lock,
        };
        match lock.into_inner::<Vec<Self>>() {
            Ok(group) => Box::new(group).adopt(locks, op_id),
            Err(lock) => Box::new(lock),
        }
    }
}

/// The guard of a [`Resumed`] job.
impl OperationGuard for Box<dyn OperationGuard> {
    fn adopt(self: Box<Self>, locks: &crate::locks::Locks, op_id: Uuid) -> Box<dyn Send> {
        (*self).adopt(locks, op_id)
    }
}

impl<G: OperationGuard> OperationGuard for Option<G> {
    fn adopt(self: Box<Self>, locks: &crate::locks::Locks, op_id: Uuid) -> Box<dyn Send> {
        Box::new(self.map(|guard| Box::new(guard).adopt(locks, op_id)))
    }
}

impl<G: OperationGuard> OperationGuard for Vec<G> {
    fn adopt(self: Box<Self>, locks: &crate::locks::Locks, op_id: Uuid) -> Box<dyn Send> {
        let kept: Vec<_> = self
            .into_iter()
            .map(|guard| Box::new(guard).adopt(locks, op_id))
            .collect();
        Box::new(kept)
    }
}

impl<A: OperationGuard, B: OperationGuard> OperationGuard for (A, B) {
    fn adopt(self: Box<Self>, locks: &crate::locks::Locks, op_id: Uuid) -> Box<dyn Send> {
        let (a, b) = *self;
        Box::new((
            Box::new(a).adopt(locks, op_id),
            Box::new(b).adopt(locks, op_id),
        ))
    }
}

impl<A: OperationGuard, B: OperationGuard, C: OperationGuard> OperationGuard for (A, B, C) {
    fn adopt(self: Box<Self>, locks: &crate::locks::Locks, op_id: Uuid) -> Box<dyn Send> {
        let (a, b, c) = *self;
        Box::new((
            Box::new(a).adopt(locks, op_id),
            Box::new(b).adopt(locks, op_id),
            Box::new(c).adopt(locks, op_id),
        ))
    }
}

/// Runs a local job whose external effects must finish before the lock can be released.
/// It has no cancellable agent orders or steps to resume.
pub fn run_local(
    state: &AppState,
    mut op: Operation,
    job: impl Future<Output = JobResult> + Send + 'static,
    lock: orbit_extension::HostLock,
) {
    let id = op.id;
    let locks = state.locks.clone();
    let guard = Box::new(lock).adopt(&locks, id);
    let settle_release = state.hooks.settle_release;
    laravel::task::spawn(async move {
        let _op_lock = OperationLockGuard { locks, id };
        let _guard = guard;
        finish(&mut op, LOCAL.scope(id, job).await, settle_release).await;
    });
}

/// Runs an internal job with the normal order and cancellation context.
pub fn run_internal(
    state: &AppState,
    mut op: Operation,
    job: impl Future<Output = JobResult> + Send + 'static,
    lock: orbit_extension::HostLock,
) {
    let id = op.id;
    let locks = state.locks.clone();
    let guard = Box::new(lock).adopt(&locks, id);
    let settle_release = state.hooks.settle_release;
    spawn_job(state, id, async move {
        let _op_lock = OperationLockGuard { locks, id };
        let _guard = guard;
        finish(&mut op, job.await, settle_release).await;
    });
}

/// Safety guard ensuring an Operation's lock map holds and FIFO entries are always released if the
/// spawned task exits early or panics. On normal completion `finish_operation` releases them in
/// `after_commit` first, making this drop a no-op.
struct OperationLockGuard {
    locks: crate::locks::Locks,
    id: Uuid,
}

impl Drop for OperationLockGuard {
    fn drop(&mut self) {
        self.locks.release(self.id);
    }
}

fn spawn(
    state: &AppState,
    mut op: Operation,
    job: impl Future<Output = JobResult> + Send + 'static,
    guard: impl OperationGuard,
    claim: bool,
) -> tokio::task::JoinHandle<Operation> {
    let id = op.id;
    let locks = state.locks.clone();
    let guard = Box::new(guard).adopt(&locks, id);
    let settle_release = state.hooks.settle_release;
    spawn_job(state, id, async move {
        // Dropped when this block ends, after `finish` stored the outcome.
        let _op_lock = OperationLockGuard {
            locks: locks.clone(),
            id,
        };
        let _guard = guard;
        if !locks.operation_granted(id) {
            let waited = cancel::wait(async {
                locks.acquire_operation(id).await;
                Ok::<(), JobError>(())
            })
            .await;
            if let Err(cancelled) = waited {
                if let Err(release) = interrupt::release(&op).await {
                    tracing::error!(%release, id = %op.id, "release records after queued cancel failed");
                }
                finish(&mut op, Err(cancelled), settle_release).await;
                return op;
            }
        }
        if claim && op.status == Status::Queued {
            match db::claim_operation(id).await {
                Ok(true) => op.status = Status::Running,
                Ok(false) => return op,
                Err(err) => {
                    finish(&mut op, Err(db_err(err).into()), settle_release).await;
                    return op;
                }
            }
        }
        finish(&mut op, job.await, settle_release).await;
        op
    })
}

/// Runs node work first, then commits the candidate records and the Operation's success together.
pub fn run_committing<T, Job, Commit>(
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
    let locks = state.locks.clone();
    let settle_release = state.hooks.settle_release;
    drop(spawn_job(state, op.id, async move {
        let _op_lock = OperationLockGuard {
            locks: locks.clone(),
            id: op.id,
        };
        if !locks.operation_granted(op.id) {
            let waited = cancel::wait(async {
                locks.acquire_operation(op.id).await;
                Ok::<(), JobError>(())
            })
            .await;
            if let Err(cancelled) = waited {
                if let Err(release) = interrupt::release(&op).await {
                    tracing::error!(%release, id = %op.id, "release records after queued cancel failed");
                }
                finish(&mut op, Err(cancelled), settle_release).await;
                return;
            }
        }
        if op.status == Status::Queued {
            match db::claim_operation(op.id).await {
                Ok(true) => op.status = Status::Running,
                Ok(false) => return,
                Err(err) => {
                    finish(&mut op, Err(db_err(err).into()), settle_release).await;
                    return;
                }
            }
        }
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
        finish(&mut op, Err(error), settle_release).await;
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

async fn finish(
    op: &mut Operation,
    outcome: JobResult,
    settle_release: Option<crate::state::SettleRelease>,
) {
    if op.kind == crate::operations::kinds::HUB_RELEASE
        && let Some(settle_release) = settle_release
    {
        if let Err(err) = settle_release(op, outcome).await {
            tracing::error!(%err, id = %op.id, "store Hub release outcome");
        }
        return;
    }
    conclude(op, outcome);
    if let Err(err) = db::finish_operation(op).await {
        tracing::error!(%err, id = %op.id, "store operation outcome");
    }
}

/// Ends `op` with its job's outcome and logs it. Failure text and the named command-output fields in
/// `Ok` results ([`orbit_redact::COMMAND_OUTPUT_FIELDS`]) are redacted with
/// [`orbit_redact::redact_credentials`], so a secret in a failed step's output (an agent's stderr,
/// an SSH bootstrap error, or a converge step error) reaches neither the log, the store, nor
/// `operation:show`. Data results (such as `database.read` rows) stay intact.
pub fn conclude(op: &mut Operation, outcome: JobResult) {
    let outcome = if outcome.is_ok() && cancel::stopped() {
        Err(rpc::cancelled())
    } else {
        outcome
    };
    let kind = if op.kind == kind::ACTION {
        op.input["kind"].as_str().unwrap_or(&op.kind)
    } else {
        &op.kind
    }
    .to_owned();
    match outcome {
        Ok(mut result) => {
            orbit_redact::redact_command_output(&kind, &mut result);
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
            // A failure that names a structured outcome (such as each node's converge) keeps it.
            op.result = error.details().cloned().map(|mut details| {
                orbit_redact::redact_command_output(&kind, &mut details);
                details
            });
            op.error = Some(orbit_redact::redact_credentials(error.message()));
            op.error_code = Some(error.code().into());
        }
    }
    op.finished_at = Some(Utc::now());
    tracing::info!(id = %op.id, kind = %op.kind, node = %op.node, status = op.status.as_str(), error = ?op.error, "operation finished");
}

/// The Operation kinds a Hub restart resumes. Agent jobs resend under the same order IDs and
/// read the agent's journal. The Hub release job reads the transient swap unit's journal.
/// Every other kind ends at restart as `failed` ([`interrupt`]).
pub const DURABLE: [&str; 18] = [
    kind::NODE_ADD,
    kinds::instances::CREATE,
    kinds::instances::DEPLOY,
    kinds::INSTANCE_TRANSFER,
    kinds::databases::SERVER_TRANSFER,
    kind::NODE_CONVERGE,
    kinds::ROLE_RELOCATE,
    kinds::HUB_RELEASE,
    kinds::PROVIDER_ROLLOUT,
    kinds::CI_SCALESET_PROOF,
    kinds::CI_SCALESET_MACOS_NATIVE,
    kinds::MACOS_IOS_DELIVERY,
    // Only a task instance's freeze-only sleep resumes; every other sleep still ends `failed` at a restart.
    kinds::INSTANCE_SLEEP,
    // Sends its change no second time: the node's report says how it ended.
    kinds::firewall::ALLOW,
    kinds::firewall::DENY,
    kinds::firewall::REMOVE,
    kinds::firewall::ACCESS,
    kinds::firewall::UFW_RETIRE,
];

/// After a Hub restart: every running durable Operation runs again and waits for the orders it already sent;
/// every other one ends `failed` with [`interrupt::error`], and its records take the state its failure path leaves
/// ([`interrupt::release`]), so its caller runs it again, or, for a task's Operation, checks the task the tasks
/// extension reconciles.
pub async fn resume(
    state: &AppState,
    resumable: fn(&AppState, &Operation) -> Option<Resumed>,
) -> crate::db::Result<()> {
    interrupt::release_restored(state).await?;
    db::held_paths::end_left().await?;
    db::conn::release_orphaned_node_ports().await?;
    let running = db::open_operations_ordered().await?;
    // Every open Operation restores its per-resource holds and persisted FIFO node order
    // (`rowid ASC`) before any job starts; one that cannot resume releases them when marked failed.
    for (rowid, op) in &running {
        let resource_keys = held_keys(&op.kind, &op.input);
        if let Some((mode, fifo_keys)) = node_keys(op).await? {
            let _ = state.locks.enqueue_operation(
                op.id,
                &op.kind,
                u64::try_from(*rowid).ok(),
                mode,
                &fifo_keys,
                &resource_keys,
            );
        } else if !resource_keys.is_empty() {
            state.locks.hold(op.id, &op.kind, &resource_keys);
        }
        // The same for the paths it was in the middle of using: a switch to strict access still comes after it.
        let admitted = db::firewall::admitted_paths(op.id).await?;
        state.locks.restore_paths(op.id, admitted);
    }
    for (_, mut op) in running {
        // A default's manual deploy queued behind copies stays queued: the copies resumed above hold the seed again,
        // and the default's automatic deployment worker claims it once the last one ends.
        if kinds::instances::waits_for_seed(&op) {
            tracing::info!(id = %op.id, kind = %op.kind, node = %op.node, "operation stays queued behind copies");
            continue;
        }
        // Only a queued, never-dispatched agent `tool.update` carrying persisted non-secret
        // `deferred_update` resumes in its original FIFO place; a `running` `tool.update` may
        // already have sent an order and never blindly replays.
        let resumable_queued_agent_update = op.kind == kinds::tools::UPDATE
            && op.status == Status::Queued
            && op.input["manager"]
                .as_str()
                .zip(op.input["package"].as_str())
                .is_some_and(|(m, p)| db::tools::is_core_tool(m, p))
            && op.input.get("deferred_update").is_some();
        // A node add, a converge, a relocation and an agent update give way to a claim that took one of their nodes since.
        let claimed = matches!(
            op.kind.as_str(),
            kind::NODE_ADD | kind::NODE_CONVERGE | kinds::ROLE_RELOCATE | kinds::tools::UPDATE
        ) && node_keys(&op)
            .await?
            .is_some_and(|(_, keys)| keys.iter().any(|key| state.locks.has_claim(key)));
        let job =
            if !claimed && (DURABLE.contains(&op.kind.as_str()) || resumable_queued_agent_update) {
                resumable(state, &op)
            } else {
                None
            };
        if let Some(job) = job {
            tracing::info!(id = %op.id, kind = %op.kind, node = %op.node, "resuming operation");
            let work = RESUMED.scope(op.status == Status::Running, job.job);
            drop(spawn(state, op, work, job.guard, job.claim));
        } else {
            tracing::info!(id = %op.id, kind = %op.kind, node = %op.node, "operation interrupted by the restart");
            op.status = Status::Failed;
            op.error = Some(interrupt::error(&op));
            op.error_code = Some(interrupt::CODE.into());
            op.finished_at = Some(Utc::now());
            // Keep the Operation eligible for recovery until its records are out of their in-progress states.
            interrupt::release(&op).await?;
            db::finish_operation(&op).await?;
        }
    }
    db::processes::fail_unfinished(Utc::now()).await?;
    db::tools::release_interrupted_orbit_apps(Utc::now()).await?;
    Ok(())
}

/// Point-in-time liveness of `node` from the Hub's single liveness rule; `None` when no node
/// has that name.
pub async fn node_liveness(state: &AppState, node: &str) -> Result<Option<Liveness>, String> {
    Ok(load_node(node).await?.map(|n| state.presence.of(&n)))
}

pub fn db_err(err: laravel::Error) -> String {
    tracing::error!(%err, "database error in operation");
    "database error".into()
}

pub async fn load_node(name: &str) -> Result<Option<db::Node>, String> {
    db::get_node(name).await.map_err(db_err)
}

/// node.action (debugging): sends any other action kind and returns its output.
pub async fn node_action(state: AppState, node: String, kind: String, params: Value) -> JobResult {
    send_action(&state, &node, &kind, params).await
}

/// Waits for an Operation's outcome and for all of its locks (including attached extension claims)
/// to be released, waking on Operation hold releases.
pub async fn wait_settled(
    state: &AppState,
    id: Uuid,
    timeout: Duration,
) -> crate::api::ApiResult<Operation> {
    let mut releases = state.locks.releases(Some(timeout));
    loop {
        let operation = db::get_operation(id)
            .await?
            .ok_or_else(|| crate::api::ApiError::not_found(format!("Operation {id} not found.")))?;
        if !operation.status.is_open() && !state.locks.has_operation(id) {
            return Ok(operation);
        }
        if !releases.next().await {
            return Err(crate::api::ApiError::conflict(
                "operation.running",
                "The Operation is still running.",
            ));
        }
    }
}

/// Whether the node is online by the presence view; None when it is not known.
///
/// A job that runs right after a start of the Hub is ahead of the bus: NATS said at the start who is there, and the bus does only
/// once the Hub found it. So for a node that is known from the bus the job waits until it shows up, for a short time after the start
/// ([`crate::bus_link::Link::first_look`]), instead of taking it for offline. Everybody else gets the answer at once.
///
/// A cancellation ends that wait at once only when no order of the job may still run. Otherwise it goes to those orders as soon as
/// their node is back ([`cancel::stop_open`]), and until then the job keeps what it holds.
///
/// # Errors
/// The records cannot be read, or a cancellation meanwhile: `operation.cancelled` once nothing runs, or why nobody can tell.
pub async fn online(state: &AppState, node: &str) -> Result<Option<bool>, JobError> {
    let online = async || {
        let liveness = node_liveness(state, node).await?;
        Ok::<_, JobError>(liveness.map(Liveness::is_online))
    };
    let now = online().await?;
    let Some(operation) = current_operation().filter(|_| now == Some(false)) else {
        return Ok(now);
    };
    if !crate::bus_link::may_show_up(state, node)
        .await
        .map_err(db_err)?
    {
        return Ok(now);
    }
    tracing::info!(%node, "waiting for a node of the message bus after the start");
    let open = db::order_transports::open(operation).await;
    let mut open = open.map_err(db_err)?;
    // Whoever waits for one already takes the cancellation to it.
    open.retain(|order| !state.bus_link.waits(&order.id, &order.node));
    let shows_up = crate::bus_link::shows_up(state, node);
    if open.is_empty() {
        cancel::wait(async {
            shows_up.await;
            Ok(())
        })
        .await?;
        return online().await;
    }
    shows_up.await;
    let now = online().await?;
    if now == Some(true) && cancel::pending() {
        cancel::stop_open(state, &open).await?;
    }
    Ok(now)
}

pub async fn require_online(
    state: &AppState,
    node: &str,
) -> Result<(), crate::operations::JobError> {
    match online(state, node).await? {
        None => Err(JobError::from(format!("node {node} not found")).with_code("node.not_found")),
        Some(false) => Err(offline(node)),
        Some(true) => Ok(()),
    }
}

fn offline(node: &str) -> JobError {
    JobError::from(format!("node {node} is offline")).with_code("node.offline")
}

/// Makes `nodes` serve the PHP and Bun minors their Instances run before the job sends the order `before` (its node and its id)
/// with a selection: converges the app roles of a node when the runtime set it reports differs
/// ([`crate::state::ConvergeRuntimes`]).
///
/// An order that went out already, before the Hub restarted, had its nodes prepared then. It may run, so the job goes on to it
/// with nothing in between: a cancellation is for that order, and a new converge would take it instead.
pub async fn ensure_runtimes(
    state: &AppState,
    nodes: &[&str],
    before: (&str, &str),
) -> Result<(), JobError> {
    let (node, id) = before;
    let sent = db::order_transports::pinned(id, node).await;
    if sent.map_err(db_err)?.is_some() {
        return Ok(());
    }
    for node in nodes {
        ensure_runtimes_for(state, node, None).await?;
    }
    Ok(())
}

/// Makes `node` serve them now, and `arriving`: the selection of an Instance whose records move to `node` only after the node
/// holds its container (a transfer's destination).
pub async fn ensure_runtimes_for(
    state: &AppState,
    node: &str,
    arriving: Option<&orbit_proto::runtimes::Selection>,
) -> Result<(), JobError> {
    match state.hooks.converge_runtimes {
        Some(converge) => converge(state, node, arriving).await.map(drop),
        None => Ok(()),
    }
}

/// Sends one action to a node and returns its output.
pub async fn send_action(state: &AppState, node: &str, kind: &str, params: Value) -> JobResult {
    send_order(state, node, kind, params, order_id(kind, None)).await
}

/// [`send_action`], and over which transport the node got the order.
pub(crate) async fn send_action_over(
    state: &AppState,
    node: &str,
    kind: &str,
    params: Value,
) -> Result<(Value, Transport), JobError> {
    let id = order_id(kind, None);
    let output = send_order(state, node, kind, params, id.clone()).await?;
    let sent = db::order_transports::pinned(&id, node)
        .await
        .map_err(db_err)?;
    let sent = sent.ok_or_else(|| format!("the transport of order {id} is not saved"))?;
    Ok((output, sent))
}

/// [`send_action`] for what belongs to NATS whatever reaches the node, and to who the node is there: the streams an agent publishes as
/// `token`. It is sent to nobody once the node is another one.
pub(crate) async fn send_action_over_nats(
    state: &AppState,
    node: &str,
    token: &str,
    kind: &str,
    params: Value,
) -> JobResult {
    let id = order_id(kind, None);
    let pinned = db::order_transports::pin(&id, node, Some(Transport::Nats)).await;
    pinned.map_err(db_err)?;
    match send_order_to(state, node, Some(token), kind, params, id).await? {
        OrderReceiptOutcome::Receipt(receipt) => receipt.into_result(),
        OrderReceiptOutcome::FencedPreStart => Err(rpc::cancelled()),
    }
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

/// Retry budget for transient `NoResponders` on `node`.
///
/// Returns [`crate::bus::NO_RESPONDERS_RETRY_BUDGET`] while the node is online in presence (e.g.
/// mid-restart within the 15 s presence TTL) or has an active node-level lock (such as an in-flight
/// `tool.update`, `tool.converge`, or `node.converge`). Genuinely offline idle nodes fail fast.
pub async fn call_retry_window(state: &AppState, node: &str) -> crate::db::Result<Duration> {
    if state.presence.is_online(node) {
        return Ok(crate::bus::NO_RESPONDERS_RETRY_BUDGET);
    }
    let id = db::node_ids::find(node).await?;
    Ok(id.map_or(Duration::ZERO, |id| retry_window(state, node, id)))
}

/// [`call_retry_window`] of the node `id`, which is called `node`.
fn retry_window(state: &AppState, node: &str, id: NodeId) -> Duration {
    if state.presence.is_online(node) || state.locks.held(&crate::locks::Key::node(id)) {
        crate::bus::NO_RESPONDERS_RETRY_BUDGET
    } else {
        Duration::ZERO
    }
}

/// Asks `node` one call ([`orbit_proto::rpc`]) over the transport that reaches it ([`crate::bus::Callee`]) and returns its
/// reply, within [`call_timeout`].
pub async fn call<C: rpc::Call>(
    state: &AppState,
    node: &str,
    call: &C,
) -> Result<C::Reply, String> {
    let Some(seal_key) = db::node_seal_key(node).await.map_err(db_err)? else {
        return Err(format!("node {node} not found"));
    };
    let Some(callee) = Callee::new(state, node, seal_key) else {
        return Err(format!(
            "node {node} has no seal key yet: its agent sends one with its first heartbeat"
        ));
    };
    let retry = call_retry_window(state, node).await.map_err(db_err)?;
    callee.call(state, call, call_timeout(C::KIND), retry).await
}

/// Sends one action as order `id` ([`step_order_id`]) and returns its output.
struct ZeroizingParams(Value);

impl Drop for ZeroizingParams {
    fn drop(&mut self) {
        orbit_proto::seal::zeroize_value(&mut self.0);
    }
}

pub async fn send_order(
    state: &AppState,
    node: &str,
    kind: &str,
    params: Value,
    id: String,
) -> JobResult {
    send_order_receipt(state, node, kind, params, id)
        .await?
        .into_result()
}

pub use cancel::OrderReceiptOutcome;

/// Sends one action as order `id` ([`step_order_id`]) and returns the full [`orbit_proto::ActionResult`]
/// receipt, preserving structured failure evidence in `output` when `ok` is `false`.
pub async fn send_order_receipt(
    state: &AppState,
    node: &str,
    kind: &str,
    params: Value,
    id: String,
) -> Result<orbit_proto::ActionResult, JobError> {
    match send_order_receipt_outcome(state, node, kind, params, id).await? {
        OrderReceiptOutcome::Receipt(receipt) => Ok(receipt),
        OrderReceiptOutcome::FencedPreStart => Err(rpc::cancelled()),
    }
}

/// Sends one action as order `id` ([`step_order_id`]) and returns [`OrderReceiptOutcome`],
/// preserving the distinction between a delivered receipt and an Orbit Agent-proven pre-start fence
/// (`CancelOrderReply::Fenced`). Order timeouts, transport failures, and dropped waiters return
/// `Err` and are never reported as [`OrderReceiptOutcome::FencedPreStart`].
pub async fn send_order_receipt_outcome(
    state: &AppState,
    node: &str,
    kind: &str,
    params: Value,
    id: String,
) -> Result<OrderReceiptOutcome, JobError> {
    send_order_to(state, node, None, kind, params, id).await
}

/// [`send_order_receipt_outcome`]. With `token`, the order goes over NATS only to the node as that.
async fn send_order_to(
    state: &AppState,
    node: &str,
    token: Option<&str>,
    kind: &str,
    params: Value,
    id: String,
) -> Result<OrderReceiptOutcome, JobError> {
    let mut params = ZeroizingParams(params);
    // The agent drops an order whose id it cannot journal without a receipt; refuse it here instead of waiting it out.
    if !orbit_proto::is_order_id(&id) {
        return Err(JobError::coded(
            "operation.order_id_invalid",
            format_args!("order id {id} is not 1 to 100 letters, digits, '-' or '.'"),
        ));
    }
    // Held until the order ended: no other sender numbers a firewall snapshot while this one is under way.
    let firewall = Box::pin(crate::firewall::snapshot::beside(state, node, kind)).await?;
    let snapshot = firewall
        .as_ref()
        .and_then(|(_, snapshot)| snapshot.as_ref());
    state
        .firewall_ports
        .configure_order(kind, &mut params.0, snapshot)?;
    crate::bulk::configure_order(state, node, kind, &mut params.0).await?;
    let timeout = order_timeout(kind, &params.0);
    let Some((to, seal_key)) = db::node_dispatch_target(node).await.map_err(db_err)? else {
        return Err(format!("node {node} not found").into());
    };
    let work = bus_work(kind, &params.0);
    // The usual order needs no look at what was saved before: whatever is proposed for it, that counts ([`begin_order`]).
    let pinned = if work == BusWork::None && seal_key.is_some() {
        None
    } else {
        let pinned = db::order_transports::pinned(&id, node).await;
        pinned.map_err(db_err)?
    };
    let reached = match pinned {
        Some(pinned) => Some(pinned),
        None => propose(state, node, seal_key.is_some(), work).await?,
    };
    let begun = begin_order(state, (to, node), &id, reached, kind, &params.0, timeout).await?;
    let order = match begun {
        // The params are sealed to the node's key: no secret is ever plain text on NATS.
        Begun::Nats => {
            let recipient = seal_key.ok_or_else(|| unsealed(node))?;
            let open = crate::node_wire::hold(state, node).await?;
            if token.is_some_and(|token| token != open.token) {
                return Err(crate::node_wire::moving(node));
            }
            // The time it may take begins when it can go out.
            let expires_at = Utc::now() + timeout;
            let sealed = Order::sealed(
                id,
                kind.into(),
                &open.token,
                &params.0,
                expires_at,
                &recipient,
            );
            cancel::Dispatch::Nats {
                order: sealed.map_err(|err| format!("seal the order for node {node}: {err}"))?,
                open,
                recipient,
            }
        }
        Begun::Bus(ready) => cancel::Dispatch::Bus(ready),
        Begun::Answered(receipt) => {
            let receipt = own_result(node, &to.to_string(), Ok(receipt))?;
            return Ok(cancel::answered(receipt));
        }
    };
    // Zeroize and release plaintext JSON params before awaiting the potentially long order run.
    drop(params);
    // Keep the order and cancellation RPC futures off the stack of multi-step jobs.
    let retry_budget = retry_window(state, node, to);
    Box::pin(cancel::send_outcome(
        state,
        node,
        &order,
        timeout,
        retry_budget,
    ))
    .await
}

/// An order whose transport is saved.
enum Begun<'a> {
    Nats,
    /// Signed, and unfinished in the records from now on.
    Bus(bus_orders::Ready<'a>),
    /// It went over the bus before, and ended with this receipt.
    Answered(orbit_proto::ActionResult),
}

/// Saves the transport of the order `id` for the node `to`, its identity and its name, and makes it ready if that is the bus. One
/// transaction does both: an order that cannot be signed leaves the records as they were.
///
/// It boxes its future itself. That is a large one, and would otherwise be on the stack of every multi-step job, if only on its way
/// into a box of the caller's.
fn begin_order<'s, 'a: 's>(
    state: &'a AppState,
    (to, node): (NodeId, &'s str),
    id: &'s str,
    reached: Option<Transport>,
    kind: &'s str,
    params: &'s Value,
    timeout: Duration,
) -> BoxFuture<'s, Result<Begun<'a>, JobError>> {
    Box::pin(async move {
        let secrets = bus_orders::holds_secrets(kind, params);
        let waiting = bus_orders::Waiting::begin(&state.bus_link, id, node);
        let begun = in_transaction(async || {
            // The time it may take begins when the database has its turn for it.
            let expires_at = Utc::now() + timeout;
            let begun = db::order_transports::pin_and_begin(
                id, to, node, reached, kind, expires_at, secrets,
            );
            let begun = begun.await.map_err(db_err)?;
            if begun.transport == Transport::Nats || begun.receipt.is_some() {
                return Ok((begun, None));
            }
            bus_orders::fits(timeout)?;
            let signed = bus_orders::sign(to, id.to_owned(), kind, params, expires_at).await?;
            Ok((begun, Some(signed)))
        })
        .await;
        match begun {
            Ok((begun, Some(signed))) => Ok(Begun::Bus(waiting.sends(signed, begun.secrets))),
            Ok((begun, None)) => {
                waiting.dismiss();
                Ok(match begun.receipt {
                    Some(receipt) => Begun::Answered(bus_orders::answered(
                        node,
                        id,
                        kind,
                        begun.secrets,
                        receipt,
                    )),
                    None => Begun::Nats,
                })
            }
            Err(error) => {
                waiting.dismiss();
                Err(error)
            }
        }
    })
}

/// Runs `work` in one database transaction. Any error rolls its writes back.
async fn in_transaction<T>(work: impl AsyncFnOnce() -> Result<T, JobError>) -> Result<T, JobError> {
    let mut refused = None;
    let done = db::transaction(async |_| {
        work().await.map_err(|error| {
            refused = Some(error);
            laravel::Error::msg("rolled back")
        })
    })
    .await;
    match refused {
        Some(error) => Err(error),
        None => Ok(done.map_err(db_err)?),
    }
}

/// The transport an order is pinned to ([`db::order_transports`]), with what it needs there.
enum Route {
    Nats {
        /// The node's public seal key.
        recipient: String,
    },
    Bus,
}

/// What an order does to the message bus that the node may run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BusWork {
    None,
    /// It starts the bus or restarts it, which can fail.
    Starts,
    /// It stops the bus for good.
    Stops,
}

fn bus_work(kind: &str, params: &Value) -> BusWork {
    let bus = |role: &Value| role.as_str() == Some(orbit_proto::BUS_ROLE);
    match kind {
        action::ROLE_REMOVE if bus(&params["role"]) => BusWork::Stops,
        action::ROLE_ADD if bus(&params["role"]) => BusWork::Starts,
        action::NODE_CONVERGE
            if params["roles"]
                .as_array()
                .is_some_and(|roles| roles.iter().any(bus)) =>
        {
            BusWork::Starts
        }
        _ => BusWork::None,
    }
}

/// The transport a new order for `node` takes: the one that reaches it ([`crate::presence::Presence::transport`]), except that
/// the bus must live as long as the order.
///
/// - An order that stops the bus which its node runs would never be answered there, so it goes over NATS, or not at all. Only a
///   caller with another bus ready sends it over the bus ([`stops_its_own_bus`]).
/// - One that starts or restarts that bus goes over NATS when that has the node.
/// - The bus counts only while the records name one. While its role is being removed the nodes may still be on it.
///
/// None when nobody reaches the node: then its last order says where it comes back.
async fn choose(
    state: &AppState,
    node: &str,
    work: BusWork,
) -> Result<Option<Transport>, JobError> {
    let reached = state.presence.transport(node);
    let on_nats = state.presence.on_nats(node);
    let runs_it = work != BusWork::None
        && db::get_role(node, orbit_proto::BUS_ROLE)
            .await
            .map_err(db_err)?
            .is_some();
    if runs_it && work == BusWork::Stops && reached == Some(Transport::Bus) && !on_nats {
        return Err(JobError::coded(
            "bus.node_not_on_nats",
            format_args!(
                "node {node} runs the message bus and is not on NATS, so it could not answer once the bus stopped"
            ),
        ));
    }
    // A holder without a usable address is no bus either.
    let named = matches!(crate::bus_link::endpoint(state).await, Ok(Some(_)));
    Ok(match reached {
        Some(Transport::Bus) if on_nats && (runs_it || !named) => Some(Transport::Nats),
        None if !named || runs_it => Some(Transport::Nats),
        reached => reached,
    })
}

fn unsealed(node: &str) -> JobError {
    JobError::from(format!(
        "node {node} has no seal key yet: its agent sends one with its first heartbeat"
    ))
}

/// What [`choose`] says for an order that was never sent, unless that needs a seal key and the node is not `sealed`.
async fn propose(
    state: &AppState,
    node: &str,
    sealed: bool,
    work: BusWork,
) -> Result<Option<Transport>, JobError> {
    let chosen = choose(state, node, work).await?;
    if !sealed && chosen != Some(Transport::Bus) {
        // Nothing can be sent, so nothing is decided either. An order on the bus needs no key.
        return Err(unsealed(node));
    }
    Ok(chosen)
}

/// The way order `id` goes to `node`, for whoever only asks about it. It is saved before anything is sent, and never changes
/// afterwards: when the node cannot be reached there, the order fails there.
async fn route(state: &AppState, node: &str, id: &str) -> Result<Route, JobError> {
    let Some(seal_key) = db::node_seal_key(node).await.map_err(db_err)? else {
        return Err(format!("node {node} not found").into());
    };
    let pinned = db::order_transports::pinned(id, node).await;
    let pinned = match pinned.map_err(db_err)? {
        Some(pinned) => pinned,
        None => {
            let chosen = propose(state, node, seal_key.is_some(), BusWork::None).await?;
            let pinned = db::order_transports::pin(id, node, chosen).await;
            pinned.map_err(db_err)?
        }
    };
    match pinned {
        Transport::Nats => Ok(Route::Nats {
            recipient: seal_key.ok_or_else(|| unsealed(node))?,
        }),
        Transport::Bus => Ok(Route::Bus),
    }
}

/// Whether the order with which the job tells `node`, as its step `step`, to stop the message bus it runs goes over that very bus.
/// Decides it, so for a caller that has another bus ready: a node that is on NATS gets the order there and answers there. One that is
/// on nothing but its own bus gets it over that, and cannot answer until it is on another one. The order stays pinned to the bus,
/// also to the next one, and never goes over NATS.
///
/// # Errors
/// The records cannot be read or written.
pub async fn stops_its_own_bus(state: &AppState, node: &str, step: &str) -> Result<bool, JobError> {
    let id = step_order_id(action::ROLE_REMOVE, step);
    let pinned = db::order_transports::pinned(&id, node).await;
    let mut pinned = pinned.map_err(db_err)?;
    if pinned.is_none()
        && state.presence.transport(node) == Some(Transport::Bus)
        && !state.presence.on_nats(node)
    {
        let bus = db::order_transports::pin(&id, node, Some(Transport::Bus)).await;
        pinned = Some(bus.map_err(db_err)?);
    }
    Ok(pinned == Some(Transport::Bus))
}

/// Tells `node` to cancel one of its orders, over the transport the order is pinned to. Each try takes up to `wait`, and the Hub
/// tries again for `retry` while nobody answers.
pub async fn cancel_order(
    state: &AppState,
    node: &str,
    order: &rpc::CancelOrder,
    wait: Duration,
    retry: Duration,
) -> Result<rpc::CancelOrderReply, String> {
    let route = route(state, node, &order.id).await;
    match route.map_err(|error| error.to_string())? {
        Route::Nats { recipient } => {
            let wire = crate::node_wire::token(node).await;
            let wire = wire.map_err(|error| error.to_string())?;
            let sent = state
                .bus
                .call_retrying(node, &wire, &recipient, order, wait, retry);
            sent.await
        }
        Route::Bus => bus_orders::cancel(&state.bus_link, node, order, wait, retry).await,
    }
}

/// Waits up to `timeout` for a receipt of an already-dispatched `order_id` on `node` without
/// publishing or replaying any order.
pub async fn wait_order_receipt(
    state: &AppState,
    node: &str,
    order_id: &str,
    timeout: Duration,
) -> Result<orbit_proto::ActionResult, JobError> {
    if !orbit_proto::is_order_id(order_id) {
        return Err(JobError::coded(
            "operation.order_id_invalid",
            format_args!("order id {order_id} is not 1 to 100 letters, digits, '-' or '.'"),
        ));
    }
    let chosen = choose(state, node, BusWork::None).await?;
    let pinned = db::order_transports::pin(order_id, node, chosen).await;
    match pinned.map_err(db_err)? {
        Transport::Nats => {
            let open = crate::node_wire::hold(state, node).await?;
            let waited = state
                .bus
                .wait_receipt(node, &open.token, order_id, timeout)
                .await;
            own_result(node, &open.token, waited)
        }
        Transport::Bus => {
            let own = on_bus(node).await?;
            let waited = bus_orders::wait_receipt(&state.bus_link, node, order_id, timeout).await;
            own_result(node, &own, waited)
        }
    }
}

/// Recalls a finished order's authoritative result from the Orbit Agent's durable journal without
/// ever executing or replaying the action. Sends an already-expired, secret-free empty-params
/// order under the exact persisted `(order_id, kind)` so the agent's journal answers stored
/// results directly and refuses execution if no journal entry exists. On the message bus the Hub asks the
/// journal itself ([`rpc::OrderOutcome`]), and an order without a result is `operation.no_result`.
pub async fn recall_order_journal(
    state: &AppState,
    node: &str,
    kind: &str,
    order_id: &str,
    timeout: Duration,
) -> Result<orbit_proto::ActionResult, JobError> {
    if !orbit_proto::is_order_id(order_id) {
        return Err(JobError::coded(
            "operation.order_id_invalid",
            format_args!("order id {order_id} is not 1 to 100 letters, digits, '-' or '.'"),
        ));
    }
    let recipient = match route(state, node, order_id).await? {
        Route::Nats { recipient } => recipient,
        Route::Bus => {
            let retry = call_retry_window(state, node)
                .await
                .map_err(db_err)?
                .min(timeout);
            let own = on_bus(node).await?;
            let recalled =
                bus_orders::recall(&state.bus_link, node, order_id, timeout, retry).await?;
            let recalled = recalled.map(|result| own_result(node, &own, Ok(result)));
            return recalled.transpose()?.ok_or_else(|| {
                JobError::coded(
                    "operation.no_result",
                    format_args!("node {node} has no result of order {order_id}"),
                )
            });
        }
    };
    let expired_at = Utc::now() - chrono::Duration::seconds(60);
    let open = crate::node_wire::hold(state, node).await?;
    let probe = Order::sealed(
        order_id.to_owned(),
        kind.to_owned(),
        &open.token,
        &serde_json::json!({}),
        expired_at,
        &recipient,
    )
    .map_err(|err| format!("seal journal recall probe for node {node}: {err}"))?;
    let recalled = state.bus.send(node, &open.token, &probe, timeout).await;
    own_result(node, &open.token, recalled)
}

/// Who `node` is on the message bus.
async fn on_bus(node: &str) -> Result<String, JobError> {
    let id = db::node_ids::require(node).await;
    Ok(id.map_err(db_err)?.to_string())
}

/// What `node` answered to an order over a transport where it is `wire`, with its state under the node's name
/// ([`crate::node_wire::own_state`]).
fn own_result(
    node: &str,
    wire: &str,
    result: Result<orbit_proto::ActionResult, JobError>,
) -> Result<orbit_proto::ActionResult, JobError> {
    result.map(|mut result| {
        crate::node_wire::own_state(node, wire, &mut result);
        result
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use serde_json::json;

    /// A `websocket.app_rotate` holds each Instance its rollout reaches, also when it resumes from its input, and counts
    /// as an Instance-holding kind for every admission that waits for one.
    #[test]
    fn a_websocket_rotation_holds_its_attached_instances() {
        let rotate = kinds::WEBSOCKET_APP_ROTATE;
        assert!(kinds::instances::holding_kinds().contains(&rotate));
        assert!(kinds::instances::busy_kinds().contains(&rotate));
        assert_eq!(
            held_keys(rotate, &json!({"name": "chat", "instance_ids": [4, 9]})),
            [
                kinds::instances::instance_key(4),
                kinds::instances::instance_key(9)
            ]
        );
        assert!(held_keys(rotate, &json!({"name": "chat", "instance_ids": []})).is_empty());
    }

    #[test]
    fn instance_exec_holds_its_instance_and_waits_as_long_as_its_command_may_run() {
        let kind = action::INSTANCE_EXEC;
        let input = json!({"instance_id": 4, "timeout_seconds": 5});
        assert_eq!(held_keys(kind, &input), [kinds::instances::instance_key(4)]);
        assert_eq!(
            order_timeout(kind, &input),
            Duration::from_secs(5) + orbit_proto::instance_exec::MARGIN + ACTION_TIMEOUT
        );
        assert_eq!(order_timeout(kind, &json!({})), action_timeout(kind));
        // A restart ends it: only the node's journal may answer it, and nothing sends the command twice.
        assert!(!DURABLE.contains(&kind));
    }

    #[test]
    fn an_order_that_changes_the_firewall_waits_for_its_turn_and_its_confirmation() {
        let budget = |kind| order_timeout(kind, &json!({}));
        // The change ahead of it waits for the Hub and puts its table back, then this one does.
        let worst_case = confirm::TURN + confirm::LIMIT;
        for kind in [
            action::FIREWALL_APPLY,
            action::DNS_CONVERGE,
            action::NODE_CONVERGE,
            action::ROLE_ADD,
            action::ROLE_REMOVE,
            action::VPN_CONVERGE,
        ] {
            assert!(budget(kind) >= worst_case + ACTION_TIMEOUT, "{kind}");
        }
        // One that switches the access is confirmed in the same time.
        let switch = json!({"snapshot": {"access": "strict"}, "switch": "firewall-switch-1"});
        assert!(order_timeout(action::FIREWALL_APPLY, &switch) >= worst_case + ACTION_TIMEOUT);
        // The agent checks that its slowest way through a retirement of `ufw` fits in the limit.
        assert_eq!(
            budget(action::FIREWALL_UFW_RETIRE),
            orbit_proto::firewall::ufw::RETIRE_LIMIT + ACTION_TIMEOUT
        );
        for kind in [
            action::HUB_SWITCH_EXECUTE,
            action::HUB_SWITCH_CONFIRM,
            action::HUB_SWITCH_ROLLBACK,
            action::VPN_HUB_FENCE,
            action::VPN_HUB_RETIRE,
            action::INCUS_PEER_TRUST_ENSURE,
            action::BULK_OFFER,
            action::BULK_RELEASE,
            // Every other order that admits a peer or a database listener.
            action::BULK_FETCH,
            action::INSTANCE_REPLICA,
            action::INSTANCE_SPLIT_WORKER_PREPARE,
            action::INSTANCE_SPLIT_WEB_DEPLOY,
            action::INSTANCE_DESTROY,
            action::PROCESS_CREATE,
            action::DATABASE_SERVER_CREATE,
            action::DATABASE_SERVER_RESTART,
            action::DATABASE_SERVER_DESTROY,
        ] {
            assert!(budget(kind) >= confirm::TURN + ACTION_TIMEOUT, "{kind}");
        }
    }

    /// Every kind with the params that let it take longest.
    #[test]
    fn no_order_takes_longer_than_a_node_lets_it_on_the_bus() {
        let longest = json!({
            "nested": {}, "seed_archive": {}, "runtime": "docker", "phase": "deliver",
            "timeout_seconds": u64::MAX, "cleanup_timeout_seconds": u64::MAX,
            "restart": vec!["unit"; 32], "databases": vec!["db"; 34], "users": vec!["login"; 3],
        });
        for kind in action::ALL {
            let budget = order_timeout(kind, &longest);
            assert!(bus_orders::fits(budget).is_ok(), "{kind}: {budget:?}");
        }
        let late = bus_orders::fits(Duration::from_hours(24));
        assert_eq!(late.unwrap_err().code(), "operation.too_long");
    }

    #[test]
    fn instance_check_order_timeout_covers_objective_budget() {
        for params in [json!({}), json!({"objectives":[{"id":"tests"}]})] {
            assert_eq!(
                order_timeout(action::INSTANCE_CHECK, &params),
                orbit_proto::instance_check::TIMEOUT + ACTION_TIMEOUT
            );
        }
    }

    #[test]
    fn mac_provider_template_orders_cover_sequential_boot_and_cleanup() {
        let budget = |kind| order_timeout(kind, &json!({}));
        let two_boot_phases = Duration::from_mins(2 * (10 + 15));
        let downloads_and_verification = Duration::from_mins(4 * (5 + 2 + 2));
        let cleanup = budget(action::PROVIDER_TEMPLATE_RECONCILE);
        assert!(cleanup >= Duration::from_mins(2 * (2 + 2)));
        assert!(
            budget(action::PROVIDER_TEMPLATE_REFRESH)
                > two_boot_phases + downloads_and_verification + cleanup
        );
        assert_eq!(budget(action::PROVIDER_TEMPLATE_INSPECT), ACTION_TIMEOUT);
    }

    /// A nested create or deploy waits for the fleet phase on top of the plain budget, with a margin; plain orders and
    /// other kinds are unchanged.
    #[test]
    fn a_nested_order_waits_for_the_fleet_phase() {
        let nested = json!({"nested": {"api": "http://10.0.0.1:8080", "nodes": ["n"]}});
        let plain = json!({"nested": null});
        for kind in [action::INSTANCE_CREATE, action::INSTANCE_DEPLOY] {
            assert_eq!(order_timeout(kind, &plain), STEPS_ACTION_TIMEOUT);
            let waits = order_timeout(kind, &nested);
            assert!(
                waits
                    >= STEPS_ACTION_TIMEOUT
                        + Duration::from_secs(orbit_proto::nested_fleet::PHASE_SECONDS + 600),
                "{kind}: {waits:?}"
            );
        }
        assert_eq!(
            order_timeout(action::INSTANCE_DESTROY, &nested),
            STEPS_ACTION_TIMEOUT
        );
    }

    /// A copy's `instance.create` holds its own Instance and its default's seed, also when it resumes from its input;
    /// the default itself stays free, and a default's own create holds no seed.
    #[test]
    fn a_copy_create_holds_its_defaults_seed_but_not_the_default() {
        let create = kinds::instances::CREATE;
        assert_eq!(
            held_keys(create, &json!({"instance_id": 9, "seed_instance_id": 4})),
            [
                kinds::instances::instance_key(9),
                kinds::instances::seed_key(4)
            ]
        );
        assert_eq!(
            held_keys(create, &json!({"instance_id": 4})),
            [kinds::instances::instance_key(4)]
        );
        assert!(
            held_keys(
                kinds::instances::DEPLOY,
                &json!({"instance_id": 4, "seed_instance_id": 4})
            )
            .iter()
            .all(|k| k.0 != crate::locks::ResourceKind::Seed)
        );
    }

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
    pub(crate) struct Captured(pub(crate) std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for Captured {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// Runs `f` with `subscriber` as this thread's default, in a process of its own. `tracing` caches whether any
    /// subscriber wants a call site process-wide: while other tests run `conclude` on other threads with no
    /// subscriber, `conclude`'s log line can stay cached as wanted by nobody, and a thread-local subscriber never
    /// sees it. So a test that reads the log back runs again as the only test of a child process (`cargo test`
    /// shares one process across tests; nextest does not) and passes when that child does.
    pub(crate) fn with_captured(
        test: &str,
        subscriber: impl tracing::Subscriber + Send + Sync + 'static,
        f: impl FnOnce(),
    ) -> bool {
        const CHILD: &str = "ORBIT_TEST_CAPTURED_LOG_CHILD";
        if std::env::var_os(CHILD).is_some() {
            tracing::subscriber::with_default(subscriber, f);
            return true;
        }
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test, "--test-threads=1", "--nocapture"])
            .env(CHILD, "1")
            .status()
            .unwrap();
        assert!(status.success(), "{test} failed in its own process");
        false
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
        if !with_captured(
            "operations::tests::a_failed_operation_is_logged_and_kept_redacted",
            subscriber,
            || conclude(&mut op, Err(stderr.into())),
        ) {
            return;
        }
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
    pub fn conclude_redacts_colored_tokens_pem_tails_and_ok_results() {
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
        if !with_captured(
            "operations::tests::conclude_redacts_colored_tokens_pem_tails_and_ok_results",
            subscriber,
            || conclude(&mut op, Err(stderr.into())),
        ) {
            return;
        }
        let log = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
        let error = op.error.unwrap();
        // The line was logged, so the absences below are real.
        assert!(log.contains("operation finished"), "{log}");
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
        assert_eq!(
            action_timeout(action::INSTANCE_WAKE_TASK),
            POWER_ACTION_TIMEOUT
        );
        assert_eq!(action_timeout(action::INSTANCE_SLEEP), POWER_ACTION_TIMEOUT);
        assert_eq!(
            action_timeout(action::INSTANCE_SLEEP_FROZEN),
            POWER_ACTION_TIMEOUT
        );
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
        assert_eq!(
            action_timeout(action::CONN_SESSION_ISSUE),
            CONN_SESSION_ACTION_TIMEOUT
        );
        assert_eq!(
            action_timeout(action::CONN_HOST_SESSION_ISSUE),
            CONN_SESSION_ACTION_TIMEOUT
        );
        assert_eq!(
            action_timeout(action::CONN_SESSION_REVOKE),
            CONN_SESSION_ACTION_TIMEOUT
        );
        assert!(
            CONN_SESSION_ACTION_TIMEOUT > orbit_proto::jetstream::ACK_WAIT,
            "conn session actions must survive a mid-swap ACK_WAIT redelivery"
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

pub mod cluster_routes;
pub mod environment;

#[cfg(test)]
mod run_held_tests {
    use super::*;
    use crate::locks::{Key, ResourceKind};
    use serde_json::json;

    /// A request that waits on the guard of a held Operation reads the settled Operation, never the running one: the
    /// guard is released only after `db::finish_operation` stored the outcome.
    #[laravel::test(app = crate::testing::testing)]
    async fn the_guard_outlives_the_stored_outcome(app: laravel::Application) {
        let s = crate::api::tests::state(&app).await;
        crate::db::insert_node("n1", "h", &[], Utc::now())
            .await
            .unwrap();
        for _ in 0..20 {
            let op = record("n1", kind::ACTION, json!({})).await.unwrap();
            let claim = s
                .locks
                .try_claim([crate::testing::node_lock("n1").await])
                .unwrap();
            let (go, wait) = tokio::sync::oneshot::channel::<()>();
            run_held(&s, op.clone(), claim, move |_| async move {
                wait.await.unwrap();
                Ok(json!({"done": true}))
            });
            // The job runs: the node stays held.
            let lock = crate::testing::node_lock("n1").await;
            assert!(s.locks.try_claim([lock.clone()]).is_err());
            go.send(()).unwrap();
            let next = s
                .locks
                .claim([lock], Some(Duration::from_secs(10)))
                .await
                .unwrap();
            let stored = crate::db::get_operation(op.id).await.unwrap().unwrap();
            assert_eq!(stored.status, Status::Succeeded, "{stored:?}");
            assert_eq!(stored.result, Some(json!({"done": true})));
            drop(next);
        }
    }

    mod order {
        use std::sync::atomic::{AtomicBool, Ordering};

        pub static GUARD_DROPPED: AtomicBool = AtomicBool::new(false);
        pub static STORED_WHILE_HELD: AtomicBool = AtomicBool::new(false);

        pub struct Guard;

        impl super::OperationGuard for Guard {
            fn adopt(self: Box<Self>, _: &crate::locks::Locks, _: uuid::Uuid) -> Box<dyn Send> {
                self
            }
        }

        impl Drop for Guard {
            fn drop(&mut self) {
                GUARD_DROPPED.store(true, Ordering::SeqCst);
            }
        }

        /// Stands in for the outcome store: it records whether the guard was still held when it ran.
        pub fn store<'a>(
            op: &'a mut crate::db::Operation,
            outcome: super::JobResult,
        ) -> futures::future::BoxFuture<'a, crate::db::Result<()>> {
            Box::pin(async move {
                STORED_WHILE_HELD.store(!GUARD_DROPPED.load(Ordering::SeqCst), Ordering::SeqCst);
                super::conclude(op, outcome);
                crate::db::finish_operation(op).await
            })
        }
    }

    fn store_outcome_in_order() -> laravel::Application {
        crate::testing::testing_with(|state| state.hooks.settle_release = Some(order::store))
    }

    /// The guard is dropped only after the outcome store ran, whatever the scheduling.
    #[laravel::test(app = store_outcome_in_order)]
    async fn the_guard_is_dropped_after_the_outcome_is_stored(app: laravel::Application) {
        use std::sync::atomic::Ordering;
        let s = crate::api::tests::state(&app).await;
        crate::db::insert_node("n1", "h", &[], Utc::now())
            .await
            .unwrap();
        let op = record("n1", kinds::HUB_RELEASE, json!({})).await.unwrap();
        let (done, finished) = tokio::sync::oneshot::channel::<()>();
        struct Signal(Option<tokio::sync::oneshot::Sender<()>>);
        impl OperationGuard for Signal {
            fn adopt(self: Box<Self>, _: &crate::locks::Locks, _: Uuid) -> Box<dyn Send> {
                self
            }
        }
        impl Drop for Signal {
            fn drop(&mut self) {
                let _ = self.0.take().map(|done| done.send(()));
            }
        }
        // Dropped in field order: the flag first, then the signal the test waits for.
        run_held(&s, op, (order::Guard, Signal(Some(done))), |_| async {
            Ok(json!({}))
        });
        finished.await.unwrap();
        assert!(order::GUARD_DROPPED.load(Ordering::SeqCst));
        assert!(
            order::STORED_WHILE_HELD.load(Ordering::SeqCst),
            "the guard was released before the outcome was stored"
        );
    }

    mod settled {
        use std::sync::Mutex;

        use super::{Key, OperationGuard, ResourceKind};

        #[derive(Clone, Debug, PartialEq, Eq)]
        pub enum Event {
            /// The outcome was stored, and whether each of [`keys`] could be claimed right then.
            Stored([bool; 2]),
            GuardDropped,
        }

        pub static EVENTS: Mutex<Vec<Event>> = Mutex::new(Vec::new());

        pub fn keys() -> [Key; 2] {
            [
                Key::new(ResourceKind::Cluster, "settled"),
                Key::new(ResourceKind::Extension("settled"), "member"),
            ]
        }

        /// A guard without a claim, which tells when it is dropped.
        pub struct Guard;

        impl OperationGuard for Guard {
            fn adopt(self: Box<Self>, _: &crate::locks::Locks, _: uuid::Uuid) -> Box<dyn Send> {
                self
            }
        }

        impl Drop for Guard {
            fn drop(&mut self) {
                EVENTS.lock().unwrap().push(Event::GuardDropped);
            }
        }

        /// Stores the outcome as every Operation does, and looks at the keys before the task can drop anything.
        pub fn store<'a>(
            op: &'a mut crate::db::Operation,
            outcome: super::JobResult,
        ) -> futures::future::BoxFuture<'a, crate::db::Result<()>> {
            Box::pin(async move {
                super::conclude(op, outcome);
                crate::db::finish_operation(op).await?;
                let state = laravel::container::resolve::<crate::AppState>().await?;
                let free = keys().map(|key| state.locks.try_claim([key]).is_ok());
                EVENTS.lock().unwrap().push(Event::Stored(free));
                Ok(())
            })
        }
    }

    fn look_at_the_keys_once_stored() -> laravel::Application {
        crate::testing::testing_with(|state| state.hooks.settle_release = Some(settled::store))
    }

    /// Every claim inside a compound guard is free once the outcome is stored, however the Operation ends and whichever
    /// way the guard came in. The rest of the guard is dropped only after that.
    #[laravel::test(app = look_at_the_keys_once_stored)]
    async fn the_claims_of_a_compound_guard_are_free_once_the_outcome_is_stored(
        app: laravel::Application,
    ) {
        use settled::{EVENTS, Event, Guard, keys};

        #[derive(Clone, Copy, Debug)]
        enum By {
            Held,
            HeldAndWait,
            Resumed,
            HostLocks,
        }
        let s = crate::api::tests::state(&app).await;
        crate::db::insert_node("n1", "h", &[], Utc::now())
            .await
            .unwrap();
        for (by, end) in [
            (By::Held, Status::Succeeded),
            (By::Held, Status::Failed),
            (By::Held, Status::Cancelled),
            (By::HeldAndWait, Status::Succeeded),
            (By::Resumed, Status::Succeeded),
            (By::HostLocks, Status::Succeeded),
        ] {
            EVENTS.lock().unwrap().clear();
            let op = record("n1", kinds::HUB_RELEASE, json!({})).await.unwrap();
            let id = op.id;
            let [cluster, member] = keys().map(|key| s.locks.try_claim([key]).unwrap());
            let (go, wait) = tokio::sync::oneshot::channel::<()>();
            let job = async move {
                cancel::wait(async {
                    wait.await.unwrap();
                    Ok::<(), JobError>(())
                })
                .await?;
                match end {
                    Status::Failed => Err(JobError::from("the job failed".to_owned())),
                    _ => Ok(json!({})),
                }
            };
            let certificates = db::certificates::changes();
            // What a Cluster change holds, beside a guard that tells when it goes.
            let follow = db::certificates::Follow;
            let mut waiting = None;
            match by {
                By::Held => run_held(&s, op, ((cluster, member, follow), Guard), |_| job),
                By::HeldAndWait => {
                    let s = s.clone();
                    waiting = Some(laravel::task::spawn(async move {
                        let guard = (Some(cluster), (member, follow), Guard);
                        run_held_and_wait(&s, op, guard, |_| job).await.unwrap()
                    }));
                    tokio::task::yield_now().await;
                }
                By::Resumed => {
                    let guard = ((cluster, member, follow), Guard);
                    let resumed = Resumed::held(guard, Box::pin(job));
                    drop(spawn(&s, op, resumed.job, resumed.guard, resumed.claim));
                }
                By::HostLocks => {
                    let group = vec![
                        orbit_extension::HostLock::new(cluster),
                        orbit_extension::HostLock::new(member),
                    ];
                    let guard = (orbit_extension::HostLock::new(group), follow, Guard);
                    run_held(&s, op, guard, |_| job);
                }
            }
            for key in keys() {
                assert!(s.locks.try_claim([key]).is_err(), "{by:?} {end:?}");
            }
            assert_eq!(*EVENTS.lock().unwrap(), [], "{by:?} {end:?}");
            if end == Status::Cancelled {
                assert!(s.operation_runs.request(id));
            } else {
                go.send(()).unwrap();
            }
            if let Some(waiting) = waiting {
                assert_eq!(waiting.await.unwrap().status, end);
            }
            s.operation_runs.wait_for_exit(id).await;
            assert_eq!(
                *EVENTS.lock().unwrap(),
                [Event::Stored([true, true]), Event::GuardDropped],
                "{by:?} {end:?}"
            );
            assert!(certificates.has_changed().unwrap(), "{by:?} {end:?}");
            let stored = crate::db::get_operation(id).await.unwrap().unwrap();
            assert_eq!(stored.status, end, "{stored:?}");
        }
    }

    /// A resumed job holds its guard the same way.
    #[laravel::test(app = crate::testing::testing)]
    async fn a_resumed_job_holds_its_guard_until_the_outcome_is_stored(app: laravel::Application) {
        let s = crate::api::tests::state(&app).await;
        crate::db::insert_node("n1", "h", &[], Utc::now())
            .await
            .unwrap();
        let op = record("n1", kind::NODE_CONVERGE, json!({})).await.unwrap();
        s.locks.release(op.id);
        fn resumable(state: &AppState, op: &Operation) -> Option<Resumed> {
            assert!(state.locks.has_queued_operation(op.id));
            let claim = state
                .locks
                .try_claim([Key::new(ResourceKind::Extension("resume-guard"), "n1")])
                .ok()?;
            Some(Resumed::held(
                claim,
                Box::pin(async { Ok(json!({"resumed": true})) }),
            ))
        }
        resume(&s, resumable).await.unwrap();
        let next = s
            .locks
            .claim(
                [
                    crate::testing::node_lock("n1").await,
                    Key::new(ResourceKind::Extension("resume-guard"), "n1"),
                ],
                Some(Duration::from_secs(10)),
            )
            .await
            .unwrap();
        let stored = crate::db::get_operation(op.id).await.unwrap().unwrap();
        assert_eq!(stored.status, Status::Succeeded, "{stored:?}");
        drop(next);
    }

    /// A claim that took the node before the resume stops an Operation that works on the node alone, and only that one.
    #[laravel::test(app = crate::testing::testing)]
    async fn a_node_operation_gives_way_to_a_claim_at_the_resume(app: laravel::Application) {
        let s = crate::api::tests::state(&app).await;
        for name in ["n1", "n2"] {
            crate::db::insert_node(name, "h", &[], Utc::now())
                .await
                .unwrap();
        }
        let mut ops = Vec::new();
        for (node, kind) in [
            ("n1", kind::NODE_ADD),
            ("n2", kind::NODE_ADD),
            ("n1", kind::NODE_CONVERGE),
            ("n1", kinds::instances::DEPLOY),
        ] {
            let op = record(node, kind, json!({"instance_id": 1})).await.unwrap();
            s.locks.release(op.id);
            ops.push(op.id);
        }
        let held = s
            .locks
            .try_claim([crate::testing::node_lock("n1").await])
            .unwrap();
        resume(&s, |_, _| {
            Some(Resumed::from(Box::pin(std::future::pending()) as Job))
        })
        .await
        .unwrap();
        let mut ended = Vec::new();
        for id in ops {
            let op = crate::db::get_operation(id).await.unwrap().unwrap();
            ended.push(!op.status.is_open());
        }
        assert_eq!(ended, [true, false, true, false]);
        drop(held);
    }

    /// `wait_settled` on a `run_local` Operation holding an extension `HostLock(Claim)` never
    /// returns while the extension key is still held, and genuinely concurrent callers still see
    /// the key busy while the job is running.
    #[laravel::test(app = crate::testing::testing)]
    async fn run_local_host_lock_is_free_the_instant_wait_settled_returns(
        app: laravel::Application,
    ) {
        let s = crate::api::tests::state(&app).await;
        crate::db::insert_node("n1", "h", &[], Utc::now())
            .await
            .unwrap();
        let key = Key::new(ResourceKind::Extension("tasks"), "task-settle-race");
        for _ in 0..50 {
            let op = record("n1", kind::ACTION, json!({})).await.unwrap();
            let claim = s.locks.try_claim([key.clone()]).unwrap();
            let host_lock = orbit_extension::HostLock::new(claim);
            let (go, wait) = tokio::sync::oneshot::channel::<()>();
            run_local(
                &s,
                op.clone(),
                async move {
                    wait.await.unwrap();
                    Ok(json!({"ok": true}))
                },
                host_lock,
            );
            // While the job is running, a competing request must still be refused immediately.
            assert!(
                s.locks.try_claim([key.clone()]).is_err(),
                "concurrent caller must see the extension key busy while the job runs"
            );
            go.send(()).unwrap();
            let settled = wait_settled(&s, op.id, Duration::from_secs(5))
                .await
                .unwrap();
            assert_eq!(settled.status, Status::Succeeded);
            // Immediately after `wait_settled` returns, a follow-up `try_claim` must succeed
            // with zero `extension.busy` window.
            let next = s
                .locks
                .try_claim([key.clone()])
                .expect("extension key must already be released when wait_settled returns");
            drop(next);
        }
    }
}

#[cfg(test)]
mod transport_tests;

#[cfg(test)]
mod order_id_tests {
    use super::*;
    use serde_json::json;
    /// An id the agent cannot journal fails the send at once instead of waiting out the order's timeout.
    #[laravel::test(app = crate::testing::testing)]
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

    #[tokio::test]
    async fn the_first_order_id_is_the_first_counted_send_of_its_operation() {
        let operation = Uuid::new_v4();
        let (first, second) = STEPS
            .scope(
                Steps {
                    operation,
                    sent: Mutex::default(),
                    run: Default::default(),
                },
                async {
                    let next = next_order_id(action::INSTANCE_CHECK);
                    assert_eq!(next, next_order_id(action::INSTANCE_CHECK));
                    let first = order_id(action::INSTANCE_CHECK, None);
                    assert_eq!(next, first, "to look does not count");
                    let next = next_order_id(action::INSTANCE_CHECK);
                    let second = order_id(action::INSTANCE_CHECK, None);
                    assert_eq!(next, second);
                    let scoped = in_step_scope("one", async {
                        let next = next_order_id(action::INSTANCE_CHECK);
                        (next, order_id(action::INSTANCE_CHECK, None))
                    });
                    let scoped = scoped.await;
                    assert_eq!(scoped.0, scoped.1);
                    assert!(scoped.0.ends_with(".instance.check.one-0"));
                    (first, second)
                },
            )
            .await;
        assert_eq!(first, first_order_id(operation, action::INSTANCE_CHECK));
        assert_eq!(first, format!("{operation}.instance.check.0"));
        assert_ne!(second, first);
        assert!(orbit_proto::is_order_id(&first));
    }

    #[tokio::test]
    async fn a_step_scope_keeps_each_items_orders_and_steps_apart() {
        let operation = Uuid::new_v4();
        let ids = STEPS
            .scope(
                Steps {
                    operation,
                    sent: Mutex::default(),
                    run: Default::default(),
                },
                async move {
                    let mut ids = vec![order_id(action::INSTANCE_DESTROY, None)];
                    for item in ["i7", "i9"] {
                        ids.extend(
                            in_step_scope(item, async {
                                assert_eq!(
                                    scoped_step("forward.export"),
                                    format!("{item}.forward.export")
                                );
                                vec![
                                    order_id(action::INSTANCE_DESTROY, None),
                                    step_order_id(action::INSTANCE_TRANSFER_EXPORT, "export"),
                                ]
                            })
                            .await,
                        );
                    }
                    assert_eq!(scoped_step("cutover"), "cutover");
                    ids.push(order_id(action::INSTANCE_DESTROY, None));
                    ids
                },
            )
            .await;
        assert_eq!(
            ids,
            [
                format!("{operation}.instance.destroy.0"),
                format!("{operation}.instance.destroy.i7-0"),
                format!("{operation}.instance.transfer-export.i7-export"),
                format!("{operation}.instance.destroy.i9-0"),
                format!("{operation}.instance.transfer-export.i9-export"),
                format!("{operation}.instance.destroy.1"),
            ]
        );
    }

    #[test]
    fn ci_scaleset_run_timeout_bounds_execution_and_cleanup_budgets() {
        let margin = orbit_proto::scaleset::ORDER_TIMEOUT_MARGIN_SECONDS;
        let normal = plain_order_timeout(
            action::CI_SCALESET_RUN,
            &json!({"timeout_seconds": 300, "cleanup_timeout_seconds": 60}),
        );
        assert_eq!(normal, Duration::from_secs(300 + 60 + margin));

        // Excessively large caller values are capped by protocol maxima.
        let capped = plain_order_timeout(
            action::CI_SCALESET_RUN,
            &json!({"timeout_seconds": 99_999, "cleanup_timeout_seconds": 99_999}),
        );
        assert_eq!(
            capped,
            Duration::from_secs(
                orbit_proto::scaleset::MAX_JOB_TIMEOUT_SECONDS
                    + orbit_proto::scaleset::MAX_CLEANUP_TIMEOUT_SECONDS
                    + margin
            )
        );
    }

    #[test]
    fn ios_delivery_timeouts_cover_prepare_and_deliver_plus_cleanup_margin() {
        use orbit_proto::ios_delivery as id;

        let prepare = order_timeout(action::MACOS_IOS_DELIVERY, &json!({"phase": "prepare"}));
        let deliver = order_timeout(action::MACOS_IOS_DELIVERY, &json!({"phase": "deliver"}));

        assert_eq!(
            prepare,
            id::PREPARE_TIMEOUT + id::CLEANUP_MARGIN + ACTION_TIMEOUT
        );
        assert_eq!(
            deliver,
            id::DELIVER_TIMEOUT + id::CLEANUP_MARGIN + ACTION_TIMEOUT
        );
        assert!(prepare > id::PREPARE_TIMEOUT + id::CLEANUP_MARGIN);
        assert!(deliver > id::DELIVER_TIMEOUT + id::CLEANUP_MARGIN);
        assert_eq!(action_timeout(action::MACOS_IOS_DELIVERY), deliver);
        assert!(DURABLE.contains(&kinds::MACOS_IOS_DELIVERY));
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn call_retry_window_and_rpc_recovery_follow_node_liveness_and_swap_lock(
        app: laravel::Application,
    ) {
        let mut s = (*crate::api::tests::state(&app).await).clone();
        let agent = crate::bus::fake::Agent::new(|_, _| Ok(json!({"managers": []})));
        s.bus = std::sync::Arc::new(
            crate::bus::Bus::new(s.nats.clone(), &s.subject_prefix)
                .with_agent(std::sync::Arc::clone(&agent)),
        );
        crate::db::insert_node("nick", "h", &[], Utc::now())
            .await
            .unwrap();
        crate::db::record_seal_key("nick", &agent.seal_key("nick"))
            .await
            .unwrap();

        // Offline idle node gets zero retry budget and fails fast on NoResponders.
        assert_eq!(call_retry_window(&s, "nick").await.unwrap(), Duration::ZERO);
        agent.fail_next_calls_with_no_responders(2);
        let err = call(&s, "nick", &rpc::ToolScan {}).await.unwrap_err();
        assert!(
            err.contains("has no agent that answers calls"),
            "offline node must fail fast: {err}"
        );

        // Node holding its Node lock (e.g. in-flight tool.update) gets the retry window even if
        // presence is currently offline, and recovers cleanly from transient NoResponders.
        let node_claim = s
            .locks
            .try_claim([crate::testing::node_lock("nick").await])
            .unwrap();
        assert_eq!(
            call_retry_window(&s, "nick").await.unwrap(),
            crate::bus::NO_RESPONDERS_RETRY_BUDGET
        );
        agent.fail_next_calls_with_no_responders(2);
        let reply = call(&s, "nick", &rpc::ToolScan {})
            .await
            .expect("node with active swap lock recovers from transient NoResponders");
        assert!(reply.managers.is_empty());
        drop(node_claim);
        assert_eq!(call_retry_window(&s, "nick").await.unwrap(), Duration::ZERO);

        // Online node gets the retry window and recovers cleanly from transient NoResponders.
        s.presence.test_heartbeat("nick", Utc::now()).await.unwrap();
        assert_eq!(
            call_retry_window(&s, "nick").await.unwrap(),
            crate::bus::NO_RESPONDERS_RETRY_BUDGET
        );
        agent.fail_next_calls_with_no_responders(2);
        let reply = call(&s, "nick", &rpc::ToolScan {})
            .await
            .expect("online node recovers from transient NoResponders");
        assert!(reply.managers.is_empty());
    }
}
