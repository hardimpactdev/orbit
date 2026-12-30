use orbit_hub_test_support::github::{TEST_KEY, store_app};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::{HeaderMap, Uri, header},
    response::IntoResponse,
    routing::{get, post},
};
use chrono::{TimeDelta, Utc};
use orbit_extension::{Host, OperationStatus};
use orbit_proto::{
    dependencies::{Inventory, Lockfile},
    rpc,
};
use serde::Deserialize;

use super::{
    Method, StatusCode, TestState, Value, call, code, create_project, enable_tasks, json,
    patch_project, state, switch, tool, tool_names,
};
use crate::{
    bus::Bus,
    db::{self, instances},
    nats_auth::tests::Live,
};

const PROJECT_PATH: &str = "/api/v1/projects/probe-project/dependencies";
const PROJECT_TOOL: &str = "project-dependencies-show";
const INSTANCE_TOOL: &str = "instance-dependencies-show";
const NODE: &str = "dependencies-dev";
const COMMIT: &str = "1111111111111111111111111111111111111111";
const NEXT_COMMIT: &str = "2222222222222222222222222222222222222222";
const COMPOSER: &[u8] =
    include_bytes!("../../../../proto/tests/fixtures/dependencies/composer.lock");
const CARGO: &[u8] = include_bytes!("../../../../proto/tests/fixtures/dependencies/Cargo.lock");
const NPM: &str = r#"{"lockfileVersion":3,"packages":{
    "":{"version":"1.0.0"},"node_modules/@acme/tool":{"version":"1.3.0"}
}}"#;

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

#[derive(Default)]
struct Sources {
    mixed_lockfiles: bool,
    extra_npm_packages: usize,
    new_commit: AtomicBool,
    provider_revision: AtomicUsize,
    scans: AtomicUsize,
}

impl Sources {
    fn commit(&self) -> &'static str {
        if self.new_commit.load(Ordering::Relaxed) {
            NEXT_COMMIT
        } else {
            COMMIT
        }
    }
}

async fn mock_sources(fixtures: Arc<Sources>) -> (String, tokio::task::JoinHandle<()>) {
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
        .route("/repos/acme/probe-project/commits/main", get(|State(fixtures): State<Arc<Sources>>, headers: HeaderMap| async move {
            require_installation(&headers);
            fixtures.scans.fetch_add(1, Ordering::Relaxed);
            Json(json!({"sha":fixtures.commit()}))
        }))
        .route("/repos/acme/probe-project/contents/{file}", get(
            |State(fixtures): State<Arc<Sources>>, headers: HeaderMap, Path(file): Path<String>, Query(reference): Query<GitRef>| async move {
                require_installation(&headers);
                assert_eq!(headers[header::ACCEPT], "application/vnd.github.raw+json");
                assert_eq!(reference.commit, fixtures.commit());
                if fixtures.provider_revision.load(Ordering::Relaxed) == 3 {
                    return StatusCode::NOT_FOUND.into_response();
                }
                match file.as_str() {
                    "composer.lock" => COMPOSER.into_response(),
                    "Cargo.lock" if fixtures.mixed_lockfiles => CARGO.into_response(),
                    "package-lock.json" if fixtures.mixed_lockfiles => {
                        let mut lockfile: Value = serde_json::from_str(NPM).unwrap();
                        for i in 0..fixtures.extra_npm_packages {
                            lockfile["packages"][format!("node_modules/maintenance-fixture-{i}")] =
                                json!({"version":"1.0.0"});
                        }
                        Json(lockfile).into_response()
                    }
                    _ => StatusCode::NOT_FOUND.into_response(),
                }
            },
        ))
        .route("/querybatch", post(|State(fixtures): State<Arc<Sources>>, headers: HeaderMap, Json(body): Json<Value>| async move {
            assert!(!headers.contains_key(header::AUTHORIZATION));
            let revision = fixtures.provider_revision.load(Ordering::Relaxed);
            if revision == 2 {
                return StatusCode::SERVICE_UNAVAILABLE.into_response();
            }
            let results = body["queries"].as_array().unwrap().iter().map(|query| {
                let package = &query["package"];
                match (package["ecosystem"].as_str(), package["name"].as_str(), query["version"].as_str()) {
                    (Some("Packagist"), Some("psr/log"), Some("3.0.2")) => json!({"vulns":[{"id":"GHSA-composer-fixture"}, {"id":"GHSA-composer-fixture"}]}),
                    (Some("Packagist"), Some("psr/container"), Some("2.0.2")) if revision == 1 => json!({"vulns":[{"id":"GHSA-new-fixture"}]}),
                    (Some("Packagist"), Some("psr/container"), Some("2.0.2")) => json!({}),
                    (Some("crates.io"), Some("itoa"), Some("1.0.15")) => json!({"vulns":[{"id":"RUSTSEC-2000-0001"}]}),
                    (Some("crates.io"), Some("ryu"), Some("1.0.20")) => json!({}),
                    (Some("npm"), Some("@acme/tool"), Some("1.3.0")) => json!({}),
                    (Some("npm"), Some(name), Some("1.0.0")) if name.starts_with("maintenance-fixture-") => json!({}),
                    _ => panic!("unexpected advisory query: {query}"),
                }
            }).collect::<Vec<_>>();
            Json(json!({"results":results})).into_response()
        }))
        .route("/p2/psr/log.json", get(|State(fixtures): State<Arc<Sources>>, headers: HeaderMap| async move {
            assert!(!headers.contains_key(header::AUTHORIZATION));
            let version = if fixtures.provider_revision.load(Ordering::Relaxed) == 1 { "5.0.0" } else { "4.0.0" };
            Json(json!({"packages":{"psr/log":[{"version":"6.0.0-beta.1"},{"version":version},{"version":"3.0.2"}]}}))
        }))
        .route("/p2/psr/container.json", get(|| async { StatusCode::NOT_FOUND }))
        .route("/-/package/{package}/dist-tags", get(|headers: HeaderMap, uri: Uri, Path(package): Path<String>| async move {
            assert!(!headers.contains_key(header::AUTHORIZATION));
            assert!(package == "@acme/tool" || package.starts_with("maintenance-fixture-"));
            if package == "@acme/tool" {
                assert_eq!(uri.path(), "/-/package/@acme%2Ftool/dist-tags");
            }
            Json(json!({"latest":"1.4.0","next":"2.0.0-beta.1"}))
        }))
        .route("/it/oa/itoa", get(|| async {
            concat!(r#"{"vers":"1.0.16","yanked":false}"#, "\n", r#"{"vers":"1.0.17","yanked":true}"#)
        }))
        .route("/3/r/ryu", get(|| async { r#"{"vers":"1.0.20","yanked":false}"# }))
        .with_state(fixtures);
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
async fn tasks_project_dependencies_read_github_and_advisories_over_http_and_mcp() {
    let (api, server) = mock_sources(Arc::default()).await;
    let origin = api.clone();
    let app = crate::app::testing_mcp_from(
        crate::app::testing_builder(move |state| {
            state.github_api = origin.clone().into();
        })
        .with_envs([("ORBIT_TASKS_OSV_QUERY_URL", format!("{api}/querybatch"))]),
    );
    app.scope(async || {
        let s = state(&app).await;
        assert_disabled(&s, PROJECT_PATH, PROJECT_TOOL, json!({"project":"probe-project"})).await;
        assert_disabled(&s, "/api/v1/instances/1/dependencies", INSTANCE_TOOL, json!({"instance":1})).await;
        enable_tasks(&s).await;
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

async fn findings(project: i64) -> (Value, Value) {
    let row = db::sql(
        "SELECT pending_updates, pending_advisories FROM task_project_observations WHERE project_id = ?1",
    )
    .unwrap()
    .bind(project)
    .select_one()
    .await
    .unwrap()
    .unwrap();
    let read = |column| serde_json::from_str(&row.try_get::<String>(column).unwrap()).unwrap();
    (read(0), read(1))
}

#[tokio::test]
async fn tasks_observe_records_changed_findings_only_for_maintenance_projects() {
    let fixtures = Arc::new(Sources {
        mixed_lockfiles: true,
        ..Default::default()
    });
    let (api, server) = mock_sources(Arc::clone(&fixtures)).await;
    let origin = api.clone();
    let app = crate::app::testing_mcp_from(
        crate::app::testing_builder(move |state| state.github_api = origin.clone().into())
            .with_envs([
                ("ORBIT_TASKS_OSV_QUERY_URL", format!("{api}/querybatch")),
                ("ORBIT_TASKS_COMPOSER_REGISTRY", api.clone()),
                ("ORBIT_TASKS_NPM_REGISTRY", api.clone()),
                ("ORBIT_TASKS_CARGO_INDEX", api),
            ]),
    );
    app.scope(async || {
        let s = state(&app).await;
        let work = &crate::extensions::registry().find("tasks").unwrap().scheduled_work()[3];
        assert_eq!(work.period, std::time::Duration::from_hours(1));
        let tick = || async {
            crate::extensions::schedule::tick("tasks", work).await.unwrap();
        };
        let project_id = create_project(&s).await;
        store_app(TEST_KEY).await;
        tick().await;
        enable_tasks(&s).await;
        tick().await;
        assert_eq!(fixtures.scans.load(Ordering::Relaxed), 0);
        assert_eq!(operation_count().await, 0);

        let (status, body) = patch_project(&s, json!({"maintenance":"on"})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (status, task) = call(&s, Method::POST, "/api/v1/tasks", Some(json!({
            "project_id":project_id, "title":"Update psr/log", "brief":"Update the dependency.",
            "objectives":[{
                "id":"psr-log", "position":1, "title":"Update psr/log",
                "verify_note":"Confirm composer.lock resolves the updated psr/log version."
            }]
        }))).await;
        assert_eq!(status, StatusCode::CREATED, "{task}");

        tick().await;
        let (updates, advisories) = findings(project_id).await;
        assert_eq!(updates, json!([
            {"ecosystem":"composer","name":"psr/log","version":"3.0.2","latest":"4.0.0"},
            {"ecosystem":"npm","name":"@acme/tool","version":"1.3.0","latest":"1.4.0"},
            {"ecosystem":"cargo","name":"itoa","version":"1.0.15","latest":"1.0.16"}
        ]));
        assert_eq!(advisories, json!([
            {"ecosystem":"composer","name":"psr/log","version":"3.0.2","id":"GHSA-composer-fixture"},
            {"ecosystem":"cargo","name":"itoa","version":"1.0.15","id":"RUSTSEC-2000-0001"}
        ]));
        let path = "/api/v1/operations?kind=project.observe";
        let (status, listing) = call(&s, Method::GET, path, None).await;
        assert_eq!(status, StatusCode::OK, "{listing}");
        assert_eq!(listing["data"].as_array().unwrap().len(), 1);
        let op = &listing["data"][0];
        assert_eq!(op["status"], "succeeded");
        assert_eq!(op["kind"], "project.observe");
        let detail = format!("/api/v1/operations/{}", op["id"].as_str().unwrap());
        let (status, detail) = call(&s, Method::GET, &detail, None).await;
        assert_eq!(status, StatusCode::OK, "{detail}");
        assert_eq!(detail["data"]["input"]["project_id"], project_id);
        assert_eq!(tool(&s, "operation-list", json!({"kind":"project.observe"})).await, (listing, false));

        fixtures.new_commit.store(true, Ordering::Relaxed);
        tick().await;
        assert_eq!(findings(project_id).await, (updates, advisories));
        assert_eq!(operation_count().await, 1);

        fixtures.provider_revision.store(1, Ordering::Relaxed);
        tick().await;
        let current = findings(project_id).await;
        assert_eq!(current.0[0]["latest"], "5.0.0");
        assert_eq!(current.1[0]["id"], "GHSA-new-fixture");
        assert_eq!(current.1.as_array().unwrap().len(), 3);
        tick().await;
        assert_eq!(operation_count().await, 2);
        fixtures.provider_revision.store(2, Ordering::Relaxed);
        tick().await;
        assert_eq!(findings(project_id).await, current);
        assert_eq!(operation_count().await, 2);

        let (status, body) = call(&s, Method::GET, "/api/v1/tasks", None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["data"].as_array().unwrap().len(), 1);
        assert_eq!(body["data"][0]["id"], task["data"]["id"]);
        assert_eq!(body["data"][0]["status"], task["data"]["status"]);

        let scans = fixtures.scans.load(Ordering::Relaxed);
        assert_eq!(patch_project(&s, json!({"maintenance":"off"})).await.0, StatusCode::OK);
        tick().await;
        assert_eq!(patch_project(&s, json!({"maintenance":"on"})).await.0, StatusCode::OK);
        assert_eq!(switch(&s, "tasks", "disable").await.0, StatusCode::OK);
        tick().await;
        assert_eq!(fixtures.scans.load(Ordering::Relaxed), scans);
        assert_eq!(findings(project_id).await, current);

        let names = tool_names(&s).await;
        assert!(!names.iter().any(|name| matches!(name.as_str(), "project-observe" | "project-maintenance-inspect")));
        assert_eq!(call(&s, Method::POST, "/api/v1/projects/probe-project/maintenance/inspect", None).await.0, StatusCode::NOT_FOUND);

        assert_eq!(switch(&s, "tasks", "enable").await.0, StatusCode::OK);
        fixtures.provider_revision.store(3, Ordering::Relaxed);
        tick().await;
        assert_eq!(findings(project_id).await, (json!([]), json!([])));
        assert_eq!(operation_count().await, 3);
    }).await;
    server.abort();
}

#[tokio::test]
async fn tasks_routine_creates_bounded_groups_and_finishes_after_the_last_task() {
    let (api, server) = mock_sources(Arc::new(Sources {
        mixed_lockfiles: true,
        extra_npm_packages: 10,
        provider_revision: AtomicUsize::new(1),
        ..Default::default()
    }))
    .await;
    let origin = api.clone();
    let app = crate::app::testing_mcp_from(
        crate::app::testing_builder(move |state| state.github_api = origin.clone().into())
            .with_envs([
                ("ORBIT_TASKS_OSV_QUERY_URL", format!("{api}/querybatch")),
                ("ORBIT_TASKS_COMPOSER_REGISTRY", api.clone()),
                ("ORBIT_TASKS_NPM_REGISTRY", api.clone()),
                ("ORBIT_TASKS_CARGO_INDEX", api),
            ]),
    );
    app.scope(async || {
        let s = state(&app).await;
        let host = app.resolve::<dyn Host>().await;
        let [_, _, _, observe, routine, ..] = crate::extensions::registry().find("tasks").unwrap().scheduled_work() else {
            panic!("Tasks must schedule observation fourth and the maintenance routine fifth");
        };
        let tick = |work| async move {
            crate::extensions::schedule::tick("tasks", work).await.unwrap();
        };
        let project_id = create_project(&s).await;
        store_app(TEST_KEY).await;
        enable_tasks(&s).await;
        assert_eq!(patch_project(&s, json!({"maintenance":"on"})).await.0, StatusCode::OK);
        tick(routine).await;
        assert_eq!(operation_count().await, 0, "a Project needs an observation");

        tick(observe).await;
        assert_eq!(patch_project(&s, json!({"maintenance":"off"})).await.0, StatusCode::OK);
        tick(routine).await;
        assert_eq!(operation_count().await, 1, "maintenance is off");
        assert_eq!(patch_project(&s, json!({"maintenance":"on"})).await.0, StatusCode::OK);

        tokio::join!(tick(routine), tick(routine));
        // Each maintenance task entered todo and started by itself; this Hub has no node, so each start fails.
        crate::extensions::settle_background().await;
        let provisions: Vec<String> = db::sql("SELECT id FROM operations WHERE kind = 'tasks.provision'")
            .unwrap().select().await.unwrap().iter().map(|r| r.try_get(0).unwrap()).collect();
        assert_eq!(provisions.len(), 3, "one automatic start per maintenance task");
        for id in provisions {
            host.wait_operation(id.parse().unwrap(), Duration::from_secs(5)).await.unwrap();
        }
        let (status, list) = call(&s, Method::GET, "/api/v1/tasks", None).await;
        assert_eq!(status, StatusCode::OK, "{list}");
        let groups = list["data"].as_array().unwrap();
        // One task per ecosystem: Composer, Cargo and JavaScript.
        assert_eq!(groups.len(), 3, "{list}");
        let mut javascript_sizes = Vec::new();
        for group in groups {
            assert_eq!(group["project"]["id"], project_id);
            assert_eq!(group["status"], "todo");
            assert_eq!(group["objectives"][0]["id"],"review");
            assert!(group["objectives"][0]["verify_note"].is_string());
            assert_eq!(group["brief_review"]["state"],"approved");
            assert_eq!(group["brief_review"]["verdict"]["reviewer"],"system:create_ready");
            assert_eq!(group["subtasks"],json!([]));
            assert!(group["deliverables"].is_null());
            let brief = group["brief"].as_str().unwrap();
            assert!(brief.contains(COMMIT));
            match group["title"].as_str().unwrap() {
                "Maintain Composer dependencies" => {
                    assert!(brief.contains("psr/log") && brief.contains("5.0.0"));
                    assert!(brief.contains("GHSA-composer-fixture"));
                    assert!(brief.contains("psr/container") && brief.contains("GHSA-new-fixture"));
                }
                "Maintain Cargo dependencies" => {
                    assert!(brief.contains("itoa") && brief.contains("1.0.16"));
                    assert!(brief.contains("RUSTSEC-2000-0001"));
                }
                "Maintain JavaScript dependencies" => {
                    javascript_sizes.push(brief.matches("update to").count());
                }
                title => panic!("unexpected task group {title}"),
            }
        }
        // The 11th JavaScript update waits for the next round.
        assert_eq!(javascript_sizes, [10]);

        let update_round_week = |week: &'static str| async move {
            db::sql("UPDATE task_maintenance_rounds SET week = date('now', 'weekday 0', ?2) WHERE project_id = ?1")
                .unwrap().bind(project_id).bind(week).statement().await.unwrap();
        };
        update_round_week("-13 days").await;
        tick(routine).await;
        let (_, after) = call(&s, Method::GET, "/api/v1/tasks", None).await;
        assert_eq!(after, list, "last week's round is still active");

        for (index, group) in groups.iter().enumerate() {
            let id = group["id"].as_i64().unwrap();
            let action = if index == 0 {
                // Set up the task state just before its normal completion endpoint: waiting, with its merge recorded.
                db::sql("UPDATE tasks SET status = 'waiting_for_review', merged_at = ?2 WHERE id = ?1")
                    .unwrap().bind(id).bind(db::ts(chrono::Utc::now())).statement().await.unwrap();
                "complete"
            } else {
                "cancel"
            };
            let (status, operation) = call(&s, Method::POST, &format!("/api/v1/tasks/{id}/{action}"), None).await;
            assert_eq!(status, StatusCode::ACCEPTED, "{operation}");
            let id = operation["data"]["id"].as_str().unwrap().parse().unwrap();
            let ended = host.wait_operation(id, Duration::from_secs(5)).await.unwrap();
            assert_eq!(ended.status, OperationStatus::Succeeded, "{ended:?}");

            let finished_at = db::sql("SELECT COALESCE(finished_at, '') FROM task_maintenance_rounds WHERE project_id = ?1")
                .unwrap().bind(project_id).scalar::<String>().await.unwrap().unwrap();
            assert_eq!(!finished_at.is_empty(), index == groups.len() - 1);
        }

        update_round_week("-6 days").await;
        tick(routine).await;
        for kind in ["project.routine", "tasks.maintenance_finish"] {
            let (listing, is_error) = tool(&s, "operation-list", json!({"kind":kind})).await;
            assert!(!is_error, "{listing}");
            assert_eq!(listing["data"].as_array().unwrap().len(), 1, "{listing}");
            assert_eq!(listing["data"][0]["kind"], kind);
            assert_eq!(listing["data"][0]["status"], "succeeded");
            let id = listing["data"][0]["id"].as_str().unwrap();
            let (status, detail) = call(&s, Method::GET, &format!("/api/v1/operations/{id}"), None).await;
            assert_eq!(status, StatusCode::OK, "{detail}");
            assert_eq!(detail["data"]["input"]["project_id"], project_id);
        }
        let names = tool_names(&s).await;
        for name in ["project-routine", "project-maintenance-routine", "tasks-maintenance-finish"] {
            assert!(!names.iter().any(|entry| entry == name));
        }
        assert_eq!(
            call(&s, Method::POST, "/api/v1/projects/probe-project/maintenance/routine", None).await.0,
            StatusCode::NOT_FOUND
        );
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
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_tasks_instance_dependencies_round_trip_through_the_agent_rpc() {
    let node_key = nkeys::KeyPair::new_user();
    let live = Live::start(&[(NODE, &node_key)]).await;
    let (api, server) = mock_sources(Arc::default()).await;
    let nats = live.hub.clone();
    let app = crate::app::testing_mcp_from(
        crate::app::testing_builder(move |state| {
            state.nats = nats.clone();
            state.subject_prefix = "alt".into();
            state.bus = Arc::new(Bus::new(nats.clone(), "alt"));
        })
        .with_envs([("ORBIT_TASKS_OSV_QUERY_URL", format!("{api}/querybatch"))]),
    );
    app.scope(async || {
        let s = state(&app).await;
        enable_tasks(&s).await;
        let project = create_project(&s).await;
        let now = Utc::now();
        db::insert_node(NODE, "10.44.0.42", &["app-dev".to_owned()], now).await.unwrap();
        let seal = Arc::new(orbit_proto::seal::SealKey::generate());
        db::record_seal_key(NODE, &seal.public()).await.unwrap();
        // The test's agent knows itself by its node's name, as one from before the identities does.
        db::node_wire::test_legacy(NODE, None).await;
        let instance = instances::insert(&instances::NewInstance {
            project_id: project, node: NODE.into(), worker_node: None, name: "work".into(), branch: Some("work".into()),
            root: None, domain: None, source_instance_id: None, environment: Default::default(),
        }, now).await.unwrap();
        let path = format!("/api/v1/instances/{}/dependencies", instance.id);
        let client = live.node(NODE, &node_key).await;
        let subscriber = rpc::serve(client.clone(), "alt", NODE, seal, Arc::new(Workspace(instance.id.try_into().unwrap())));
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
