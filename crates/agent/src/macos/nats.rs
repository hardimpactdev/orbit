//! macOS NATS RPC responder (`orbit_proto::rpc::serve`) and JetStream order consumer.

use std::collections::BTreeMap;
use std::process::Command;
use std::sync::Arc;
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

use super::{config, host};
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
        let scanned = host::scan_tools(self.primary_user.as_deref()).unwrap_or_default();
        NodeState {
            apt_auto_upgrades_disabled: None,
            reboot_required: false,
            node: self.node.clone(),
            observed_at: Utc::now(),
            roles: BTreeMap::new(),
            tools: host::tools_for_node_state(&scanned),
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
            metrics: Some(host::node_metrics()),
        }
    }
}

/// Core NATS RPC handler for macOS nodes (`node.metrics`, `node.doctor`, `tool.scan`).
pub struct MacRpcHandler {
    ctx: Arc<MacContext>,
}

impl MacRpcHandler {
    pub fn new(ctx: Arc<MacContext>) -> Self {
        Self { ctx }
    }
}

impl rpc::Handler for MacRpcHandler {
    async fn node_metrics(
        &self,
        _: rpc::SampleNodeMetrics,
    ) -> Result<orbit_proto::metrics::NodeMetrics, String> {
        tokio::task::spawn_blocking(host::node_metrics)
            .await
            .map_err(|_| "rpc.failed: metrics task panicked".to_owned())
    }

    fn node_doctor(&self, _: rpc::NodeDoctor) -> Result<NodeState, String> {
        Ok(self.ctx.build_node_state())
    }

    fn tool_scan(&self, _: rpc::ToolScan) -> Result<ToolScanReply, String> {
        let scanned = host::scan_tools(self.ctx.primary_user.as_deref())
            .map_err(|err| format!("tool.scan_failed: {err}"))?;
        let by_manager = host::tools_for_node_state(&scanned);
        let mut managers = Vec::with_capacity(2);
        for name in ["brew", "brew-cask"] {
            let packages: Vec<Value> = by_manager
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
    manager: String,
    package: String,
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
        action::TOOL_INSTALL => match serde_json::from_value::<ToolOrderParams>(params.clone()) {
            Ok(p) => {
                match host::install_tool(ctx.primary_user.as_deref(), &p.manager, &p.package) {
                    Ok(_) => ActionResult::success(
                        run_id,
                        json!({"status": "installed", "manager": p.manager, "package": p.package}),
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
        action::TOOL_UPDATE => match serde_json::from_value::<ToolOrderParams>(params.clone()) {
            Ok(p) => {
                if !matches!(p.manager.as_str(), "brew" | "brew-cask") {
                    return ActionResult::failure(
                        run_id,
                        ActionError::coded(
                            "node.unsupported_platform",
                            format!("unsupported macOS tool manager: {}", p.manager),
                        ),
                    );
                }
                match host::upgrade_tools(
                    ctx.primary_user.as_deref(),
                    std::slice::from_ref(&p.package),
                ) {
                    Ok(_) => ActionResult::success(
                        run_id,
                        json!({"status": "installed", "manager": p.manager, "package": p.package}),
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
        action::TOOL_REMOVE => match serde_json::from_value::<ToolOrderParams>(params.clone()) {
            Ok(p) => match host::remove_tool(ctx.primary_user.as_deref(), &p.manager, &p.package) {
                Ok(_) => ActionResult::success(
                    run_id,
                    json!({"status": "removed", "manager": p.manager, "package": p.package}),
                ),
                Err(err) => {
                    ActionResult::failure(run_id, ActionError::coded("tool.manager_failed", err))
                }
            },
            Err(err) => ActionResult::failure(
                run_id,
                ActionError::coded("validation.failed", format!("invalid tool params: {err}")),
            ),
        },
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
