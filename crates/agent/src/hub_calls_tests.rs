use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use orbit_bus_client::client::LogReader;
use orbit_proto::conn::{ReceiptFile, Work};
use orbit_proto::dashboard;
use orbit_proto::dependencies::{Ecosystem, Inventory, Package};
use orbit_proto::firewall::Report;
use orbit_proto::rpc::{Answer, Call, kind};
use orbit_proto::seal::SealKey;
use orbit_proto::state::NodeState;
use orbit_proto::websocket_apps::App;
use orbit_proto::{advisories, task_insights};
use serde_json::{Value, json};
use tokio::sync::Notify;

use super::*;
use crate::test_bus::{Line, NODE, SOON, eventually, logs};
use crate::test_nats::Nats;

const SECRET: &str = "synthetic-hunter2";

/// Decides every kind of call, and says of each that it did. An answer holds something of its request, so it shows that the request
/// came whole.
#[derive(Default)]
struct Desk {
    handled: Mutex<Vec<&'static str>>,
    /// Holds each `tool.scan` until it is told to go on.
    go_on: Option<Arc<Notify>>,
    running: AtomicUsize,
    ended: AtomicUsize,
    /// How often it was looked at an order that never ends.
    looks: AtomicUsize,
}

impl Desk {
    fn note<C: Call>(&self, _: &C) {
        self.handled.lock().unwrap().push(C::KIND);
    }

    /// The kinds that were handled since the last look.
    fn handled(&self) -> Vec<&'static str> {
        std::mem::take(&mut self.handled.lock().unwrap())
    }
}

fn state(node: &str) -> NodeState {
    serde_json::from_value(json!({
        "node": node, "observed_at": "2026-12-30T00:00:00Z", "roles": {}, "tools": {}, "settings": "s",
    }))
    .unwrap()
}

impl rpc::Handler for Desk {
    async fn model_catalog_deliver(
        &self,
        call: rpc::ModelCatalogDeliver,
    ) -> Result<rpc::ModelCatalogReply, String> {
        self.note(&call);
        Ok(rpc::ModelCatalogReply {
            revision: call.catalog.revision,
            applied: call.instance_id == Some(7),
        })
    }
    async fn annotation_deliver(
        &self,
        call: rpc::AnnotationDeliver,
    ) -> Result<rpc::AnnotationDeliverReply, String> {
        self.note(&call);
        Ok(rpc::AnnotationDeliverReply {
            posted: call.annotation_id == 5,
        })
    }
    async fn task_owner_thread(
        &self,
        call: rpc::TaskOwnerThread,
    ) -> Result<rpc::TaskOwnerThreadReply, String> {
        self.note(&call);
        Ok(rpc::TaskOwnerThreadReply::Created {
            thread_id: call.request_id.to_string(),
            created: true,
        })
    }
    async fn task_deliver(&self, call: rpc::TaskDeliver) -> Result<rpc::TaskDeliverReply, String> {
        self.note(&call);
        Ok(rpc::TaskDeliverReply::Delivered {
            posted: call.event.wake,
            synced: call.event.sequence == 9,
            attached: false,
        })
    }
    async fn task_turn(&self, call: rpc::TaskTurn) -> Result<rpc::TaskTurnReply, String> {
        self.note(&call);
        let rpc::TaskTurnTarget::Existing { thread_id } = call.target else {
            return Err("desk.target: another target".into());
        };
        Ok(rpc::TaskTurnReply {
            thread_id,
            run_id: call.prompt,
        })
    }
    async fn task_metrics(&self, call: rpc::TaskMetrics) -> Result<rpc::TaskMetricsReply, String> {
        self.note(&call);
        Ok(rpc::TaskMetricsReply {
            usage: Err(call.thread_id),
            line_diff: Err("no diff".into()),
            activity: None,
        })
    }
    async fn task_receipt(&self, call: rpc::TaskReceipt) -> Result<ReceiptFile, String> {
        self.note(&call);
        Ok(ReceiptFile::Present(call.handoff.to_string()))
    }
    async fn task_work(&self, call: rpc::TaskWork) -> Result<Work, String> {
        self.note(&call);
        Ok(work(call.instance_id))
    }
    async fn task_history(&self, call: rpc::TaskHistory) -> Result<rpc::TaskHistoryReply, String> {
        self.note(&call);
        Ok(history(&call.thread_id))
    }
    fn docker_process_state(
        &self,
        call: rpc::DockerProcessState,
    ) -> Result<Option<String>, String> {
        self.note(&call);
        Ok(Some(call.name))
    }
    fn docker_available(&self, call: rpc::DockerAvailable) -> Result<bool, String> {
        self.note(&call);
        Ok(true)
    }
    async fn caddy_metrics_discovery(
        &self,
        call: rpc::CaddyMetricsDiscovery,
    ) -> Result<Option<orbit_proto::metrics::CaddyMetricsTargets>, String> {
        self.note(&call);
        Ok(None)
    }
    async fn metrics_dashboard(&self, call: dashboard::Query) -> Result<dashboard::Reply, String> {
        self.note(&call);
        Ok(dashboard::Reply::gap(&call, dashboard::Reason::TimedOut))
    }
    async fn metrics_routes(
        &self,
        call: dashboard::routes::Query,
    ) -> Result<dashboard::routes::Reply, String> {
        self.note(&call);
        let reason = dashboard::Reason::TimedOut;
        Ok(dashboard::routes::Reply::gap(&call, reason))
    }
    async fn metrics_runs(
        &self,
        call: dashboard::runs::Query,
    ) -> Result<dashboard::runs::Reply, String> {
        self.note(&call);
        let reason = dashboard::Reason::TimedOut;
        Ok(dashboard::runs::Reply::gap(&call, reason))
    }
    async fn metrics_databases(
        &self,
        call: dashboard::databases::Query,
    ) -> Result<dashboard::databases::Reply, String> {
        self.note(&call);
        let reason = dashboard::Reason::TimedOut;
        Ok(dashboard::databases::Reply::gap(&call, reason))
    }
    async fn metrics_processes(
        &self,
        call: dashboard::processes::Query,
    ) -> Result<dashboard::processes::Reply, String> {
        self.note(&call);
        let reason = dashboard::Reason::TimedOut;
        Ok(dashboard::processes::Reply::gap(&call, reason))
    }
    fn metrics_task_facts(
        &self,
        call: task_insights::FactsCall,
    ) -> Result<task_insights::Cursor, String> {
        self.note(&call);
        let task_insights::FactsCall::Apply(page) = call else {
            return Err("desk.facts: another call".into());
        };
        Ok(task_insights::Cursor {
            epoch: Some(page.epoch),
            copy: Some(page.copy),
            seed: page.start.map_or(0, |start| start.seed),
            revision: page.upto,
            gap: page.tasks.is_empty(),
        })
    }
    fn metrics_task_report(
        &self,
        query: task_insights::Query,
    ) -> Result<task_insights::Reply, String> {
        self.note(&query);
        Ok(task_insights::Reply::Behind(task_insights::Cursor {
            epoch: Some(query.epoch),
            copy: None,
            seed: 0,
            revision: query.revision,
            gap: query.deploying.contains(&3),
        }))
    }
    fn metrics_task_rolling(
        &self,
        query: task_insights::RollingQuery,
    ) -> Result<task_insights::RollingReply, String> {
        self.note(&query);
        Ok(task_insights::RollingReply::Summary(
            task_insights::Rolling {
                until: query.until,
                projects: Vec::new(),
            },
        ))
    }
    fn metrics_advisories(&self, query: advisories::Query) -> Result<advisories::Reply, String> {
        self.note(&query);
        Ok(advisories::Reply {
            feeds: Vec::new(),
            packages: vec![advisories::Match::default(); query.packages.len()],
        })
    }
    fn metrics_advisories_assess(
        &self,
        call: advisories::Assess,
    ) -> Result<advisories::Assessment, String> {
        self.note(&call);
        Ok(assessment(call.subjects.len()))
    }
    async fn metrics_advisories_refresh(
        &self,
        call: advisories::Refresh,
    ) -> Result<Vec<advisories::Feed>, String> {
        self.note(&call);
        Ok(vec![feed()])
    }
    fn order_outcome(&self, id: &str) -> Result<rpc::OrderOutcomeReply, String> {
        if id == "op.long" {
            self.looks.fetch_add(1, Ordering::SeqCst);
            return Ok(rpc::OrderOutcomeReply::Running);
        }
        self.handled.lock().unwrap().push(rpc::OrderOutcome::KIND);
        Ok(rpc::OrderOutcomeReply::Ended(ended(id)))
    }
    fn cancel_order(&self, call: rpc::CancelOrder) -> Result<rpc::CancelOrderReply, String> {
        self.note(&call);
        Ok(rpc::CancelOrderReply::Finished)
    }
    fn websocket_health(&self, call: rpc::WebsocketHealth) -> Result<bool, String> {
        self.note(&call);
        Ok(call.0.key == "key")
    }
    fn firewall_list(&self, call: rpc::FirewallList) -> Result<Report, String> {
        self.note(&call);
        Ok(firewall())
    }
    fn firewall_audit(
        &self,
        call: rpc::FirewallAudit,
    ) -> Result<orbit_proto::firewall::audit::Audit, String> {
        self.note(&call);
        Err("desk.audit: refused".into())
    }
    fn firewall_ufw_preflight(
        &self,
        call: rpc::FirewallUfwPreflight,
    ) -> Result<orbit_proto::firewall::ufw::Preflight, String> {
        self.note(&call);
        Ok(ufw_rules())
    }
    fn process_logs(&self, call: rpc::ProcessLogs) -> Result<rpc::ProcessLogsReply, String> {
        self.note(&call);
        assert_ne!(call.name, "panics", "synthetic");
        Ok(rpc::ProcessLogsReply {
            unit: call.name,
            output: "line\n".into(),
        })
    }
    fn schedule_logs(&self, call: rpc::ScheduleLogs) -> Result<rpc::ScheduleLogsReply, String> {
        self.note(&call);
        Ok(rpc::ScheduleLogsReply {
            unit: call.schedule_id,
            output: "ran\n".into(),
            truncated: false,
        })
    }
    fn dependency_scan(&self, call: rpc::DependencyScan) -> Result<Inventory, String> {
        self.note(&call);
        Ok(inventory(call.instance_id))
    }
    fn node_doctor(&self, call: rpc::NodeDoctor) -> Result<NodeState, String> {
        self.note(&call);
        Ok(state(NODE))
    }
    fn tool_scan(&self, call: rpc::ToolScan) -> Result<rpc::ToolScanReply, String> {
        self.note(&call);
        self.running.fetch_add(1, Ordering::SeqCst);
        if let Some(go_on) = &self.go_on {
            tokio::runtime::Handle::current().block_on(go_on.notified());
        }
        self.ended.fetch_add(1, Ordering::SeqCst);
        Ok(rpc::ToolScanReply {
            managers: Vec::new(),
        })
    }
    fn broker_inspect(&self, call: rpc::BrokerInspect) -> Result<rpc::BrokerInspection, String> {
        self.note(&call);
        Ok(broker(&call.ports))
    }
    fn database_tables(&self, call: rpc::DatabaseTables) -> Result<rpc::TableNames, String> {
        self.note(&call);
        Ok(rpc::TableNames {
            tables: vec![call.login.database.clone()],
        })
    }
    fn database_schema(&self, call: rpc::DatabaseSchema) -> Result<rpc::SchemaTables, String> {
        self.note(&call);
        Err(format!("desk.schema: {}", call.login.address))
    }
    fn database_query(&self, call: rpc::DatabaseQuery) -> Result<rpc::QueryRows, String> {
        self.note(&call);
        Ok(rows(call.sql.len()))
    }
}

fn ended(id: &str) -> orbit_proto::ActionResult {
    orbit_proto::ActionResult::success(uuid::Uuid::nil(), json!({"id": id}))
}

fn work(instance: u64) -> Work {
    serde_json::from_value(json!({"readAt": instance.to_string(), "state": "clean"})).unwrap()
}

fn history(thread: &str) -> rpc::TaskHistoryReply {
    rpc::TaskHistoryReply {
        version: orbit_proto::conn::TASK_HISTORY_VERSION,
        thread_id: thread.into(),
        delegated_from: None,
        status: rpc::TaskHistoryStatus::Complete,
        reason: None,
        items: Vec::new(),
        omitted_items: 0,
        oversized_items: Vec::new(),
        export_next_cursor: None,
        export_has_more: false,
        children: Vec::new(),
        children_next_cursor: None,
        children_has_more: false,
    }
}

fn firewall() -> Report {
    let report =
        json!({"table": "orbit", "present": true, "in_sync": true, "rules": [], "live": []});
    serde_json::from_value(report).unwrap()
}

fn ufw_rules() -> orbit_proto::firewall::ufw::Preflight {
    orbit_proto::firewall::ufw::Preflight {
        rules: vec!["22/tcp ALLOW IN Anywhere # ssh".into()],
        ufw_rules_sha256: orbit_proto::firewall::Digest::of(b"22/tcp ALLOW IN Anywhere # ssh"),
    }
}

fn inventory(instance: u64) -> Inventory {
    Inventory {
        lockfiles: vec![format!("{instance}/bun.lock")],
        packages: Vec::new(),
        ..Inventory::default()
    }
}

fn package() -> Package {
    Package {
        ecosystem: Ecosystem::Npm,
        name: "example".into(),
        version: "1.0.0".into(),
        unverified: false,
    }
}

fn assessment(subjects: usize) -> advisories::Assessment {
    advisories::Assessment {
        catalogs: Vec::new(),
        comparable: vec![false; subjects],
        rulings: Vec::new(),
        more: false,
    }
}

fn feed() -> advisories::Feed {
    advisories::Feed {
        ecosystem: Ecosystem::Npm,
        state: advisories::FeedState::Stale,
        source: "https://feeds.example/npm/all.zip".into(),
        revision: None,
        published_at: None,
        checked_at: None,
        databases: Vec::new(),
    }
}

fn broker(ports: &[u16]) -> rpc::BrokerInspection {
    rpc::BrokerInspection {
        unit: format!("{ports:?}"),
        ..Default::default()
    }
}

fn rows(count: usize) -> rpc::QueryRows {
    rpc::QueryRows {
        columns: vec!["n".into()],
        row_count: count,
        rows: Vec::new(),
        truncated: false,
    }
}

/// A call and all that comes of it.
struct Case {
    kind: &'static str,
    params: Value,
    /// The whole answer.
    answer: Result<Value, String>,
    /// Whether a handler hears of it.
    handled: bool,
}

impl Case {
    fn handlers(&self) -> &[&'static str] {
        if self.handled {
            std::slice::from_ref(&self.kind)
        } else {
            &[]
        }
    }
}

fn valid<C: Call>(call: &C, answer: Result<C::Reply, String>) -> Case {
    Case {
        kind: C::KIND,
        params: serde_json::to_value(call).unwrap(),
        answer: answer.map(|reply| serde_json::to_value(reply).unwrap()),
        // The protocol itself acknowledges that one.
        handled: C::KIND != kind::TASK_REVIEW_READY,
    }
}

/// A request that its node can read for every kind of call.
fn valid_calls() -> Vec<Case> {
    let login = || rpc::DatabaseLogin {
        driver: rpc::SqlDriver::Pgsql,
        address: "10.44.0.9".into(),
        port: 5432,
        database: "shop".into(),
        username: "shop".into(),
        password: SECRET.into(),
    };
    let models: Value =
        serde_json::from_str(include_str!("../../../contracts/ai-router-models.json")).unwrap();
    let catalog: rpc::ModelCatalog =
        serde_json::from_value(models["list"]["answer"]["catalog"].clone()).unwrap();
    let revision = catalog.revision;
    let handoff = uuid::Uuid::from_u128(9);
    let counted = dashboard::Query {
        scope: dashboard::Scope::Node { id: handoff },
        epoch: handoff,
        reach: dashboard::Reach::default(),
        end: "2026-12-30T10:42:00Z".parse().unwrap(),
        period: dashboard::Period::Day,
    };
    let routes = dashboard::routes::Query {
        routes: vec![dashboard::routes::Route {
            id: 7,
            since: counted.end,
        }],
        end: counted.end,
        period: counted.period,
    };
    let unread = dashboard::routes::Reply::gap(&routes, dashboard::Reason::TimedOut);
    let runs = dashboard::runs::Query {
        about: dashboard::runs::About::Schedules {
            fleet: false,
            ids: vec![uuid::Uuid::from_u128(7)],
        },
        end: counted.end,
        period: counted.period,
    };
    let unread_runs = dashboard::runs::Reply::gap(&runs, dashboard::Reason::TimedOut);
    let databases = dashboard::databases::Query {
        servers: vec![dashboard::databases::Server {
            id: 3,
            node: "synthetic".into(),
            since: counted.end,
        }],
        databases: Vec::new(),
        end: counted.end,
        period: counted.period,
    };
    let unread_databases =
        dashboard::databases::Reply::gap(&databases, dashboard::Reason::TimedOut);
    let processes = dashboard::processes::Query {
        processes: vec![dashboard::processes::Process {
            id: 7,
            instance: Some(3),
            since: counted.end,
        }],
        end: counted.end,
        period: counted.period,
    };
    let unread_processes =
        dashboard::processes::Reply::gap(&processes, dashboard::Reason::TimedOut);
    vec![
        valid(&routes, Ok(unread)),
        valid(&processes, Ok(unread_processes)),
        valid(&runs, Ok(unread_runs)),
        valid(&databases, Ok(unread_databases)),
        valid(
            &rpc::ModelCatalogDeliver {
                instance_id: Some(7),
                environment_id: "env".into(),
                catalog,
            },
            Ok(rpc::ModelCatalogReply {
                revision,
                applied: true,
            }),
        ),
        valid(
            &rpc::AnnotationDeliver {
                instance_id: Some(7),
                environment_id: "env".into(),
                thread_id: "thread".into(),
                annotation_id: 5,
                revision: 1,
            },
            Ok(rpc::AnnotationDeliverReply { posted: true }),
        ),
        valid(
            &rpc::TaskOwnerThread {
                instance_id: Some(7),
                environment_id: "env".into(),
                request_id: handoff,
                title: "ACME-3: Fix the menu".into(),
                model: rpc::TaskTurnModel {instance_id: "codex".into(), model: "gpt-5.4".into(), effort: None},
            },
            Ok(rpc::TaskOwnerThreadReply::Created { thread_id: handoff.to_string(), created: true }),
        ),
        valid(
            &rpc::TaskDeliver {
                instance_id: Some(7),
                event: serde_json::from_value(json!({
                "environmentId": "env", "threadId": "thread", "eventKey": "task:5:seq:9:merged", "sequence": 9,
                "eventKind": "merged", "wake": true,
                "task": {"taskId": 5, "taskKey": "ACME-3", "projectSlug": "acme", "title": "Fix the menu",
                    "mode": "manual", "status": "completed", "stage": "completed", "chainComplete": true,
                    "needsAttention": false, "updatedAt": "2026-01-01T00:00:00Z"},
            })).unwrap(),
            },
            Ok(rpc::TaskDeliverReply::Delivered {
                posted: true,
                synced: true,
                attached: false,
            }),
        ),
        valid(&rpc::TaskReviewReady {}, Ok(true)),
        valid(
            &rpc::TaskTurn {
                instance_id: 7,
                request_id: handoff,
                target: rpc::TaskTurnTarget::Existing {
                    thread_id: "thread".into(),
                },
                prompt: "go on".into(),
                agent_home_files: Vec::new(),
            },
            Ok(rpc::TaskTurnReply {
                thread_id: "thread".into(),
                run_id: "go on".into(),
            }),
        ),
        valid(
            &rpc::TaskMetrics {
                instance_id: 7,
                thread_id: "thread".into(),
                run_id: None,
                base_commit: None,
            },
            Ok(rpc::TaskMetricsReply {
                usage: Err("thread".into()),
                line_diff: Err("no diff".into()),
                activity: None,
            }),
        ),
        valid(
            &rpc::TaskReceipt {
                instance_id: 7,
                handoff,
            },
            Ok(ReceiptFile::Present(handoff.to_string())),
        ),
        valid(&rpc::TaskWork { instance_id: 41 }, Ok(work(41))),
        valid(
            &rpc::TaskHistory {
                instance_id: 7,
                thread_id: "thread".into(),
                include_export: true,
                export_cursor: None,
                include_children: false,
                children_cursor: None,
                limit: Some(5),
            },
            Ok(history("thread")),
        ),
        valid(
            &rpc::DockerProcessState {
                id: 1,
                name: "worker".into(),
            },
            Ok(Some("worker".into())),
        ),
        valid(&rpc::DockerAvailable, Ok(true)),
        valid(&rpc::CaddyMetricsDiscovery, Ok(None)),
        valid(
            &counted,
            Ok(dashboard::Reply::gap(&counted, dashboard::Reason::TimedOut)),
        ),
        valid(
            &task_insights::FactsCall::Apply(task_insights::Changes {
                format: task_insights::FORMAT,
                epoch: handoff,
                copy: handoff,
                start: Some(task_insights::Start {
                    replaces: None,
                    seed: 12,
                }),
                after: 4,
                upto: 9,
                at: counted.end,
                tasks: vec![task_insights::Change {
                    task: 5,
                    revision: 9,
                    facts: Some(task_insights::Facts::default()),
                }],
            }),
            Ok(task_insights::Cursor {
                epoch: Some(handoff),
                copy: Some(handoff),
                seed: 12,
                revision: 9,
                gap: false,
            }),
        ),
        valid(
            &task_insights::Query {
                project_id: Some(7),
                period: task_insights::Period::Week,
                now: counted.end,
                epoch: handoff,
                revision: 9,
                deploying: [3].into(),
            },
            Ok(task_insights::Reply::Behind(task_insights::Cursor {
                epoch: Some(handoff),
                copy: None,
                seed: 0,
                revision: 9,
                gap: true,
            })),
        ),
        valid(
            &task_insights::RollingQuery {
                until: counted.end,
                epoch: handoff,
                revision: 9,
            },
            Ok(task_insights::RollingReply::Summary(
                task_insights::Rolling {
                    until: counted.end,
                    projects: Vec::new(),
                },
            )),
        ),
        valid(
            &advisories::Query {
                packages: vec![package()],
            },
            Ok(advisories::Reply {
                feeds: Vec::new(),
                packages: vec![advisories::Match::default()],
            }),
        ),
        valid(
            &advisories::Assess {
                subjects: vec![advisories::Subject {
                    catalog: advisories::Catalog::Ubuntu,
                    release: Some("24.04".into()),
                    name: "openssh".into(),
                    version: "1:9.6p1-3ubuntu13".into(),
                    ids: std::collections::BTreeSet::new(),
                }],
                skip: 0,
            },
            Ok(assessment(1)),
        ),
        valid(&advisories::Refresh {}, Ok(vec![feed()])),
        valid(
            &rpc::WebsocketHealth(App {
                app_id: "chat".into(),
                key: "key".into(),
                secret: SECRET.into(),
                credential_generation: 1,
            }),
            Ok(true),
        ),
        valid(&rpc::FirewallList {}, Ok(firewall())),
        valid(&rpc::FirewallAudit {}, Err("desk.audit: refused".into())),
        valid(&rpc::FirewallUfwPreflight {}, Ok(ufw_rules())),
        valid(
            &process_logs("worker"),
            Ok(rpc::ProcessLogsReply {
                unit: "worker".into(),
                output: "line\n".into(),
            }),
        ),
        valid(
            &rpc::ScheduleLogs {
                instance_id: Some(7),
                schedule_id: "nightly".into(),
                production: false,
                lines: 5,
                redact: vec![SECRET.into()],
            },
            Ok(rpc::ScheduleLogsReply {
                unit: "nightly".into(),
                output: "ran\n".into(),
                truncated: false,
            }),
        ),
        valid(&rpc::NodeDoctor {}, Ok(state(NODE))),
        valid(
            &rpc::ToolScan {},
            Ok(rpc::ToolScanReply {
                managers: Vec::new(),
            }),
        ),
        valid(
            &rpc::DatabaseTables { login: login() },
            Ok(rpc::TableNames {
                tables: vec!["shop".into()],
            }),
        ),
        valid(
            &rpc::DatabaseSchema { login: login() },
            Err("desk.schema: 10.44.0.9".into()),
        ),
        valid(
            &rpc::DatabaseQuery {
                login: login(),
                sql: "select 1".into(),
            },
            Ok(rows(8)),
        ),
        valid(
            &rpc::BrokerInspect {
                ports: vec![4222, 4253],
            },
            Ok(broker(&[4222, 4253])),
        ),
        valid(
            &rpc::OrderOutcome {
                id: "op.0".into(),
                wait_seconds: 5,
            },
            Ok(rpc::OrderOutcomeReply::Ended(ended("op.0"))),
        ),
        valid(
            &rpc::CancelOrder {
                id: "op.0".into(),
                kind: "node.converge".into(),
            },
            Ok(rpc::CancelOrderReply::Finished),
        ),
        valid(
            &rpc::DependencyScan {
                branch: Some("main".into()),
                instance_id: 41,
                production: false,
            },
            Ok(inventory(41)),
        ),
    ]
}

fn process_logs(name: &str) -> rpc::ProcessLogs {
    rpc::ProcessLogs {
        process_id: 1,
        name: name.into(),
        instance_id: None,
        production: false,
        runtime: rpc::ProcessRuntime::Systemd,
        lines: 5,
    }
}

/// Every kind that the node answers has exactly one valid call here. Those whose names stand apart from [`kind::ALL`] are calls
/// too.
fn assert_complete(calls: &[Case]) {
    let mut own: Vec<_> = calls.iter().map(|call| call.kind).collect();
    let mut all = [
        kind::ALL,
        &[
            rpc::OrderOutcome::KIND,
            rpc::CancelOrder::KIND,
            rpc::DependencyScan::KIND,
        ],
    ]
    .concat();
    own.sort_unstable();
    all.sort_unstable();
    assert_eq!(own, all);
}

/// The calls that fail, each with every word of its answer. No handler hears of what is no call of the node, or what it cannot
/// read.
fn failing_calls() -> [Case; 5] {
    let refused = |kind, params, why: &str| Case {
        kind,
        params,
        answer: Err(why.to_owned()),
        handled: false,
    };
    [
        // The handler panics.
        Case {
            handled: true,
            ..refused(
                kind::PROCESS_LOGS,
                serde_json::to_value(process_logs("panics")).unwrap(),
                "rpc.failed: the call panicked",
            )
        },
        refused(
            "instance.destroy",
            json!({"id": 7}),
            "rpc.unknown: no call instance.destroy",
        ),
        refused(
            kind::PROCESS_LOGS,
            json!({"name": "worker"}),
            "validation.failed: the process.logs call is unreadable: missing field `process_id`",
        ),
        refused(
            kind::TASK_WORK,
            json!({}),
            "validation.failed: the task.work call is unreadable: missing field `instance_id`",
        ),
        refused(
            kind::MODEL_CATALOG_DELIVER,
            json!({"catalog": SECRET}),
            "validation.failed: invalid model catalog delivery",
        ),
    ]
}

/// The answer to what is no request at all.
const NO_CALL: &str = "rpc.request_invalid: the request is not a call";

async fn over_bus(line: &Line, kind: &str, params: &Value) -> Vec<u8> {
    let request = rpc::Request {
        kind: kind.to_owned(),
        params: params.clone(),
    };
    let payload = request.encode().unwrap().to_vec();
    let subject = fleet::to_node(NODE, fleet::RPC);
    let answer = line.hub.call(&subject, payload.into(), SOON).await;
    answer.unwrap().to_vec()
}

fn said(answer: &[u8]) -> Result<Value, String> {
    let answer: Answer<Value> = serde_json::from_slice(answer).unwrap();
    answer.into_result()
}

/// Each kind reaches its own method, and the Hub gets what that says.
#[tokio::test(flavor = "multi_thread")]
async fn every_valid_call_reaches_its_handler_over_the_bus() {
    let line = Line::start().await;
    let desk = Arc::new(Desk::default());
    let _calls = serve_calls(&line.node, NODE, Arc::clone(&desk))
        .await
        .unwrap();
    let calls = valid_calls();
    assert_complete(&calls);
    for call in calls {
        let answer = said(&over_bus(&line, call.kind, &call.params).await);
        assert_eq!(answer, call.answer, "{}", call.kind);
        assert_eq!(desk.handled(), call.handlers(), "{}", call.kind);
    }
}

/// What is no call, or none that the node can read, is refused before any handler, and a handler that panics is a failed call. No
/// answer says more than its reason.
#[tokio::test(flavor = "multi_thread")]
async fn an_unknown_unreadable_or_panicking_call_fails_with_its_reason_alone() {
    let line = Line::start().await;
    let desk = Arc::new(Desk::default());
    let _calls = serve_calls(&line.node, NODE, Arc::clone(&desk))
        .await
        .unwrap();
    for call in failing_calls() {
        let answer = said(&over_bus(&line, call.kind, &call.params).await);
        assert_eq!(answer, call.answer, "{}", call.kind);
        assert_eq!(desk.handled(), call.handlers(), "{}", call.kind);
    }
    let subject = fleet::to_node(NODE, fleet::RPC);
    let malformed = line.hub.call(&subject, SECRET.into(), SOON).await.unwrap();
    assert_eq!(said(&malformed), Err(NO_CALL.into()));
    assert_eq!(desk.handled(), [""; 0]);
}

/// The same bytes come back over the bus and over a real `nats-server`: for a valid call of every kind, for one whose
/// handler panics, and for what is no call. Each is the whole answer that is due, and each handler hears of its call once each way.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_every_call_gets_the_same_answer_over_both() {
    let (line, nats) = tokio::join!(Line::start(), Nats::start());
    let desk = Arc::new(Desk::default());
    let _calls = serve_calls(&line.node, NODE, Arc::clone(&desk))
        .await
        .unwrap();
    let seal = Arc::new(SealKey::generate());
    let agent = async_nats::connect(&nats.url).await.unwrap();
    let hub = async_nats::connect(&nats.url).await.unwrap();
    let recipient = seal.public();
    let subject = orbit_proto::subject::rpc("orbit", NODE);
    tokio::spawn(rpc::serve(agent, "orbit", NODE, seal, Arc::clone(&desk)));
    let raw_over_nats = async |what: &str, payload: Bytes| {
        let answered = async {
            loop {
                match hub.request(subject.clone(), payload.clone()).await {
                    Ok(answer) => return answer.payload.to_vec(),
                    // The node does not listen yet, so nobody got it.
                    Err(error) => assert_eq!(
                        error.kind(),
                        async_nats::RequestErrorKind::NoResponders,
                        "{what}"
                    ),
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        tokio::time::timeout(SOON, answered).await.unwrap()
    };
    let over_nats = async |kind: &str, params: &Value| {
        let expires = chrono::Utc::now() + chrono::TimeDelta::minutes(1);
        let id = "rpc-synthetic".to_owned();
        let order =
            orbit_proto::Order::sealed(id, kind.into(), NODE, params, expires, &recipient).unwrap();
        raw_over_nats(kind, serde_json::to_vec(&order).unwrap().into()).await
    };
    let calls = valid_calls();
    assert_complete(&calls);
    for call in calls.into_iter().chain(failing_calls()) {
        let nats = over_nats(call.kind, &call.params).await;
        assert_eq!(said(&nats), call.answer, "{} over NATS", call.kind);
        assert_eq!(desk.handled(), call.handlers(), "{} over NATS", call.kind);
        let bus = over_bus(&line, call.kind, &call.params).await;
        assert_eq!(bus, nats, "{}", call.kind);
        assert_eq!(
            desk.handled(),
            call.handlers(),
            "{} over the bus",
            call.kind
        );
    }
    let nats = raw_over_nats("no call", SECRET.into()).await;
    assert_eq!(said(&nats), Err(NO_CALL.into()));
    let to_node = fleet::to_node(NODE, fleet::RPC);
    let bus = line.hub.call(&to_node, SECRET.into(), SOON).await.unwrap();
    assert_eq!(bus, nats);
    assert_eq!(desk.handled(), [""; 0]);
}

/// A call that began runs on when the Hub gives it up, and holds one of the slots until it ends.
#[tokio::test(flavor = "multi_thread")]
async fn at_most_so_many_calls_run_and_one_that_began_is_finished() {
    let line = Line::start().await;
    let go_on = Arc::new(Notify::new());
    let desk = Arc::new(Desk {
        go_on: Some(Arc::clone(&go_on)),
        ..Desk::default()
    });
    let _calls = serve_calls(&line.node, NODE, Arc::clone(&desk))
        .await
        .unwrap();
    let subject = fleet::to_node(NODE, fleet::RPC);
    let scan = Bytes::from(json!({"kind": kind::TOOL_SCAN, "params": {}}).to_string());
    let running = || desk.running.load(Ordering::SeqCst);
    let mut asked = tokio::task::JoinSet::new();
    for _ in 0..rpc::SLOTS {
        let (hub, subject, scan) = (line.hub.clone(), subject.clone(), scan.clone());
        asked.spawn(async move { hub.call(&subject, scan, Duration::from_secs(2)).await });
    }
    eventually("every slot is taken", || running() == rpc::SLOTS).await;
    // One more is given up while it waits, so it never begins.
    let late = line.hub.call(&subject, scan, Duration::from_millis(200));
    assert_eq!(late.await.unwrap_err().code(), Some(code::TIMEOUT));
    while let Some(answer) = asked.join_next().await {
        assert_eq!(answer.unwrap().unwrap_err().code(), Some(code::TIMEOUT));
    }
    assert_eq!(desk.ended.load(Ordering::SeqCst), 0);
    for _ in 0..rpc::SLOTS {
        go_on.notify_one();
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    eventually("the calls that began end", || {
        go_on.notify_one();
        desk.ended.load(Ordering::SeqCst) == rpc::SLOTS
    })
    .await;
    assert_eq!(running(), rpc::SLOTS);
}

/// However many ask about an order that goes on, the calls that do something get their slots. Each question is answered in the time that
/// it names, and nobody looks after that.
#[tokio::test(flavor = "multi_thread")]
async fn waiting_for_an_order_to_end_holds_up_no_call() {
    let line = Line::start().await;
    let desk = Arc::new(Desk::default());
    let _calls = serve_calls(&line.node, NODE, Arc::clone(&desk))
        .await
        .unwrap();
    let ask = json!({"id": "op.long", "wait_seconds": 3});
    let looks = || desk.looks.load(Ordering::SeqCst);
    let began = std::time::Instant::now();
    let asked = (0..2 * rpc::SLOTS).map(|_| over_bus(&line, rpc::OrderOutcome::KIND, &ask));
    let other = async {
        eventually("all of them look", || looks() >= 2 * rpc::SLOTS).await;
        let answer = over_bus(&line, kind::DOCKER_AVAILABLE, &Value::Null).await;
        (said(&answer), began.elapsed())
    };
    let (answers, (other, after)) = tokio::join!(futures::future::join_all(asked), other);
    assert_eq!(other, Ok(json!(true)));
    let waited = Duration::from_secs(3);
    assert!(after < waited, "it was held up for {after:?}");
    assert!(began.elapsed() >= waited);
    for answer in answers {
        assert_eq!(said(&answer), Ok(json!("running")));
    }
    let before = looks();
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(looks(), before);
}

/// Logs that a test writes. The request is the log's name.
#[derive(Default)]
struct Written {
    open: Arc<Mutex<Vec<String>>>,
}

struct Lines {
    name: String,
    left: Option<usize>,
    open: Arc<Mutex<Vec<String>>>,
}

impl Drop for Lines {
    fn drop(&mut self) {
        self.open.lock().unwrap().retain(|name| *name != self.name);
    }
}

impl Log for Lines {
    async fn next(&mut self) -> Option<Vec<u8>> {
        match &mut self.left {
            Some(0) => None,
            Some(left) => {
                *left -= 1;
                Some(vec![b'x'; 64 * 1024])
            }
            None => std::future::pending().await,
        }
    }
}

impl Logs for Written {
    type Log = Lines;
    async fn open(&self, request: Bytes) -> Result<Lines, String> {
        let name = String::from_utf8(request.to_vec()).unwrap();
        let left = match name.as_str() {
            "quiet" | "quiet too" => None,
            "endless" => Some(usize::MAX),
            "three" => Some(3),
            other => return Err(other.to_owned()),
        };
        self.open.lock().unwrap().push(name.clone());
        Ok(Lines {
            name,
            left,
            open: Arc::clone(&self.open),
        })
    }
}

async fn open(line: &Line, name: &str) -> LogReader {
    let subject = fleet::to_node(NODE, fleet::LOG);
    let mut log = line
        .hub
        .open_log(&subject, name.to_owned().into())
        .await
        .unwrap();
    let first = tokio::time::timeout(SOON, log.next()).await.unwrap();
    assert_eq!(first.unwrap(), Some(Bytes::new()), "{name} opened");
    log
}

#[tokio::test(flavor = "multi_thread")]
async fn a_log_begins_with_an_empty_frame_and_ends_or_is_refused_with_its_reason() {
    let line = Line::start().await;
    let _logs = serve_logs(&line.node, NODE, Arc::new(Written::default()))
        .await
        .unwrap();
    let mut log = open(&line, "three").await;
    for _ in 0..3 {
        assert_eq!(log.next().await.unwrap().unwrap().len(), 64 * 1024);
    }
    assert_eq!(log.next().await.unwrap(), None);

    let subject = fleet::to_node(NODE, fleet::LOG);
    for (reason, code, message) in [
        ("log.limit: too many", "log.limit", "too many"),
        (
            "process.target_inactive: container x is not running",
            "process.target_inactive",
            "container x is not running",
        ),
        // The Hub shows these as the node said them.
        (
            "process.not_found: no unit",
            "log.source_failed",
            "process.not_found: no unit",
        ),
        ("no colon", "log.source_failed", "no colon"),
    ] {
        let mut log = line.hub.open_log(&subject, reason.into()).await.unwrap();
        let refused = log.next().await.unwrap_err();
        assert_eq!(refused, Error::Refused(Refusal::new(code, message)));
    }
}

/// A reader that takes nothing holds up neither the other readers nor a call, and its source waits with it.
#[tokio::test(flavor = "multi_thread")]
async fn a_stalled_log_reader_delays_neither_another_reader_nor_a_call() {
    let line = Line::start().await;
    let _logs = serve_logs(&line.node, NODE, Arc::new(Written::default()))
        .await
        .unwrap();
    let _calls = serve_calls(&line.node, NODE, Arc::new(Desk::default()))
        .await
        .unwrap();
    let mut stalled = Vec::new();
    for _ in 0..4 {
        stalled.push(open(&line, "endless").await);
    }
    // Their windows fill up meanwhile.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let soon = Duration::from_secs(5);
    let reads = async {
        let mut log = open(&line, "endless").await;
        // More than the whole connection may hold for readers that stand still.
        for _ in 0..200 {
            log.next().await.unwrap().unwrap();
        }
        let call = over_bus(&line, kind::DOCKER_AVAILABLE, &Value::Null).await;
        assert_eq!(said(&call), Ok(json!(true)));
    };
    tokio::time::timeout(soon, reads)
        .await
        .expect("a stalled reader held it up");
}

/// The source ends when its reader closes the log, and when the connection is lost.
#[tokio::test(flavor = "multi_thread")]
async fn a_closed_log_and_a_lost_connection_end_the_source() {
    let mut line = Line::start().await;
    let logs = Arc::new(Written::default());
    let sources = Arc::clone(&logs.open);
    let running = || sources.lock().unwrap().clone();
    let _logs = serve_logs(&line.node, NODE, logs).await.unwrap();
    let first = open(&line, "quiet").await;
    let mut second = open(&line, "quiet too").await;
    assert_eq!(running(), ["quiet", "quiet too"]);
    drop(first);
    eventually("the closed log's source ends", || {
        running() == ["quiet too"]
    })
    .await;

    line.cut().await;
    eventually("the lost log's source ends", || running().is_empty()).await;
    assert!(matches!(second.next().await, Err(Error::Lost(_))));
    // It is served again over the next connection.
    line.mend().await;
    let again = async {
        loop {
            let subject = fleet::to_node(NODE, fleet::LOG);
            let log = line.hub.open_log(&subject, "three".into()).await;
            if let Ok(mut log) = log
                && log.next().await.is_ok()
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    tokio::time::timeout(SOON, again).await.unwrap();
}

/// Whoever is not the Hub gets no answer, even where a bus would let it ask.
#[test]
fn only_the_hub_is_answered() {
    let request = |from| Request {
        subject: fleet::to_node(NODE, fleet::RPC),
        from,
        generation: Default::default(),
        payload: Bytes::new(),
    };
    assert_eq!(of_the_hub(&request(Principal::Hub)), Ok(()));
    let node = of_the_hub(&request(Principal::Node(NODE.into())));
    assert_eq!(node.unwrap_err().code, code::FORBIDDEN);
}

/// Neither a call, nor its answer, nor a line of a log is ever logged.
#[tokio::test]
async fn no_log_shows_what_a_call_or_a_live_log_holds() {
    let (log, _logging) = logs();
    let line = Line::start().await;
    let _calls = serve_calls(&line.node, NODE, Arc::new(Desk::default()))
        .await
        .unwrap();
    let _logs = serve_logs(&line.node, NODE, Arc::new(Written::default()))
        .await
        .unwrap();
    for call in valid_calls().into_iter().chain(failing_calls()) {
        let answer = said(&over_bus(&line, call.kind, &call.params).await);
        assert_eq!(answer, call.answer, "{}", call.kind);
    }
    let wrong = json!({"login": SECRET});
    let refused = said(&over_bus(&line, kind::DATABASE_QUERY, &wrong).await);
    assert!(refused.unwrap_err().starts_with("validation.failed: "));
    let subject = fleet::to_node(NODE, fleet::LOG);
    let mut refused = line.hub.open_log(&subject, SECRET.into()).await.unwrap();
    assert!(refused.next().await.is_err());
    let logged = String::from_utf8_lossy(&log.lock().unwrap()).into_owned();
    assert!(!logged.is_empty() && !logged.contains(SECRET), "{logged}");
}
