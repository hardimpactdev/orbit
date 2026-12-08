//! The agent's answers to the Gateway's calls ([`orbit_proto::rpc`]): fast, read-only reads over Core NATS
//! request/reply, served beside the order consumer. A call never changes the node, so it takes no journal entry, no
//! Instance lock and no order slot. Every error goes through [`orbit_redact::redact_credentials`], as an order's does.

use std::sync::Arc;

use orbit_proto::rpc::{
    ActivityReply, DatabaseQuery, DatabaseSchema, DatabaseTables, FirewallList, Handler,
    InstanceActivity, ProcessLogs, ProcessLogsReply, QueryRows, SchemaTables, TableNames, ToolScan,
    ToolScanReply, WebsocketHealth,
};

use super::{Context, database, firewall, processes};

/// Answers calls with the agent's [`Context`].
pub struct Calls(pub Arc<Context>);

fn redacted<T>(result: Result<T, String>) -> Result<T, String> {
    result.map_err(|error| orbit_redact::redact_credentials(&error))
}

impl Handler for Calls {
    fn websocket_health(&self, call: WebsocketHealth) -> Result<bool, String> {
        Ok(super::websocket::healthy(&self.0, &call.0))
    }

    fn firewall_list(&self, _: FirewallList) -> Result<orbit_proto::firewall::Report, String> {
        redacted(firewall::list(&self.0))
    }

    fn instance_activity(&self, call: InstanceActivity) -> Result<ActivityReply, String> {
        if call.instance_ids.len() > 1000 {
            return Err("validation.failed: instance_ids holds at most 1,000 ids".into());
        }
        let caddy = crate::caddy::node(&self.0.roles);
        crate::caddy::block_on(crate::caddy::metrics::read(caddy, &call.instance_ids))?
    }

    fn process_logs(&self, call: ProcessLogs) -> Result<ProcessLogsReply, String> {
        redacted(processes::logs_call(&self.0, &call))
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

#[cfg(test)]
mod tests {
    use super::*;
    use orbit_proto::rpc::{DatabaseLogin, ProcessRuntime, SqlDriver};

    fn calls() -> Calls {
        Calls(Arc::new(crate::executor::tests::ctx()))
    }

    #[test]
    fn each_call_reaches_its_read() {
        let calls = calls();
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
}
