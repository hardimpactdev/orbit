//! The agent's answers to the Hub's calls over the message bus, served beside its orders.
//! Cancellation can fence a queued order in the journal. Calls use no Instance lock or order slot.

use std::sync::Arc;

use orbit_proto::rpc::{
    AnnotationDeliver, AnnotationDeliverReply, CaddyMetricsDiscovery, CancelOrder,
    CancelOrderReply, DatabaseQuery, DatabaseSchema, DatabaseTables, DependencyScan,
    DockerProcessState, FirewallList, Handler, NodeDoctor, OrderOutcome, OrderOutcomeReply,
    ProcessLogs, ProcessLogsReply, QueryRows, RunningOrders, ScheduleLogs, ScheduleLogsReply,
    SchemaTables, TableNames, TaskHistory, TaskHistoryReply, TaskMetrics, TaskMetricsReply,
    TaskReceipt, TaskTurn, TaskTurnReply, TaskWork, ToolScan, ToolScanReply, WebsocketHealth,
};

use super::{Context, bus::NodeOrders, database, firewall, processes, schedules};

/// Answers calls with the agent's [`Context`].
pub(crate) struct Calls(
    pub Arc<Context>,
    pub Arc<NodeOrders>,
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
        self.2.annotation_deliver(call, self.host_prompt()).await
    }

    async fn model_catalog_deliver(
        &self,
        call: orbit_proto::rpc::ModelCatalogDeliver,
    ) -> Result<orbit_proto::rpc::ModelCatalogReply, String> {
        self.2.model_catalog_deliver(call, self.host_prompt()).await
    }

    async fn task_turn(&self, call: TaskTurn) -> Result<TaskTurnReply, String> {
        crate::observer::conn::Guests(self.0.roles.clone())
            .require_managed_cli(&call)
            .await?;
        self.2.task_turn(call).await
    }

    async fn task_metrics(&self, call: TaskMetrics) -> Result<TaskMetricsReply, String> {
        self.2.task_metrics(call).await
    }

    async fn task_history(&self, call: TaskHistory) -> Result<TaskHistoryReply, String> {
        self.2.task_history(call).await
    }

    async fn task_receipt(
        &self,
        call: TaskReceipt,
    ) -> Result<orbit_proto::conn::ReceiptFile, String> {
        self.2.task_receipt(call).await
    }

    async fn task_work(&self, call: TaskWork) -> Result<orbit_proto::conn::Work, String> {
        self.2.task_work(call).await
    }

    fn docker_process_state(&self, call: DockerProcessState) -> Result<Option<String>, String> {
        processes::docker::runtime_state(&self.0.roles.prefix, call.id, &call.name)
            .map_err(|error| error.to_string())
    }

    async fn caddy_metrics_discovery(
        &self,
        _: CaddyMetricsDiscovery,
    ) -> Result<Option<orbit_proto::metrics::CaddyMetricsTargets>, String> {
        super::metrics::caddy_targets(&self.0).await
    }

    fn cancel_order(&self, call: CancelOrder) -> Result<CancelOrderReply, String> {
        self.0.running.cancel(self.1.journal(), call)
    }

    async fn order_outcome(&self, call: OrderOutcome) -> Result<OrderOutcomeReply, String> {
        let wait = std::time::Duration::from_secs(call.wait_seconds);
        self.1.outcome(&call.id, wait).await
    }

    fn confirm_removal(&self, call: orbit_proto::rpc::ConfirmRemoval) -> Result<(), String> {
        self.1.confirm_removal(&call.order)
    }

    fn running_orders(&self, _: RunningOrders) -> Result<usize, String> {
        Ok(self.1.count())
    }

    fn websocket_health(&self, call: WebsocketHealth) -> Result<bool, String> {
        Ok(super::websocket::healthy(&self.0, &call.0))
    }

    fn firewall_list(&self, _: FirewallList) -> Result<orbit_proto::firewall::Report, String> {
        redacted(firewall::list(&self.0))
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

/// The `node_doctor` report: the node state the observer publishes, with each running Instance's Conn Server outcome,
/// so a Hub that records it as the node's newest report never loses a deferred or failed Conn Server.
fn doctor_report(
    ctx: &Context,
    running_since: impl FnMut(&str, &str) -> Result<Option<String>, String>,
) -> orbit_proto::state::NodeState {
    crate::observer::state::with_instance_conn_servers_using(
        crate::observer::state::observe(&ctx.roles, &ctx.node, &ctx.session_key),
        &ctx.deferred_conn_servers,
        running_since,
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
            Arc::clone(&ctx),
            NodeOrders::new(
                ctx.node.clone(),
                Default::default(),
                crate::journal::Journal::open(dir.path()).unwrap(),
                super::super::bus::LinuxOrders::new(ctx, Arc::default()),
            ),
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
        assert_eq!(calls.running_orders(RunningOrders {}), Ok(0));
        let scan = calls.tool_scan(ToolScan {}).unwrap();
        let managers: Vec<_> = scan.managers.iter().map(|m| m.manager.as_str()).collect();
        assert_eq!(managers, ["apt", "composer", "vp", "brew"]);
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
