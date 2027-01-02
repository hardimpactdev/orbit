//! The Mac's answers to the Hub's calls, whatever brings them: Core NATS ([`orbit_proto::rpc::serve`]) or the message bus
//! ([`orbit_agent::hub_calls`]).

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use orbit_agent::conn_guest::GuestInstances;
use orbit_agent::conn_guest::host::{ConnServerCli, HostSystem, LiveHost};
use orbit_agent::conn_relay::{Access, Relay, Session};
use orbit_agent::hub_calls::{Log, Logs};
use orbit_agent::package_evidence;
use orbit_proto::action;
use orbit_proto::rpc::{self, ManagerScan, ScanState, ToolScanReply};
use orbit_proto::state::NodeState;
use serde_json::{Map, Value, json};
use tokio_util::bytes::Bytes;

use super::clones::conn_guest;
use super::context::MacContext;
use super::orders::{CancelClaim, InFlight, unsupported};
use super::{host, vmpal};
use crate::journal::Journal;

/// The Conn relay of a macOS node: its task clones are the guests.
pub(crate) type MacRelay = Relay<GuestInstances<vmpal::SystemGuest>>;

/// The relay for the clones of `ctx`'s node.
pub(crate) fn conn_relay(ctx: &MacContext) -> Result<MacRelay, reqwest::Error> {
    Relay::new(
        GuestInstances::new(conn_guest(ctx)),
        vmpal::GUEST_CONN_WORKSPACE_ROOT,
    )
}

/// A prompt session of the Mac's own Conn Server serving `environment`, reached at the address it listens on.
/// `locate` refuses a Conn Server of another environment. No session is issued for an address that `holds_address` does not
/// find on this Mac. It needs no Instance facts.
fn host_annotation_session(
    system: &dyn HostSystem,
    run: ConnServerCli<'_>,
    holds_address: impl Fn(std::net::Ipv4Addr) -> Result<bool, String>,
    environment: &str,
) -> Result<Session, String> {
    let conn_server = orbit_agent::conn_guest::host::locate(system, environment)?;
    let foreign =
        "conn.unavailable: the host Conn Server is not set to listen on an address of this Mac";
    let at = conn_server.address().ok_or(foreign)?;
    if !holds_address(*at.ip()).map_err(|e| format!("conn.unavailable: {e}"))? {
        return Err(foreign.into());
    }
    orbit_agent::conn_guest::relay_session(
        &|args| run(&conn_server, args),
        format!("http://{at}"),
        Access::Prompt,
    )
}

/// Answers the calls to a Mac (`node.doctor`, `tool.scan`, `annotation.deliver`, `task:turn`, `task.metrics`,
/// `task.work`, `operation.cancel`).
pub struct MacRpcHandler {
    ctx: Arc<MacContext>,
    relay: Arc<MacRelay>,
    journal: Journal,
    in_flight: InFlight,
}

impl MacRpcHandler {
    fn host_prompt(
        &self,
    ) -> impl FnOnce(&str) -> Result<orbit_agent::conn_relay::Session, String> + Send + 'static + use<>
    {
        let system = LiveHost {
            user: self.ctx.primary_user.clone(),
        };
        move |environment| {
            host_annotation_session(
                &system,
                &|conn_server, args| conn_server.cli(args),
                host::holds_address,
                environment,
            )
        }
    }

    pub(crate) fn new(
        ctx: Arc<MacContext>,
        relay: Arc<MacRelay>,
        journal: Journal,
        in_flight: InFlight,
    ) -> Self {
        Self {
            ctx,
            relay,
            journal,
            in_flight,
        }
    }
}

/// A live log of a Mac. It has none.
pub enum NoLog {}

impl Log for NoLog {
    async fn next(&mut self) -> Option<Vec<u8>> {
        match *self {}
    }
}

impl Logs for MacRpcHandler {
    type Log = NoLog;

    /// Refuses each one as [`super::orders`] refuses the `log.streams_apply` that lists them over NATS.
    async fn open(&self, _: Bytes) -> Result<NoLog, String> {
        let refused = unsupported(action::LOG_STREAMS_APPLY);
        Err(format!("{}: {}", refused.code(), refused.message()))
    }
}

/// Converts a per-manager isolated [`host::FullToolScan`] into a [`ToolScanReply`], marking any
/// absent or failed/timed-out manager as [`ScanState::NotObserved`] while preserving healthy ones.
fn tool_scan_reply_from(scan: host::FullToolScan) -> ToolScanReply {
    let observed: HashSet<&str> = scan.observed_managers.iter().map(String::as_str).collect();
    let mut by_manager: BTreeMap<&str, Vec<&host::ToolItem>> = BTreeMap::new();
    for item in &scan.items {
        by_manager.entry(item.manager()).or_default().push(item);
    }

    let mut managers = Vec::with_capacity(10);
    for (name, scope, include_display_name) in [
        ("brew", "homebrew", false),
        ("brew-cask", "homebrew", false),
        ("mas", "appstore", true),
        ("composer", "composer", false),
        ("bun", "bun", false),
        ("vp", "vp", false),
        ("uv", "uv", false),
        ("cargo", "cargo", false),
        ("pnpm", "pnpm", false),
        ("npm", "npm", false),
    ] {
        if observed.contains(name) {
            let mut items = by_manager.remove(name).unwrap_or_default();
            if !include_display_name {
                items.sort_by(|a, b| a.package_key().cmp(b.package_key()));
            }
            let packages: Vec<Value> = items
                .into_iter()
                .map(|item| {
                    if include_display_name {
                        json!({
                            "name": item.package_key(),
                            "display_name": item.name,
                            "version": item.current,
                        })
                    } else {
                        json!({
                            "name": item.package_key(),
                            "version": item.current,
                        })
                    }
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
        } else {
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
    ToolScanReply { managers }
}

impl rpc::Handler for MacRpcHandler {
    fn node_doctor(&self, _: rpc::NodeDoctor) -> Result<NodeState, String> {
        Ok(self.ctx.build_node_state())
    }

    fn tool_scan(&self, _: rpc::ToolScan) -> Result<ToolScanReply, String> {
        if self.ctx.awaiting_fixed_path {
            return Err(
                "tool.agent_migration_pending: macOS tool scan is deferred until orbit-agent runs from /opt/orbit-agent/live/bin/orbit-agent"
                    .into(),
            );
        }
        let user = self.ctx.primary_user.as_deref();
        let scans = &self.ctx.scans;
        let scan = (scans.tools)(user).map_err(|err| format!("tool.scan_failed: {err}"))?;
        let packages = scan.packages.clone();
        let mut reply = tool_scan_reply_from(scan);
        let (updates, checked_at) = self.ctx.sync.manager_checks();
        let prefixes: Vec<&Path> = scans.brew_prefixes.iter().map(PathBuf::as_path).collect();
        package_evidence::describe(
            &mut reply.managers,
            &packages,
            &prefixes,
            package_evidence::Checks {
                updates: &updates,
                checked_at: &checked_at,
            },
        );
        orbit_proto::packages::pack(&mut reply.managers, orbit_proto::packages::ANSWER_BYTES);
        Ok(reply)
    }

    /// With an Instance, the clone's guest Conn Server while the clone runs; without one, the Mac's own Conn Server.
    async fn annotation_deliver(
        &self,
        call: rpc::AnnotationDeliver,
    ) -> Result<rpc::AnnotationDeliverReply, String> {
        self.relay
            .annotation_deliver(call, self.host_prompt())
            .await
    }

    async fn task_owner_thread(
        &self,
        call: rpc::TaskOwnerThread,
    ) -> Result<rpc::TaskOwnerThreadReply, String> {
        Ok(self.relay.task_owner_thread(call, self.host_prompt()).await)
    }

    async fn task_deliver(&self, call: rpc::TaskDeliver) -> Result<rpc::TaskDeliverReply, String> {
        Ok(self.relay.task_deliver(call, self.host_prompt()).await)
    }

    async fn model_catalog_deliver(
        &self,
        call: orbit_proto::rpc::ModelCatalogDeliver,
    ) -> Result<orbit_proto::rpc::ModelCatalogReply, String> {
        self.relay
            .model_catalog_deliver(call, self.host_prompt())
            .await
    }

    async fn task_turn(&self, call: rpc::TaskTurn) -> Result<rpc::TaskTurnReply, String> {
        self.relay.task_turn(call).await
    }

    async fn task_metrics(&self, call: rpc::TaskMetrics) -> Result<rpc::TaskMetricsReply, String> {
        self.relay.task_metrics(call).await
    }

    async fn task_history(&self, call: rpc::TaskHistory) -> Result<rpc::TaskHistoryReply, String> {
        self.relay.task_history(call).await
    }

    async fn task_receipt(
        &self,
        call: rpc::TaskReceipt,
    ) -> Result<orbit_proto::conn::ReceiptFile, String> {
        self.relay.task_receipt(call).await
    }

    async fn task_work(&self, call: rpc::TaskWork) -> Result<orbit_proto::conn::Work, String> {
        self.relay.task_work(call).await
    }

    fn order_outcome(&self, id: &str) -> Result<rpc::OrderOutcomeReply, String> {
        self.in_flight.outcome(&self.journal, id)
    }

    fn cancel_order(&self, call: rpc::CancelOrder) -> Result<rpc::CancelOrderReply, String> {
        if call.kind != action::CI_SCALESET_RUN {
            return self.in_flight.cancel(&self.journal, call);
        }
        if !orbit_proto::is_order_id(&call.id) {
            return Err("validation.failed: invalid order id".into());
        }
        // Serialize journal recovery with delivery of this order only. Other orders remain
        // cancellable while we check process and directory absence, unless the swap has already
        // sealed admission for restart.
        let _claim = match self.in_flight.claim_or_signal(&call.id, true) {
            CancelClaim::Claimed(claim) => claim,
            CancelClaim::Signaled => {
                let _ = self.ctx.scaleset.signal_active_order(&call.id);
                return Ok(rpc::CancelOrderReply::Signaled);
            }
            CancelClaim::Sealed => {
                return Err("operation.cancel_failed: agent swap is restarting; retry".into());
            }
        };
        self.ctx
            .scaleset
            .cancel_idle_order(&self.journal, &call.id)
            .map_err(|err| format!("operation.cancel_failed: {err}"))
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

#[cfg(test)]
mod annotation_tests;

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use uuid::Uuid;

    use super::*;

    /// A Conn that launches the task thread only on the real path macOS gives `/srv/workspace` (`/etc/synthetic.conf`).
    async fn mock_conn(
        headers: axum::http::HeaderMap,
        axum::Json(request): axum::Json<Value>,
    ) -> axum::response::Response {
        use axum::response::IntoResponse as _;

        assert_eq!(headers["authorization"], "Bearer prompt-session");
        let structured = match request["params"]["name"].as_str() {
            None if request["method"] == "initialize" => {
                return axum::response::Response::builder()
                    .header("mcp-session-id", "test-mcp")
                    .body(axum::body::Body::empty())
                    .unwrap();
            }
            None => return axum::http::StatusCode::ACCEPTED.into_response(),
            Some("orchestrator_capabilities") => json!({
                "providers": [{
                    "providerInstanceId": "codex", "driverKind": "codex",
                    "models": [{"id": "gpt"}]
                }]
            }),
            Some("conn_thread_launch") => {
                let arguments = &request["params"]["arguments"];
                assert_eq!(arguments["projectId"], "project:50f7c518676ca542");
                assert_eq!(
                    arguments["workspaceStrategy"],
                    json!({"type": "existing_folder", "folderPath": "/Users/Shared/srv/workspace"})
                );
                // A current Conn Server: it checked the selection and saved it without `exact`.
                json!({
                    "threadId": "thread-1",
                    "modelSelection": {"instanceId": "codex", "model": "gpt", "options": []}
                })
            }
            Some(_) => {
                json!({"threadId": "thread-1", "runId": "run:thread-1:1", "status": "queued"})
            }
        };
        axum::response::Response::builder()
            .header("content-type", "text/event-stream")
            .body(axum::body::Body::from(format!(
                "event: message\ndata: {}\n\n",
                json!({"jsonrpc": "2.0", "id": 1, "result": {"isError": false, "structuredContent": structured}})
            )))
            .unwrap()
    }

    struct ConnAt(String);

    impl orbit_agent::conn_relay::Instances for ConnAt {
        async fn sync_home_files(
            &self,
            _: u64,
            _: Vec<orbit_proto::instance::AgentHomeFile>,
            _: std::time::Instant,
        ) -> Result<(), String> {
            unreachable!("the turn carries no files")
        }

        async fn session(
            &self,
            _: u64,
            _: orbit_agent::conn_relay::Access,
        ) -> Result<orbit_agent::conn_relay::Session, String> {
            Ok(orbit_agent::conn_relay::Session::new(
                self.0.clone(),
                zeroize::Zeroizing::new("prompt-session".into()),
            ))
        }

        async fn receipt(&self, _: u64, _: &str) -> orbit_proto::conn::ReceiptFile {
            orbit_proto::conn::ReceiptFile::Missing
        }
    }

    #[tokio::test]
    async fn the_mac_relay_launches_on_the_canonical_workspace_conn_sees() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let conn = ConnAt(format!("http://{}", listener.local_addr().unwrap()));
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                axum::Router::new().route("/mcp", axum::routing::post(mock_conn)),
            )
            .await
            .unwrap();
        });
        let turn = || rpc::TaskTurn {
            instance_id: 7,
            request_id: Uuid::new_v4(),
            target: rpc::TaskTurnTarget::New {
                title: "Task".into(),
                model: rpc::TaskTurnModel {
                    instance_id: "codex".into(),
                    model: "gpt".into(),
                    effort: None,
                },
            },
            prompt: "Do it".into(),
            agent_home_files: Vec::new(),
        };

        let mac = Relay::new(conn, vmpal::GUEST_CONN_WORKSPACE_ROOT).unwrap();
        assert_eq!(mac.task_turn(turn()).await.unwrap().thread_id, "thread-1");
        server.abort();
    }

    #[test]
    fn tool_scan_reply_marks_unobserved_brew_as_not_observed_while_keeping_healthy_managers() {
        let scan = host::FullToolScan {
            items: vec![
                host::ToolItem {
                    name: "Bear".into(),
                    kind: "mas".into(),
                    package: Some("1091189122".into()),
                    current: "2.3.0".into(),
                    latest: "2.3.0".into(),
                    outdated: false,
                    needs_quit: false,
                    ..Default::default()
                },
                host::ToolItem {
                    name: "typescript".into(),
                    kind: "bun".into(),
                    package: None,
                    current: "5.7.0".into(),
                    latest: "5.7.0".into(),
                    outdated: false,
                    needs_quit: false,
                    ..Default::default()
                },
            ],
            observed_managers: vec!["mas".into(), "bun".into()],
            ..Default::default()
        };

        let reply = tool_scan_reply_from(scan);
        assert_eq!(reply.managers.len(), 10);

        let by_name: HashMap<&str, &ManagerScan> = reply
            .managers
            .iter()
            .map(|m| (m.manager.as_str(), m))
            .collect();
        for failed in ["brew", "brew-cask", "composer", "npm"] {
            assert_eq!(by_name[failed].scan_state, ScanState::NotObserved);
            assert_eq!(by_name[failed].facts["scope"], Value::Null);
            assert_eq!(by_name[failed].facts["packages"], json!([]));
        }

        assert_eq!(by_name["mas"].scan_state, ScanState::Complete);
        assert_eq!(by_name["mas"].facts["scope"], json!("appstore"));
        assert_eq!(
            by_name["mas"].facts["packages"],
            json!([{"name": "1091189122", "display_name": "Bear", "version": "2.3.0"}])
        );

        assert_eq!(by_name["bun"].scan_state, ScanState::Complete);
        assert_eq!(by_name["bun"].facts["scope"], json!("bun"));
        assert_eq!(
            by_name["bun"].facts["packages"],
            json!([{"name": "typescript", "version": "5.7.0"}])
        );
    }
}
