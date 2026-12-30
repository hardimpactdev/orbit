use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use orbit_bus_client::client::LogReader;
use orbit_proto::rpc::{Answer, kind};
use orbit_proto::seal::SealKey;
use serde_json::{Value, json};
use tokio::sync::Notify;

use super::*;
use crate::test_bus::{Line, NODE, SOON, eventually, logs};
use crate::test_nats::Nats;

const SECRET: &str = "synthetic-hunter2";

/// Decides every kind of call: most fail with a word of their own, so that no two are alike.
#[derive(Default)]
struct Desk {
    /// Holds each `tool.scan` until it is told to go on.
    go_on: Option<Arc<Notify>>,
    running: AtomicUsize,
    ended: AtomicUsize,
}

fn own(what: &str) -> String {
    format!("desk.{what}: refused")
}

impl rpc::Handler for Desk {
    async fn model_catalog_deliver(
        &self,
        _: rpc::ModelCatalogDeliver,
    ) -> Result<rpc::ModelCatalogReply, String> {
        Err(own("model_catalog"))
    }
    async fn annotation_deliver(
        &self,
        _: rpc::AnnotationDeliver,
    ) -> Result<rpc::AnnotationDeliverReply, String> {
        Err(own("annotation"))
    }
    async fn task_turn(&self, _: rpc::TaskTurn) -> Result<rpc::TaskTurnReply, String> {
        Err(own("task_turn"))
    }
    async fn task_metrics(&self, _: rpc::TaskMetrics) -> Result<rpc::TaskMetricsReply, String> {
        Err(own("task_metrics"))
    }
    async fn task_receipt(
        &self,
        _: rpc::TaskReceipt,
    ) -> Result<orbit_proto::conn::ReceiptFile, String> {
        Err(own("task_receipt"))
    }
    async fn task_work(&self, _: rpc::TaskWork) -> Result<orbit_proto::conn::Work, String> {
        Err(own("task_work"))
    }
    async fn task_history(&self, _: rpc::TaskHistory) -> Result<rpc::TaskHistoryReply, String> {
        Err(own("task_history"))
    }
    fn docker_process_state(
        &self,
        call: rpc::DockerProcessState,
    ) -> Result<Option<String>, String> {
        Ok(Some(call.name))
    }
    fn docker_available(&self, _: rpc::DockerAvailable) -> Result<bool, String> {
        Ok(true)
    }
    async fn caddy_metrics_discovery(
        &self,
        _: rpc::CaddyMetricsDiscovery,
    ) -> Result<Option<orbit_proto::metrics::CaddyMetricsTargets>, String> {
        Ok(None)
    }
    fn cancel_order(&self, _: rpc::CancelOrder) -> Result<rpc::CancelOrderReply, String> {
        Ok(rpc::CancelOrderReply::Finished)
    }
    fn websocket_health(&self, _: rpc::WebsocketHealth) -> Result<bool, String> {
        Ok(true)
    }
    fn firewall_list(&self, _: rpc::FirewallList) -> Result<orbit_proto::firewall::Report, String> {
        Err(own("firewall_list"))
    }
    fn firewall_audit(
        &self,
        _: rpc::FirewallAudit,
    ) -> Result<orbit_proto::firewall::audit::Audit, String> {
        Err(own("firewall_audit"))
    }
    fn process_logs(&self, call: rpc::ProcessLogs) -> Result<rpc::ProcessLogsReply, String> {
        assert_ne!(call.name, "panics", "synthetic");
        Ok(rpc::ProcessLogsReply {
            unit: call.name,
            output: "line\n".into(),
        })
    }
    fn schedule_logs(&self, _: rpc::ScheduleLogs) -> Result<rpc::ScheduleLogsReply, String> {
        Err(own("schedule_logs"))
    }
    fn dependency_scan(
        &self,
        _: rpc::DependencyScan,
    ) -> Result<orbit_proto::dependencies::Inventory, String> {
        Err(own("dependency_scan"))
    }
    fn node_doctor(&self, _: rpc::NodeDoctor) -> Result<orbit_proto::state::NodeState, String> {
        Err(own("node_doctor"))
    }
    fn tool_scan(&self, _: rpc::ToolScan) -> Result<rpc::ToolScanReply, String> {
        self.running.fetch_add(1, Ordering::SeqCst);
        if let Some(go_on) = &self.go_on {
            tokio::runtime::Handle::current().block_on(go_on.notified());
        }
        self.ended.fetch_add(1, Ordering::SeqCst);
        Err(own("tool_scan"))
    }
    fn broker_inspect(&self, _: rpc::BrokerInspect) -> Result<rpc::BrokerInspection, String> {
        Err(own("broker_inspect"))
    }
    fn database_tables(&self, _: rpc::DatabaseTables) -> Result<rpc::TableNames, String> {
        Err(own("database_tables"))
    }
    fn database_schema(&self, _: rpc::DatabaseSchema) -> Result<rpc::SchemaTables, String> {
        Err(own("database_schema"))
    }
    fn database_query(&self, call: rpc::DatabaseQuery) -> Result<rpc::QueryRows, String> {
        Err(format!("desk.database_query: {} rows", call.sql.len()))
    }
}

/// Params for every kind of call that the handler reads, by kind.
fn params(kind: &str) -> Value {
    let id = uuid::Uuid::nil();
    let login = json!({
        "driver": "pgsql", "address": "10.44.0.9", "port": 5432, "database": "shop", "username": "shop",
        "password": SECRET,
    });
    match kind {
        kind::DOCKER_AVAILABLE | kind::CADDY_METRICS_DISCOVERY => Value::Null,
        kind::DOCKER_PROCESS_STATE => json!({"id": 1, "name": "worker"}),
        kind::PROCESS_LOGS => {
            json!({"process_id": 1, "name": "worker", "runtime": "systemd", "lines": 5})
        }
        kind::TASK_RECEIPT => json!({"instance_id": 1, "handoff": id}),
        kind::DATABASE_TABLES | kind::DATABASE_SCHEMA => json!({"login": login}),
        kind::DATABASE_QUERY => json!({"login": login, "sql": "select 1"}),
        <rpc::CancelOrder as rpc::Call>::KIND => json!({"id": "op.0", "kind": "node.converge"}),
        <rpc::DependencyScan as rpc::Call>::KIND => json!({"instance_id": 1, "production": false}),
        // Some of these are no such call: that is an answer too.
        _ => json!({}),
    }
}

fn calls() -> Vec<(String, Value)> {
    let more = [
        <rpc::CancelOrder as rpc::Call>::KIND,
        <rpc::DependencyScan as rpc::Call>::KIND,
    ];
    let mut calls: Vec<_> = kind::ALL
        .iter()
        .chain(&more)
        .map(|kind| ((*kind).to_owned(), params(kind)))
        .collect();
    calls.push(("instance.destroy".into(), json!({"id": 7})));
    calls.push((kind::PROCESS_LOGS.into(), json!({"name": "worker"})));
    let mut panics = params(kind::PROCESS_LOGS);
    panics["name"] = json!("panics");
    calls.push((kind::PROCESS_LOGS.into(), panics));
    calls
}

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

/// Each kind reaches its own method, and what is none is refused in words that hold nothing of it.
#[tokio::test(flavor = "multi_thread")]
async fn every_call_is_answered_and_an_unknown_one_is_refused() {
    let line = Line::start().await;
    let _calls = serve_calls(&line.node, NODE, Arc::new(Desk::default()))
        .await
        .unwrap();
    let mut answers = Vec::new();
    for (kind, params) in calls() {
        answers.push((kind.clone(), said(&over_bus(&line, &kind, &params).await)));
    }
    let of = |kind: &str| &answers.iter().find(|(own, _)| own == kind).unwrap().1;
    for kind in kind::ALL {
        let unread = matches!(of(kind), Err(why) if why.starts_with("rpc."));
        assert!(!unread, "{kind}: {:?}", of(kind));
    }
    assert_eq!(of(kind::DOCKER_PROCESS_STATE), &Ok(json!("worker")));
    assert_eq!(
        of(kind::PROCESS_LOGS),
        &Ok(json!({"unit": "worker", "output": "line\n"}))
    );
    assert_eq!(of(kind::TOOL_SCAN), &Err(own("tool_scan")));
    assert_eq!(
        of("instance.destroy"),
        &Err("rpc.unknown: no call instance.destroy".into())
    );
    assert_eq!(
        answers.last().unwrap().1,
        Err("rpc.failed: the call panicked".into())
    );
    let subject = fleet::to_node(NODE, fleet::RPC);
    let malformed = line.hub.call(&subject, SECRET.into(), SOON).await.unwrap();
    assert_eq!(
        said(&malformed),
        Err("rpc.request_invalid: the request is not a call".into())
    );
}

/// The same bytes come back over the bus and over a real `nats-server`, for every kind and for what is none.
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
    tokio::spawn(rpc::serve(agent.clone(), "orbit", NODE, seal, desk));
    let mut compared = 0;
    for (kind, params) in calls() {
        let expires = chrono::Utc::now() + chrono::TimeDelta::minutes(1);
        let id = format!("rpc-{compared}");
        let order =
            orbit_proto::Order::sealed(id, kind.clone(), NODE, &params, expires, &recipient)
                .unwrap();
        let order = serde_json::to_vec(&order).unwrap();
        let subject = orbit_proto::subject::rpc("orbit", NODE);
        // The first one may come before the node listens.
        let over_nats = loop {
            let answer = hub.request(subject.clone(), order.clone().into()).await;
            match answer {
                Ok(answer) => break answer.payload.to_vec(),
                Err(_) => tokio::time::sleep(Duration::from_millis(20)).await,
            }
        };
        assert_eq!(over_bus(&line, &kind, &params).await, over_nats, "{kind}");
        compared += 1;
    }
    assert_eq!(compared, kind::ALL.len() + 5);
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
    let query = params(kind::DATABASE_QUERY);
    assert!(said(&over_bus(&line, kind::DATABASE_QUERY, &query).await).is_err());
    let wrong = json!({"login": SECRET});
    over_bus(&line, kind::DATABASE_QUERY, &wrong).await;
    let subject = fleet::to_node(NODE, fleet::LOG);
    let mut refused = line.hub.open_log(&subject, SECRET.into()).await.unwrap();
    assert!(refused.next().await.is_err());
    let logged = String::from_utf8_lossy(&log.lock().unwrap()).into_owned();
    assert!(!logged.is_empty() && !logged.contains(SECRET), "{logged}");
}
