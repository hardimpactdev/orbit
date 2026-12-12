//! macOS NATS RPC responder (`orbit_proto::rpc::serve`) and JetStream order consumer.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_nats::jetstream;
use chrono::{DateTime, Utc};
use orbit_proto::jetstream::with_progress_ack;
use orbit_proto::rpc::{self, ManagerScan, ScanState, ToolScanReply};
use orbit_proto::seal::SealKey;
use orbit_proto::state::NodeState;
use orbit_proto::{ActionError, ActionResult, Order, action, tool_pins};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio::sync::Notify;
use uuid::Uuid;

use orbit_agent::conn_guest::{Guest as _, GuestInstances, IssueParams};
use orbit_agent::conn_relay::Relay;

use super::vmpal;
use super::wireguard::WireGuardManager;
use super::{config, host, metrics, sync::MacSync};
use crate::credentials;
use crate::journal::Journal;
use crate::orders::{
    ClaimBusy, JetStreamReceipts, OrderConsumer, OrderDelivery, OrderHandler, should_stop_self,
};

const LAUNCHD_LABEL: &str = "dev.hardimpact.orbit-agent";

pub struct MacContext {
    pub node: String,
    pub state_dir: String,
    pub primary_user: Option<String>,
    pub started_at: DateTime<Utc>,
    pub sync: Arc<MacSync>,
}

impl MacContext {
    pub fn build_node_state(&self) -> NodeState {
        let user = self.primary_user.as_deref();
        let scan = host::scan_all_tools(user, host::ScanMode::LocalOnly).unwrap_or_default();
        let mut tools: BTreeMap<String, BTreeMap<String, String>> = scan
            .observed_managers
            .into_iter()
            .map(|mgr| (mgr, BTreeMap::new()))
            .collect();
        for (mgr, pkgs) in host::tools_for_node_state(&scan.items) {
            tools.insert(mgr, pkgs);
        }
        let tool_names = host::tool_names_for_node_state(&scan.items);
        let (tool_updates, tool_updates_checked_at) = self.sync.cached_updates();
        NodeState {
            apt_auto_upgrades_disabled: None,
            fleet_root_ca_sha256: None,
            reboot_required: false,
            node: self.node.clone(),
            observed_at: Utc::now(),
            roles: BTreeMap::new(),
            tools,
            tool_names,
            tool_updates,
            tool_updates_checked_at,
            settings: String::new(),
            reserved: BTreeMap::new(),
            apt_repositories: BTreeMap::new(),
            role_settings: None,
            runtimes: None,
            pki: None,
            bridge_address: None,
            firewall: None,
            wireguard_peer: None,
            instance_power: BTreeMap::new(),
        }
    }
}

/// The Conn relay of a macOS node: its task clones are the guests.
pub(crate) type MacRelay = Relay<GuestInstances<vmpal::SystemGuest>>;

/// The relay for the clones of `ctx`'s node.
pub(crate) fn conn_relay(ctx: &MacContext) -> Result<MacRelay, reqwest::Error> {
    Relay::new(GuestInstances::new(conn_guest(ctx)), vmpal::GUEST_WORKSPACE)
}

/// The clones as the Conn relay reaches them: through the host's forwards and `vmpal exec` as the `primary_user`.
fn conn_guest(ctx: &MacContext) -> vmpal::SystemGuest {
    let primary_user = ctx.primary_user.clone();
    vmpal::guest(Path::new(&ctx.state_dir), move || {
        vmpal_run_as(primary_user.as_deref()).map_err(|e| e.message().to_owned())
    })
}

/// Core NATS RPC handler for macOS nodes (`node.doctor`, `tool.scan`, `task:turn`, `task.metrics`).
pub struct MacRpcHandler {
    ctx: Arc<MacContext>,
    relay: Arc<MacRelay>,
}

impl MacRpcHandler {
    pub(crate) fn new(ctx: Arc<MacContext>, relay: Arc<MacRelay>) -> Self {
        Self { ctx, relay }
    }
}

impl rpc::Handler for MacRpcHandler {
    fn node_doctor(&self, _: rpc::NodeDoctor) -> Result<NodeState, String> {
        Ok(self.ctx.build_node_state())
    }

    fn tool_scan(&self, _: rpc::ToolScan) -> Result<ToolScanReply, String> {
        let user = self.ctx.primary_user.as_deref();
        let brew = host::scan_brew_tools(user, host::ScanMode::LocalOnly)
            .map_err(|err| format!("tool.scan_failed: {err}"))?;
        let mas = host::scan_mas_tools(user, host::ScanMode::LocalOnly).unwrap_or(None);
        let composer = host::scan_composer_tools(user, host::ScanMode::LocalOnly).unwrap_or(None);
        let bun = host::scan_bun_tools(user, host::ScanMode::LocalOnly).unwrap_or(None);
        let vp = host::scan_vp_tools(user, host::ScanMode::LocalOnly).unwrap_or(None);
        let uv = host::scan_uv_tools(user, host::ScanMode::LocalOnly).unwrap_or(None);
        let cargo = host::scan_cargo_tools(user, host::ScanMode::LocalOnly).unwrap_or(None);
        let pnpm = host::scan_pnpm_tools(user, host::ScanMode::LocalOnly).unwrap_or(None);
        let npm = host::scan_npm_tools(user, host::ScanMode::LocalOnly).unwrap_or(None);
        let by_brew = host::tools_for_node_state(&brew);

        let mut managers = Vec::with_capacity(10);
        for name in ["brew", "brew-cask"] {
            let packages: Vec<Value> = by_brew
                .get(name)
                .into_iter()
                .flat_map(|pkgs| pkgs.iter())
                .map(|(pkg, ver)| json!({"name": pkg, "version": ver}))
                .collect();
            let mut facts = Map::new();
            facts.insert("scope".into(), json!("homebrew"));
            facts.insert("packages".into(), Value::Array(packages));
            managers.push(ManagerScan {
                manager: name.into(),
                scan_state: ScanState::Complete,
                facts,
            });
        }
        match mas {
            Some(items) => {
                let packages: Vec<Value> = items
                    .into_iter()
                    .map(|item| {
                        json!({
                            "name": item.package_key(),
                            "display_name": item.name,
                            "version": item.current,
                        })
                    })
                    .collect();
                let mut facts = Map::new();
                facts.insert("scope".into(), json!("appstore"));
                facts.insert("packages".into(), Value::Array(packages));
                managers.push(ManagerScan {
                    manager: "mas".into(),
                    scan_state: ScanState::Complete,
                    facts,
                });
            }
            None => {
                let mut facts = Map::new();
                facts.insert("scope".into(), Value::Null);
                facts.insert("packages".into(), Value::Array(Vec::new()));
                managers.push(ManagerScan {
                    manager: "mas".into(),
                    scan_state: ScanState::NotObserved,
                    facts,
                });
            }
        }
        for (name, scope, scanned) in [
            ("composer", "composer", composer),
            ("bun", "bun", bun),
            ("vp", "vp", vp),
            ("uv", "uv", uv),
            ("cargo", "cargo", cargo),
            ("pnpm", "pnpm", pnpm),
            ("npm", "npm", npm),
        ] {
            match scanned {
                Some(items) => {
                    let packages: Vec<Value> = items
                        .into_iter()
                        .map(|item| {
                            json!({
                                "name": item.package_key(),
                                "version": item.current,
                            })
                        })
                        .collect();
                    let mut facts = Map::new();
                    facts.insert("scope".into(), json!(scope));
                    facts.insert("packages".into(), Value::Array(packages));
                    managers.push(ManagerScan {
                        manager: name.into(),
                        scan_state: ScanState::Complete,
                        facts,
                    });
                }
                None => {
                    let mut facts = Map::new();
                    facts.insert("scope".into(), Value::Null);
                    facts.insert("packages".into(), Value::Array(Vec::new()));
                    managers.push(ManagerScan {
                        manager: name.into(),
                        scan_state: ScanState::NotObserved,
                        facts,
                    });
                }
            }
        }
        Ok(ToolScanReply { managers })
    }

    async fn task_turn(&self, call: rpc::TaskTurn) -> Result<rpc::TaskTurnReply, String> {
        self.relay.task_turn(call).await
    }

    async fn task_metrics(&self, call: rpc::TaskMetrics) -> Result<rpc::TaskMetricsReply, String> {
        self.relay.task_metrics(call).await
    }

    fn process_logs(&self, _: rpc::ProcessLogs) -> Result<rpc::ProcessLogsReply, String> {
        Err("node.unsupported_platform: process.logs is not supported on macos".into())
    }

    fn schedule_logs(&self, _: rpc::ScheduleLogs) -> Result<rpc::ScheduleLogsReply, String> {
        Err("node.unsupported_platform: schedule.logs is not supported on macos".into())
    }

    fn database_tables(&self, _: rpc::DatabaseTables) -> Result<rpc::TableNames, String> {
        Err("node.unsupported_platform: database.tables is not supported on macos".into())
    }

    fn database_schema(&self, _: rpc::DatabaseSchema) -> Result<rpc::SchemaTables, String> {
        Err("node.unsupported_platform: database.schema is not supported on macos".into())
    }

    fn database_query(&self, _: rpc::DatabaseQuery) -> Result<rpc::QueryRows, String> {
        Err("node.unsupported_platform: database.query is not supported on macos".into())
    }
}

#[derive(Deserialize)]
struct ToolOrderParams {
    #[serde(default)]
    id: Option<i64>,
    manager: String,
    package: String,
    /// An exact version to install, for a manager that pins ([`tool_pins::macos_pins_exact_version`]).
    #[serde(default)]
    desired_version: Option<String>,
    /// Whether Orbit installed or adopted the package. An older Gateway leaves it out for the Tools it owns.
    #[serde(default = "owned_when_unset")]
    package_owned: bool,
}

fn owned_when_unset() -> bool {
    true
}

#[derive(Deserialize)]
struct ConvergeParams {
    #[serde(default)]
    tools: Vec<ToolOrderParams>,
}

/// One package manager write at a time: Homebrew and the registry managers hold their own locks, and a concurrent write
/// would fail on them. Other orders, such as `ping` and `node.remove`, run beside a long write.
static TOOL_WRITES: Mutex<()> = Mutex::new(());

fn tool_writes() -> std::sync::MutexGuard<'static, ()> {
    TOOL_WRITES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn supported_macos_manager(manager: &str) -> bool {
    matches!(
        manager,
        "brew" | "brew-cask" | "mas" | "composer" | "bun" | "vp" | "uv" | "cargo" | "pnpm" | "npm"
    )
}

fn unsupported_manager(manager: &str) -> ActionError {
    ActionError::coded(
        "node.unsupported_platform",
        format!("unsupported macOS tool manager: {manager}"),
    )
}

/// The pinned version of a write, checked before anything runs.
fn checked_pin(p: &ToolOrderParams) -> Result<Option<&str>, ActionError> {
    let Some(version) = p.desired_version.as_deref() else {
        return Ok(None);
    };
    if !tool_pins::macos_pins_exact_version(&p.manager) {
        return Err(ActionError::coded(
            "validation.failed",
            format!(
                "{} does not install an exact version on macOS; desired_version {version} is refused",
                p.manager
            ),
        ));
    }
    if !tool_pins::valid_exact_version(version) {
        return Err(ActionError::coded(
            "validation.failed",
            format!("desired_version {version} is not an exact version"),
        ));
    }
    Ok(Some(version))
}

/// The outcome of a write from the versions before and after it. A pinned write must leave exactly the pin.
fn write_outcome(
    package: &str,
    pin: Option<&str>,
    before: Option<&str>,
    after: Option<&str>,
) -> Result<&'static str, ActionError> {
    if let Some(pin) = pin
        && after != Some(pin)
    {
        return Err(ActionError::coded(
            "tool.installed_version_mismatch",
            format!(
                "{package} is {} after the write, not the pinned {pin}",
                after.unwrap_or("not installed")
            ),
        ));
    }
    Ok(if before.is_some() && before == after {
        "unchanged"
    } else {
        "applied"
    })
}

fn apply_tool_write(
    primary_user: Option<&str>,
    p: &ToolOrderParams,
    update: bool,
) -> Result<Value, ActionError> {
    if !supported_macos_manager(&p.manager) {
        return Err(unsupported_manager(&p.manager));
    }
    let pin = checked_pin(p)?;
    let _writes = tool_writes();
    let before = host::installed_tool_version(primary_user, &p.manager, &p.package);
    let res = match pin {
        // Already at the pin: nothing to write.
        Some(version) if before.as_deref() == Some(version) => Ok(String::new()),
        Some(version) => host::install_tool_version(primary_user, &p.manager, &p.package, version),
        None if update || before.is_some() => {
            host::upgrade_tool(primary_user, &p.manager, &p.package)
        }
        None => host::install_tool(primary_user, &p.manager, &p.package),
    };
    res.map_err(|err| ActionError::coded("tool.manager_failed", err))?;
    let after = host::installed_tool_version(primary_user, &p.manager, &p.package);
    let outcome = write_outcome(&p.package, pin, before.as_deref(), after.as_deref())?;
    let mut out = json!({
        "status": "installed",
        "outcome": outcome,
        "manager": p.manager,
        "package": p.package,
        "installed_version": after,
    });
    if let Some(id) = p.id {
        out["id"] = json!(id);
    }
    Ok(out)
}

/// Removes a Tool. A package Orbit does not own (`package_owned: false`) is only released: the user's software stays.
fn remove_tool(primary_user: Option<&str>, p: &ToolOrderParams) -> Result<Value, ActionError> {
    if !supported_macos_manager(&p.manager) {
        return Err(unsupported_manager(&p.manager));
    }
    if !p.package_owned {
        return Ok(json!({
            "status": "removed",
            "outcome": "record_only",
            "package_removed": false,
            "manager": p.manager,
            "package": p.package,
        }));
    }
    let _writes = tool_writes();
    host::remove_tool(primary_user, &p.manager, &p.package)
        .map_err(|err| ActionError::coded("tool.manager_failed", err))?;
    Ok(json!({
        "status": "removed",
        "package_removed": true,
        "manager": p.manager,
        "package": p.package,
    }))
}

pub fn macos_tool_managers(primary_user: Option<&str>) -> Value {
    let brew = host::find_program_for_user(primary_user, "brew");
    let entries: [(&str, Option<String>); 10] = [
        ("brew", brew.clone()),
        ("brew-cask", brew),
        ("mas", host::find_program_for_user(primary_user, "mas")),
        (
            "composer",
            host::find_program_for_user(primary_user, "composer"),
        ),
        ("bun", host::find_program_for_user(primary_user, "bun")),
        ("vp", host::find_program_for_user(primary_user, "vp")),
        ("uv", host::find_program_for_user(primary_user, "uv")),
        ("cargo", host::find_program_for_user(primary_user, "cargo")),
        ("pnpm", host::find_program_for_user(primary_user, "pnpm")),
        ("npm", host::find_program_for_user(primary_user, "npm")),
    ];
    let managers: Vec<Value> = entries
        .into_iter()
        .map(|(manager, scope)| {
            json!({
                "manager": manager,
                "state": if scope.is_some() { "active" } else { "uninstalled" },
                "scope": scope,
                "writes": true,
            })
        })
        .collect();
    json!({ "managers": managers })
}

/// Dispatches one opened JetStream order on macOS. `instance.task_export` needs the node's out-bucket and is refused
/// here; the order consumer runs it through [`dispatch_order_with`].
#[cfg(test)]
pub fn dispatch_order(ctx: &MacContext, kind: &str, params: &Value) -> ActionResult {
    dispatch_order_with(ctx, kind, params, None)
}

/// [`dispatch_order`] with the sink `instance.task_export` uploads its verified bundle to.
fn dispatch_order_with(
    ctx: &MacContext,
    kind: &str,
    params: &Value,
    sink: Option<&dyn vmpal::BundleSink>,
) -> ActionResult {
    let run_id = Uuid::new_v4();
    match kind {
        action::PING => ActionResult::success(
            run_id,
            json!({
                "hostname": host::local_hostname(),
                "uptime_secs": host::system_uptime_secs(),
                "agent_uptime_secs": (Utc::now() - ctx.started_at).num_seconds(),
                "platform": "macos",
            }),
        ),
        action::TOOL_MANAGER_LIST => {
            ActionResult::success(run_id, macos_tool_managers(ctx.primary_user.as_deref()))
        }
        action::TOOL_INSTALL => match serde_json::from_value::<ToolOrderParams>(params.clone()) {
            Ok(p) => match apply_tool_write(ctx.primary_user.as_deref(), &p, false) {
                Ok(out) => ActionResult::success(run_id, out),
                Err(err) => ActionResult::failure(run_id, err),
            },
            Err(err) => ActionResult::failure(
                run_id,
                ActionError::coded("validation.failed", format!("invalid tool params: {err}")),
            ),
        },
        action::TOOL_UPDATE => match serde_json::from_value::<ToolOrderParams>(params.clone()) {
            Ok(p) => match apply_tool_write(ctx.primary_user.as_deref(), &p, true) {
                Ok(out) => ActionResult::success(run_id, out),
                Err(err) => ActionResult::failure(run_id, err),
            },
            Err(err) => ActionResult::failure(
                run_id,
                ActionError::coded("validation.failed", format!("invalid tool params: {err}")),
            ),
        },
        action::TOOL_REMOVE => match serde_json::from_value::<ToolOrderParams>(params.clone()) {
            Ok(p) => match remove_tool(ctx.primary_user.as_deref(), &p) {
                Ok(out) => ActionResult::success(run_id, out),
                Err(err) => ActionResult::failure(run_id, err),
            },
            Err(err) => ActionResult::failure(
                run_id,
                ActionError::coded("validation.failed", format!("invalid tool params: {err}")),
            ),
        },
        action::TOOL_CONVERGE => match serde_json::from_value::<ConvergeParams>(params.clone()) {
            Ok(p) => {
                let mut results = Vec::with_capacity(p.tools.len());
                for tool in &p.tools {
                    match apply_tool_write(ctx.primary_user.as_deref(), tool, false) {
                        Ok(out) => results.push(out),
                        Err(err) => {
                            let mut failed = json!({
                                "status": "failed",
                                "manager": tool.manager,
                                "package": tool.package,
                                "error_code": err.code(),
                                "error": err.message(),
                            });
                            if let Some(id) = tool.id {
                                failed["id"] = json!(id);
                            }
                            results.push(failed);
                        }
                    }
                }
                ActionResult::success(run_id, json!({"repositories": [], "tools": results}))
            }
            Err(err) => ActionResult::failure(
                run_id,
                ActionError::coded(
                    "validation.failed",
                    format!("invalid tool.converge params: {err}"),
                ),
            ),
        },
        action::METRICS_EXPORTER_CONVERGE | action::METRICS_EXPORTER_REMOVE => {
            let result = if kind == action::METRICS_EXPORTER_CONVERGE {
                metrics::converge(ctx, params)
            } else {
                metrics::remove(params)
            };
            match result {
                Ok(data) => ActionResult::success(run_id, data),
                Err(err) => ActionResult::failure(run_id, err),
            }
        }
        action::NODE_REMOVE => ActionResult::success(
            run_id,
            json!({
                "launchd": host::is_root(),
                "label": LAUNCHD_LABEL,
                "stopping": true,
            }),
        ),
        action::INSTANCE_CREATE => vmpal_result(run_id, ctx, params, vmpal::create),
        action::INSTANCE_DESTROY => vmpal_result(run_id, ctx, params, vmpal::destroy),
        action::CONN_SESSION_ISSUE => match conn_session_issue(ctx, params) {
            Ok(output) => ActionResult::success(run_id, output),
            Err(err) => ActionResult::failure(run_id, ActionError::from(err)),
        },
        action::INSTANCE_TASK_VERIFY => vmpal_result(run_id, ctx, params, |uid, _, params| {
            vmpal::task_verify(uid, params)
        }),
        action::INSTANCE_CHECK => vmpal_result(run_id, ctx, params, |uid, _, params| {
            vmpal::check(uid, params)
        }),
        action::INSTANCE_TASK_MERGE_BASE => {
            vmpal_result(run_id, ctx, params, |uid, state_dir, params| {
                vmpal::task_merge_base(uid, state_dir, params)
            })
        }
        action::INSTANCE_TASK_EXPORT => match sink {
            Some(sink) => vmpal_result(run_id, ctx, params, |uid, _, params| {
                vmpal::task_export(uid, sink, params)
            }),
            None => ActionResult::failure(
                run_id,
                ActionError::coded(
                    "tasks.bundle_failed",
                    "Could not transfer the reviewed branch from its node.",
                ),
            ),
        },
        other => ActionResult::failure(
            run_id,
            ActionError::coded(
                "node.unsupported_platform",
                format!("action {other} is not supported on macos"),
            ),
        ),
    }
}

/// The uid VMPal commands run as: the `primary_user` under the root daemon, none in a developer's own run.
fn vmpal_run_as(primary_user: Option<&str>) -> Result<Option<u32>, ActionError> {
    if !host::is_root() {
        return Ok(None);
    }
    host::primary_account(primary_user)
        .map(|user| Some(user.uid))
        .map_err(|err| ActionError::from_parts(err, None, Some("host".into())))
}

/// `conn.session_issue`: a session of the clone's Conn Server, sealed to the key the order names.
fn conn_session_issue(ctx: &MacContext, params: &Value) -> Result<Value, String> {
    let p: IssueParams =
        serde_json::from_value(params.clone()).map_err(|e| format!("invalid params: {e}"))?;
    p.check()?;
    let guest = conn_guest(ctx);
    orbit_agent::conn_guest::session_issue(&|args| guest.cli(p.instance_id, args), &p)
}

/// Runs a VMPal lifecycle order as the `primary_user` and turns its outcome into the order's result.
fn vmpal_result(
    run_id: Uuid,
    ctx: &MacContext,
    params: &Value,
    run: impl FnOnce(Option<u32>, &Path, &Value) -> Result<Value, ActionError>,
) -> ActionResult {
    let state_dir = Path::new(&ctx.state_dir);
    match vmpal_run_as(ctx.primary_user.as_deref()).and_then(|uid| run(uid, state_dir, params)) {
        Ok(output) => ActionResult::success(run_id, output),
        Err(err) => ActionResult::failure(run_id, err),
    }
}

/// The orders this agent runs now, by id. It outlives one consumer pull, so a redelivery after a pull restart never
/// runs an order a second time while the first run goes on.
#[derive(Clone, Default)]
pub struct InFlight(Arc<Mutex<HashSet<String>>>);

impl InFlight {
    fn claim(&self, order: &str) -> Option<Claim> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(order.to_owned())
            .then(|| Claim(self.clone(), order.to_owned()))
    }
}

/// An order this agent runs. Dropping it releases the id.
struct Claim(InFlight, String);

impl Drop for Claim {
    fn drop(&mut self) {
        (self.0)
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.1);
    }
}

/// The results journal folder in the agent's state folder.
fn journal_dir(state_dir: &str) -> PathBuf {
    Path::new(state_dir).join("journal")
}

/// Returns true when `kind` mutates installed macOS tools and must serialize with local IPC updates.
fn is_tool_mutation(kind: &str) -> bool {
    matches!(
        kind,
        action::TOOL_INSTALL | action::TOOL_UPDATE | action::TOOL_REMOVE | action::TOOL_CONVERGE
    )
}

/// Platform hooks for macOS orders on the shared [`OrderConsumer`].
struct MacOrderHandler {
    client: async_nats::Client,
    prefix: String,
    ctx: Arc<MacContext>,
    changed: Arc<Notify>,
    shutdown: Arc<Notify>,
    in_flight: InFlight,
}

impl OrderHandler for MacOrderHandler {
    type Claim = Claim;
    type After = ();

    fn claim(&self, order_id: &str) -> Result<Self::Claim, ClaimBusy> {
        self.in_flight.claim(order_id).ok_or(ClaimBusy::Running)
    }

    async fn execute<D: OrderDelivery>(
        &self,
        delivery: &D,
        _claim: &Self::Claim,
        _resuming: bool,
        request: orbit_proto::ActionRequest,
        ack_wait: Duration,
    ) -> (ActionResult, Option<Self::After>) {
        let ctx = Arc::clone(&self.ctx);
        let sink = vmpal::JetStreamSink {
            client: self.client.clone(),
            runtime: tokio::runtime::Handle::current(),
            prefix: self.prefix.clone(),
            node: ctx.node.clone(),
        };
        with_progress_ack(delivery, ack_wait, async move {
            let mutation_lock = ctx.sync.mutation_lock();
            let _guard = if is_tool_mutation(&request.kind) {
                Some(mutation_lock.lock().await)
            } else {
                None
            };
            let kind = request.kind;
            let params = request.params;
            let result = tokio::task::spawn_blocking(move || {
                dispatch_order_with(&ctx, &kind, &params, Some(&sink))
            })
            .await
            .unwrap_or_else(|_| ActionResult::failure(Uuid::nil(), "order task panicked"));
            (result, None)
        })
        .await
    }

    async fn on_settled(
        &self,
        order: &Order,
        result: &ActionResult,
        fresh: bool,
        _acked: bool,
        _after: Option<Self::After>,
    ) {
        if fresh {
            if is_tool_mutation(&order.kind) {
                let sync = Arc::clone(&self.ctx.sync);
                let primary_user = self.ctx.primary_user.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    sync.refresh_observed_blocking(
                        primary_user.as_deref(),
                        host::ScanMode::WithOutdated,
                    )
                })
                .await;
            }
            self.changed.notify_one();
        }
        // Also on a journal answer: an earlier delivery may have run `node.remove` and lost its receipt.
        if should_stop_self(&order.kind, result) {
            let _ = self.client.flush().await;
            cleanup_and_stop(&self.ctx.state_dir);
            self.shutdown.notify_one();
        }
    }
}

/// Pulls orders for this macOS node from JetStream on demand and replies with durable receipts.
/// Shares admission, journaling, receipt publishing, and settlement with the Linux agent via
/// [`OrderConsumer`].
pub async fn run_orders(
    client: async_nats::Client,
    prefix: String,
    seal: Arc<SealKey>,
    ctx: Arc<MacContext>,
    changed: Arc<Notify>,
    shutdown: Arc<Notify>,
    in_flight: InFlight,
) -> anyhow::Result<()> {
    let js = jetstream::new(client.clone());
    let journal = Journal::open(&journal_dir(&ctx.state_dir))?;
    match journal.prune() {
        Ok(0) => {}
        Ok(n) => tracing::info!(results = n, "pruned old journal results"),
        Err(err) => tracing::warn!(%err, "journal prune failed"),
    }
    let consumer = Arc::new(OrderConsumer {
        node: ctx.node.clone(),
        journal,
        seal,
        receipts: JetStreamReceipts::new(js.clone(), prefix.clone(), ctx.node.clone()),
        handler: MacOrderHandler {
            client,
            prefix: prefix.clone(),
            ctx,
            changed,
            shutdown,
            in_flight,
        },
    });
    consumer.run(&js, &prefix).await
}

/// Leaves the node after `node.remove` answered: stops the Orbit-managed node exporter and the active WireGuard
/// tunnel, removes the agent's keys, config and journal, and boots out its LaunchDaemon.
fn cleanup_and_stop(state_dir: &str) {
    if let Err(err) = metrics::teardown() {
        tracing::warn!(%err, "could not remove the node exporter job");
    }
    if let Err(err) = WireGuardManager::new(state_dir).disconnect() {
        tracing::warn!(%err, "could not disconnect the active WireGuard tunnel");
    }
    let _ = std::fs::remove_file(config::nats_key_path(state_dir));
    let _ = std::fs::remove_file(credentials::seal_key_path(state_dir));
    let _ = std::fs::remove_file(config::config_path(state_dir));
    let _ = std::fs::remove_file(config::managed_cache_path(state_dir));
    let _ = std::fs::remove_dir_all(journal_dir(state_dir));
    if host::is_root() {
        let _ = Command::new("launchctl")
            .args(["bootout", &format!("system/{LAUNCHD_LABEL}")])
            .status();
    }
}

#[cfg(test)]
mod tests {
    use orbit_proto::jetstream::receipt_headers;

    use crate::journal::answer;

    use super::*;

    fn ctx() -> MacContext {
        let state_dir = std::env::temp_dir().display().to_string();
        MacContext {
            node: "mac".into(),
            sync: Arc::new(MacSync::new(&state_dir)),
            state_dir,
            primary_user: None,
            started_at: Utc::now(),
        }
    }

    fn params(value: Value) -> ToolOrderParams {
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn package_ownership_defaults_to_owned_for_older_gateways() {
        let p = params(json!({"manager": "brew", "package": "jq"}));
        assert!(p.package_owned);
        assert_eq!(p.desired_version, None);
        let p = params(
            json!({"manager": "npm", "package": "x", "package_owned": false,
                              "desired_version": "1.2.3"}),
        );
        assert!(!p.package_owned);
        assert_eq!(p.desired_version.as_deref(), Some("1.2.3"));
    }

    /// Relinquishing a package Orbit does not own only releases the Tool; the manager never runs.
    #[test]
    fn removing_an_unowned_tool_keeps_the_users_package() {
        let result = dispatch_order(
            &ctx(),
            action::TOOL_REMOVE,
            &json!({"manager": "brew-cask", "package": "orbit-test-user-app",
                    "package_owned": false}),
        );
        assert!(result.ok, "{result:?}");
        assert_eq!(result.output["outcome"], "record_only");
        assert_eq!(result.output["package_removed"], false);
        assert_eq!(result.output["package"], "orbit-test-user-app");

        let unsupported = dispatch_order(
            &ctx(),
            action::TOOL_REMOVE,
            &json!({"manager": "apt", "package": "jq", "package_owned": false}),
        );
        assert_eq!(
            unsupported.error_code.as_deref(),
            Some("node.unsupported_platform")
        );
    }

    /// A pin is refused before anything runs unless the manager installs exact versions and the pin is exact.
    #[test]
    fn pins_are_checked_before_the_manager_runs() {
        let refused = |value| {
            apply_tool_write(None, &params(value), false)
                .unwrap_err()
                .code()
                .to_owned()
        };
        assert_eq!(
            refused(json!({"manager": "brew", "package": "jq", "desired_version": "1.7"})),
            "validation.failed"
        );
        assert_eq!(
            refused(json!({"manager": "npm", "package": "x", "desired_version": "^1.2"})),
            "validation.failed"
        );
        let pinned = params(json!({"manager": "pnpm", "package": "x", "desired_version": "2.0.1"}));
        assert_eq!(checked_pin(&pinned).unwrap(), Some("2.0.1"));
        let unpinned = params(json!({"manager": "brew", "package": "jq"}));
        assert_eq!(checked_pin(&unpinned).unwrap(), None);
    }

    #[test]
    fn a_pinned_write_must_leave_exactly_the_pin() {
        assert_eq!(
            write_outcome("x", Some("1.2.3"), None, Some("1.2.3")).unwrap(),
            "applied"
        );
        assert_eq!(
            write_outcome("x", Some("1.2.3"), Some("1.2.3"), Some("1.2.3")).unwrap(),
            "unchanged"
        );
        let mismatch = write_outcome("x", Some("1.2.3"), Some("1.0.0"), Some("1.3.0")).unwrap_err();
        assert_eq!(mismatch.code(), "tool.installed_version_mismatch");
        assert_eq!(
            write_outcome("x", Some("1.2.3"), None, None)
                .unwrap_err()
                .code(),
            "tool.installed_version_mismatch"
        );
        assert_eq!(
            write_outcome("x", None, Some("1"), Some("2")).unwrap(),
            "applied"
        );
    }

    /// The first answer to an order carries its id as `Nats-Msg-Id`. A resent order is answered from the journal
    /// without one, so JetStream's duplicate window never drops it, and the action does not run again.
    #[tokio::test]
    async fn a_resent_order_is_answered_from_the_journal_without_a_message_id() {
        let dir = tempfile::tempdir().unwrap();
        let journal = Journal::open(dir.path()).unwrap();
        let key = SealKey::generate();
        let order = Order::sealed(
            "op-1.tool.remove.0".into(),
            action::TOOL_REMOVE.into(),
            "mac",
            &json!({"manager": "brew-cask", "package": "orbit-test-user-app", "package_owned": false}),
            Utc::now() + chrono::TimeDelta::minutes(1),
            &key.public(),
        )
        .unwrap();
        let runs = std::sync::atomic::AtomicUsize::new(0);
        let context = ctx();
        let run = |request: orbit_proto::ActionRequest| {
            runs.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let result = dispatch_order(&context, &request.kind, &request.params);
            async move { (result, None::<()>) }
        };

        let recall = journal.recall(&order.id, &order.kind).unwrap();
        let first = answer(&journal, "mac", &key, &order, recall, run)
            .await
            .unwrap();
        assert!(first.fresh && first.result.ok);
        let headers = receipt_headers(&order.id, first.fresh).unwrap();
        assert_eq!(
            headers.get("Nats-Msg-Id").map(|value| value.as_str()),
            Some(order.id.as_str())
        );

        let recall = journal.recall(&order.id, &order.kind).unwrap();
        let resent = answer(&journal, "mac", &key, &order, recall, run)
            .await
            .unwrap();
        assert!(!resent.fresh);
        assert_eq!(resent.result, first.result);
        assert!(receipt_headers(&order.id, resent.fresh).is_none());
        assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn an_order_is_claimed_once_until_it_ends() {
        let in_flight = InFlight::default();
        let claim = in_flight.claim("op.0").unwrap();
        assert!(in_flight.claim("op.0").is_none());
        assert!(in_flight.claim("op.1").is_some());
        drop(claim);
        assert!(in_flight.claim("op.0").is_some());
    }
}
