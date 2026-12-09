use std::sync::Arc;

use axum::{
    Json, Router,
    extract::{Path, Query},
    http::{HeaderMap, header},
    response::IntoResponse,
    routing::{get, post},
};
use chrono::{TimeDelta, Utc};
use orbit_proto::{
    dependencies::{Inventory, Lockfile},
    rpc,
};
use serde::Deserialize;

use super::{
    Method, StatusCode, TestState, Value, call, code, create_project, enable_factory, json, state,
    tool, tool_names,
};
use crate::{
    bus::Bus,
    db::{self, instances},
    github::{tests::TEST_KEY, token::cache_tests::store_app},
    nats_auth::tests::Live,
};

const PROJECT_PATH: &str = "/api/v1/projects/probe-project/dependencies";
const PROJECT_TOOL: &str = "project-dependencies-show";
const INSTANCE_TOOL: &str = "instance-dependencies-show";
const NODE: &str = "dependencies-dev";
const COMMIT: &str = "1111111111111111111111111111111111111111";
const COMPOSER: &[u8] =
    include_bytes!("../../../../proto/tests/fixtures/dependencies/composer.lock");
const CARGO: &[u8] = include_bytes!("../../../../proto/tests/fixtures/dependencies/Cargo.lock");

#[derive(Deserialize)]
struct GitRef {
    #[serde(rename = "ref")]
    commit: String,
}

fn require_app(headers: &HeaderMap) {
    assert!(
        headers[header::AUTHORIZATION]
            .to_str()
            .unwrap()
            .starts_with("Bearer ey")
    );
}

fn require_installation(headers: &HeaderMap) {
    assert_eq!(
        headers[header::AUTHORIZATION],
        "Bearer ghs_contents_fixture"
    );
}

async fn mock_sources() -> (String, tokio::task::JoinHandle<()>) {
    let source = Router::new()
        .route("/repos/acme/probe-project/installation", get(|headers: HeaderMap| async move {
            require_app(&headers);
            Json(json!({"id": 5, "permissions":{"contents":"read"}}))
        }))
        .route("/app/installations/5/access_tokens", post(|headers: HeaderMap, Json(body): Json<Value>| async move {
            require_app(&headers);
            assert_eq!(body["repositories"], json!(["probe-project"]));
            assert_eq!(body["permissions"], json!({"contents":"read"}));
            Json(json!({
                "token":"ghs_contents_fixture", "permissions":{"contents":"read","metadata":"read"},
                "expires_at":(Utc::now() + TimeDelta::minutes(55)).to_rfc3339(),
            }))
        }))
        .route("/repos/acme/probe-project", get(|headers: HeaderMap| async move {
            require_installation(&headers);
            Json(json!({"default_branch":"main"}))
        }))
        .route("/repos/acme/probe-project/commits/main", get(|headers: HeaderMap| async move {
            require_installation(&headers);
            Json(json!({"sha":COMMIT}))
        }))
        .route("/repos/acme/probe-project/contents/{file}", get(
            |headers: HeaderMap, Path(file): Path<String>, Query(reference): Query<GitRef>| async move {
                require_installation(&headers);
                assert_eq!(headers[header::ACCEPT], "application/vnd.github.raw+json");
                assert_eq!(reference.commit, COMMIT);
                match file.as_str() {
                    "composer.lock" => COMPOSER.into_response(),
                    _ => StatusCode::NOT_FOUND.into_response(),
                }
            },
        ))
        .route("/querybatch", post(|headers: HeaderMap, Json(body): Json<Value>| async move {
            assert!(!headers.contains_key(header::AUTHORIZATION));
            let results = body["queries"].as_array().unwrap().iter().map(|query| {
                let package = &query["package"];
                match (package["ecosystem"].as_str(), package["name"].as_str(), query["version"].as_str()) {
                    (Some("Packagist"), Some("psr/log"), Some("3.0.2")) => json!({"vulns":[{"id":"GHSA-composer-fixture"}]}),
                    (Some("Packagist"), Some("psr/container"), Some("2.0.2")) => json!({}),
                    (Some("crates.io"), Some("itoa"), Some("1.0.15")) => json!({"vulns":[{"id":"RUSTSEC-2000-0001"}]}),
                    (Some("crates.io"), Some("ryu"), Some("1.0.20")) => json!({}),
                    _ => panic!("unexpected advisory query: {query}"),
                }
            }).collect::<Vec<_>>();
            Json(json!({"results":results}))
        }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, source).await.unwrap() });
    (api, server)
}

async fn operation_count() -> i64 {
    db::sql("SELECT count(*) FROM operations")
        .unwrap()
        .scalar()
        .await
        .unwrap()
        .unwrap()
}

async fn assert_disabled(s: &TestState, path: &str, name: &str, args: Value) {
    assert!(!tool_names(s).await.iter().any(|entry| entry == name));
    let (status, body) = call(s, Method::GET, path, None).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(code(&body), "extension.disabled");
    let (body, is_error) = tool(s, name, args).await;
    assert!(is_error);
    assert_eq!(body["status"], 409);
    assert_eq!(code(&body), "extension.disabled");
}

#[tokio::test]
async fn factory_project_dependencies_read_github_and_advisories_over_http_and_mcp() {
    let (api, server) = mock_sources().await;
    let origin = api.clone();
    let app = crate::app::testing_mcp_from(
        crate::app::testing_builder(move |state| {
            state.github_api = origin.clone().into();
        })
        .with_envs([("ORBIT_FACTORY_OSV_QUERY_URL", format!("{api}/querybatch"))]),
    );
    app.scope(async || {
        let s = state(&app).await;
        assert_disabled(&s, PROJECT_PATH, PROJECT_TOOL, json!({"project":"probe-project"})).await;
        assert_disabled(&s, "/api/v1/instances/1/dependencies", INSTANCE_TOOL, json!({"instance":1})).await;
        enable_factory(&s).await;
        let project_id = create_project(&s).await;
        store_app(TEST_KEY).await;
        let before = operation_count().await;
        let (status, http) = call(&s, Method::GET, PROJECT_PATH, None).await;
        assert_eq!(status, StatusCode::OK, "{http}");
        assert_eq!(http, json!({"data":{
            "source":{"type":"project","project_id":project_id,"branch":"main","commit":COMMIT},
            "lockfiles":["composer.lock"],
            "packages":[
                {"ecosystem":"composer","name":"psr/container","version":"2.0.2","advisory_ids":[]},
                {"ecosystem":"composer","name":"psr/log","version":"3.0.2","advisory_ids":["GHSA-composer-fixture"]},
            ]
        }}));
        assert!(tool_names(&s).await.contains(&PROJECT_TOOL.to_owned()));
        assert_eq!(tool(&s, PROJECT_TOOL, json!({"project":"probe-project"})).await, (http, false));
        assert_eq!(operation_count().await, before);
    }).await;
    server.abort();
}

struct Workspace(u64);

impl rpc::Handler for Workspace {
    fn dependency_scan(&self, call: rpc::DependencyScan) -> Result<Inventory, String> {
        assert_eq!(call.instance_id, self.0);
        assert!(!call.production);
        orbit_agent::dependencies::scan(
            |file| Ok((file == Lockfile::Cargo).then(|| CARGO.to_vec())),
        )
    }

    fn process_logs(&self, _: rpc::ProcessLogs) -> Result<rpc::ProcessLogsReply, String> {
        unreachable!()
    }
    fn schedule_logs(&self, _: rpc::ScheduleLogs) -> Result<rpc::ScheduleLogsReply, String> {
        unreachable!()
    }
    fn tool_scan(&self, _: rpc::ToolScan) -> Result<rpc::ToolScanReply, String> {
        unreachable!()
    }
    fn database_tables(&self, _: rpc::DatabaseTables) -> Result<rpc::TableNames, String> {
        unreachable!()
    }
    fn database_schema(&self, _: rpc::DatabaseSchema) -> Result<rpc::SchemaTables, String> {
        unreachable!()
    }
    fn database_query(&self, _: rpc::DatabaseQuery) -> Result<rpc::QueryRows, String> {
        unreachable!()
    }
}

#[tokio::test]
async fn factory_instance_dependencies_round_trip_through_the_agent_rpc() {
    let node_key = nkeys::KeyPair::new_user();
    let Some(live) = Live::start(&[(NODE, &node_key)]).await else {
        return;
    };
    let (api, server) = mock_sources().await;
    let nats = live.gateway.clone();
    let app = crate::app::testing_mcp_from(
        crate::app::testing_builder(move |state| {
            state.nats = nats.clone();
            state.subject_prefix = "omega".into();
            state.bus = Arc::new(Bus::new(nats.clone(), "omega"));
        })
        .with_envs([("ORBIT_FACTORY_OSV_QUERY_URL", format!("{api}/querybatch"))]),
    );
    app.scope(async || {
        let s = state(&app).await;
        enable_factory(&s).await;
        let project = create_project(&s).await;
        let now = Utc::now();
        db::insert_node(NODE, "10.44.0.42", &["app-dev".to_owned()], now).await.unwrap();
        let seal = Arc::new(orbit_proto::seal::SealKey::generate());
        db::record_seal_key(NODE, &seal.public()).await.unwrap();
        let instance = instances::insert(&instances::NewInstance {
            project_id: project, node: NODE.into(), name: "work".into(), branch: Some("work".into()),
            root: None, domain: None, source_instance_id: None, environment: Default::default(),
        }, now).await.unwrap();
        let path = format!("/api/v1/instances/{}/dependencies", instance.id);
        let client = live.node(NODE, &node_key).await;
        let subscriber = rpc::serve(client.clone(), "omega", NODE, seal, Arc::new(Workspace(instance.id.try_into().unwrap())));
        tokio::pin!(subscriber);
        tokio::select! {
            biased;
            result = &mut subscriber => panic!("agent's call server ended: {result:?}"),
            () = async {
                client.flush().await.unwrap();
                let before = operation_count().await;
                let (status, http) = call(&s, Method::GET, &path, None).await;
                assert_eq!(status, StatusCode::OK, "{http}");
                assert_eq!(http, json!({"data":{
                    "source":{"type":"instance","project_id":project,"instance_id":instance.id,"branch":"work"},
                    "lockfiles":["Cargo.lock"],
                    "packages":[
                        {"ecosystem":"cargo","name":"itoa","version":"1.0.15","advisory_ids":["RUSTSEC-2000-0001"]},
                        {"ecosystem":"cargo","name":"ryu","version":"1.0.20","advisory_ids":[]},
                    ]
                }}));
                let args = json!({"instance":instance.id});
                assert_eq!(tool(&s, INSTANCE_TOOL, args).await, (http, false));
                assert_eq!(operation_count().await, before);
            } => {}
        }
    }).await;
    server.abort();
    assert!(live.violations().is_empty(), "{:?}", live.violations());
}
