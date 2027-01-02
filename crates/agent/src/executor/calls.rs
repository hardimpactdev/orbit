//! The agent's answers to the Hub's calls, whatever brings them: Core NATS ([`orbit_proto::rpc::serve`]) or the message bus
//! ([`orbit_agent::hub_calls`]), served beside the orders.
//! Cancellation can fence a queued order in the journal. Calls use no Instance lock or order slot.

use std::sync::Arc;

use orbit_agent::hub_calls::Logs;
use orbit_proto::rpc::{
    AnnotationDeliver, AnnotationDeliverReply, BrokerInspect, BrokerInspection,
    CaddyMetricsDiscovery, CancelOrder, CancelOrderReply, DatabaseQuery, DatabaseSchema,
    DatabaseTables, DependencyScan, DockerAvailable, DockerProcessState, FirewallAudit,
    FirewallList, FirewallUfwPreflight, Handler, NodeDoctor, OrderOutcomeReply, ProcessLogs,
    ProcessLogsReply, QueryRows, ScheduleLogs, ScheduleLogsReply, SchemaTables, TableNames,
    TaskHistory, TaskHistoryReply, TaskMetrics, TaskMetricsReply, TaskReceipt, TaskTurn,
    TaskTurnReply, TaskWork, ToolScan, ToolScanReply, WebsocketHealth,
};
use tokio_util::bytes::Bytes;

use super::{Context, bus::Running, database, firewall, journal::Journal, processes, schedules};

/// Answers calls with the agent's [`Context`].
pub(crate) struct Calls(
    pub Arc<Context>,
    pub Running,
    pub Journal,
    pub Arc<orbit_agent::conn_relay::Relay<crate::observer::conn::Guests>>,
);

fn redacted<T>(result: Result<T, String>) -> Result<T, String> {
    result.map_err(|error| orbit_redact::redact_credentials(&error))
}

impl Calls {
    fn host_prompt(
        &self,
    ) -> impl FnOnce(&str) -> Result<orbit_agent::conn_relay::Session, String> + Send + 'static + use<>
    {
        let roles = self.0.roles.clone();
        move |environment| super::providers::Host::live(&roles).relay_prompt(environment)
    }
}

impl Handler for Calls {
    async fn annotation_deliver(
        &self,
        call: AnnotationDeliver,
    ) -> Result<AnnotationDeliverReply, String> {
        self.3.annotation_deliver(call, self.host_prompt()).await
    }

    async fn task_owner_thread(
        &self,
        call: orbit_proto::rpc::TaskOwnerThread,
    ) -> Result<orbit_proto::rpc::TaskOwnerThreadReply, String> {
        Ok(self.3.task_owner_thread(call, self.host_prompt()).await)
    }

    async fn task_deliver(
        &self,
        call: orbit_proto::rpc::TaskDeliver,
    ) -> Result<orbit_proto::rpc::TaskDeliverReply, String> {
        Ok(self.3.task_deliver(call, self.host_prompt()).await)
    }

    async fn model_catalog_deliver(
        &self,
        call: orbit_proto::rpc::ModelCatalogDeliver,
    ) -> Result<orbit_proto::rpc::ModelCatalogReply, String> {
        self.3.model_catalog_deliver(call, self.host_prompt()).await
    }

    async fn task_turn(&self, call: TaskTurn) -> Result<TaskTurnReply, String> {
        crate::observer::conn::Guests(self.0.roles.clone())
            .require_managed_cli(&call)
            .await?;
        self.3.task_turn(call).await
    }

    async fn task_metrics(&self, call: TaskMetrics) -> Result<TaskMetricsReply, String> {
        self.3.task_metrics(call).await
    }

    async fn task_history(&self, call: TaskHistory) -> Result<TaskHistoryReply, String> {
        self.3.task_history(call).await
    }

    async fn task_receipt(
        &self,
        call: TaskReceipt,
    ) -> Result<orbit_proto::conn::ReceiptFile, String> {
        self.3.task_receipt(call).await
    }

    async fn task_work(&self, call: TaskWork) -> Result<orbit_proto::conn::Work, String> {
        self.3.task_work(call).await
    }

    fn docker_process_state(&self, call: DockerProcessState) -> Result<Option<String>, String> {
        processes::docker::runtime_state(&self.0.roles.prefix, call.id, &call.name)
            .map_err(|error| error.to_string())
    }

    fn docker_available(&self, _: DockerAvailable) -> Result<bool, String> {
        Ok(super::metrics::docker_available())
    }

    async fn caddy_metrics_discovery(
        &self,
        _: CaddyMetricsDiscovery,
    ) -> Result<Option<orbit_proto::metrics::CaddyMetricsTargets>, String> {
        super::metrics::caddy_targets(&self.0).await
    }

    async fn metrics_dashboard(
        &self,
        query: orbit_proto::dashboard::Query,
    ) -> Result<orbit_proto::dashboard::Reply, String> {
        let port = orbit_proto::metrics::PROMETHEUS_PORT;
        let url = format!("http://127.0.0.1:{port}");
        Ok(orbit_agent::dashboard::answer(&url, &query, orbit_proto::dashboard::BUDGET).await)
    }

    async fn metrics_routes(
        &self,
        query: orbit_proto::dashboard::routes::Query,
    ) -> Result<orbit_proto::dashboard::routes::Reply, String> {
        let port = orbit_proto::metrics::PROMETHEUS_PORT;
        let url = format!("http://127.0.0.1:{port}");
        let budget = orbit_proto::dashboard::BUDGET;
        Ok(orbit_agent::dashboard::routes::answer(&url, &query, budget).await)
    }

    async fn metrics_runs(
        &self,
        query: orbit_proto::dashboard::runs::Query,
    ) -> Result<orbit_proto::dashboard::runs::Reply, String> {
        let port = orbit_proto::metrics::PROMETHEUS_PORT;
        let url = format!("http://127.0.0.1:{port}");
        let budget = orbit_proto::dashboard::BUDGET;
        Ok(orbit_agent::dashboard::runs::answer(&url, &query, budget).await)
    }

    async fn metrics_databases(
        &self,
        query: orbit_proto::dashboard::databases::Query,
    ) -> Result<orbit_proto::dashboard::databases::Reply, String> {
        let port = orbit_proto::metrics::PROMETHEUS_PORT;
        let url = format!("http://127.0.0.1:{port}");
        let budget = orbit_proto::dashboard::BUDGET;
        Ok(orbit_agent::dashboard::databases::answer(&url, &query, budget).await)
    }

    async fn metrics_processes(
        &self,
        query: orbit_proto::dashboard::processes::Query,
    ) -> Result<orbit_proto::dashboard::processes::Reply, String> {
        let port = orbit_proto::metrics::PROMETHEUS_PORT;
        let url = format!("http://127.0.0.1:{port}");
        let budget = orbit_proto::dashboard::BUDGET;
        Ok(orbit_agent::dashboard::processes::answer(&url, &query, budget).await)
    }

    fn metrics_task_facts(
        &self,
        call: orbit_proto::task_insights::FactsCall,
    ) -> Result<orbit_proto::task_insights::Cursor, String> {
        self.0.task_insights.sync(call)
    }

    fn metrics_task_report(
        &self,
        query: orbit_proto::task_insights::Query,
    ) -> Result<orbit_proto::task_insights::Reply, String> {
        self.0.task_insights.answer(&query)
    }

    fn metrics_task_rolling(
        &self,
        query: orbit_proto::task_insights::RollingQuery,
    ) -> Result<orbit_proto::task_insights::RollingReply, String> {
        self.0.task_insights.rolling(&query)
    }

    fn metrics_advisories(
        &self,
        query: orbit_proto::advisories::Query,
    ) -> Result<orbit_proto::advisories::Reply, String> {
        self.0.advisories.answer(&query, chrono::Utc::now())
    }

    fn metrics_advisories_assess(
        &self,
        call: orbit_proto::advisories::Assess,
    ) -> Result<orbit_proto::advisories::Assessment, String> {
        self.0.advisories.assess(&call, chrono::Utc::now())
    }

    async fn metrics_advisories_refresh(
        &self,
        _: orbit_proto::advisories::Refresh,
    ) -> Result<Vec<orbit_proto::advisories::Feed>, String> {
        let now = chrono::Utc::now();
        if self.0.advisories.due(now) {
            let advisories = Arc::clone(&self.0.advisories);
            tokio::spawn(async move { advisories.refresh(now).await });
        }
        Ok(self.0.advisories.feeds(now))
    }

    fn order_outcome(&self, id: &str) -> Result<OrderOutcomeReply, String> {
        self.1.outcome(&self.2, id)
    }

    fn cancel_order(&self, call: CancelOrder) -> Result<CancelOrderReply, String> {
        self.1.cancel(&self.2, call)
    }

    fn websocket_health(&self, call: WebsocketHealth) -> Result<bool, String> {
        Ok(super::websocket::healthy(&self.0, &call.0))
    }

    fn firewall_list(&self, _: FirewallList) -> Result<orbit_proto::firewall::Report, String> {
        redacted(firewall::list(&self.0))
    }

    fn firewall_audit(
        &self,
        _: FirewallAudit,
    ) -> Result<orbit_proto::firewall::audit::Audit, String> {
        Ok(firewall::audit(&self.0))
    }

    fn firewall_ufw_preflight(
        &self,
        _: FirewallUfwPreflight,
    ) -> Result<orbit_proto::firewall::ufw::Preflight, String> {
        redacted(firewall::preflight(&self.0))
    }

    fn process_logs(&self, call: ProcessLogs) -> Result<ProcessLogsReply, String> {
        redacted(processes::logs_call(&self.0, &call))
    }

    fn schedule_logs(&self, call: ScheduleLogs) -> Result<ScheduleLogsReply, String> {
        redacted(schedules::logs_call(&self.0, &call))
    }

    fn dependency_scan(
        &self,
        call: DependencyScan,
    ) -> Result<orbit_proto::dependencies::Inventory, String> {
        redacted(super::instance::dependencies::scan(&self.0, call))
    }

    fn node_doctor(&self, _: NodeDoctor) -> Result<orbit_proto::state::NodeState, String> {
        Ok(doctor_report(
            &self.0,
            crate::executor::instance::running_since,
        ))
    }

    fn tool_scan(&self, _: ToolScan) -> Result<ToolScanReply, String> {
        Ok(crate::observer::tool_scan(&self.0))
    }

    fn broker_inspect(&self, call: BrokerInspect) -> Result<BrokerInspection, String> {
        redacted(super::roles::nats::inspect(&call))
    }

    fn database_tables(&self, call: DatabaseTables) -> Result<TableNames, String> {
        redacted(database::read::tables(&call))
    }

    fn database_schema(&self, call: DatabaseSchema) -> Result<SchemaTables, String> {
        redacted(database::read::schema(&call))
    }

    fn database_query(&self, call: DatabaseQuery) -> Result<QueryRows, String> {
        redacted(database::read::query(&call))
    }
}

impl Logs for Calls {
    type Log = super::logs::Stream;

    async fn open(&self, request: Bytes) -> Result<Self::Log, String> {
        let ctx = Arc::clone(&self.0);
        tokio::task::spawn_blocking(move || super::logs::open(&ctx, &request))
            .await
            .unwrap_or_else(|_| Err("the log could not be opened".into()))
    }
}

/// The `node_doctor` report: the node state the observer publishes, with each running Instance's Conn Server outcome,
/// so a Hub that records it as the node's newest report never loses a deferred or failed Conn Server, and with the
/// Terminal's state. `remote_control_terminal.converge` answers it too.
pub(super) fn doctor_report(
    ctx: &Context,
    running_since: impl FnMut(&str, &str) -> Result<Option<String>, String>,
) -> orbit_proto::state::NodeState {
    crate::observer::state::with_terminal(
        crate::observer::state::with_instance_conn_servers_using(
            crate::observer::state::observe(&ctx.roles, &ctx.node, &ctx.session_key),
            &ctx.deferred_conn_servers,
            running_since,
        ),
        &ctx.terminal,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use orbit_proto::rpc::{DatabaseLogin, ProcessRuntime, SqlDriver};

    #[test]
    fn each_call_reaches_its_read() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = Arc::new(crate::executor::tests::ctx());
        let relay = orbit_agent::conn_relay::Relay::new(
            crate::observer::conn::Guests(ctx.roles.clone()),
            crate::executor::roles::instances::WORKSPACE,
        )
        .unwrap();
        let calls = Calls(
            ctx,
            Running::default(),
            Journal::open(dir.path()).unwrap(),
            Arc::new(relay),
        );
        let login = DatabaseLogin {
            driver: SqlDriver::Pgsql,
            address: "127.0.0.1".into(),
            port: 5432,
            database: "shop".into(),
            username: "shop".into(),
            password: "pw".into(),
        };
        let refused = "params.address must be the server's private IPv4 address";
        assert_eq!(
            calls
                .database_tables(DatabaseTables {
                    login: login.clone()
                })
                .unwrap_err(),
            refused
        );
        assert_eq!(
            calls
                .database_schema(DatabaseSchema {
                    login: login.clone()
                })
                .unwrap_err(),
            refused
        );
        assert_eq!(
            calls
                .database_query(DatabaseQuery {
                    login,
                    sql: "SELECT 1".into(),
                })
                .unwrap_err(),
            refused
        );
        let logs = calls
            .process_logs(ProcessLogs {
                process_id: 5,
                name: "web".into(),
                instance_id: None,
                production: true,
                runtime: ProcessRuntime::Systemd,
                lines: 10,
            })
            .unwrap_err();
        assert!(
            logs.contains("a production Process names its instance_id"),
            "{logs}"
        );
        let scan = calls.tool_scan(ToolScan {}).unwrap();
        let managers: Vec<_> = scan.managers.iter().map(|m| m.manager.as_str()).collect();
        assert_eq!(managers, ["apt", "composer", "vp", "brew"]);
    }

    /// The agent's own handler as both transports ask it: the same words for the same call. A log that names no source is
    /// refused as `log.streams_apply` refuses it, and nobody hears what the request held.
    #[tokio::test]
    async fn the_real_handler_answers_a_request_from_the_bus_and_opens_no_bad_log() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = Arc::new(crate::executor::tests::ctx());
        let relay = orbit_agent::conn_relay::Relay::new(
            crate::observer::conn::Guests(ctx.roles.clone()),
            crate::executor::roles::instances::WORKSPACE,
        )
        .unwrap();
        let journal = Journal::open(dir.path()).unwrap();
        let calls = Arc::new(Calls(
            Arc::clone(&ctx),
            Running::default(),
            journal,
            Arc::new(relay),
        ));
        let cancel = CancelOrder {
            id: "op.0".into(),
            kind: "node.converge".into(),
        };
        let request = orbit_proto::rpc::Request::new(&cancel).unwrap();
        let request = request.encode().unwrap();
        let answer = orbit_proto::rpc::answer_request(Arc::clone(&calls), &request);
        let answer: orbit_proto::rpc::Answer<CancelOrderReply> =
            serde_json::from_slice(&answer.await).unwrap();
        assert_eq!(answer.into_result(), Ok(CancelOrderReply::Fenced));
        for (id, running) in [("op.0", false), ("op.1", true)] {
            let _claim = running.then(|| calls.1.claim(id));
            let outcome = calls.order_outcome(id).unwrap();
            assert_eq!(outcome == OrderOutcomeReply::Running, running);
            if let OrderOutcomeReply::Ended(result) = outcome {
                let code = result.error_code.as_deref();
                assert_eq!(code, Some(orbit_proto::rpc::CANCELLED));
            }
        }

        for (request, reason) in [
            (serde_json::json!("synthetic-hunter2"), "invalid stream: "),
            (
                serde_json::json!({"lines": 0, "source": {"type": "docker", "process_id": 1, "name": "x"}}),
                "lines is 1 to 1,000",
            ),
            (
                serde_json::json!({"lines": 5, "source": {"type": "process", "process_id": 1, "name": "x", "instance_id": null, "production": true}}),
                "a production Process names its instance_id",
            ),
        ] {
            let list = serde_json::json!({"streams": [
                {"id": "a".repeat(32), "lines": request["lines"], "source": request["source"]},
            ]});
            let refused = calls.open(request.to_string().into()).await.err().unwrap();
            assert!(refused.contains(reason), "{refused}");
            if request.is_object() {
                let mut ctx = crate::executor::tests::ctx();
                ctx.roles = calls.0.roles.clone();
                let (_, listed) = crate::executor::logs::refusals(&ctx, &list);
                assert_eq!(listed, [refused]);
            }
        }
        let refused = calls.open(Bytes::from_static(b"synthetic-hunter2"));
        assert_eq!(refused.await.err().unwrap(), "the request is no stream");
    }

    #[test]
    fn node_doctor_reports_the_recorded_instance_conn_server_outcomes() {
        use orbit_proto::conn_server::{InstanceConnServer, InstanceConnServerState};

        let ctx = crate::executor::tests::ctx();
        ctx.deferred_conn_servers.observe(
            "p",
            "instance-4",
            Some(InstanceConnServer {
                state: InstanceConnServerState::DeferredBusy,
                target: Some("0.7.7".into()),
            }),
            Some("run-1".into()),
        );
        let report = doctor_report(&ctx, |_, _| Ok(Some("run-1".into())));
        let instances = report.conn_server_observation.unwrap().instances;
        assert_eq!(instances[&4].state, InstanceConnServerState::DeferredBusy);
    }
}
