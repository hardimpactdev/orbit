use axum::http::StatusCode;
use laravel::Application;
use serde_json::{Value, json};

use crate::api::tests::{GatewayRequests as _, record_serving};

const NODE: &str = "metrics-node";
const PATH: &str = "/api/v1/nodes/metrics-node/metrics";
const FRESH: &str = "/api/v1/nodes/metrics-node/metrics?fresh=true";

async fn get(app: &Application, uri: &str) -> (StatusCode, Value) {
    let response = app.get(uri).await;
    (
        response.status(),
        serde_json::from_str(&response.text()).unwrap(),
    )
}

async fn tool(app: &Application) -> (bool, Value) {
    let response = app
        .post("/mcp")
        .json(json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": "node-metrics", "arguments": {"node": NODE, "fresh": true}},
        }))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let response: Value = serde_json::from_str(&response.text()).unwrap();
    let result = &response["result"];
    (
        result["isError"].as_bool().unwrap(),
        serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap(),
    )
}

async fn enable(app: &Application) {
    app.post("/api/v1/extensions/metrics/enable")
        .await
        .assert_ok();
}

#[laravel::test(app = crate::app::testing_mcp)]
async fn node_metrics_gate_and_errors_follow_the_http_and_mcp_contract(app: Application) {
    record_serving().await;
    let (status, body) = get(&app, PATH).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"]["code"], "extension.disabled");
    let (is_error, body) = tool(&app).await;
    assert!(is_error);
    assert_eq!(body["status"], 409);
    assert_eq!(body["error"]["code"], "extension.disabled");

    enable(&app).await;
    let (status, body) = get(&app, PATH).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"]["code"], "not_found");

    crate::db::insert_node(NODE, "10.44.0.52", &[], chrono::Utc::now())
        .await
        .unwrap();
    let (status, body) = get(&app, &format!("{PATH}?fresh=invalid")).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"]["code"], "validation.failed");

    let (status, body) = get(&app, FRESH).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body["error"]["code"], "node.offline");
}

#[cfg(target_os = "linux")]
mod live {
    use std::{
        sync::Arc,
        time::{Duration, Instant},
    };

    use chrono::Utc;
    use orbit_agent::node_metrics::{Sampler, Sources};
    use orbit_proto::{
        kv,
        metrics::{ByteUsage, ContainerRuntime, ContainerUsage, NodeMetrics, StoragePoolUsage},
        rpc::{
            self, DatabaseQuery, DatabaseSchema, DatabaseTables, Handler, ProcessLogs,
            ProcessLogsReply, QueryRows, SampleNodeMetrics, ScheduleLogs, ScheduleLogsReply,
            SchemaTables, TableNames, ToolScan, ToolScanReply,
        },
        seal::SealKey,
        state::NodeState,
    };

    use super::*;
    use crate::{api::tests::state, bus::Bus, db, nats_auth::tests::Live, presence};

    struct Agent(Arc<Sampler>);

    impl Handler for Agent {
        async fn node_metrics(&self, _: SampleNodeMetrics) -> Result<NodeMetrics, String> {
            self.0.sample(Sources::default()).await
        }

        fn process_logs(&self, _: ProcessLogs) -> Result<ProcessLogsReply, String> {
            unreachable!()
        }

        fn schedule_logs(&self, _: ScheduleLogs) -> Result<ScheduleLogsReply, String> {
            unreachable!()
        }

        fn tool_scan(&self, _: ToolScan) -> Result<ToolScanReply, String> {
            unreachable!()
        }

        fn database_tables(&self, _: DatabaseTables) -> Result<TableNames, String> {
            unreachable!()
        }

        fn database_schema(&self, _: DatabaseSchema) -> Result<SchemaTables, String> {
            unreachable!()
        }

        fn database_query(&self, _: DatabaseQuery) -> Result<QueryRows, String> {
            unreachable!()
        }
    }

    async fn fast<T>(request: impl Future<Output = T>) -> T {
        let start = Instant::now();
        let response = tokio::time::timeout(Duration::from_secs(1), request)
            .await
            .unwrap();
        assert!(start.elapsed() < Duration::from_secs(1));
        response
    }

    #[tokio::test]
    async fn node_metrics_reads_live_nats_kv_and_sealed_agent_rpc_in_under_a_second() {
        let key = nkeys::KeyPair::new_user();
        let Some(nats) = Live::start(&[(NODE, &key)]).await else {
            return;
        };
        let gateway = nats.gateway.clone();
        let app = crate::app::testing_mcp_with(move |state| {
            state.nats = gateway.clone();
            state.subject_prefix = "omega".into();
            state.bus = Arc::new(Bus::new(gateway.clone(), "omega"));
        });
        tokio::time::timeout(
            Duration::from_secs(20),
            app.scope(async || {
                record_serving().await;
                enable(&app).await;
                db::insert_node(NODE, "10.44.0.52", &[], Utc::now())
                    .await
                    .unwrap();
                db::set_nats_key(NODE, &key.public_key()).await.unwrap();

                let state = state(&app).await;
                let (presence_kv, state_kv) =
                    presence::buckets(&state.nats, "omega").await.unwrap();
                let client = nats.node(NODE, &key).await;
                let js = async_nats::jetstream::new(client.clone());
                let seal = Arc::new(SealKey::generate());
                let mut beat = presence::test_beat(NODE);
                beat.seal_key = seal.public();
                kv::put(
                    &js,
                    kv::presence_subject("omega", NODE),
                    serde_json::to_vec(&beat).unwrap(),
                )
                .await
                .unwrap();
                presence::start(&state).await.unwrap();

                let (status, body) = fast(get(&app, PATH)).await;
                assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
                assert_eq!(body["error"]["code"], "node.metrics_unavailable");
                let (status, body) = fast(get(&app, FRESH)).await;
                assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
                assert_eq!(body["error"]["code"], "node.offline");

                let sampler = Arc::new(Sampler::new());
                let mut recorded = sampler.sample(Sources::default()).await.unwrap();
                recorded.cores = vec![Some(0.25), None];
                recorded.storage_pools.push(StoragePoolUsage {
                    name: "omega-instances".into(),
                    driver: "zfs".into(),
                    space: ByteUsage {
                        used: 100,
                        total: 1024,
                    },
                });
                recorded.containers.push(ContainerUsage {
                    runtime: ContainerRuntime::Incus,
                    name: "orbit-i1".into(),
                    project: Some("omega-instances".into()),
                    cpu_usage_ns: Some(50),
                    memory_used_bytes: Some(256),
                    disk_used_bytes: Some(100),
                });
                let report: NodeState = serde_json::from_value(json!({
                    "node": NODE, "observed_at": recorded.observed_at, "roles": {},
                    "tools": {}, "settings": "", "metrics": recorded,
                }))
                .unwrap();
                kv::put(
                    &js,
                    kv::node_state_subject("omega", NODE),
                    serde_json::to_vec(&report).unwrap(),
                )
                .await
                .unwrap();
                let (status, body) = fast(get(&app, PATH)).await;
                assert_eq!(status, StatusCode::OK, "{body}");
                assert_eq!(body["data"]["node_name"], NODE);
                assert_eq!(
                    serde_json::from_value::<NodeMetrics>(body["data"].clone()).unwrap(),
                    recorded
                );

                let mut server = Box::pin(rpc::serve(
                    client.clone(),
                    "omega",
                    NODE,
                    seal,
                    Arc::new(Agent(sampler)),
                ));
                // Queue the subscription on its connection before sending the same-connection barrier.
                assert!(futures::poll!(&mut server).is_pending());
                Live::node_synced(&client, NODE).await;
                let server = tokio::spawn(server);
                let (status, body) = fast(get(&app, FRESH)).await;
                assert_eq!(status, StatusCode::OK, "{body}");
                let sampled: NodeMetrics = serde_json::from_value(body["data"].clone()).unwrap();
                assert!(sampled.observed_at > recorded.observed_at);
                assert!(sampled.memory.total > 0);
                assert!(!sampled.cores.is_empty());
                assert!(sampled.disks.iter().any(|disk| disk.mount == "/"));
                let (is_error, body) = fast(tool(&app)).await;
                assert!(!is_error, "{body}");
                let sampled_again: NodeMetrics =
                    serde_json::from_value(body["data"].clone()).unwrap();
                assert!(sampled_again.observed_at > sampled.observed_at);

                let mut changes = state.presence.changes();
                presence_kv.delete(NODE).await.unwrap();
                changes
                    .wait_for(|_| !state.presence.is_online(NODE))
                    .await
                    .unwrap();
                assert!(
                    state_kv.get(NODE).await.unwrap().is_some(),
                    "the KV sample remains"
                );
                for path in [PATH, FRESH] {
                    let (status, body) = fast(get(&app, path)).await;
                    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
                    assert_eq!(body["error"]["code"], "node.offline");
                }
                assert_eq!(
                    db::sql("SELECT count(*) FROM operations")
                        .unwrap()
                        .scalar::<i64>()
                        .await
                        .unwrap(),
                    Some(0)
                );
                assert!(nats.violations().is_empty(), "{:?}", nats.violations());
                server.abort();
            }),
        )
        .await
        .unwrap();
    }
}
