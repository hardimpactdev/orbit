//! macOS NATS RPC responder (`orbit_proto::rpc::serve`) and JetStream order consumer.

use std::collections::BTreeMap;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use async_nats::jetstream::{self, AckKind};
use chrono::{DateTime, Utc};
use futures::StreamExt as _;
use orbit_proto::rpc::{self, ManagerScan, ScanState, ToolScanReply};
use orbit_proto::seal::SealKey;
use orbit_proto::state::NodeState;
use orbit_proto::{ActionError, ActionResult, Order, Receipt, action, stream, subject};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio::sync::Notify;
use uuid::Uuid;

use super::{config, host, metrics};
use crate::credentials;

const LAUNCHD_LABEL: &str = "dev.hardimpact.orbit-agent";
const CONSUMER_WAIT: Duration = Duration::from_secs(2);

pub struct MacContext {
    pub node: String,
    pub state_dir: String,
    pub primary_user: Option<String>,
    pub started_at: DateTime<Utc>,
}

impl MacContext {
    pub fn build_node_state(&self) -> NodeState {
        let user = self.primary_user.as_deref();
        let mut items = Vec::new();
        let mut tools: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
        if let Ok(brew_items) = host::scan_brew_tools(user) {
            tools.insert("brew".into(), BTreeMap::new());
            tools.insert("brew-cask".into(), BTreeMap::new());
            items.extend(brew_items);
        }
        let optional_scans = [
            ("mas", host::scan_mas_tools(user)),
            ("composer", host::scan_composer_tools(user)),
            ("bun", host::scan_bun_tools(user)),
            ("vp", host::scan_vp_tools(user, false)),
            ("uv", host::scan_uv_tools(user, false)),
            ("cargo", host::scan_cargo_tools(user, false)),
            ("pnpm", host::scan_pnpm_tools(user, false)),
            ("npm", host::scan_npm_tools(user, false)),
        ];
        for (mgr, scanned) in optional_scans {
            if let Ok(Some(found)) = scanned {
                tools.insert(mgr.into(), BTreeMap::new());
                items.extend(found);
            }
        }
        for (mgr, pkgs) in host::tools_for_node_state(&items) {
            tools.insert(mgr, pkgs);
        }
        let tool_names = host::tool_names_for_node_state(&items);
        NodeState {
            apt_auto_upgrades_disabled: None,
            fleet_root_ca_sha256: None,
            reboot_required: false,
            node: self.node.clone(),
            observed_at: Utc::now(),
            roles: BTreeMap::new(),
            tools,
            tool_names,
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

/// Core NATS RPC handler for macOS nodes (`node.doctor`, `tool.scan`).
pub struct MacRpcHandler {
    ctx: Arc<MacContext>,
}

impl MacRpcHandler {
    pub fn new(ctx: Arc<MacContext>) -> Self {
        Self { ctx }
    }
}

impl rpc::Handler for MacRpcHandler {
    fn node_doctor(&self, _: rpc::NodeDoctor) -> Result<NodeState, String> {
        Ok(self.ctx.build_node_state())
    }

    fn tool_scan(&self, _: rpc::ToolScan) -> Result<ToolScanReply, String> {
        let user = self.ctx.primary_user.as_deref();
        let brew = host::scan_brew_tools(user).map_err(|err| format!("tool.scan_failed: {err}"))?;
        let mas = host::scan_mas_tools(user).unwrap_or(None);
        let composer = host::scan_composer_tools(user).unwrap_or(None);
        let bun = host::scan_bun_tools(user).unwrap_or(None);
        let vp = host::scan_vp_tools(user, false).unwrap_or(None);
        let uv = host::scan_uv_tools(user, false).unwrap_or(None);
        let cargo = host::scan_cargo_tools(user, false).unwrap_or(None);
        let pnpm = host::scan_pnpm_tools(user, false).unwrap_or(None);
        let npm = host::scan_npm_tools(user, false).unwrap_or(None);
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
}

#[derive(Deserialize)]
struct ConvergeParams {
    #[serde(default)]
    tools: Vec<ToolOrderParams>,
}

fn supported_macos_manager(manager: &str) -> bool {
    matches!(
        manager,
        "brew" | "brew-cask" | "mas" | "composer" | "bun" | "vp" | "uv" | "cargo" | "pnpm" | "npm"
    )
}

fn apply_tool_write(
    primary_user: Option<&str>,
    p: &ToolOrderParams,
    update: bool,
) -> Result<Value, ActionError> {
    if !supported_macos_manager(&p.manager) {
        return Err(ActionError::coded(
            "node.unsupported_platform",
            format!("unsupported macOS tool manager: {}", p.manager),
        ));
    }
    let before = host::installed_tool_version(primary_user, &p.manager, &p.package);
    let res = if update || before.is_some() {
        host::upgrade_tool(primary_user, &p.manager, &p.package)
    } else {
        host::install_tool(primary_user, &p.manager, &p.package)
    };
    res.map_err(|err| ActionError::coded("tool.manager_failed", err))?;
    let after = host::installed_tool_version(primary_user, &p.manager, &p.package);
    let outcome = if before.is_some() && before == after {
        "unchanged"
    } else {
        "applied"
    };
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

/// Dispatches one opened JetStream order on macOS.
pub fn dispatch_order(ctx: &MacContext, kind: &str, params: &Value) -> ActionResult {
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
            Ok(p) => {
                if !supported_macos_manager(&p.manager) {
                    return ActionResult::failure(
                        run_id,
                        ActionError::coded(
                            "node.unsupported_platform",
                            format!("unsupported macOS tool manager: {}", p.manager),
                        ),
                    );
                }
                match host::remove_tool(ctx.primary_user.as_deref(), &p.manager, &p.package) {
                    Ok(_) => ActionResult::success(
                        run_id,
                        json!({"status": "removed", "manager": p.manager, "package": p.package}),
                    ),
                    Err(err) => ActionResult::failure(
                        run_id,
                        ActionError::coded("tool.manager_failed", err),
                    ),
                }
            }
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
        other => ActionResult::failure(
            run_id,
            ActionError::coded(
                "node.unsupported_platform",
                format!("action {other} is not supported on macos"),
            ),
        ),
    }
}

/// Pulls orders for this macOS node from JetStream and replies with durable receipts.
pub async fn run_orders(
    client: async_nats::Client,
    prefix: String,
    seal: Arc<SealKey>,
    ctx: Arc<MacContext>,
    changed: Arc<Notify>,
    tools_generation: Arc<AtomicU64>,
    shutdown: Arc<Notify>,
) -> anyhow::Result<()> {
    let js = jetstream::new(client.clone());
    let consumer_name = stream::node_consumer(&ctx.node);
    let orders_stream = stream::orders(&prefix);
    let mut waited = false;
    let consumer: jetstream::consumer::PullConsumer = loop {
        match js
            .get_consumer_from_stream(&consumer_name, &orders_stream)
            .await
        {
            Ok(c) => break c,
            Err(err) => {
                if !waited {
                    tracing::info!(%err, consumer = %consumer_name, "waiting for Gateway order consumer");
                    waited = true;
                }
                tokio::time::sleep(CONSUMER_WAIT).await;
            }
        }
    };
    let mut messages = consumer
        .stream()
        .max_messages_per_batch(1)
        .messages()
        .await?;
    while let Some(next) = messages.next().await {
        let message = next.map_err(|e| anyhow::anyhow!("pull macos orders: {e}"))?;
        let order: Order = match serde_json::from_slice(&message.payload) {
            Ok(order) => order,
            Err(err) => {
                tracing::warn!(%err, "unreadable order dropped");
                let _ = message.ack_with(AckKind::Term).await;
                continue;
            }
        };
        if !orbit_proto::is_order_id(&order.id) {
            let _ = message.ack_with(AckKind::Term).await;
            continue;
        }
        let result = if Utc::now() > order.expires_at {
            ActionResult::failure(Uuid::nil(), "order expired before the node ran it")
        } else {
            match order.open(&ctx.node, &seal) {
                Ok(params) => {
                    let ctx_run = Arc::clone(&ctx);
                    let kind = order.kind.clone();
                    tokio::task::spawn_blocking(move || dispatch_order(&ctx_run, &kind, &params))
                        .await
                        .unwrap_or_else(|_| {
                            ActionResult::failure(Uuid::nil(), "order task panicked")
                        })
                }
                Err(err) => ActionResult::failure(
                    Uuid::nil(),
                    format!("{err}: the order's params do not open with this node's seal key"),
                ),
            }
        };
        let is_remove = order.kind == action::NODE_REMOVE && result.ok;
        let receipt = Receipt {
            order: order.id.clone(),
            result,
        };
        if !publish_receipt(&js, &prefix, &ctx.node, &receipt).await {
            tracing::warn!(id = %order.id, "receipt publish failed; leaving order unacked");
            continue;
        }
        let _ = message.double_ack().await;
        if matches!(
            order.kind.as_str(),
            action::TOOL_INSTALL
                | action::TOOL_UPDATE
                | action::TOOL_REMOVE
                | action::TOOL_CONVERGE
        ) {
            tools_generation.fetch_add(1, Ordering::Relaxed);
        }
        changed.notify_one();
        if is_remove {
            let _ = client.flush().await;
            cleanup_and_stop(&ctx.state_dir);
            shutdown.notify_one();
            break;
        }
    }
    Ok(())
}

async fn publish_receipt(
    js: &jetstream::Context,
    prefix: &str,
    node: &str,
    receipt: &Receipt,
) -> bool {
    let Ok(body) = serde_json::to_vec(receipt) else {
        return false;
    };
    let subject = subject::receipts(prefix, node);
    let mut headers = async_nats::HeaderMap::new();
    headers.insert("Nats-Msg-Id", receipt.order.as_str());
    match js.publish_with_headers(subject, headers, body.into()).await {
        Ok(ack) => ack.await.is_ok(),
        Err(_) => false,
    }
}

fn cleanup_and_stop(state_dir: &str) {
    let _ = std::fs::remove_file(config::nats_key_path(state_dir));
    let _ = std::fs::remove_file(credentials::seal_key_path(state_dir));
    let _ = std::fs::remove_file(std::path::Path::new(state_dir).join("config.json"));
    if host::is_root() {
        let _ = Command::new("launchctl")
            .args(["bootout", &format!("system/{LAUNCHD_LABEL}")])
            .status();
    }
}
