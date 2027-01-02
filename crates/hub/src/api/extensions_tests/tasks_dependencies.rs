use hmac::{Hmac, Mac as _};
use orbit_hub_test_support::github::{TEST_KEY, store_app_with_secret};
use sha2::{Digest as _, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path, Query, State},
    http::{HeaderMap, header},
    response::IntoResponse,
    routing::{get, post},
};
use chrono::{TimeDelta, Utc};
use laravel::{foundation::ApplicationBuilder, testing::*};
use orbit_agent::advisories::{
    Store,
    fixture::{self, Failure, Feeds, Request, advisory},
};
use orbit_extension::{Host, OperationStatus};
use orbit_proto::{
    advisories::{self, Catalog},
    dependencies::{Ecosystem, Inventory, Lockfile},
    rpc,
};
use serde::Deserialize;

use super::{
    Method, StatusCode, TestState, Value, call, code, create_project, enable_tasks, json,
    patch_project, state, switch, tool, tool_names,
};
use crate::{
    api::metrics_node_tests::MetricsNode,
    bus::{Bus, fake::Agent},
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
    "":{"version":"1.0.0"},
    "node_modules/@acme/tool":{"version":"1.3.0","resolved":"https://registry.npmjs.org/@acme/tool/-/tool-1.3.0.tgz"}
}}"#;
const WEBHOOK_SECRET: &str = "synthetic-webhook-secret";

mod tasks_advisory_findings;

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
    /// Lockfiles by name, in place of the public ones.
    private: BTreeMap<&'static str, String>,
    new_commit: AtomicBool,
    no_lockfiles: AtomicBool,
    /// GitHub fails to tell the head of the branch.
    fails: AtomicBool,
    /// GitHub takes that request and never answers.
    hangs: AtomicBool,
    /// The head of the branch, in place of the first commit or the new one.
    head: Mutex<Option<String>>,
    /// Lockfiles by name, in place of all others.
    served: Mutex<Option<BTreeMap<&'static str, String>>>,
    scans: AtomicUsize,
    /// What GitHub says of the repository when it lists those of the installation.
    listed_private: AtomicBool,
    /// Everything GitHub was asked.
    requests: Mutex<Vec<Request>>,
}

impl Sources {
    fn commit(&self) -> String {
        let usual = if self.new_commit.load(Ordering::Relaxed) {
            NEXT_COMMIT
        } else {
            COMMIT
        };
        let head = self.head.lock().unwrap().clone();
        head.unwrap_or_else(|| usual.to_owned())
    }

    fn go_to(&self, commit: &str) {
        *self.head.lock().unwrap() = Some(commit.to_owned());
    }

    fn serve<const N: usize>(&self, lockfiles: [(&'static str, String); N]) {
        *self.served.lock().unwrap() = Some(BTreeMap::from(lockfiles));
    }

    /// What GitHub was asked since the last call, in no order.
    fn asked(&self) -> Vec<String> {
        let requests = std::mem::take(&mut *self.requests.lock().unwrap());
        let mut asked: Vec<_> = requests
            .iter()
            .map(|request| format!("{} {}", request.method, request.uri))
            .collect();
        asked.sort();
        asked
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
            if body.get("repositories").is_none() {
                assert_eq!(body, json!({"permissions":{"metadata":"read"}}));
                return Json(json!({
                    "token":"ghs_listing_fixture", "permissions":{"metadata":"read"},
                    "expires_at":(Utc::now() + TimeDelta::minutes(55)).to_rfc3339(),
                }));
            }
            assert_eq!(body["repositories"], json!(["probe-project"]));
            assert_eq!(body["permissions"], json!({"contents":"read"}));
            Json(json!({
                "token":"ghs_contents_fixture", "permissions":{"contents":"read","metadata":"read"},
                "expires_at":(Utc::now() + TimeDelta::minutes(55)).to_rfc3339(),
            }))
        }))
        .route("/app/installations", get(|headers: HeaderMap| async move {
            require_app(&headers);
            Json(json!([{
                "id":5, "app_id":77, "account":{"login":"Acme","type":"Organization"},
                "repository_selection":"all", "suspended_at":null,
            }]))
        }))
        .route("/installation/repositories", get(|State(fixtures): State<Arc<Sources>>, headers: HeaderMap| async move {
            assert_eq!(headers[header::AUTHORIZATION], "Bearer ghs_listing_fixture");
            let private = fixtures.listed_private.load(Ordering::Relaxed);
            Json(json!({"total_count":2, "repositories":[
                {"full_name":"acme/other", "private":false, "visibility":"public"},
                {"full_name":"Acme/Probe-Project", "private":private, "visibility":if private { "private" } else { "public" }},
            ]}))
        }))
        .route("/repos/acme/probe-project", get(|headers: HeaderMap| async move {
            require_installation(&headers);
            Json(json!({"default_branch":"main"}))
        }))
        .route("/repos/acme/probe-project/commits/main", get(|State(fixtures): State<Arc<Sources>>, headers: HeaderMap| async move {
            require_installation(&headers);
            fixtures.scans.fetch_add(1, Ordering::Relaxed);
            if fixtures.fails.load(Ordering::Relaxed) {
                return StatusCode::NOT_FOUND.into_response();
            }
            if fixtures.hangs.load(Ordering::Relaxed) {
                std::future::pending::<()>().await;
            }
            // GitHub's answer has the changes of the commit, so its ETag differs with the lockfiles too.
            Json(json!({"sha":fixtures.commit(), "files":fixtures.private})).into_response()
        }))
        .route("/repos/acme/probe-project/contents/{file}", get(
            |State(fixtures): State<Arc<Sources>>, headers: HeaderMap, Path(file): Path<String>, Query(reference): Query<GitRef>| async move {
                require_installation(&headers);
                assert_eq!(headers[header::ACCEPT], "application/vnd.github.raw+json");
                assert_eq!(reference.commit, fixtures.commit());
                if fixtures.no_lockfiles.load(Ordering::Relaxed) {
                    return StatusCode::NOT_FOUND.into_response();
                }
                if let Some(served) = &*fixtures.served.lock().unwrap() {
                    return served.get(file.as_str()).map_or_else(
                        || StatusCode::NOT_FOUND.into_response(),
                        |lockfile| lockfile.clone().into_response(),
                    );
                }
                if !fixtures.private.is_empty() {
                    return fixtures.private.get(file.as_str()).map_or_else(
                        || StatusCode::NOT_FOUND.into_response(),
                        |lockfile| lockfile.clone().into_response(),
                    );
                }
                match file.as_str() {
                    "composer.lock" => COMPOSER.into_response(),
                    "Cargo.lock" if fixtures.mixed_lockfiles => CARGO.into_response(),
                    "package-lock.json" if fixtures.mixed_lockfiles => {
                        let mut lockfile: Value = serde_json::from_str(NPM).unwrap();
                        for i in 0..fixtures.extra_npm_packages {
                            lockfile["packages"][format!("node_modules/maintenance-fixture-{i}")] = json!({
                                "version":"1.0.0",
                                "resolved":format!("https://registry.npmjs.org/maintenance-fixture-{i}/-/maintenance-fixture-{i}-1.0.0.tgz"),
                            });
                        }
                        Json(lockfile).into_response()
                    }
                    _ => StatusCode::NOT_FOUND.into_response(),
                }
            },
        ))
        .layer(axum::middleware::from_fn_with_state(Arc::clone(&fixtures), record))
        .with_state(fixtures);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, source).await.unwrap() });
    (api, server)
}

/// Stores the App, and has GitHub tell of the Project's repository in a signed webhook.
async fn store_app(s: &TestState, private: bool) {
    store_app_with_secret(TEST_KEY, Some(WEBHOOK_SECRET)).await;
    tell_visibility(s, private).await;
}

async fn tell_visibility(s: &TestState, private: bool) {
    let body = json!({
        "action": "edited",
        "repository": {
            "id": 5, "full_name": "acme/probe-project", "private": private,
            "updated_at": db::ts(Utc::now()),
        },
    });
    deliver(s, "repository", &body).await;
}

/// GitHub tells in a signed webhook of its push `number`, which moved `branch` from `before` to `head` that many seconds after the
/// last hour. The repository defaults to `main`.
async fn push(s: &TestState, branch: &str, before: &str, head: &str, number: i64) {
    let body = json!({
        "ref": format!("refs/heads/{branch}"), "before": before, "after": head, "deleted": false,
        "repository": {
            "id": 5, "full_name": "Acme/Probe-Project", "default_branch": "main",
            "pushed_at": Utc::now().timestamp() - 3600 + number,
        },
    });
    deliver(s, "push", &body).await;
}

/// Every source was last asked for this many minutes ago.
async fn asked_before(minutes: i64) {
    db::sql(
        "UPDATE task_project_sources
         SET attempted_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now', '-' || ?1 || ' minutes')",
    )
    .unwrap()
    .bind(minutes)
    .statement()
    .await
    .unwrap();
}

/// The hourly tick when every source is due again.
async fn reconcile() {
    asked_before(6 * 60).await;
    hour().await;
}

/// The hourly tick when every source is due again. Answers what the reads of the sources were refused with.
async fn refusals() -> Vec<String> {
    let log = Arc::<Mutex<Vec<u8>>>::default();
    let writer = Arc::clone(&log);
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(move || Log(Arc::clone(&writer)))
        .finish();
    let logged = tracing::subscriber::set_default(subscriber);
    reconcile().await;
    drop(logged);
    let log = String::from_utf8(log.lock().unwrap().clone()).unwrap();
    log.lines()
        .filter(|line| line.contains("Project observation failed"))
        .map(|line| {
            let code = line.split_once("code=\"").unwrap().1;
            code.split_once('"').unwrap().0.to_owned()
        })
        .collect()
}

/// A read over HTTP of what `path` has recorded, which MCP answers alike. It starts no Operation and has no Instance read.
async fn read(
    app: &laravel::Application,
    path: &str,
    name: &str,
    args: Value,
) -> (StatusCode, Value) {
    let s = state(app).await;
    let before = (operation_count().await, agent_scans(app).await);
    let (status, http) = call(&s, Method::GET, path, None).await;
    let (body, is_error) = tool(&s, name, args).await;
    assert_eq!(is_error, status != StatusCode::OK, "{body}");
    if is_error {
        assert_eq!(code(&body), code(&http));
    } else {
        assert_eq!(body, http);
    }
    assert_eq!((operation_count().await, agent_scans(app).await), before);
    (status, http)
}

async fn read_project(app: &laravel::Application) -> (StatusCode, Value) {
    let args = json!({"project":"probe-project"});
    read(app, PROJECT_PATH, PROJECT_TOOL, args).await
}

async fn read_instance(app: &laravel::Application, instance: i64) -> (StatusCode, Value) {
    let path = format!("/api/v1/instances/{instance}/dependencies");
    read(app, &path, INSTANCE_TOOL, json!({"instance":instance})).await
}

/// Each package of a read with its advisories.
fn packages(body: &Value) -> Vec<(String, Value)> {
    let packages = body["data"]["packages"].as_array().unwrap().iter();
    packages
        .map(|package| {
            let name = package["name"].as_str().unwrap();
            (name.to_owned(), package["advisory_ids"].clone())
        })
        .collect()
}

/// A `deploy` or `rollback` of `instance` to `commit` ends as Orbit records it. Answers once all that follows from it has ended.
async fn end(
    app: &laravel::Application,
    instance: i64,
    kind: &str,
    commit: &str,
    succeeded: bool,
) -> String {
    let id = begin(instance, kind, commit, succeeded).await;
    ended(app).await;
    id
}

/// As [`end`], and what follows goes on.
async fn begin(instance: i64, kind: &str, commit: &str, succeeded: bool) -> String {
    use orbit_hub_core::operations::{
        self,
        kinds::{INSTANCE_ROLLBACK, instances::DEPLOY},
    };
    let now = Utc::now();
    let rollback = kind == db::deployments::kind::ROLLBACK;
    let operation = if rollback { INSTANCE_ROLLBACK } else { DEPLOY };
    let input = json!({"instance_id":instance});
    let mut op = operations::record(NODE, operation, input).await.unwrap();
    let id = op.id.to_string();
    let start = db::deployments::Start {
        instance_id: instance,
        operation: &id,
        kind,
        origin: db::deployments::origin::MANUAL,
        branch: Some("main"),
        commit: Some(commit),
        from_commit: None,
    };
    db::deployments::open(&start, now).await.unwrap();
    let finish = db::deployments::Finish {
        succeeded,
        ..Default::default()
    };
    db::deployments::finish(&id, &finish, now).await.unwrap();
    op.status = if succeeded {
        db::Status::Succeeded
    } else {
        db::Status::Failed
    };
    op.finished_at = Some(now);
    db::finish_operation(&op).await.unwrap();
    id
}

async fn ended(app: &laravel::Application) {
    crate::api::tests::admission_signals_settled(app).await;
    crate::extensions::settle_background().await;
}

async fn minute() {
    let work = crate::extensions::registry()
        .find("tasks")
        .unwrap()
        .scheduled_work();
    crate::extensions::schedule::tick("tasks", &work[6])
        .await
        .unwrap();
    crate::extensions::settle_background().await;
}

/// Lets `hours` pass for what Tasks recorded of deployed Instances.
async fn pass(hours: i64) {
    db::sql(
        "UPDATE task_instance_observations
         SET next_at = strftime('%Y-%m-%dT%H:%M:%fZ', next_at, '-' || ?1 || ' hours'),
             observed_at = strftime('%Y-%m-%dT%H:%M:%fZ', observed_at, '-' || ?1 || ' hours')",
    )
    .unwrap()
    .bind(hours)
    .statement()
    .await
    .unwrap();
}

/// Everything that is recorded of a deployed Instance but its times.
async fn evidence(instance: i64) -> Option<Value> {
    let row = db::sql(
        "SELECT json_object(
            'project', project_id, 'deployment', deployment_id, 'commit', deployed_commit,
            'of', observed_deployment_id, 'dated', observed_at IS NOT NULL, 'waits', next_at IS NOT NULL,
            'error', last_error, 'observed', json(observed), 'inventory', json(inventory))
         FROM task_instance_observations WHERE instance_id = ?1",
    );
    let row = row.unwrap().bind(instance).scalar::<String>();
    row.await
        .unwrap()
        .map(|row| serde_json::from_str(&row).unwrap())
}

/// Another Instance of `project` on the node of its `default`.
async fn instance(project: i64, name: &str, production: bool) -> i64 {
    let instance = instances::NewInstance {
        project_id: project,
        node: NODE.into(),
        worker_node: None,
        name: name.into(),
        branch: Some("main".into()),
        root: None,
        domain: None,
        source_instance_id: None,
        environment: Default::default(),
    };
    let id = instances::insert(&instance, Utc::now()).await.unwrap().id;
    if production {
        db::sql("UPDATE instances SET kind = 'production' WHERE id = ?1")
            .unwrap()
            .bind(id)
            .statement()
            .await
            .unwrap();
    }
    id
}

/// What an agent finds in an Instance that runs `commit` with `crates`, each with its version.
fn running(commit: &str, crates: &[(&str, &str)]) -> Value {
    let crates = crates
        .iter()
        .map(|(name, version)| json!({"ecosystem":"cargo","name":name,"version":version}));
    json!({
        "lockfiles":["Cargo.lock"],
        "packages":crates.collect::<Vec<_>>(),
        "registries":true,
        "observed":{"commit":commit,"release":null,"installed":[]},
    })
}

/// The hourly maintenance routine. Answers how many rounds there are.
async fn routine() -> i64 {
    let work = crate::extensions::registry()
        .find("tasks")
        .unwrap()
        .scheduled_work();
    crate::extensions::schedule::tick("tasks", &work[4])
        .await
        .unwrap();
    crate::extensions::settle_background().await;
    let rounds = db::sql("SELECT count(*) FROM task_maintenance_rounds").unwrap();
    rounds.scalar::<i64>().await.unwrap().unwrap()
}

/// The hourly tick.
async fn hour() {
    let work = crate::extensions::registry()
        .find("tasks")
        .unwrap()
        .scheduled_work();
    crate::extensions::schedule::tick("tasks", &work[3])
        .await
        .unwrap();
}

async fn deliver(s: &TestState, event: &str, body: &Value) {
    let body = body.to_string();
    let mut mac = Hmac::<Sha256>::new_from_slice(WEBHOOK_SECRET.as_bytes()).unwrap();
    mac.update(body.as_bytes());
    let signature = data_encoding::HEXLOWER.encode(&mac.finalize().into_bytes());
    let answer = s
        .app
        .request(Method::POST, "/api/v1/github/webhook")
        .header("x-github-event", event)
        .header("x-hub-signature-256", format!("sha256={signature}"))
        .header("content-type", "application/json")
        .body(body)
        .await;
    assert_eq!(answer.status(), StatusCode::ACCEPTED, "{}", answer.text());
}

/// A `default` Instance of `project` on a node. Its agent reads `committed` at the checkout's commit, and `edited` in the files
/// of the workspace.
async fn checkout(
    app: &laravel::Application,
    project: i64,
    committed: Arc<Mutex<Value>>,
    edited: Arc<Mutex<Value>>,
) -> i64 {
    let now = Utc::now();
    db::insert_node(NODE, "10.44.0.42", &["app-dev".to_owned()], now)
        .await
        .unwrap();
    let agent = Arc::clone(crate::api::tests::state(app).await.bus.agent().unwrap());
    db::record_seal_key(NODE, &agent.seal_key(NODE))
        .await
        .unwrap();
    agent.answers_for(NODE, move |kind, params| {
        (kind == <rpc::DependencyScan as rpc::Call>::KIND).then(|| {
            let read = if params["branch"].is_string() {
                &committed
            } else {
                &edited
            };
            Ok(read.lock().unwrap().clone())
        })
    });
    crate::presence::test_heartbeat(NODE, now).await.unwrap();
    let instance = instances::NewInstance {
        project_id: project,
        node: NODE.into(),
        worker_node: None,
        name: "default".into(),
        branch: Some("main".into()),
        root: None,
        domain: None,
        source_instance_id: None,
        environment: Default::default(),
    };
    instances::insert(&instance, now).await.unwrap().id
}

/// What an agent reads in a checkout at `commit` of `branch`: one package of crates.io with an advisory.
fn scanned(commit: &str, branch: &str) -> Value {
    json!({
        "lockfiles":["Cargo.lock"],
        "packages":[{"ecosystem":"cargo","name":"itoa","version":"1.0.15"}],
        "registries":true,
        "unverified":[],
        "head":{"commit":commit,"branch":branch},
    })
}

/// Notes what GitHub is asked. A signature and its token differ between any two runs, so only their kind counts.
async fn record(
    State(fixtures): State<Arc<Sources>>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let (parts, body) = request.into_parts();
    let body: Bytes = axum::body::to_bytes(body, 1024 * 1024).await.unwrap();
    let headers = parts.headers.iter().map(|(name, value)| {
        let value = match name.as_str() {
            "authorization" => "Bearer",
            _ => value.to_str().unwrap(),
        };
        (name.to_string(), value.to_owned())
    });
    fixtures.requests.lock().unwrap().push(Request {
        method: parts.method.to_string(),
        uri: parts.uri.to_string(),
        headers: headers.filter(|(name, _)| name != "host").collect(),
        body: body.to_vec(),
    });
    let conditional = parts.headers.get(header::IF_NONE_MATCH).cloned();
    let answer = next
        .run(axum::extract::Request::from_parts(parts, body.into()))
        .await;
    if answer.status() != StatusCode::OK {
        return answer;
    }
    // GitHub names every answer after its content, and only those with any.
    let (mut parts, body) = answer.into_parts();
    let body = axum::body::to_bytes(body, 1024 * 1024).await.unwrap();
    let etag = format!("\"{:x}\"", Sha256::digest(&body));
    if conditional.is_some_and(|known| known == etag.as_str()) {
        return StatusCode::NOT_MODIFIED.into_response();
    }
    parts.headers.insert(header::ETAG, etag.parse().unwrap());
    axum::response::Response::from_parts(parts, body.into())
}

/// Publishes the public feeds as they are at `revision`. They name packages that the public lockfiles have.
fn publish(feeds: &Feeds, revision: usize) {
    let fixed =
        |introduced: &str, fixed: &str| json!([{"introduced": introduced}, {"fixed": fixed}]);
    let composer =
        |id: &str, name: &str, events: Value| advisory(id, Ecosystem::Composer, name, &events);
    let latest = if revision == 1 { "5.0.0" } else { "4.0.0" };
    let mut packagist = vec![
        composer("GHSA-composer-fixture", "psr/log", fixed("0", latest)),
        composer(
            "GHSA-prerelease-fixture",
            "psr/log",
            fixed("6.0.0-alpha.1", "6.0.0-beta.1"),
        ),
    ];
    if revision == 1 {
        let events = json!([{"introduced": "2.0.0"}, {"last_affected": "2.0.2"}]);
        packagist.push(composer("GHSA-new-fixture", "psr/container", events));
    }
    feeds.publish(Ecosystem::Composer, &packagist);
    let npm = |id: &str, name: &str| advisory(id, Ecosystem::Npm, name, &fixed("1.3.5", "1.4.0"));
    let mut tools = vec![npm("GHSA-tool-fixture", "@acme/tool")];
    tools.extend((0..10).map(|i| {
        npm(
            &format!("GHSA-maintenance-{i}"),
            &format!("maintenance-fixture-{i}"),
        )
    }));
    feeds.publish(Ecosystem::Npm, &tools);
    let mut withdrawn = advisory(
        "RUSTSEC-1999-0001",
        Ecosystem::Cargo,
        "ryu",
        &fixed("0", "9.0.0"),
    );
    withdrawn["withdrawn"] = json!("2000-01-01T00:00:00Z");
    let itoa = advisory(
        "RUSTSEC-2000-0001",
        Ecosystem::Cargo,
        "itoa",
        &fixed("0", "1.0.16"),
    );
    let collides = advisory(
        "RUSTSEC-2000-0002",
        Ecosystem::Cargo,
        "collides",
        &fixed("0", "2.0.0"),
    );
    feeds.publish(Ecosystem::Cargo, &[itoa, withdrawn, collides]);
}

/// A test Hub whose GitHub is at `api`, with an agent on its bus.
fn hub(api: &str) -> ApplicationBuilder {
    let origin = api.to_owned();
    crate::app::testing_builder(move |state| {
        state.github_api = origin.clone().into();
        let bus = Bus::new(state.nats.clone(), &state.subject_prefix);
        state.bus = Arc::new(bus.with_agent(Agent::new(|_, _| Ok(json!({})))));
    })
}

/// How a read credits the feed of `ecosystem` in `feeds`.
fn credit(body: &Value, feeds: &Feeds, ecosystem: &str, state: &str) {
    let feed = body["data"]["advisory_feeds"]
        .as_array()
        .unwrap()
        .iter()
        .find(|feed| feed["ecosystem"] == ecosystem)
        .unwrap();
    assert_eq!(feed["state"], state, "{feed}");
    assert!(feed["source"].as_str().unwrap().starts_with(&feeds.origin));
    assert_eq!(feed["revision"].as_str().unwrap().len(), 64);
    assert!(feed["checked_at"].is_string() && feed["published_at"].is_string());
    assert!(
        feed["databases"]
            .as_array()
            .unwrap()
            .iter()
            .any(|database| {
                database["name"] == "GitHub Advisory Database" && database["licence"] == "CC-BY-4.0"
            })
    );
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
    let fixtures = Arc::<Sources>::default();
    let (api, server) = mock_sources(Arc::clone(&fixtures)).await;
    let feeds = Feeds::start().await;
    publish(&feeds, 0);
    let app = crate::app::testing_mcp_from(hub(&api));
    app.scope(async || {
        let s = state(&app).await;
        assert_disabled(&s, PROJECT_PATH, PROJECT_TOOL, json!({"project":"probe-project"})).await;
        assert_disabled(&s, "/api/v1/instances/1/dependencies", INSTANCE_TOOL, json!({"instance":1})).await;
        enable_tasks(&s).await;
        let project_id = create_project(&s).await;
        store_app(&s, false).await;
        // Without an observation the packages are not known, and a read does not look for them.
        let (status, missing) = read_project(&app).await;
        assert_eq!((status, code(&missing)), (StatusCode::CONFLICT, "dependencies.checkout_required"));
        assert_eq!(fixtures.scans.load(Ordering::Relaxed), 0);
        hour().await;
        assert_eq!(fixtures.scans.load(Ordering::Relaxed), 1);
        fixtures.asked();
        let before = operation_count().await;
        let unavailable = async || {
            let (status, body) = call(&s, Method::GET, PROJECT_PATH, None).await;
            assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
            assert_eq!(code(&body), "dependencies.advisories_unavailable");
            assert!(!body.to_string().contains("psr/"), "{body}");
            let (refused, is_error) = tool(&s, PROJECT_TOOL, json!({"project":"probe-project"})).await;
            assert!(is_error);
            assert_eq!(code(&refused), code(&body));
        };
        // Nobody else is asked when no node can match them.
        unavailable().await;
        let metrics = MetricsNode::place(&app, &s).await;
        metrics.fail(Some("rpc.unknown: no call metrics.advisories"));
        unavailable().await;
        metrics.fail(None);
        let read = async || {
            let (status, http) = call(&s, Method::GET, PROJECT_PATH, None).await;
            assert_eq!(status, StatusCode::OK, "{http}");
            assert_eq!(tool(&s, PROJECT_TOOL, json!({"project":"probe-project"})).await, (http.clone(), false));
            http
        };
        // Without a copy nothing is clean.
        let missing = read().await;
        assert_eq!(missing["data"]["advisory_feeds"][0]["state"], "missing");
        assert!(missing["data"]["packages"].as_array().unwrap().iter().all(|package| package["advisory_ids"].is_null()));
        metrics.follow(&feeds).await;

        let mut http = read().await;
        credit(&http, &feeds, "composer", "current");
        // Only the feed of an ecosystem that the Project has.
        assert_eq!(http["data"]["advisory_feeds"].as_array().unwrap().len(), 1);
        http["data"].as_object_mut().unwrap().remove("advisory_feeds");
        http["data"].as_object_mut().unwrap().remove("advisory_findings").unwrap();
        assert_eq!(http, json!({"data":{
            "source":{"type":"project","project_id":project_id,"branch":"main","commit":COMMIT},
            "lockfiles":["composer.lock"],
            "packages":[
                {"ecosystem":"composer","name":"psr/container","version":"2.0.2","advisory_ids":[]},
                {"ecosystem":"composer","name":"psr/log","version":"3.0.2","advisory_ids":["GHSA-composer-fixture"]},
            ]
        }}));
        assert!(tool_names(&s).await.contains(&PROJECT_TOOL.to_owned()));
        assert_eq!(operation_count().await, before);
        assert!(fixtures.asked().is_empty(), "a read asks GitHub nothing");

        // An outage leaves the last good copy: what it names holds, and the rest is unknown.
        feeds.fail(Some(Failure::Interrupted));
        metrics.refresh(Utc::now() + TimeDelta::hours(25)).await;
        let stale = read().await;
        credit(&stale, &feeds, "composer", "stale");
        assert_eq!(stale["data"]["packages"], json!([
            {"ecosystem":"composer","name":"psr/container","version":"2.0.2","advisory_ids":null},
            {"ecosystem":"composer","name":"psr/log","version":"3.0.2","advisory_ids":["GHSA-composer-fixture"]},
        ]));
    }).await;
    server.abort();
}

/// Orbit may not read that source at GitHub, so it reads the checkout that the fleet has, and asks nobody there.
#[tokio::test]
async fn tasks_project_dependencies_without_the_app_come_from_the_checkout_in_the_fleet() {
    let fixtures = Arc::<Sources>::default();
    let (api, server) = mock_sources(Arc::clone(&fixtures)).await;
    let feeds = Feeds::start().await;
    publish(&feeds, 0);
    let app = crate::app::testing_mcp_from(hub(&api));
    app.scope(async || {
        let s = state(&app).await;
        enable_tasks(&s).await;
        let project = create_project(&s).await;
        db::sql("UPDATE projects SET source_access = 'manual' WHERE id = ?1")
            .unwrap().bind(project).statement().await.unwrap();
        let metrics = MetricsNode::place(&app, &s).await;
        metrics.follow(&feeds).await;
        assert_eq!(refusals().await, ["source.github_app_required"]);
        let (status, body) = read_project(&app).await;
        assert_eq!((status, code(&body)), (StatusCode::CONFLICT, "dependencies.checkout_required"));

        let inventory = Arc::new(Mutex::new(scanned(COMMIT, "main")));
        checkout(&app, project, Arc::clone(&inventory), inventory).await;
        let (status, body) = read_project(&app).await;
        assert_eq!((status, code(&body)), (StatusCode::CONFLICT, "dependencies.checkout_unusable"));
        assert_eq!(refusals().await, Vec::<String>::new());
        let (status, body) = read_project(&app).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["data"]["source"], json!({"type":"project","project_id":project,"branch":"main","commit":COMMIT}));
        assert_eq!(body["data"]["packages"], json!([
            {"ecosystem":"cargo","name":"itoa","version":"1.0.15","advisory_ids":["RUSTSEC-2000-0001"]}
        ]));
        assert!(fixtures.requests.lock().unwrap().is_empty());
    }).await;
    server.abort();
}

/// The App could read it, but it is not public.
#[tokio::test]
async fn tasks_dependencies_of_a_protected_source_come_from_the_checkout_in_the_fleet() {
    let fixtures = Arc::new(Sources {
        listed_private: AtomicBool::new(true),
        ..Default::default()
    });
    let (api, server) = mock_sources(Arc::clone(&fixtures)).await;
    let feeds = Feeds::start().await;
    publish(&feeds, 0);
    let app = crate::app::testing_mcp_from(hub(&api));
    app.scope(async || {
        let s = state(&app).await;
        enable_tasks(&s).await;
        let project = create_project(&s).await;
        store_app_with_secret(TEST_KEY, Some(WEBHOOK_SECRET)).await;
        assert_eq!(patch_project(&s, json!({"maintenance":"on","default_branch":"main"})).await.0, StatusCode::OK);
        let metrics = MetricsNode::place(&app, &s).await;
        metrics.follow(&feeds).await;
        let observe = reconcile;
        let observed = async || {
            db::sql("SELECT repository || ' ' || branch || ' ' || commit_sha || ' ' || pending_advisories FROM task_project_observations")
                .unwrap().scalar::<String>().await.unwrap()
        };
        let asked = || std::mem::take(&mut *fixtures.requests.lock().unwrap());
        let unnamed = |why: &str| {
            for request in asked() {
                let text = format!("{} {:?} {}", request.uri, request.headers, String::from_utf8_lossy(&request.body));
                assert!(!text.to_lowercase().contains("probe-project"), "{why}: {text}");
            }
        };
        let refused = async |expected: &str| {
            assert_eq!(refusals().await, [expected]);
            let (status, body) = read_project(&app).await;
            if observed().await.is_none() {
                assert_eq!((status, code(&body)), (StatusCode::CONFLICT, expected));
            } else {
                // What was recorded last stays, with the commit that it is of.
                assert_eq!((status, &body["data"]["source"]["commit"]), (StatusCode::OK, &json!(COMMIT)));
            }
        };

        // Without a checkout there is no answer, and no request names the Project: whether nobody told of it, a webhook from
        // before it was privatized said that it is public, or one said that it is private.
        refused("dependencies.checkout_required").await;
        unnamed("nobody told");
        tell_visibility(&s, false).await;
        refused("dependencies.checkout_required").await;
        unnamed("privatized without a webhook");
        tell_visibility(&s, true).await;
        refused("dependencies.checkout_required").await;
        assert!(asked().is_empty(), "GitHub said already that it is private");
        assert_eq!(observed().await, None);

        // A local edit has one more dependency with an advisory, and lacks the one that is committed.
        let committed = Arc::new(Mutex::new(scanned(COMMIT, "main")));
        let mut edit = scanned(COMMIT, "main");
        edit["packages"] = json!([{"ecosystem":"cargo","name":"collides","version":"1.0.0"}]);
        let instance = checkout(&app, project, Arc::clone(&committed), Arc::new(Mutex::new(edit))).await;
        let read = async |commit: &str| {
            let (status, http) = read_project(&app).await;
            assert_eq!(status, StatusCode::OK, "{http}");
            assert_eq!(http["data"]["source"], json!({"type":"project","project_id":project,"branch":"main","commit":commit}));
            http["data"]["packages"].clone()
        };
        let itoa = json!([{"ecosystem":"cargo","name":"itoa","version":"1.0.15","advisory_ids":["RUSTSEC-2000-0001"]}]);
        // Also where GitHub would be asked without the checkout.
        for private in [true, false] {
            tell_visibility(&s, private).await;
            fixtures.listed_private.store(private, Ordering::Relaxed);
            observe().await;
            assert_eq!(read(COMMIT).await, itoa);
            assert!(asked().is_empty(), "the checkout is enough");
        }
        let good = observed().await;
        let advisories = r#"[{"ecosystem":"cargo","name":"itoa","version":"1.0.15","id":"RUSTSEC-2000-0001"}]"#;
        assert_eq!(good, Some(format!("acme/probe-project main {COMMIT} {advisories}")));
        // What the Project has says nothing of the Instance. Its own read shows what its workspace had after it was deployed.
        let (status, unknown) = read_instance(&app, instance).await;
        assert_eq!((status, code(&unknown)), (StatusCode::CONFLICT, "instance.workspace_unavailable"));
        end(&app, instance, "deploy", COMMIT, true).await;
        let (_, workspace) = read_instance(&app, instance).await;
        assert_eq!(workspace["data"]["packages"][0]["name"], "collides");
        assert_eq!(workspace["data"]["source"]["type"], "instance");

        // A checkout that is elsewhere, or does not say where it is, proves nothing about the default branch.
        fixtures.listed_private.store(true, Ordering::Relaxed);
        for head in [json!({"commit":NEXT_COMMIT,"branch":"feature"}), json!({"commit":NEXT_COMMIT,"branch":null}), Value::Null] {
            let mut elsewhere = scanned(NEXT_COMMIT, "main");
            elsewhere["head"] = head;
            elsewhere["packages"] = json!([]);
            *committed.lock().unwrap() = elsewhere;
            refused("dependencies.checkout_unusable").await;
            assert_eq!(observed().await, good);
            unnamed("the last webhook still says that it is public");
        }
        // For a source that is public now, GitHub has the default branch.
        fixtures.listed_private.store(false, Ordering::Relaxed);
        observe().await;
        let packages = read(COMMIT).await;
        assert_eq!(packages.as_array().unwrap().len(), 2, "{packages}");
        assert!(!asked().is_empty());

        // A change counts once it is committed.
        fixtures.listed_private.store(true, Ordering::Relaxed);
        let mut next = scanned(NEXT_COMMIT, "main");
        next["packages"] = json!([{"ecosystem":"cargo","name":"itoa","version":"1.0.16"}]);
        *committed.lock().unwrap() = next;
        observe().await;
        assert_eq!(observed().await, Some(format!("acme/probe-project main {NEXT_COMMIT} []")));
        assert!(asked().is_empty());

        // Also a Project without maintenance is observed, and as privately.
        assert_eq!(patch_project(&s, json!({"maintenance":"off"})).await.0, StatusCode::OK);
        *committed.lock().unwrap() = scanned(COMMIT, "main");
        observe().await;
        assert_eq!(observed().await, good);
        assert!(asked().is_empty());
    }).await;
    server.abort();
}

/// What the lockfiles of a readable checkout have decides the answer, and never whether somebody outside is asked.
#[tokio::test]
async fn tasks_dependencies_refused_in_the_checkout_are_not_looked_up_at_github() {
    let fixtures = Arc::<Sources>::default();
    let (api, server) = mock_sources(Arc::clone(&fixtures)).await;
    let feeds = Feeds::start().await;
    publish(&feeds, 0);
    let app = crate::app::testing_mcp_from(hub(&api));
    app.scope(async || {
        let s = state(&app).await;
        enable_tasks(&s).await;
        let project = create_project(&s).await;
        // No webhook told whether it is public, and GitHub would say that it is.
        store_app_with_secret(TEST_KEY, Some(WEBHOOK_SECRET)).await;
        assert_eq!(patch_project(&s, json!({"maintenance":"on"})).await.0, StatusCode::OK);
        let metrics = MetricsNode::place(&app, &s).await;
        metrics.follow(&feeds).await;
        let good = Arc::new(Mutex::new(scanned(COMMIT, "main")));
        checkout(&app, project, Arc::clone(&good), good).await;
        let observe = reconcile;
        let confirmed = async || {
            let count = db::sql("SELECT count(*) FROM task_project_observations WHERE evidence IS NOT NULL").unwrap();
            count.scalar::<i64>().await.unwrap() == Some(1)
        };
        observe().await;
        let found = findings(project).await;
        assert_eq!(found.1[0]["name"], "itoa");
        assert!(confirmed().await);

        // Both lockfiles are under the limit for a file, and only the second inventory is over the one for a reply.
        let workspace = |padding: &str| {
            let mut lockfile = "lockfileVersion: '9.0'\npackages:\n".to_owned();
            for index in 0..8_000 {
                lockfile.push_str(&format!("  '@example/{padding}module-{index:04}@1.0.0':\n    resolution: {{integrity: sha512-fixture}}\n"));
            }
            assert!(lockfile.len() < orbit_proto::dependencies::MAX_LOCKFILE_BYTES);
            lockfile
        };
        let agent = Arc::clone(crate::api::tests::state(&app).await.bus.agent().unwrap());
        let answers = |lockfile: String| {
            let scan = orbit_agent::dependencies::scan(|file| {
                Ok((file == Lockfile::Pnpm).then(|| lockfile.clone().into_bytes()))
            });
            let answer = scan.map(|mut inventory| {
                inventory.head = Some(orbit_proto::dependencies::Head { commit: NEXT_COMMIT.into(), branch: Some("main".into()) });
                serde_json::to_value(inventory).unwrap()
            });
            agent.answers_for(NODE, move |kind, _| {
                (kind == <rpc::DependencyScan as rpc::Call>::KIND).then(|| answer.clone().map_err(Into::into))
            });
        };
        let invalid = [
            (workspace(&"x".repeat(30)), "dependencies.inventory_too_large"),
            ("lockfileVersion: '99.0'\n".to_owned(), "dependencies.lockfile_invalid"),
        ];
        for (lockfile, expected) in invalid {
            answers(lockfile);
            assert_eq!(refusals().await, [expected]);
            // A read still has the commit that was recorded before.
            let (status, body) = read_project(&app).await;
            assert_eq!((status, &body["data"]["source"]["commit"]), (StatusCode::OK, &json!(COMMIT)));
            assert_eq!(findings(project).await, found);
            assert!(!confirmed().await, "{expected}");
            assert!(fixtures.requests.lock().unwrap().is_empty(), "{expected}: GitHub was asked");
        }
        // A file that the node cannot read, and a node that gives no answer in time, can be for what is in it too.
        for (error, expected) in [
            ("dependencies.lockfile_unreadable: could not read pnpm-lock.yaml", "dependencies.lockfile_unreadable"),
            ("rpc.failed: synthetic", "dependencies.agent_unavailable"),
        ] {
            agent.answers_for(NODE, move |kind, _| {
                (kind == <rpc::DependencyScan as rpc::Call>::KIND).then(|| Err(error.to_owned().into()))
            });
            assert_eq!(refusals().await, [expected]);
            assert_eq!(read_project(&app).await.0, StatusCode::OK);
            assert!(fixtures.requests.lock().unwrap().is_empty(), "{expected}: GitHub was asked");
        }
        answers(workspace(""));
        observe().await;
        let (status, body) = read_project(&app).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["data"]["packages"].as_array().unwrap().len(), 8_000);
        assert!(confirmed().await);
        assert!(fixtures.requests.lock().unwrap().is_empty());

        // A checkout that cannot be used, whatever it has, leaves the public source to GitHub.
        for error in [
            "dependencies.checkout_unusable: synthetic",
            "instance.workspace_unavailable: synthetic",
        ] {
            agent.answers_for(NODE, move |kind, _| {
                (kind == <rpc::DependencyScan as rpc::Call>::KIND).then(|| Err(error.to_owned().into()))
            });
            observe().await;
            let (status, body) = read_project(&app).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(body["data"]["source"]["commit"], COMMIT);
            assert!(!std::mem::take(&mut *fixtures.requests.lock().unwrap()).is_empty());
        }
        // So does a node that is away, which is known before anything is read.
        answers(workspace(&"x".repeat(30)));
        let scans = agent_scans(&app).await;
        crate::presence::test_go_offline(&*crate::api::tests::state(&app).await, NODE, Utc::now()).await;
        observe().await;
        let (status, body) = read_project(&app).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(agent_scans(&app).await, scans);
        assert!(!fixtures.requests.lock().unwrap().is_empty());
    }).await;
    server.abort();
}

/// What someone edits in the default Instance is not what the recorded commit has.
#[tokio::test]
async fn tasks_maintenance_follows_the_commit_of_a_checkout_and_not_its_local_edits() {
    let fixtures = Arc::new(Sources {
        listed_private: AtomicBool::new(true),
        ..Default::default()
    });
    let (api, server) = mock_sources(Arc::clone(&fixtures)).await;
    let feeds = Feeds::start().await;
    publish(&feeds, 0);
    let app = crate::app::testing_mcp_from(hub(&api));
    app.scope(async || {
        let s = state(&app).await;
        enable_tasks(&s).await;
        let project = create_project(&s).await;
        store_app(&s, true).await;
        assert_eq!(
            patch_project(&s, json!({"maintenance":"on"})).await.0,
            StatusCode::OK
        );
        let metrics = MetricsNode::place(&app, &s).await;
        metrics.follow(&feeds).await;
        let work = crate::extensions::registry()
            .find("tasks")
            .unwrap()
            .scheduled_work();
        let hour = async || {
            asked_before(6 * 60).await;
            for work in [&work[3], &work[4]] {
                crate::extensions::schedule::tick("tasks", work)
                    .await
                    .unwrap();
            }
            crate::extensions::settle_background().await;
        };
        let rounds = async || {
            db::sql("SELECT count(*) FROM task_maintenance_rounds")
                .unwrap()
                .scalar::<i64>()
                .await
                .unwrap()
                .unwrap()
        };
        let clean = |commit: &str| {
            let mut clean = scanned(commit, "main");
            clean["packages"] = json!([{"ecosystem":"cargo","name":"ryu","version":"1.0.20"}]);
            clean
        };
        // The commit is clean, and the workspace has a dependency with an advisory and a fix.
        let committed = Arc::new(Mutex::new(clean(COMMIT)));
        let edited = Arc::new(Mutex::new(scanned(COMMIT, "main")));
        checkout(&app, project, Arc::clone(&committed), Arc::clone(&edited)).await;
        hour().await;
        assert_eq!(findings(project).await, (json!([]), json!([])));
        assert_eq!(rounds().await, 0);

        // Once that is committed it counts, and removing it in the workspace alone does not end it.
        *committed.lock().unwrap() = scanned(NEXT_COMMIT, "main");
        *edited.lock().unwrap() = clean(NEXT_COMMIT);
        hour().await;
        let (updates, advisories) = findings(project).await;
        assert_eq!(
            (&updates[0]["name"], &advisories[0]["name"]),
            (&json!("itoa"), &json!("itoa"))
        );
        assert_eq!(rounds().await, 1);
        let (_, tasks) = call(&s, Method::GET, "/api/v1/tasks", None).await;
        assert!(
            tasks["data"][0]["brief"]
                .as_str()
                .unwrap()
                .contains(NEXT_COMMIT)
        );
        assert!(fixtures.requests.lock().unwrap().is_empty());
    })
    .await;
    server.abort();
}

/// pnpm names no registry, so every package of its lockfile is unverified.
#[tokio::test]
async fn tasks_dependencies_keep_every_package_of_a_large_workspace_without_registries() {
    const PACKAGES: usize = 8_000;
    let mut lockfile = "lockfileVersion: '9.0'\npackages:\n".to_owned();
    for index in 0..PACKAGES {
        lockfile.push_str(&format!(
            "  '@example/module-{index:04}@1.0.0':\n    resolution: {{integrity: sha512-fixture}}\n"
        ));
    }
    let scan = {
        let lockfile = lockfile.clone();
        orbit_agent::dependencies::scan(|file| {
            Ok((file == Lockfile::Pnpm).then(|| lockfile.clone().into_bytes()))
        })
    };
    let inventory = serde_json::to_value(scan.expect("the agent answers")).unwrap();
    let fixtures = Arc::new(Sources {
        private: BTreeMap::from([("pnpm-lock.yaml", lockfile)]),
        ..Default::default()
    });
    let (api, server) = mock_sources(fixtures).await;
    let feeds = Feeds::start().await;
    publish(&feeds, 0);
    let app = crate::app::testing_mcp_from(hub(&api));
    app.scope(async || {
        let s = state(&app).await;
        enable_tasks(&s).await;
        let project = create_project(&s).await;
        store_app(&s, false).await;
        assert_eq!(patch_project(&s, json!({"maintenance":"on"})).await.0, StatusCode::OK);
        let metrics = MetricsNode::place(&app, &s).await;
        metrics.follow(&feeds).await;
        let unknown = async |path: &str| {
            let (status, body) = call(&s, Method::GET, path, None).await;
            assert_eq!(status, StatusCode::OK, "{}", code(&body));
            let packages = body["data"]["packages"].as_array().unwrap();
            assert_eq!(packages.len(), PACKAGES);
            assert_eq!(packages[7], json!({"ecosystem":"npm","name":"@example/module-0007","version":"1.0.0","advisory_ids":null}));
            assert!(packages.iter().all(|package| package["advisory_ids"].is_null() && package.as_object().unwrap().len() == 4));
        };
        hour().await;
        unknown(PROJECT_PATH).await;
        let stored = db::sql("SELECT inventory FROM task_project_observations WHERE evidence IS NOT NULL")
            .unwrap().scalar::<String>().await.unwrap().expect("the observation is recorded");
        let stored: Inventory = serde_json::from_str(&stored).unwrap();
        assert_eq!(stored.packages.len(), PACKAGES);

        let inventory = Arc::new(Mutex::new(inventory));
        let instance = checkout(&app, project, Arc::clone(&inventory), inventory).await;
        end(&app, instance, "deploy", COMMIT, true).await;
        unknown(&format!("/api/v1/instances/{instance}/dependencies")).await;
    }).await;
    server.abort();
}

async fn agent_scans(app: &laravel::Application) -> usize {
    let state = crate::api::tests::state(app).await;
    let runs = state.bus.agent().unwrap().runs();
    runs.iter()
        .filter(|run| run.kind == <rpc::DependencyScan as rpc::Call>::KIND)
        .count()
}

/// What the world outside the fleet saw of one Hub, and what its callers and its log did.
struct Seen {
    github: Vec<Request>,
    feeds: Vec<Request>,
    /// The host of every connection that any HTTP client of the process began, whoever made it.
    connections: BTreeSet<String>,
    read: Value,
    findings: (Value, Value),
    log: String,
}

/// The hosts in `log` that `reqwest` began to connect to.
fn connections(log: &str) -> BTreeSet<String> {
    log.lines()
        .filter(|line| line.contains("reqwest::connect"))
        .filter_map(|line| {
            line.split_once("starting new connection '")?
                .1
                .split('"')
                .nth(1)
        })
        .map(str::to_owned)
        .collect()
}

/// Reads, observes, loses the feeds, tries again and recovers, for a Project with the lockfiles of `private`.
async fn watch(private: BTreeMap<&'static str, String>) -> Seen {
    let fixtures = Arc::new(Sources {
        private,
        ..Default::default()
    });
    let (api, server) = mock_sources(Arc::clone(&fixtures)).await;
    let feeds = Feeds::start().await;
    publish(&feeds, 0);
    // `reqwest` tells the `log` crate of its connections.
    let _ = tracing_log::LogTracer::init();
    let log = Arc::<Mutex<Vec<u8>>>::default();
    let writer = Arc::clone(&log);
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_ansi(false)
        .with_writer(move || Log(Arc::clone(&writer)))
        .finish();
    let _logged = tracing::subscriber::set_default(subscriber);
    let app = crate::app::testing_mcp_from(hub(&api));
    let (read, found) = app
        .scope(async || {
            let s = state(&app).await;
            enable_tasks(&s).await;
            let project = create_project(&s).await;
            store_app(&s, false).await;
            assert_eq!(
                patch_project(&s, json!({"maintenance":"on"})).await.0,
                StatusCode::OK
            );
            let metrics = MetricsNode::place(&app, &s).await;
            let start = Utc::now();
            // No copy yet, a good one, two outages that are tried again, and a good one.
            reconcile().await;
            metrics.follow(&feeds).await;
            for (hours, failure) in [
                (0, None),
                (25, Some(Failure::Refused)),
                (27, Some(Failure::Interrupted)),
                (29, None),
            ] {
                feeds.fail(failure);
                metrics.refresh(start + TimeDelta::hours(hours)).await;
                reconcile().await;
                let (status, body) = call(&s, Method::GET, PROJECT_PATH, None).await;
                assert_eq!(status, StatusCode::OK, "{body}");
                assert!(
                    !tool(&s, PROJECT_TOOL, json!({"project":"probe-project"}))
                        .await
                        .1
                );
            }
            let (_, read) = call(&s, Method::GET, PROJECT_PATH, None).await;
            (read, findings(project).await)
        })
        .await;
    server.abort();
    let feeds = feeds.requests().into_iter().map(|mut request| {
        // The port of the test's own server.
        request.headers.retain(|(name, _)| name != "host");
        request
    });
    let log = || String::from_utf8(log.lock().unwrap().clone()).unwrap();
    let seen = log();
    // The recorder hears of a host that no fixture stands for, also when nobody answers there.
    let stray = orbit_http::hardened_client(Duration::from_secs(1), Duration::from_secs(1))
        .build()
        .unwrap();
    stray
        .get("http://registry.example.invalid/@customer-acme")
        .send()
        .await
        .unwrap_err();
    assert!(connections(&log()).contains("registry.example.invalid"));
    Seen {
        connections: connections(&seen),
        github: std::mem::take(&mut *fixtures.requests.lock().unwrap()),
        feeds: feeds.collect(),
        read,
        findings: found,
        log: seen,
    }
}

struct Log(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Log {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn tasks_dependencies_leave_no_trace_of_the_inventory_outside_the_fleet() {
    let public = watch(BTreeMap::from([(
        "package-lock.json",
        json!({"lockfileVersion":3,"packages":{"":{"version":"1.0.0"}}}).to_string(),
    )]))
    .await;
    // Other names, versions and lockfiles, one of them with a version that nobody can check.
    let private = watch(BTreeMap::from([
        ("npm-shrinkwrap.json", json!({"lockfileVersion":3,"packages":{
            "":{"version":"1.0.0"},
            "node_modules/@customer-acme/secret-billing":{
                "version":"7.7.71","resolved":"https://registry.customer-acme.example/@customer-acme/secret-billing-7.7.71.tgz"
            },
            "node_modules/@acme/tool":{"version":"1.3.0","resolved":"https://registry.npmjs.org/@acme/tool/-/tool-1.3.0.tgz"},
        }}).to_string()),
        ("composer.lock", json!({"packages":[
            {"name":"customer-acme/private-plugin","version":"dev-customer-branch"},
            {"name":"psr/log","version":"3.0.2","notification-url":"https://packagist.org/downloads/"},
        ]}).to_string()),
        // `collides` is also the name of a public crate with an advisory and a fix. This one is another crate.
        ("Cargo.lock", r#"
            version = 4
            [[package]]
            name = "internal_ledger"
            version = "9.8.76"
            source = "registry+https://registry.customer-acme.example/index"
            [[package]]
            name = "collides"
            version = "1.0.0"
            source = "sparse+https://registry.customer-acme.example/index/"
            [[package]]
            name = "itoa"
            version = "1.0.15"
            source = "registry+https://github.com/rust-lang/crates.io-index"
        "#.to_owned()),
    ]))
    .await;

    // The results differ, so the inventories were matched.
    assert_eq!(public.read["data"]["packages"], json!([]));
    assert_eq!(public.findings, (json!([]), json!([])));
    assert_eq!(
        private.read["data"]["packages"],
        json!([
            {"ecosystem":"composer","name":"customer-acme/private-plugin","version":"dev-customer-branch","advisory_ids":null},
            {"ecosystem":"composer","name":"psr/log","version":"3.0.2","advisory_ids":["GHSA-composer-fixture"]},
            {"ecosystem":"npm","name":"@acme/tool","version":"1.3.0","advisory_ids":[]},
        {"ecosystem":"npm","name":"@customer-acme/secret-billing","version":"7.7.71","advisory_ids":null},
        {"ecosystem":"cargo","name":"collides","version":"1.0.0","advisory_ids":null},
        {"ecosystem":"cargo","name":"internal_ledger","version":"9.8.76","advisory_ids":null},
        {"ecosystem":"cargo","name":"itoa","version":"1.0.15","advisory_ids":["RUSTSEC-2000-0001"]},
        ])
    );
    let names = |findings: &Value| {
        let findings = findings.as_array().unwrap().iter();
        findings
            .map(|finding| finding["name"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        names(&private.findings.0),
        ["psr/log", "@acme/tool", "itoa"]
    );
    assert_eq!(names(&private.findings.1), ["psr/log", "itoa"]);

    // Only the two fixtures were ever connected to: no registry, also not in vain.
    for seen in [&public, &private] {
        assert_eq!(seen.connections, BTreeSet::from(["127.0.0.1".to_owned()]));
    }
    // Nobody outside could tell the two apart: each destination, path, header and body is the same.
    assert_eq!(public.feeds, private.feeds);
    // Six catalogs at 0, 25, 27 and 29 hours.
    assert_eq!(private.feeds.len(), 24);
    assert!(
        private
            .feeds
            .iter()
            .all(|request| request.method == "GET" && request.body.is_empty())
    );
    let sorted = |requests: Vec<Request>| {
        // The lockfiles are read at the same time, so they arrive in any order.
        let mut requests: Vec<_> = requests
            .into_iter()
            .map(|request| format!("{request:?}"))
            .collect();
        requests.sort();
        requests
    };
    let (public_github, private_github) = (sorted(public.github), sorted(private.github));
    assert!(!private_github.is_empty());
    assert_eq!(public_github, private_github);

    let outside = format!("{:?}{}", private.feeds, private_github.concat());
    for name in [
        "customer-acme",
        "secret-billing",
        "private-plugin",
        "customer-branch",
        "internal_ledger",
        "collides",
        "psr/log",
        "@acme/tool",
    ] {
        assert!(!outside.contains(name), "a request names {name}");
        assert!(!private.log.contains(name), "the log names {name}");
    }
    for version in ["7.7.71", "9.8.76"] {
        assert!(!outside.contains(version), "a request has {version}");
        assert!(!private.log.contains(version), "the log has {version}");
    }
    assert!(
        private.log.contains("dependencies.advisories_stale"),
        "the log tells of the outage"
    );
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

/// The repository and branch that `project` is recorded for, the commit, and whether its findings are confirmed.
async fn observation(project: i64) -> Option<(String, String, bool)> {
    let row = db::sql(
        "SELECT repository || ' ' || branch, commit_sha, evidence IS NOT NULL FROM task_project_observations WHERE project_id = ?1",
    )
    .unwrap()
    .bind(project)
    .select_one()
    .await
    .unwrap()?;
    Some((
        row.try_get(0).unwrap(),
        row.try_get(1).unwrap(),
        row.try_get(2).unwrap(),
    ))
}

#[tokio::test]
async fn tasks_observe_records_changed_findings_of_every_project() {
    let fixtures = Arc::new(Sources {
        mixed_lockfiles: true,
        ..Default::default()
    });
    let (api, server) = mock_sources(Arc::clone(&fixtures)).await;
    let feeds = Feeds::start().await;
    publish(&feeds, 0);
    let app = crate::app::testing_mcp_from(hub(&api));
    app.scope(async || {
        let s = state(&app).await;
        let work = &crate::extensions::registry().find("tasks").unwrap().scheduled_work()[3];
        assert_eq!(work.period, std::time::Duration::from_hours(1));
        let minute = &crate::extensions::registry().find("tasks").unwrap().scheduled_work()[6];
        assert_eq!(minute.period, std::time::Duration::from_mins(1));
        let metrics = MetricsNode::place(&app, &s).await;
        metrics.follow(&feeds).await;
        let mut now = Utc::now();
        let tick = reconcile;
        let hour = || crate::extensions::schedule::tick("tasks", work);
        // Nobody turns maintenance on for any of them. The first is public at GitHub. The second has a checkout in the fleet on the
        // branch that it releases from, and no App. Of the third there is no source that Orbit could read.
        let project_id = create_project(&s).await;
        store_app(&s, false).await;
        let mut others = Vec::new();
        for slug in ["customer", "unreadable"] {
            let (status, body) = call(&s, Method::POST, "/api/v1/projects", Some(json!({
                "slug":slug, "type":"laravel-app", "root":"public",
                "repository_url":format!("https://git.example.com/acme/{slug}.git"), "default_branch":"release",
            }))).await;
            assert_eq!(status, StatusCode::CREATED, "{body}");
            others.push(body["data"]["id"].as_i64().unwrap());
        }
        let [customer, unreadable] = others[..] else { panic!("two more Projects") };
        let committed = Arc::new(Mutex::new(scanned(COMMIT, "release")));
        let instance = checkout(&app, customer, Arc::clone(&committed), Arc::default()).await;
        // Its container sleeps, and nothing wakes it for this.
        db::sql("UPDATE instances SET power = 'asleep', branch = 'release' WHERE id = ?1")
            .unwrap().bind(instance).statement().await.unwrap();
        tick().await;
        assert_eq!(agent_scans(&app).await, 0, "Tasks is off");
        enable_tasks(&s).await;
        // The feeds are kept up to date also while no Project is observed.
        let refreshes = || metrics.asked(rpc::kind::METRICS_ADVISORIES_REFRESH);
        assert!(refreshes().is_empty());
        crate::extensions::schedule::tick("tasks", minute).await.unwrap();
        assert_eq!(refreshes(), [json!({})]);
        assert!(metrics.asked(rpc::kind::METRICS_ADVISORIES).is_empty());
        assert_eq!(fixtures.scans.load(Ordering::Relaxed), 0);
        assert_eq!(operation_count().await, 0);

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
        let mut changed = BTreeSet::new();
        for op in listing["data"].as_array().unwrap() {
            assert_eq!(op["status"], "succeeded");
            assert_eq!(op["kind"], "project.observe");
            let detail = format!("/api/v1/operations/{}", op["id"].as_str().unwrap());
            let (status, detail) = call(&s, Method::GET, &detail, None).await;
            assert_eq!(status, StatusCode::OK, "{detail}");
            changed.insert(detail["data"]["input"]["project_id"].as_i64().unwrap());
        }
        assert_eq!(changed, BTreeSet::from([project_id, customer]));
        assert_eq!(operation_count().await, 2);
        assert_eq!(tool(&s, "operation-list", json!({"kind":"project.observe"})).await, (listing, false));

        // The one that cannot be read holds up no other, and nothing says that it is clean.
        assert_eq!(observation(project_id).await, Some(("acme/probe-project main".into(), COMMIT.into(), true)));
        assert_eq!(observation(customer).await, Some(("git.example.com/acme/customer release".into(), COMMIT.into(), true)));
        assert_eq!(observation(unreadable).await, None);
        assert_eq!(findings(customer).await.1, json!([
            {"ecosystem":"cargo","name":"itoa","version":"1.0.15","id":"RUSTSEC-2000-0001"}
        ]));

        // Until the next hour would be the seventh nobody is asked again, whether there was an answer or not.
        let counts = async || (fixtures.scans.load(Ordering::Relaxed), agent_scans(&app).await, fixtures.requests.lock().unwrap().len());
        let asked = counts().await;
        for minutes in [0, 4 * 60 + 59] {
            asked_before(minutes).await;
            hour().await.unwrap();
            assert_eq!(counts().await, asked, "after {minutes} minutes");
        }
        // At the same commit the recorded inventory is good, so GitHub is asked for no lockfile.
        let requests = asked.2;
        asked_before(5 * 60).await;
        hour().await.unwrap();
        assert_eq!((counts().await.0, counts().await.1), (asked.0 + 1, asked.1 + 1));
        let later: Vec<_> = fixtures.requests.lock().unwrap()[requests..].iter().map(|request| request.uri.clone()).collect();
        assert!(!later.iter().any(|uri| uri.contains("/contents/")), "{later:?}");

        // A new commit is recorded, and alone is no Operation.
        fixtures.new_commit.store(true, Ordering::Relaxed);
        *committed.lock().unwrap() = scanned(NEXT_COMMIT, "release");
        tick().await;
        assert_eq!(findings(project_id).await, (updates, advisories));
        for project in [project_id, customer] {
            let (_, commit, confirmed) = observation(project).await.unwrap();
            assert_eq!((commit.as_str(), confirmed), (NEXT_COMMIT, true));
        }
        assert_eq!(operation_count().await, 2);
        // A checkout on another branch says nothing about the one that is configured.
        *committed.lock().unwrap() = scanned(COMMIT, "main");
        tick().await;
        let (_, commit, confirmed) = observation(customer).await.unwrap();
        assert_eq!((commit.as_str(), confirmed), (NEXT_COMMIT, false));
        assert!(observation(project_id).await.unwrap().2);
        *committed.lock().unwrap() = scanned(NEXT_COMMIT, "release");
        let orders: BTreeSet<_> = crate::api::tests::state(&app).await.bus.agent().unwrap().runs()
            .into_iter().filter(|run| run.node == NODE).map(|run| run.kind).collect();
        assert_eq!(orders, BTreeSet::from([<rpc::DependencyScan as rpc::Call>::KIND.to_owned()]), "its node was asked for nothing else");

        publish(&feeds, 1);
        now += TimeDelta::hours(25);
        metrics.refresh(now).await;
        tick().await;
        let current = findings(project_id).await;
        assert_eq!(current.0[0]["latest"], "5.0.0");
        assert_eq!(current.1[0]["id"], "GHSA-new-fixture");
        assert_eq!(current.1.as_array().unwrap().len(), 3);
        tick().await;
        assert_eq!(operation_count().await, 3);
        // Neither an outage nor a node that does not answer ends a finding, although the feeds would have fewer now.
        publish(&feeds, 0);
        for failure in [Failure::Refused, Failure::Interrupted, Failure::Garbled] {
            feeds.fail(Some(failure));
            now += TimeDelta::hours(25);
            metrics.refresh(now).await;
            tick().await;
            assert_eq!(findings(project_id).await, current);
            assert_eq!(operation_count().await, 3);
        }
        feeds.fail(None);
        publish(&feeds, 1);
        now += TimeDelta::hours(25);
        metrics.refresh(now).await;
        metrics.fail(Some("rpc.unknown: no call metrics.advisories"));
        tick().await;
        metrics.fail(None);
        assert_eq!(findings(project_id).await, current);
        assert_eq!(operation_count().await, 3);

        // Good findings start nothing in a Project that did not ask for maintenance.
        tick().await;
        assert!(observation(project_id).await.unwrap().2 && observation(customer).await.unwrap().2);
        let routine = &crate::extensions::registry().find("tasks").unwrap().scheduled_work()[4];
        crate::extensions::schedule::tick("tasks", routine).await.unwrap();
        let rounds = db::sql("SELECT count(*) FROM task_maintenance_rounds").unwrap();
        assert_eq!(rounds.scalar::<i64>().await.unwrap(), Some(0));
        let (status, body) = call(&s, Method::GET, "/api/v1/tasks", None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["data"].as_array().unwrap().len(), 1);
        assert_eq!(body["data"][0]["id"], task["data"]["id"]);
        assert_eq!(body["data"][0]["status"], task["data"]["status"]);

        let scans = fixtures.scans.load(Ordering::Relaxed);
        assert_eq!(switch(&s, "tasks", "disable").await.0, StatusCode::OK);
        tick().await;
        assert_eq!(fixtures.scans.load(Ordering::Relaxed), scans);
        assert_eq!(findings(project_id).await, current);

        let names = tool_names(&s).await;
        assert!(!names.iter().any(|name| matches!(name.as_str(), "project-observe" | "project-maintenance-inspect")));
        assert_eq!(call(&s, Method::POST, "/api/v1/projects/probe-project/maintenance/inspect", None).await.0, StatusCode::NOT_FOUND);

        assert_eq!(switch(&s, "tasks", "enable").await.0, StatusCode::OK);
        fixtures.no_lockfiles.store(true, Ordering::Relaxed);
        fixtures.new_commit.store(false, Ordering::Relaxed);
        tick().await;
        assert_eq!(findings(project_id).await, (json!([]), json!([])));
        assert_eq!(operation_count().await, 4);
    }).await;
    server.abort();
}

/// The feeds change, and nobody can read the source of the Project.
#[tokio::test]
async fn tasks_match_recorded_packages_again_without_their_source() {
    let fixtures = Arc::<Sources>::default();
    let (api, server) = mock_sources(Arc::clone(&fixtures)).await;
    let feeds = Feeds::start().await;
    publish(&feeds, 0);
    let app = crate::app::testing_mcp_from(hub(&api));
    app.scope(async || {
        let s = state(&app).await;
        enable_tasks(&s).await;
        let project = create_project(&s).await;
        store_app(&s, true).await;
        checkout(
            &app,
            project,
            Arc::new(Mutex::new(scanned(COMMIT, "main"))),
            Arc::default(),
        )
        .await;
        let hour = async || {
            let work = crate::extensions::registry()
                .find("tasks")
                .unwrap()
                .scheduled_work();
            crate::extensions::schedule::tick("tasks", &work[3])
                .await
                .unwrap();
        };
        let confirmed = async || observation(project).await.unwrap().2;
        // The inventory is recorded before there is anything to match it in, and nothing says that it is clean.
        hour().await;
        assert_eq!(findings(project).await, (json!([]), json!([])));
        assert!(!confirmed().await);
        let scans = agent_scans(&app).await;
        assert_eq!(scans, 1);

        // From here on the node of the Project is away.
        crate::presence::test_go_offline(&*crate::api::tests::state(&app).await, NODE, Utc::now())
            .await;
        let metrics = MetricsNode::place(&app, &s).await;
        metrics.follow(&feeds).await;
        hour().await;
        let (updates, advisories) = findings(project).await;
        assert_eq!(
            (&updates[0]["latest"], &advisories[0]["id"]),
            (&json!("1.0.16"), &json!("RUSTSEC-2000-0001"))
        );
        assert!(confirmed().await);
        // An unchanged feed is not asked again.
        let matched = || metrics.asked(rpc::kind::METRICS_ADVISORIES).len();
        let before = matched();
        hour().await;
        assert_eq!(matched(), before);

        let itoa = |id: &str, fixed: &str| {
            let events = json!([{"introduced": "0"}, {"fixed": fixed}]);
            advisory(id, Ecosystem::Cargo, "itoa", &events)
        };
        let mut now = Utc::now();
        let mut next = async |id: &str, fixed: &str, failure: Option<Failure>| {
            feeds.publish(Ecosystem::Cargo, &[itoa(id, fixed)]);
            feeds.fail(failure);
            now += TimeDelta::hours(25);
            metrics.refresh(now).await;
            hour().await;
            let (updates, advisories) = findings(project).await;
            (
                updates[0]["latest"].as_str().unwrap().to_owned(),
                advisories[0]["id"].as_str().unwrap().to_owned(),
            )
        };
        let found = |fixed: &str, id: &str| (fixed.to_owned(), id.to_owned());
        assert_eq!(
            next("RUSTSEC-2", "1.0.17", None).await,
            found("1.0.17", "RUSTSEC-2")
        );
        assert!(confirmed().await);
        // A feed that fails ends nothing and confirms nothing, until it is back.
        assert_eq!(
            next("RUSTSEC-3", "1.0.18", Some(Failure::Refused)).await,
            found("1.0.17", "RUSTSEC-2")
        );
        assert!(!confirmed().await);
        assert_eq!(
            next("RUSTSEC-3", "1.0.18", None).await,
            found("1.0.18", "RUSTSEC-3")
        );
        assert!(confirmed().await);
        assert_eq!(agent_scans(&app).await, scans);
        assert!(
            fixtures.requests.lock().unwrap().is_empty(),
            "no source was asked"
        );

        // Once the source is due and does not answer, the recorded packages are matched on, but a feed does not confirm them.
        asked_before(6 * 60).await;
        assert_eq!(
            next("RUSTSEC-4", "1.0.19", None).await,
            found("1.0.19", "RUSTSEC-4")
        );
        assert!(!confirmed().await);
        assert_eq!(
            next("RUSTSEC-5", "1.0.20", None).await,
            found("1.0.20", "RUSTSEC-5")
        );
        assert!(!confirmed().await);
        assert_eq!(observation(project).await.unwrap().1, COMMIT);
        // The source is back.
        crate::presence::test_heartbeat(NODE, Utc::now())
            .await
            .unwrap();
        reconcile().await;
        assert!(confirmed().await);
    })
    .await;
    server.abort();
}

/// A push makes what is recorded of the commit before stale at once: the routine is a job of its own and does not wait for a read.
#[tokio::test]
async fn tasks_start_no_maintenance_from_a_commit_that_a_push_left_behind() {
    let fixtures = Arc::new(Sources {
        listed_private: AtomicBool::new(true),
        ..Default::default()
    });
    let (api, server) = mock_sources(Arc::clone(&fixtures)).await;
    let feeds = Feeds::start().await;
    publish(&feeds, 0);
    let app = crate::app::testing_mcp_from(hub(&api));
    app.scope(async || {
        let s = state(&app).await;
        enable_tasks(&s).await;
        let project = create_project(&s).await;
        store_app(&s, true).await;
        let configured = json!({"maintenance":"on","default_branch":"release"});
        assert_eq!(patch_project(&s, configured).await.0, StatusCode::OK);
        let metrics = MetricsNode::place(&app, &s).await;
        metrics.follow(&feeds).await;
        let committed = Arc::new(Mutex::new(scanned(COMMIT, "release")));
        checkout(&app, project, Arc::clone(&committed), Arc::default()).await;
        let routine = async || {
            let work = crate::extensions::registry()
                .find("tasks")
                .unwrap()
                .scheduled_work();
            crate::extensions::schedule::tick("tasks", &work[4])
                .await
                .unwrap();
            let rounds = db::sql("SELECT count(*) FROM task_maintenance_rounds").unwrap();
            rounds.scalar::<i64>().await.unwrap().unwrap()
        };
        let recorded = async || {
            let (_, commit, confirmed) = observation(project).await.unwrap();
            (commit, confirmed)
        };
        reconcile().await;
        assert_eq!(recorded().await, (COMMIT.to_owned(), true));
        let good = findings(project).await;

        // Pushes to another branch say nothing about the one that is configured.
        push(&s, "main", COMMIT, NEXT_COMMIT, 1).await;
        crate::extensions::settle_background().await;
        assert_eq!(recorded().await, (COMMIT.to_owned(), true));
        push(&s, "release", COMMIT, NEXT_COMMIT, 2).await;
        assert_eq!(routine().await, 0, "its read may not even have begun");
        crate::extensions::settle_background().await;
        // The checkout is behind until someone updates it. What an earlier release recorded of it does not count either.
        reconcile().await;
        assert_eq!(recorded().await, (COMMIT.to_owned(), false));
        assert_eq!(findings(project).await, good);
        assert_eq!(routine().await, 0);
        db::sql("UPDATE task_project_observations SET evidence = '{}'")
            .unwrap()
            .statement()
            .await
            .unwrap();
        assert_eq!(routine().await, 0);

        // A deploy of the default Instance updates the checkout.
        *committed.lock().unwrap() = scanned(NEXT_COMMIT, "release");
        let tasks = crate::extensions::registry().find("tasks").unwrap();
        tasks
            .copy_admission_may_have_reopened(project)
            .await
            .unwrap();
        crate::extensions::settle_background().await;
        assert_eq!(recorded().await, (NEXT_COMMIT.to_owned(), true));
        assert_eq!(routine().await, 1);
        let (_, tasks) = call(&s, Method::GET, "/api/v1/tasks", None).await;
        let brief = tasks["data"][0]["brief"].as_str().unwrap();
        assert!(
            brief.contains(NEXT_COMMIT) && !brief.contains(COMMIT),
            "{brief}"
        );
        assert!(
            fixtures.requests.lock().unwrap().is_empty(),
            "nobody outside was asked"
        );
    })
    .await;
    server.abort();
}

/// What the lockfiles of a checkout have decides neither whether GitHub is asked nor when anybody is, also after a push that left
/// the checkout behind.
#[tokio::test]
async fn tasks_ask_the_same_of_a_checkout_that_is_behind_whatever_its_lockfiles_have() {
    let fixtures = Arc::new(Sources {
        new_commit: AtomicBool::new(true),
        ..Default::default()
    });
    let (api, server) = mock_sources(Arc::clone(&fixtures)).await;
    let feeds = Feeds::start().await;
    publish(&feeds, 0);
    let app = crate::app::testing_mcp_from(hub(&api));
    app.scope(async || {
        let s = state(&app).await;
        enable_tasks(&s).await;
        let project = create_project(&s).await;
        // No webhook told whether it is public, and GitHub would say that it is.
        store_app_with_secret(TEST_KEY, Some(WEBHOOK_SECRET)).await;
        let metrics = MetricsNode::place(&app, &s).await;
        metrics.follow(&feeds).await;
        let committed = Arc::new(Mutex::new(scanned(COMMIT, "main")));
        checkout(&app, project, Arc::clone(&committed), Arc::default()).await;
        reconcile().await;
        assert!(observation(project).await.unwrap().2);
        push(&s, "main", COMMIT, NEXT_COMMIT, 1).await;
        crate::extensions::settle_background().await;

        let agent = Arc::clone(crate::api::tests::state(&app).await.bus.agent().unwrap());
        let refused = |reason: &'static str| {
            agent.answers_for(NODE, move |kind, _| {
                (kind == <rpc::DependencyScan as rpc::Call>::KIND)
                    .then(|| Err(reason.to_owned().into()))
            });
        };
        let work = crate::extensions::registry()
            .find("tasks")
            .unwrap()
            .scheduled_work();
        for reason in [
            None,
            Some("dependencies.lockfile_invalid: synthetic"),
            Some("dependencies.inventory_too_large: synthetic"),
        ] {
            reason.map(refused);
            let scans = agent_scans(&app).await;
            reconcile().await;
            for _ in 0..2 {
                crate::extensions::schedule::tick("tasks", &work[3])
                    .await
                    .unwrap();
            }
            assert_eq!(agent_scans(&app).await, scans + 1, "{reason:?}");
            let asked = fixtures.requests.lock().unwrap().len();
            assert_eq!(asked, 0, "{reason:?}: GitHub was asked");
            let (_, commit, confirmed) = observation(project).await.unwrap();
            assert_eq!((commit.as_str(), confirmed), (COMMIT, false), "{reason:?}");
        }
        // Another branch is asked for within the hour, and no sooner again when that is refused.
        let scans = agent_scans(&app).await;
        for branch in ["release", "main"] {
            db::sql("UPDATE projects SET default_branch = ?2 WHERE id = ?1")
                .unwrap()
                .bind(project)
                .bind(branch)
                .statement()
                .await
                .unwrap();
            for _ in 0..2 {
                crate::extensions::schedule::tick("tasks", &work[3])
                    .await
                    .unwrap();
            }
        }
        assert_eq!(agent_scans(&app).await, scans + 2);
        assert!(fixtures.requests.lock().unwrap().is_empty());
        // A checkout that is known to be unusable before a lockfile is read leaves the public source to GitHub, as ever.
        refused("dependencies.checkout_unusable: synthetic");
        reconcile().await;
        assert!(!fixtures.requests.lock().unwrap().is_empty());
        let (_, commit, confirmed) = observation(project).await.unwrap();
        assert_eq!((commit.as_str(), confirmed), (NEXT_COMMIT, true));
        // There a push is followed by a read of its own.
        fixtures.new_commit.store(false, Ordering::Relaxed);
        push(&s, "main", NEXT_COMMIT, COMMIT, 2).await;
        crate::extensions::settle_background().await;
        let (_, commit, confirmed) = observation(project).await.unwrap();
        assert_eq!((commit.as_str(), confirmed), (COMMIT, true));
    })
    .await;
    server.abort();
}

/// The release before reads and writes the same table, also after this one did.
#[tokio::test]
async fn tasks_observations_stay_readable_and_writable_for_the_release_before() {
    let fixtures = Arc::<Sources>::default();
    let (api, server) = mock_sources(Arc::clone(&fixtures)).await;
    let feeds = Feeds::start().await;
    publish(&feeds, 0);
    let app = crate::app::testing_mcp_from(hub(&api));
    app.scope(async || {
        let s = state(&app).await;
        enable_tasks(&s).await;
        let project = create_project(&s).await;
        store_app(&s, false).await;
        let metrics = MetricsNode::place(&app, &s).await;
        metrics.follow(&feeds).await;
        patch_project(&s, json!({"maintenance":"on"})).await;
        // Its statements, word for word.
        let write = async |commit: &str, updates: &str| {
            db::sql(
                "INSERT INTO task_project_observations
                    (project_id, repository, branch, commit_sha, inventory, pending_updates, pending_advisories)
                 SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7 FROM task_project_settings
                 WHERE project_id = ?1 AND maintenance = 'on'
                 ON CONFLICT (project_id) DO UPDATE SET
                    repository = excluded.repository,
                    branch = excluded.branch,
                    commit_sha = excluded.commit_sha,
                    inventory = excluded.inventory,
                    pending_updates = excluded.pending_updates,
                    pending_advisories = excluded.pending_advisories
                 WHERE (repository, branch, inventory, pending_updates, pending_advisories)
                    <> (excluded.repository, excluded.branch, excluded.inventory,
                        excluded.pending_updates, excluded.pending_advisories)",
            )
            .unwrap()
            .bind(project)
            .bind("acme/probe-project")
            .bind("main")
            .bind(commit)
            .bind(r#"{"lockfiles":["composer.lock"],"packages":[{"ecosystem":"composer","name":"psr/log","version":"2.0.0"}]}"#)
            .bind(updates)
            .bind("[]")
            .update()
            .await
            .unwrap()
        };
        let pending = r#"[{"ecosystem":"composer","name":"psr/log","version":"2.0.0","latest":"3.0.0"}]"#;
        assert_eq!(write(NEXT_COMMIT, pending).await, 1);
        // Its pending work stays while this release only matches, and until it reads the source.
        let kept = (serde_json::from_str::<Value>(pending).unwrap(), json!([]));
        assert_eq!(findings(project).await, kept);
        // Its inventory does not say which packages are public, so nothing is known of them while the source is away.
        fixtures.fails.store(true, Ordering::Relaxed);
        reconcile().await;
        for _ in 0..2 {
            assert_eq!(findings(project).await, kept);
            assert!(!observation(project).await.unwrap().2);
            assert_eq!(routine().await, 0);
            hour().await;
        }
        fixtures.fails.store(false, Ordering::Relaxed);
        // The source is back with the same version, and its lockfile does not prove any more that it is the public package.
        fixtures.serve([("composer.lock", json!({"packages":[{"name":"psr/log","version":"2.0.0"}]}).to_string())]);
        fixtures.go_to(&"5".repeat(40));
        reconcile().await;
        for _ in 0..2 {
            let (updates, advisories) = findings(project).await;
            assert_eq!((&updates[0]["name"], &updates[0]["latest"]), (&json!("psr/log"), &json!("3.0.0")));
            assert_eq!((updates.as_array().unwrap().len(), advisories), (1, json!([])));
            assert_eq!(recorded(project).await, ("5".repeat(40), false));
            assert_eq!(routine().await, 0);
            hour().await;
        }
        *fixtures.served.lock().unwrap() = None;
        fixtures.go_to(COMMIT);
        reconcile().await;
        assert_eq!(observation(project).await.unwrap(), ("acme/probe-project main".into(), COMMIT.into(), true));
        let (updates, advisories) = findings(project).await;
        assert_eq!(updates, json!([{"ecosystem":"composer","name":"psr/log","version":"3.0.2","latest":"4.0.0"}]));
        assert_eq!(advisories, json!([{"ecosystem":"composer","name":"psr/log","version":"3.0.2","id":"GHSA-composer-fixture"}]));
        assert_eq!(write(NEXT_COMMIT, pending).await, 1);
        reconcile().await;
        assert_eq!(findings(project).await, (updates, advisories));
        assert_eq!(routine().await, 1);
    })
    .await;
    server.abort();
}

/// A public App Project on a Hub with current feeds.
struct Public {
    fixtures: Arc<Sources>,
    feeds: Feeds,
    metrics: MetricsNode,
    project: i64,
}

/// Runs `test` for a [`Public`] Project with `settings`, which has no checkout in the fleet yet.
async fn with_public(
    settings: Value,
    test: impl AsyncFnOnce(&laravel::Application, &TestState, Public),
) {
    let fixtures = Arc::<Sources>::default();
    let (api, server) = mock_sources(Arc::clone(&fixtures)).await;
    let feeds = Feeds::start().await;
    publish(&feeds, 0);
    let app = crate::app::testing_mcp_from(hub(&api));
    app.scope(async || {
        let s = state(&app).await;
        enable_tasks(&s).await;
        let project = create_project(&s).await;
        store_app(&s, false).await;
        assert_eq!(patch_project(&s, settings).await.0, StatusCode::OK);
        let metrics = MetricsNode::place(&app, &s).await;
        metrics.follow(&feeds).await;
        let public = Public {
            fixtures,
            feeds,
            metrics,
            project,
        };
        test(&app, &s, public).await;
    })
    .await;
    server.abort();
}

/// The commit that is recorded of `project`, and whether that is confirmed.
async fn recorded(project: i64) -> (String, bool) {
    let (_, commit, confirmed) = observation(project).await.unwrap();
    (commit, confirmed)
}

/// Whatever the checkout had when it was last read, GitHub gets the same requests once it has to be asked.
#[tokio::test]
async fn tasks_read_a_public_source_alike_whatever_the_checkout_had_before() {
    let mut seen = Vec::new();
    for refusal in [
        None,
        Some("dependencies.lockfile_invalid: synthetic"),
        Some("dependencies.inventory_too_large: synthetic"),
    ] {
        with_public(json!({"maintenance":"off"}), async |app, _, public| {
            let Public {
                fixtures, project, ..
            } = public;
            let contents = |asked: &[String]| {
                asked
                    .iter()
                    .filter(|uri| uri.contains("/contents/"))
                    .count()
            };
            reconcile().await;
            assert_eq!(contents(&fixtures.asked()), Lockfile::ALL.len());
            // Nothing changed, so the recorded packages are good.
            reconcile().await;
            assert_eq!(contents(&fixtures.asked()), 0);
            assert_eq!(recorded(project).await, (COMMIT.to_owned(), true));

            // Someone works in the default Instance, and has not published the commit.
            let unpublished = Arc::new(Mutex::new(scanned(&"3".repeat(40), "main")));
            checkout(app, project, unpublished, Arc::default()).await;
            if let Some(refusal) = refusal {
                let agent = Arc::clone(crate::api::tests::state(app).await.bus.agent().unwrap());
                agent.answers_for(NODE, move |kind, _| {
                    (kind == <rpc::DependencyScan as rpc::Call>::KIND)
                        .then(|| Err(refusal.to_owned().into()))
                });
            }
            reconcile().await;
            assert!(fixtures.asked().is_empty(), "{refusal:?}");
            crate::presence::test_go_offline(
                &*crate::api::tests::state(app).await,
                NODE,
                Utc::now(),
            )
            .await;
            let mut asked = Vec::new();
            for _ in 0..3 {
                reconcile().await;
                asked.push(fixtures.asked());
            }
            assert_eq!(
                recorded(project).await,
                (COMMIT.to_owned(), true),
                "{refusal:?}"
            );
            assert_eq!(
                asked
                    .iter()
                    .map(|asked| contents(asked))
                    .collect::<Vec<_>>(),
                [Lockfile::ALL.len(), 0, 0],
                "{refusal:?}"
            );
            seen.push(asked);
        })
        .await;
    }
    assert!(seen.iter().all(|asked| *asked == seen[0]), "{seen:?}");
}

/// The same after a push that GitHub does not tell of yet, and that is taken back before it does.
#[tokio::test]
async fn tasks_read_a_public_source_alike_around_an_answer_that_is_not_believed() {
    for before in [COMMIT.to_owned(), "6".repeat(40)] {
        let mut seen = Vec::new();
        for refusal in [
            None,
            Some("dependencies.lockfile_invalid: synthetic"),
            Some("dependencies.inventory_too_large: synthetic"),
        ] {
            with_public(json!({"maintenance":"off"}), async |app, s, public| {
                let Public {
                    fixtures, project, ..
                } = public;
                reconcile().await;
                let unpublished = Arc::new(Mutex::new(scanned(&"3".repeat(40), "main")));
                checkout(app, project, unpublished, Arc::default()).await;
                if let Some(refusal) = refusal {
                    let agent =
                        Arc::clone(crate::api::tests::state(app).await.bus.agent().unwrap());
                    agent.answers_for(NODE, move |kind, _| {
                        (kind == <rpc::DependencyScan as rpc::Call>::KIND)
                            .then(|| Err(refusal.to_owned().into()))
                    });
                }
                reconcile().await;
                crate::presence::test_go_offline(
                    &*crate::api::tests::state(app).await,
                    NODE,
                    Utc::now(),
                )
                .await;
                fixtures.asked();

                // Each step, and the hour after it. GitHub has the first commit all the time.
                let mut asked = Vec::new();
                push(s, "main", &before, NEXT_COMMIT, 3600).await;
                crate::extensions::settle_background().await;
                asked.push(fixtures.asked());
                assert!(!recorded(project).await.1);
                hour().await;
                asked.push(fixtures.asked());
                push(s, "main", NEXT_COMMIT, COMMIT, 3601).await;
                crate::extensions::settle_background().await;
                asked.push(fixtures.asked());
                assert_eq!(
                    recorded(project).await,
                    (COMMIT.to_owned(), true),
                    "{refusal:?}"
                );
                hour().await;
                asked.push(fixtures.asked());
                reconcile().await;
                asked.push(fixtures.asked());
                let contents = |asked: &Vec<String>| {
                    asked
                        .iter()
                        .filter(|uri| uri.contains("/contents/"))
                        .count()
                };
                let all = Lockfile::ALL.len();
                assert_eq!(
                    asked.iter().map(contents).collect::<Vec<_>>(),
                    [all, all, all, 0, 0],
                    "{refusal:?}"
                );
                assert!(asked[3].is_empty(), "the source is not due");
                seen.push(asked);
            })
            .await;
        }
        assert!(seen.iter().all(|asked| *asked == seen[0]), "{seen:?}");
    }
}

/// Of two packages with pending work one stops to prove where it comes from. Its work stays and waits, and that of the other goes on.
#[tokio::test]
async fn tasks_keep_pending_work_that_nothing_proves_to_be_done() {
    with_public(json!({"maintenance":"on"}), async |_, s, public| {
        let Public {
            fixtures, project, ..
        } = public;
        let cargo = || ("Cargo.lock", String::from_utf8(CARGO.to_vec()).unwrap());
        let composer =
            |packages: Value| ("composer.lock", json!({"packages":packages}).to_string());
        fixtures.serve([
            cargo(),
            (
                "composer.lock",
                String::from_utf8(COMPOSER.to_vec()).unwrap(),
            ),
        ]);
        reconcile().await;
        let names = |findings: &Value| {
            let findings = findings.as_array().unwrap().iter();
            findings
                .map(|finding| finding["name"].as_str().unwrap().to_owned())
                .collect::<Vec<_>>()
        };
        let good = findings(project).await;
        assert_eq!(
            (names(&good.0), names(&good.1)),
            (
                vec!["psr/log".into(), "itoa".into()],
                vec!["psr/log".into(), "itoa".into()]
            )
        );

        fixtures.serve([
            cargo(),
            composer(json!([{"name":"psr/log","version":"3.0.2"}])),
        ]);
        fixtures.go_to(NEXT_COMMIT);
        reconcile().await;
        let kept = findings(project).await;
        assert_eq!(
            (names(&kept.0), names(&kept.1)),
            (names(&good.0), names(&good.1))
        );
        assert_eq!(recorded(project).await, (NEXT_COMMIT.to_owned(), true));
        assert_eq!(routine().await, 1);
        let (_, tasks) = call(s, Method::GET, "/api/v1/tasks", None).await;
        let titles: Vec<_> = tasks["data"]
            .as_array()
            .unwrap()
            .iter()
            .map(|task| task["title"].clone())
            .collect();
        assert_eq!(titles, ["Maintain Cargo dependencies"]);

        // Alone it confirms nothing, and it ends with its package.
        fixtures.serve([composer(json!([{"name":"psr/log","version":"3.0.2"}]))]);
        fixtures.go_to(&"7".repeat(40));
        reconcile().await;
        assert_eq!(names(&findings(project).await.0), ["psr/log"]);
        assert!(!recorded(project).await.1);
        fixtures.serve([composer(json!([{"name":"psr/log","version":"5.0.0"}]))]);
        fixtures.go_to(&"8".repeat(40));
        reconcile().await;
        assert_eq!(findings(project).await, (json!([]), json!([])));
    })
    .await;
}

/// The default Instance follows another branch than the one that GitHub is asked for while it is away.
#[tokio::test]
async fn tasks_remember_what_a_branch_left_through_a_read_of_another() {
    with_public(json!({"maintenance":"on"}), async |app, s, public| {
        let Public {
            fixtures,
            feeds,
            metrics,
            project,
        } = public;
        let committed = Arc::new(Mutex::new(scanned(COMMIT, "release")));
        let instance = checkout(app, project, Arc::clone(&committed), Arc::default()).await;
        db::sql("UPDATE instances SET branch = 'release' WHERE id = ?1")
            .unwrap()
            .bind(instance)
            .statement()
            .await
            .unwrap();
        reconcile().await;
        assert_eq!(
            observation(project).await,
            Some(("acme/probe-project release".into(), COMMIT.into(), true))
        );

        crate::presence::test_go_offline(&*crate::api::tests::state(app).await, NODE, Utc::now())
            .await;
        fixtures.go_to(&"4".repeat(40));
        push(s, "release", COMMIT, NEXT_COMMIT, 1).await;
        crate::extensions::settle_background().await;
        assert_eq!(
            observation(project).await,
            Some(("acme/probe-project main".into(), "4".repeat(40), true))
        );
        reconcile().await;

        crate::presence::test_heartbeat(NODE, Utc::now())
            .await
            .unwrap();
        for revision in [0, 1] {
            publish(&feeds, revision);
            metrics
                .refresh(Utc::now() + TimeDelta::hours(25 * (revision as i64 + 1)))
                .await;
            reconcile().await;
            hour().await;
            assert!(!recorded(project).await.1);
            assert_eq!(routine().await, 0);
        }
        *committed.lock().unwrap() = scanned(NEXT_COMMIT, "release");
        reconcile().await;
        assert_eq!(
            observation(project).await,
            Some((
                "acme/probe-project release".into(),
                NEXT_COMMIT.into(),
                true
            ))
        );
        assert_eq!(routine().await, 1);
    })
    .await;
}

/// However many pushes came since, a checkout that stayed where it was is not confirmed again.
#[tokio::test]
async fn tasks_do_not_confirm_a_checkout_that_comes_back_after_many_pushes() {
    with_public(json!({"maintenance":"on"}), async |app, s, public| {
        let Public {
            fixtures,
            feeds,
            metrics,
            project,
        } = public;
        let committed = Arc::new(Mutex::new(scanned(COMMIT, "main")));
        checkout(app, project, Arc::clone(&committed), Arc::default()).await;
        reconcile().await;
        assert_eq!(recorded(project).await, (COMMIT.to_owned(), true));

        crate::presence::test_go_offline(&*crate::api::tests::state(app).await, NODE, Utc::now())
            .await;
        let mut before = COMMIT.to_owned();
        for number in 1..=60 {
            let head = format!("{number:040x}");
            fixtures.go_to(&head);
            push(s, "main", &before, &head, number).await;
            crate::extensions::settle_background().await;
            assert_eq!(recorded(project).await, (head.clone(), true));
            before = head;
        }
        crate::presence::test_heartbeat(NODE, Utc::now())
            .await
            .unwrap();
        reconcile().await;
        assert!(!recorded(project).await.1);
        // Nor does another feed.
        publish(&feeds, 1);
        metrics.refresh(Utc::now() + TimeDelta::hours(25)).await;
        for _ in 0..2 {
            hour().await;
            assert!(!recorded(project).await.1);
            assert_eq!(routine().await, 0);
            reconcile().await;
        }

        // A commit that was made there since has another package. It is recorded and matched on, and starts no round: after so many
        // pushes nobody knows whether the branch left it.
        let unpublished = "c".repeat(40);
        let mut made = scanned(&unpublished, "main");
        made["packages"] = json!([{"ecosystem":"cargo","name":"collides","version":"1.0.0"}]);
        *committed.lock().unwrap() = made;
        reconcile().await;
        assert_eq!(recorded(project).await, (unpublished.clone(), false));
        let (updates, _) = findings(project).await;
        assert_eq!(
            (&updates[0]["name"], &updates[0]["latest"]),
            (&json!("collides"), &json!("2.0.0"))
        );
        let events = json!([{"introduced": "0"}, {"fixed": "3.0.0"}]);
        feeds.publish(
            Ecosystem::Cargo,
            &[advisory("RUSTSEC-3", Ecosystem::Cargo, "collides", &events)],
        );
        metrics.refresh(Utc::now() + TimeDelta::hours(50)).await;
        let scans = agent_scans(app).await;
        hour().await;
        let (updates, advisories) = findings(project).await;
        assert_eq!(
            (&updates[0]["latest"], &advisories[0]["id"]),
            (&json!("3.0.0"), &json!("RUSTSEC-3"))
        );
        assert_eq!(agent_scans(app).await, scans);
        // One that the branch is known to have left does not take its place.
        *committed.lock().unwrap() = scanned(&format!("{:040x}", 55), "main");
        reconcile().await;
        assert_eq!(recorded(project).await, (unpublished, false));
        assert_eq!(routine().await, 0);
        publish(&feeds, 1);
        metrics.refresh(Utc::now() + TimeDelta::hours(75)).await;

        // The branch goes back to where the checkout is.
        *committed.lock().unwrap() = scanned(COMMIT, "main");
        fixtures.go_to(COMMIT);
        push(s, "main", &before, COMMIT, 61).await;
        crate::extensions::settle_background().await;
        assert_eq!(recorded(project).await, (COMMIT.to_owned(), true));
        assert_eq!(routine().await, 1);
    })
    .await;
}

/// GitHub says itself where the branch of a public source is, so a webhook that was missed holds nothing up for good.
#[tokio::test]
async fn tasks_follow_a_public_branch_that_went_back_without_a_webhook() {
    with_public(json!({"maintenance":"on"}), async |_, s, public| {
        let Public {
            fixtures, project, ..
        } = public;
        reconcile().await;
        fixtures.go_to(NEXT_COMMIT);
        push(s, "main", COMMIT, NEXT_COMMIT, 1).await;
        crate::extensions::settle_background().await;
        assert_eq!(recorded(project).await, (NEXT_COMMIT.to_owned(), true));

        fixtures.go_to(COMMIT);
        reconcile().await;
        assert_eq!(recorded(project).await, (COMMIT.to_owned(), true));
        assert_eq!(routine().await, 1);

        // Right after a push GitHub can still answer with the commit before. That is read again within the hour.
        push(s, "main", COMMIT, NEXT_COMMIT, 3600).await;
        crate::extensions::settle_background().await;
        assert_eq!(recorded(project).await, (COMMIT.to_owned(), false));
        fixtures.go_to(NEXT_COMMIT);
        hour().await;
        assert_eq!(recorded(project).await, (NEXT_COMMIT.to_owned(), true));
    })
    .await;
}

/// The Hub stops while it waits for the source.
#[tokio::test]
async fn tasks_confirm_nothing_after_a_read_that_was_cut_off() {
    with_public(json!({"maintenance":"on"}), async |_, _, public| {
        let Public {
            fixtures,
            feeds,
            metrics,
            project,
        } = public;
        reconcile().await;
        assert_eq!(recorded(project).await, (COMMIT.to_owned(), true));
        let good = findings(project).await;

        fixtures.hangs.store(true, Ordering::Relaxed);
        fixtures.go_to(NEXT_COMMIT);
        let scans = fixtures.scans.load(Ordering::Relaxed);
        let cut_off = async {
            while fixtures.scans.load(Ordering::Relaxed) == scans {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        tokio::select! {
            () = reconcile() => panic!("GitHub does not answer"),
            () = cut_off => {}
        }
        assert_eq!(recorded(project).await, (COMMIT.to_owned(), false));
        assert_eq!(findings(project).await, good);
        assert_eq!(routine().await, 0);

        // The next tick reads it again at once. A changed feed alone confirms nothing.
        publish(&feeds, 1);
        metrics.refresh(Utc::now() + TimeDelta::hours(25)).await;
        fixtures.hangs.store(false, Ordering::Relaxed);
        fixtures.fails.store(true, Ordering::Relaxed);
        hour().await;
        assert_eq!(fixtures.scans.load(Ordering::Relaxed), scans + 2);
        assert_eq!(recorded(project).await, (COMMIT.to_owned(), false));
        assert_eq!(findings(project).await.0[0]["latest"], "5.0.0");
        assert_eq!(routine().await, 0);
        fixtures.fails.store(false, Ordering::Relaxed);
        reconcile().await;
        assert_eq!(recorded(project).await, (NEXT_COMMIT.to_owned(), true));
        assert_eq!(routine().await, 1);
    })
    .await;
}

/// Each lockfile is under the limit for a file, and together they are over the one that the Metrics node can be asked about.
#[tokio::test]
async fn tasks_keep_the_last_inventory_that_can_be_matched() {
    with_public(json!({"maintenance":"on"}), async |_, _, public| {
        let Public { fixtures, feeds, metrics, project } = public;
        reconcile().await;
        let good = (recorded(project).await, findings(project).await);
        assert!(good.0.1 && !good.1.0.as_array().unwrap().is_empty());
        let inventory = async || {
            let inventory = db::sql("SELECT inventory FROM task_project_observations").unwrap();
            inventory.scalar::<String>().await.unwrap()
        };
        let packages = inventory().await;

        let mut pnpm = "lockfileVersion: '9.0'\npackages:\n".to_owned();
        for index in 0..8_000 {
            pnpm.push_str(&format!("  '@example/module-{index:04}@1.0.0':\n    resolution: {{integrity: sha512-fixture}}\n"));
        }
        let composer: Vec<_> = (0..8_000)
            .map(|index| json!({"name":format!("example/module-{index:04}"),"version":"1.0.0"}))
            .collect();
        fixtures.serve([
            ("pnpm-lock.yaml", pnpm),
            ("composer.lock", json!({"packages":composer}).to_string()),
        ]);
        fixtures.go_to(NEXT_COMMIT);
        reconcile().await;
        assert_eq!(recorded(project).await, (COMMIT.to_owned(), false));
        assert_eq!((inventory().await, findings(project).await), (packages, good.1));
        assert_eq!(routine().await, 0);
        // The packages that are recorded are matched on.
        publish(&feeds, 1);
        metrics.refresh(Utc::now() + TimeDelta::hours(25)).await;
        hour().await;
        assert_eq!(findings(project).await.0[0]["latest"], "5.0.0");
        assert_eq!(recorded(project).await, (COMMIT.to_owned(), false));

        fixtures.serve([("composer.lock", String::from_utf8(COMPOSER.to_vec()).unwrap())]);
        reconcile().await;
        assert_eq!(recorded(project).await, (NEXT_COMMIT.to_owned(), true));
        assert_eq!(routine().await, 1);
    })
    .await;
}

/// The push that repairs a source is heard, although nothing is recorded that would say which branch it is about.
#[tokio::test]
async fn tasks_hear_of_a_push_to_the_repository_default_before_anything_is_recorded() {
    with_public(json!({"maintenance":"off"}), async |_, s, public| {
        let Public {
            fixtures, project, ..
        } = public;
        fixtures.serve([("package-lock.json", "{".to_owned())]);
        reconcile().await;
        assert_eq!(observation(project).await, None);
        fixtures.asked();

        fixtures.serve([(
            "composer.lock",
            String::from_utf8(COMPOSER.to_vec()).unwrap(),
        )]);
        fixtures.go_to(NEXT_COMMIT);
        push(s, "feature", COMMIT, NEXT_COMMIT, 1).await;
        crate::extensions::settle_background().await;
        assert!(fixtures.asked().is_empty());
        push(s, "main", COMMIT, NEXT_COMMIT, 2).await;
        crate::extensions::settle_background().await;
        assert_eq!(recorded(project).await, (NEXT_COMMIT.to_owned(), true));

        // A branch that is configured counts, and not the default of the repository.
        assert_eq!(
            patch_project(s, json!({"default_branch":"release"}))
                .await
                .0,
            StatusCode::OK
        );
        fixtures.asked();
        push(s, "main", NEXT_COMMIT, COMMIT, 3).await;
        crate::extensions::settle_background().await;
        assert!(fixtures.asked().is_empty());
        push(s, "release", COMMIT, NEXT_COMMIT, 4).await;
        crate::extensions::settle_background().await;
        let asked = fixtures.asked();
        assert!(
            asked.iter().any(|uri| uri.contains("/commits/release")),
            "{asked:?}"
        );
    })
    .await;
}

#[tokio::test]
async fn tasks_routine_creates_bounded_groups_and_finishes_after_the_last_task() {
    let fixtures = Arc::new(Sources {
        mixed_lockfiles: true,
        extra_npm_packages: 10,
        ..Default::default()
    });
    let (api, server) = mock_sources(Arc::clone(&fixtures)).await;
    let feeds = Feeds::start().await;
    publish(&feeds, 1);
    let app = crate::app::testing_mcp_from(hub(&api));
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
        store_app(&s, false).await;
        enable_tasks(&s).await;
        assert_eq!(patch_project(&s, json!({"maintenance":"on"})).await.0, StatusCode::OK);
        tick(routine).await;
        assert_eq!(operation_count().await, 0, "a Project needs an observation");

        // The inventory alone is the one Operation until there are findings.
        tick(observe).await;
        tick(routine).await;
        assert_eq!(operation_count().await, 1, "a round needs a Metrics node");
        let metrics = MetricsNode::place(&app, &s).await;
        tick(observe).await;
        tick(routine).await;
        assert_eq!(operation_count().await, 1, "a round needs every feed");
        metrics.follow(&feeds).await;

        tick(observe).await;
        assert_eq!(patch_project(&s, json!({"maintenance":"off"})).await.0, StatusCode::OK);
        tick(routine).await;
        assert_eq!(operation_count().await, 2, "maintenance is off");
        assert_eq!(patch_project(&s, json!({"maintenance":"on"})).await.0, StatusCode::OK);

        // A read of the source that failed confirms nothing until the next one.
        fixtures.fails.store(true, Ordering::Relaxed);
        reconcile().await;
        tick(routine).await;
        assert_eq!(operation_count().await, 2, "the source could not be read");
        fixtures.fails.store(false, Ordering::Relaxed);
        reconcile().await;
        // Another Project has the same good findings and did not ask for maintenance.
        let (status, other) = call(&s, Method::POST, "/api/v1/projects", Some(json!({
            "slug":"opted-out", "type":"laravel-app", "root":"public",
            "repository_url":"https://github.com/acme/opted-out.git",
        }))).await;
        assert_eq!(status, StatusCode::CREATED, "{other}");
        db::sql("INSERT INTO task_project_observations
                 SELECT ?1, 'acme/opted-out', branch, commit_sha, inventory, pending_updates, pending_advisories, evidence
                 FROM task_project_observations WHERE project_id = ?2")
            .unwrap().bind(other["data"]["id"].as_i64().unwrap()).bind(project_id).statement().await.unwrap();
        // No round starts from another source than the one that is configured now, or from a commit that the last read did not confirm.
        for (spoil, mend) in [
            ("UPDATE task_project_observations SET repository = 'acme/before' WHERE repository = 'acme/probe-project'",
             "UPDATE task_project_observations SET repository = 'acme/probe-project' WHERE repository = 'acme/before'"),
            ("UPDATE task_project_sources SET read_commit = 'other'",
             "UPDATE task_project_sources SET read_commit = (SELECT commit_sha FROM task_project_observations)"),
        ] {
            db::sql(spoil).unwrap().statement().await.unwrap();
            tick(routine).await;
            assert_eq!(operation_count().await, 2, "{spoil}");
            db::sql(mend).unwrap().statement().await.unwrap();
        }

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

#[tokio::test]
async fn tasks_routine_waits_for_evidence_that_is_current() {
    let (api, server) = mock_sources(Arc::new(Sources {
        mixed_lockfiles: true,
        ..Default::default()
    }))
    .await;
    let feeds = Feeds::start().await;
    publish(&feeds, 1);
    let app = crate::app::testing_mcp_from(hub(&api));
    app.scope(async || {
        let s = state(&app).await;
        let project = create_project(&s).await;
        store_app(&s, false).await;
        enable_tasks(&s).await;
        assert_eq!(
            patch_project(&s, json!({"maintenance":"on"})).await.0,
            StatusCode::OK
        );
        let metrics = MetricsNode::place(&app, &s).await;
        metrics.follow(&feeds).await;
        let work = crate::extensions::registry()
            .find("tasks")
            .unwrap()
            .scheduled_work();
        let observe = reconcile;
        let routine = async || {
            crate::extensions::schedule::tick("tasks", &work[4])
                .await
                .unwrap()
        };
        observe().await;
        let good = findings(project).await;
        assert!(!good.0.as_array().unwrap().is_empty() && !good.1.as_array().unwrap().is_empty());
        let idle = async |why: &str| {
            crate::extensions::settle_background().await;
            assert_eq!(findings(project).await, good, "{why}");
            assert_eq!(operation_count().await, 1, "{why}");
            for table in ["tasks", "task_maintenance_rounds"] {
                let count = db::sql(if table == "tasks" {
                    "SELECT count(*) FROM tasks"
                } else {
                    "SELECT count(*) FROM task_maintenance_rounds"
                });
                assert_eq!(
                    count.unwrap().scalar::<i64>().await.unwrap(),
                    Some(0),
                    "{why}: {table}"
                );
            }
        };

        // The download is cut off after the observation, and before the routine looks.
        let mut now = Utc::now() + TimeDelta::hours(25);
        feeds.fail(Some(Failure::Interrupted));
        metrics.refresh(now).await;
        routine().await;
        idle("the feeds are stale since the observation").await;
        observe().await;
        routine().await;
        idle("the observation failed on stale feeds").await;

        // The node goes away, with feeds that were current.
        feeds.fail(None);
        now += TimeDelta::hours(1);
        metrics.refresh(now).await;
        metrics.fail(Some("rpc.unknown: no call metrics.advisories"));
        observe().await;
        routine().await;
        idle("the node does not answer").await;
        metrics.fail(None);
        routine().await;
        idle("nothing observed the Project since").await;

        // Another copy can say something else about the same packages.
        observe().await;
        publish(&feeds, 2);
        now += TimeDelta::hours(25);
        metrics.refresh(now).await;
        routine().await;
        idle("the observation is of an earlier copy").await;

        publish(&feeds, 1);
        now += TimeDelta::hours(25);
        metrics.refresh(now).await;
        observe().await;
        routine().await;
        crate::extensions::settle_background().await;
        let rounds = db::sql("SELECT count(*) FROM task_maintenance_rounds").unwrap();
        assert_eq!(rounds.scalar::<i64>().await.unwrap(), Some(1));
        let (_, list) = call(&s, Method::GET, "/api/v1/tasks", None).await;
        assert_eq!(list["data"].as_array().unwrap().len(), 3, "{list}");
        assert_eq!(findings(project).await, good);
    })
    .await;
    server.abort();
}

/// The default and production Instances of a Project, one for a feature and one of a task, whose node finds in each what the map says.
struct Deployed {
    default: i64,
    production: i64,
    feature: i64,
    task: i64,
    project: i64,
    metrics: MetricsNode,
    finds: Arc<Mutex<BTreeMap<i64, Result<Value, &'static str>>>>,
}

impl Deployed {
    async fn start(app: &laravel::Application, feeds: &Feeds) -> Self {
        let s = state(app).await;
        enable_tasks(&s).await;
        let project = create_project(&s).await;
        db::sql("UPDATE projects SET source_access = 'manual' WHERE id = ?1")
            .unwrap()
            .bind(project)
            .statement()
            .await
            .unwrap();
        let metrics = MetricsNode::place(app, &s).await;
        metrics.follow(feeds).await;
        let committed = Arc::new(Mutex::new(scanned(COMMIT, "main")));
        let default = checkout(app, project, Arc::clone(&committed), committed).await;
        let finds = Arc::<Mutex<BTreeMap<i64, Result<Value, &'static str>>>>::default();
        let found = Arc::clone(&finds);
        let agent = Arc::clone(crate::api::tests::state(app).await.bus.agent().unwrap());
        agent.answers_for(NODE, move |kind, params| {
            (kind == <rpc::DependencyScan as rpc::Call>::KIND).then(|| {
                if params["branch"].is_string() {
                    return Ok(scanned(COMMIT, "main"));
                }
                let instance = params["instance_id"].as_i64().unwrap();
                found.lock().unwrap()[&instance]
                    .clone()
                    .map_err(|error| error.to_owned().into())
            })
        });
        Self {
            default,
            production: instance(project, "production", true).await,
            feature: instance(project, "feature-x", false).await,
            task: instance(project, "task-7-copy", false).await,
            project,
            metrics,
            finds,
        }
    }

    fn finds(&self, instance: i64, found: Result<Value, &'static str>) {
        self.finds.lock().unwrap().insert(instance, found);
    }
}

/// The Instances whose workspace was read since `before` calls of the agent.
async fn scanned_since(app: &laravel::Application, before: usize) -> Vec<i64> {
    let state = crate::api::tests::state(app).await;
    let runs = state.bus.agent().unwrap().runs();
    let scans = runs.iter().skip(before).filter(|run| {
        run.kind == <rpc::DependencyScan as rpc::Call>::KIND && !run.params["branch"].is_string()
    });
    scans
        .map(|run| run.params["instance_id"].as_i64().unwrap())
        .collect()
}

async fn agent_calls(app: &laravel::Application) -> usize {
    let state = crate::api::tests::state(app).await;
    state.bus.agent().unwrap().runs().len()
}

#[tokio::test]
async fn tasks_instance_dependencies_follow_successful_deployments_and_nothing_else() {
    let feeds = Feeds::start().await;
    publish(&feeds, 0);
    let app = crate::app::testing_mcp_from(hub("http://127.0.0.1:9"));
    app.scope(async || {
        let d = Deployed::start(&app, &feeds).await;
        reconcile().await;
        let itoa = ("itoa".to_owned(), json!(["RUSTSEC-2000-0001"]));
        let ryu = ("ryu".to_owned(), json!([]));
        let of_project = read_project(&app).await;
        assert_eq!(packages(&of_project.1), std::slice::from_ref(&itoa));
        // No Instance has that installed for all that is known.
        for instance in [d.default, d.production, d.feature, d.task] {
            let (status, body) = read_instance(&app, instance).await;
            assert_eq!((status, code(&body)), (StatusCode::CONFLICT, "instance.workspace_unavailable"));
        }

        // Each deployment has only its own Instance read, also that of the default beside a production Instance.
        let (a, b) = (COMMIT, NEXT_COMMIT);
        d.finds(d.default, Ok(running(b, &[("ryu", "1.0.20")])));
        let mut live = running(a, &[("itoa", "1.0.15")]);
        live["observed"]["release"] = json!("instance-7-fixture");
        live["observed"]["installed"] = json!([{"manifest":"node_modules/.package-lock.json","ecosystem":"npm","missing":[],"extra":[]}]);
        d.finds(d.production, Ok(live.clone()));
        let mut calls = agent_calls(&app).await;
        end(&app, d.default, "deploy", b, true).await;
        assert_eq!(scanned_since(&app, calls).await, [d.default]);
        assert_eq!(evidence(d.production).await, None);
        calls = agent_calls(&app).await;
        end(&app, d.production, "deploy", a, true).await;
        assert_eq!(scanned_since(&app, calls).await, [d.production]);
        let recorded = evidence(d.production).await.unwrap();
        assert_eq!(recorded["observed"], live["observed"]);
        assert_eq!(recorded["inventory"]["lockfiles"], json!(["Cargo.lock"]));
        assert_eq!((&recorded["project"], &recorded["commit"]), (&json!(d.project), &json!(a)));
        assert_eq!((&recorded["of"], &recorded["dated"]), (&recorded["deployment"], &json!(1)));

        // The answer has the schema and values that it had, and each read its own revision.
        let (status, mut body) = read_instance(&app, d.default).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        credit(&body, &feeds, "cargo", "current");
        body["data"].as_object_mut().unwrap().remove("advisory_feeds");
        // Nothing was matched for the findings yet.
        let none = json!({"state":"unknown","matched_at":null,"open":0,"closed":0,"uncovered":null,"items":[]});
        assert_eq!(body["data"].as_object_mut().unwrap().remove("advisory_findings"), Some(none));
        assert_eq!(body, json!({"data":{
            "source":{"type":"instance","project_id":d.project,"instance_id":d.default,"branch":"main"},
            "lockfiles":["Cargo.lock"],
            "packages":[{"ecosystem":"cargo","name":"ryu","version":"1.0.20","advisory_ids":[]}],
        }}));
        assert_eq!(packages(&read_instance(&app, d.production).await.1), std::slice::from_ref(&itoa));

        // Production goes on and back. Nothing of the default changes with it.
        let default = evidence(d.default).await;
        d.finds(d.production, Ok(running(b, &[("ryu", "1.0.20")])));
        end(&app, d.production, "deploy", b, true).await;
        assert_eq!(packages(&read_instance(&app, d.production).await.1), std::slice::from_ref(&ryu));
        d.finds(d.production, Ok(live));
        calls = agent_calls(&app).await;
        let back = end(&app, d.production, "rollback", a, true).await;
        assert_eq!(scanned_since(&app, calls).await, [d.production]);
        assert_eq!(packages(&read_instance(&app, d.production).await.1), std::slice::from_ref(&itoa));
        assert_eq!(evidence(d.default).await, default);

        // Nothing else has an Instance read: what failed, a feature or task Instance, a success that is told of again, a Hub start,
        // or the time.
        let recorded = (default, evidence(d.production).await);
        calls = agent_calls(&app).await;
        end(&app, d.production, "deploy", b, false).await;
        end(&app, d.production, "rollback", b, false).await;
        end(&app, d.default, "deploy", a, false).await;
        end(&app, d.feature, "deploy", a, true).await;
        end(&app, d.task, "deploy", a, true).await;
        let kind = orbit_hub_core::operations::kinds::INSTANCE_ROLLBACK;
        let again = db::deployments::deployed(kind, &back).await.unwrap().unwrap();
        orbit_hub_core::extensions::spawn_instance_deployed(again).await;
        ended(&app).await;
        let tasks = crate::extensions::registry().find("tasks").unwrap();
        tasks.reconcile_runtime().await.unwrap();
        ended(&app).await;
        pass(6).await;
        reconcile().await;
        minute().await;
        assert_eq!(scanned_since(&app, calls).await, Vec::<i64>::new());
        for instance in [d.feature, d.task] {
            assert_eq!(evidence(instance).await, None);
            assert_eq!(read_instance(&app, instance).await.0, StatusCode::CONFLICT);
        }

        // Nor does a feed that changed. What is recorded is matched in it at the next read.
        let collides = advisory("RUSTSEC-2000-0009", Ecosystem::Cargo, "ryu", &json!([{"introduced":"0"}]));
        feeds.publish(Ecosystem::Cargo, &[collides]);
        d.metrics.refresh(Utc::now() + TimeDelta::hours(25)).await;
        hour().await;
        minute().await;
        let changed = [("ryu".to_owned(), json!(["RUSTSEC-2000-0009"]))];
        assert_eq!(packages(&read_instance(&app, d.default).await.1), changed);
        assert_eq!(packages(&read_instance(&app, d.production).await.1), [("itoa".to_owned(), json!([]))]);
        assert_eq!(packages(&read_project(&app).await.1), [("itoa".to_owned(), json!([]))]);
        assert_eq!(scanned_since(&app, calls).await, Vec::<i64>::new());
        assert_eq!((evidence(d.default).await, evidence(d.production).await), recorded);
    })
    .await;
}

#[tokio::test]
async fn tasks_instance_dependencies_are_stale_and_not_clean_until_a_retry_succeeds() {
    const AWAY: &str = "rpc.failed: synthetic-secret";
    let feeds = Feeds::start().await;
    publish(&feeds, 0);
    let app = crate::app::testing_mcp_from(hub("http://127.0.0.1:9"));
    app.scope(async || {
        let d = Deployed::start(&app, &feeds).await;
        let both = [("itoa", "1.0.15"), ("ryu", "1.0.20")];
        let itoa = ("itoa".to_owned(), json!(["RUSTSEC-2000-0001"]));
        let clean = [itoa.clone(), ("ryu".to_owned(), json!([]))];
        let stale = [itoa, ("ryu".to_owned(), Value::Null)];
        d.finds(d.production, Ok(running(COMMIT, &both)));
        d.finds(d.default, Err(AWAY));
        end(&app, d.production, "deploy", COMMIT, true).await;
        assert_eq!(packages(&read_instance(&app, d.production).await.1), clean);
        // It was never read, so the lockfiles of the Project do not stand in for it, also once they are recorded.
        end(&app, d.default, "deploy", COMMIT, true).await;
        reconcile().await;
        assert_eq!(read_project(&app).await.0, StatusCode::OK);
        let (status, body) = read_instance(&app, d.default).await;
        assert_eq!(
            (status, code(&body)),
            (StatusCode::CONFLICT, "instance.workspace_unavailable")
        );

        // Both sleep. The evidence of the deployment before stays, and proves nothing to be clean.
        db::sql("UPDATE instances SET power = 'asleep'")
            .unwrap()
            .statement()
            .await
            .unwrap();
        d.finds(d.production, Err(AWAY));
        end(&app, d.production, "deploy", NEXT_COMMIT, true).await;
        let (status, body) = read_instance(&app, d.production).await;
        assert_eq!((status, packages(&body)), (StatusCode::OK, stale.to_vec()));
        let owed = evidence(d.production).await.unwrap();
        assert_eq!(
            (&owed["error"], &owed["waits"]),
            (&json!("dependencies.agent_unavailable"), &json!(1))
        );
        assert_ne!(owed["of"], owed["deployment"]);
        assert!(!format!("{owed}{body}").contains("synthetic-secret"));

        // A retry waits for its time, and has only those read that are owed. One that still fails does not hold up the other.
        let calls = agent_calls(&app).await;
        d.finds(d.production, Ok(running(NEXT_COMMIT, &both)));
        minute().await;
        assert_eq!(scanned_since(&app, calls).await, Vec::<i64>::new());
        pass(1).await;
        minute().await;
        let mut asked = scanned_since(&app, calls).await;
        asked.sort_unstable();
        assert_eq!(asked, [d.default, d.production]);
        assert_eq!(packages(&read_instance(&app, d.production).await.1), clean);

        // Once the agent of the node is back, only what is still owed is read, and at once.
        let calls = agent_calls(&app).await;
        d.finds(d.default, Ok(running(COMMIT, &both)));
        orbit_hub_core::extensions::spawn_node_agent_returned(NODE.into()).await;
        ended(&app).await;
        assert_eq!(scanned_since(&app, calls).await, [d.default]);
        assert_eq!(packages(&read_instance(&app, d.default).await.1), clean);

        // Nobody was woken for it.
        let asleep = db::sql("SELECT count(*) FROM instances WHERE power = 'asleep'").unwrap();
        assert_eq!(asleep.scalar::<i64>().await.unwrap(), Some(4));
        let wakes = db::sql("SELECT count(*) FROM operations WHERE kind LIKE '%wake%'").unwrap();
        assert_eq!(wakes.scalar::<i64>().await.unwrap(), Some(0));

        // An agent from before tells of no release. What it finds is known, and nothing is proven by it.
        let mut older = running(NEXT_COMMIT, &both);
        older.as_object_mut().unwrap().remove("observed");
        d.finds(d.production, Ok(older));
        end(&app, d.production, "deploy", NEXT_COMMIT, true).await;
        assert_eq!(
            evidence(d.production).await.unwrap()["observed"],
            Value::Null
        );
        assert_eq!(packages(&read_instance(&app, d.production).await.1), stale);

        // A stale feed still says so, and a missing one.
        feeds.fail(Some(Failure::Refused));
        d.metrics.refresh(Utc::now() + TimeDelta::hours(25)).await;
        let (_, body) = read_instance(&app, d.default).await;
        credit(&body, &feeds, "cargo", "stale");
        assert_eq!(packages(&body), stale);
        d.metrics
            .fail(Some("rpc.unknown: no call metrics.advisories"));
        let (status, body) = read_instance(&app, d.default).await;
        assert_eq!(
            (status, code(&body)),
            (
                StatusCode::BAD_GATEWAY,
                "dependencies.advisories_unavailable"
            )
        );
    })
    .await;
}

/// The Hub cannot write down what a deployment asks for while this is there.
const FULL: [&str; 2] = [
    "CREATE TRIGGER full_insert BEFORE INSERT ON task_instance_observations BEGIN SELECT RAISE(ABORT, 'synthetic: full'); END",
    "CREATE TRIGGER full_update BEFORE UPDATE ON task_instance_observations BEGIN SELECT RAISE(ABORT, 'synthetic: full'); END",
];
const FREE: [&str; 2] = ["DROP TRIGGER full_insert", "DROP TRIGGER full_update"];

async fn run(statements: [&'static str; 2]) {
    for statement in statements {
        db::sql(statement).unwrap().statement().await.unwrap();
    }
}

/// A deployment counts from its own record on, whatever became of the work that it starts.
#[tokio::test]
async fn tasks_instance_dependencies_recover_a_deployment_that_could_not_be_written_down() {
    let feeds = Feeds::start().await;
    publish(&feeds, 0);
    let app = crate::app::testing_mcp_from(hub("http://127.0.0.1:9"));
    app.scope(async || {
        let d = Deployed::start(&app, &feeds).await;
        let clean = ("ryu".to_owned(), json!([]));
        let stale = ("ryu".to_owned(), Value::Null);
        let ryu = [("ryu", "1.0.20")];
        for instance in [d.default, d.production] {
            d.finds(instance, Ok(running(COMMIT, &ryu)));
            end(&app, instance, "deploy", COMMIT, true).await;
        }
        let of = async |instance: i64| packages(&read_instance(&app, instance).await.1);
        assert_eq!(of(d.production).await, std::slice::from_ref(&clean));

        // The evidence of before is stale at once, although nothing of the deployment was written down for it.
        let before = evidence(d.production).await;
        let calls = agent_calls(&app).await;
        run(FULL).await;
        end(&app, d.production, "deploy", NEXT_COMMIT, true).await;
        assert_eq!(evidence(d.production).await, before);
        assert_eq!(of(d.production).await, std::slice::from_ref(&stale));
        assert_eq!(of(d.default).await, std::slice::from_ref(&clean));
        minute().await;
        assert_eq!(scanned_since(&app, calls).await, Vec::<i64>::new());

        // With room again the next minute has that Instance read, and retries it as any other.
        run(FREE).await;
        d.finds(d.production, Err("rpc.failed: synthetic"));
        minute().await;
        assert_eq!(scanned_since(&app, calls).await, [d.production]);
        minute().await;
        assert_eq!(scanned_since(&app, calls).await, [d.production]);
        assert_eq!(of(d.production).await, std::slice::from_ref(&stale));
        d.finds(d.production, Ok(running(NEXT_COMMIT, &ryu)));
        pass(1).await;
        minute().await;
        minute().await;
        assert_eq!(
            scanned_since(&app, calls).await,
            [d.production, d.production]
        );
        assert_eq!(of(d.production).await, std::slice::from_ref(&clean));

        // One that is made up for late does not take the place of a rollback that came after it.
        let calls = agent_calls(&app).await;
        run(FULL).await;
        end(&app, d.production, "deploy", NEXT_COMMIT, true).await;
        run(FREE).await;
        d.finds(d.production, Ok(running(COMMIT, &ryu)));
        end(&app, d.production, "rollback", COMMIT, true).await;
        let back = evidence(d.production).await;
        minute().await;
        assert_eq!(scanned_since(&app, calls).await, [d.production]);
        assert_eq!(evidence(d.production).await, back);
        assert_eq!(back.unwrap()["observed"]["commit"], COMMIT);
        assert_eq!(of(d.production).await, std::slice::from_ref(&clean));
    })
    .await;
}

/// A node that only serves production tells of its return as well.
#[tokio::test]
async fn tasks_instance_dependencies_recover_once_a_production_only_node_is_back() {
    const PRODUCTION: &str = "dependencies-prod";
    let feeds = Feeds::start().await;
    publish(&feeds, 0);
    let app = crate::app::testing_mcp_from(hub("http://127.0.0.1:9"));
    app.scope(async || {
        let d = Deployed::start(&app, &feeds).await;
        let s = crate::api::tests::state(&app).await;
        let agent = Arc::clone(s.bus.agent().unwrap());
        let now = Utc::now();
        db::insert_node(PRODUCTION, "10.44.0.43", &["app-prod".to_owned()], now).await.unwrap();
        db::set_role(PRODUCTION, "app-prod", "active", now).await.unwrap();
        // The Hub takes in the report of a node that it gave a key only.
        db::sql("UPDATE nodes SET nats_key = 'synthetic-key' WHERE name = ?1")
            .unwrap().bind(PRODUCTION).statement().await.unwrap();
        db::record_seal_key(PRODUCTION, &agent.seal_key(PRODUCTION)).await.unwrap();
        db::sql("UPDATE instances SET power = 'asleep', node = (SELECT id FROM nodes WHERE name = ?2) WHERE id = ?1")
            .unwrap().bind(d.production).bind(PRODUCTION).statement().await.unwrap();
        let found = Arc::clone(&d.finds);
        let production = d.production;
        agent.answers_for(PRODUCTION, move |kind, _| {
            (kind == <rpc::DependencyScan as rpc::Call>::KIND)
                .then(|| found.lock().unwrap()[&production].clone().map_err(|error| error.to_owned().into()))
        });
        let started = |at| {
            let mut report: orbit_proto::state::NodeState = serde_json::from_value(json!({
                "node":PRODUCTION, "observed_at":Utc::now().to_rfc3339(), "roles":{}, "tools":{}, "settings":"",
            })).unwrap();
            let mut process = crate::presence::test_agent_state(agent.seal_key(PRODUCTION));
            process.started_at = at;
            report.agent = Some(process);
            report
        };
        assert!(crate::presence::test_come_online(&s, PRODUCTION, now).await.unwrap());
        let reports = async |at| {
            let accepted = crate::presence::test_node_state_put(&s, started(at), Utc::now(), false).await;
            assert!(accepted);
        };

        // The agent comes back with a new connection, and then as a new process on the one that it has.
        for (commit, reconnects) in [(COMMIT, true), (NEXT_COMMIT, false)] {
            reports(now).await;
            d.finds(production, Err("rpc.failed: synthetic"));
            let mut calls = agent_calls(&app).await;
            end(&app, production, "deploy", commit, true).await;
            for _ in 0..5 {
                pass(1).await;
                minute().await;
            }
            assert_eq!(scanned_since(&app, calls).await, [production; 6]);
            pass(24).await;
            minute().await;
            assert_eq!(scanned_since(&app, calls).await, [production; 6], "no attempt is left");
            assert_eq!(evidence(production).await.unwrap()["waits"], 0);

            d.finds(production, Ok(running(commit, &[("ryu", "1.0.20")])));
            let back = async |process: i64| {
                if reconnects {
                    crate::presence::test_go_offline(&s, PRODUCTION, Utc::now()).await;
                    assert!(crate::presence::test_come_online(&s, PRODUCTION, Utc::now()).await.unwrap());
                } else {
                    reports(now + TimeDelta::seconds(process)).await;
                    // What the report tells goes on in the background, before it is a signal to wait for.
                    tokio::time::sleep(Duration::from_millis(300)).await;
                }
                ended(&app).await;
            };
            calls = agent_calls(&app).await;
            back(1).await;
            assert_eq!(scanned_since(&app, calls).await, [production], "reconnects: {reconnects}");
            assert_eq!(packages(&read_instance(&app, production).await.1), [("ryu".to_owned(), json!([]))]);
            back(2).await;
            minute().await;
            assert_eq!(scanned_since(&app, calls).await, [production], "reconnects: {reconnects}");
        }
        let asleep = db::sql("SELECT count(*) FROM instances WHERE power = 'asleep'").unwrap();
        assert_eq!(asleep.scalar::<i64>().await.unwrap(), Some(1));
        let wakes = db::sql("SELECT count(*) FROM operations WHERE kind LIKE '%wake%'").unwrap();
        assert_eq!(wakes.scalar::<i64>().await.unwrap(), Some(0));
    })
    .await;
}

/// The public feeds have a clock of their own. What they bring counts for what is recorded, and nobody is asked for that again.
#[tokio::test]
async fn tasks_dependencies_are_matched_again_in_a_feed_that_is_checked_every_six_hours() {
    let fixtures = Arc::<Sources>::default();
    let (api, server) = mock_sources(Arc::clone(&fixtures)).await;
    let feeds = Feeds::start().await;
    publish(&feeds, 0);
    let app = crate::app::testing_mcp_from(hub(&api));
    app.scope(async || {
        let d = Deployed::start(&app, &feeds).await;
        d.finds(d.default, Ok(running(COMMIT, &[("ryu", "1.0.20")])));
        d.finds(d.production, Ok(running(NEXT_COMMIT, &[("collides", "1.0.0")])));
        end(&app, d.default, "deploy", COMMIT, true).await;
        end(&app, d.production, "deploy", NEXT_COMMIT, true).await;
        reconcile().await;
        let checked = Utc::now();
        let source = async || {
            let source = db::sql("SELECT json_array(s.attempted_at, s.read_commit, o.commit_sha, o.inventory) FROM task_project_sources s JOIN task_project_observations o USING (project_id)");
            source.unwrap().scalar::<String>().await.unwrap().unwrap()
        };
        let advisories = async || {
            let bodies = [
                read_project(&app).await.1,
                read_instance(&app, d.default).await.1,
                read_instance(&app, d.production).await.1,
            ];
            for body in &bodies {
                credit(body, &feeds, "cargo", "current");
            }
            bodies.map(|body| packages(&body))
        };
        let of = |itoa: Value, ryu: Value, collides: Value| {
            [("itoa", itoa), ("ryu", ryu), ("collides", collides)].map(|(name, ids)| vec![(name.to_owned(), ids)])
        };
        assert_eq!(advisories().await, of(json!(["RUSTSEC-2000-0001"]), json!([]), json!(["RUSTSEC-2000-0002"])));
        let before = (source().await, evidence(d.default).await, evidence(d.production).await, operation_count().await);
        let calls = agent_scans(&app).await;
        feeds.requests();
        fixtures.asked();

        // Nothing but the time passes, and no source is looked at.
        let ryu = advisory("RUSTSEC-2000-0009", Ecosystem::Cargo, "ryu", &json!([{"introduced":"0"}]));
        feeds.publish(Ecosystem::Cargo, &[ryu]);
        d.metrics.refresh(checked + TimeDelta::minutes(5 * 60 + 58)).await;
        let asked: Vec<_> = feeds.requests().into_iter().map(|request| request.uri).collect();
        assert_eq!(asked, [fixture::path(Catalog::KnownExploited)], "only what is exploited is due before");
        d.metrics.refresh(checked + TimeDelta::hours(6)).await;
        let asked: Vec<_> = feeds.requests().into_iter().map(|request| (request.uri, request.body)).collect();
        let whole = Catalog::ALL.into_iter().filter(|of| *of != Catalog::KnownExploited);
        let whole: Vec<_> = whole.map(|of| (fixture::path(of).to_owned(), Vec::new())).collect();
        assert_eq!(asked, whole);
        assert_eq!(advisories().await, of(json!([]), json!(["RUSTSEC-2000-0009"]), json!([])));

        assert_eq!(agent_scans(&app).await, calls);
        assert!(fixtures.asked().is_empty() && feeds.requests().is_empty());
        let after = (source().await, evidence(d.default).await, evidence(d.production).await, operation_count().await);
        assert_eq!(after, before);
    })
    .await;
    server.abort();
}

/// A grant to the node of an Instance opens the read of that one and of its Project, and of no Instance or Project elsewhere.
#[tokio::test]
async fn tasks_dependencies_recorded_of_one_instance_need_a_grant_to_its_node() {
    const OPERATOR: [u8; 4] = [10, 44, 0, 40];
    let feeds = Feeds::start().await;
    publish(&feeds, 0);
    let app = crate::app::testing_mcp_from(hub("http://127.0.0.1:9"));
    app.scope(async || {
        let d = Deployed::start(&app, &feeds).await;
        let now = Utc::now();
        for node in ["operator", "elsewhere"] {
            db::insert_node(node, "ssh.example.com", &[], now).await.unwrap();
        }
        db::access::set_address("operator", Some("10.44.0.40")).await.unwrap();
        d.finds(d.default, Ok(running(COMMIT, &[("itoa", "1.0.15")])));
        d.finds(d.production, Ok(running(COMMIT, &[("collides", "1.0.0")])));
        reconcile().await;
        for instance in [d.default, d.production] {
            end(&app, instance, "deploy", COMMIT, true).await;
        }
        db::sql("UPDATE instances SET node = (SELECT id FROM nodes WHERE name = 'elsewhere') WHERE id = ?1")
            .unwrap().bind(d.production).statement().await.unwrap();
        let peer = async |path: String| {
            let answer = app.get(path).with_ip(OPERATOR).await;
            (answer.status(), answer.text())
        };
        let s = state(&app).await;
        let other = json!({"slug":"other-project", "type":"generic"});
        assert_eq!(call(&s, Method::POST, "/api/v1/projects", Some(other)).await.0, StatusCode::CREATED);
        let other = "/api/v1/projects/other-project/dependencies".to_owned();
        let path = |instance: i64| format!("/api/v1/instances/{instance}/dependencies");
        for path in [path(d.default), path(d.production), PROJECT_PATH.to_owned(), other.clone()] {
            assert_eq!(peer(path).await.0, StatusCode::FORBIDDEN);
        }
        db::access::add_grant("operator", NODE, now).await.unwrap();
        for path in [path(d.default), PROJECT_PATH.to_owned()] {
            let (status, body) = peer(path).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert!(body.contains("itoa") && !body.contains("collides"), "{body}");
        }
        for path in [path(d.production), other] {
            let (status, body) = peer(path).await;
            assert_eq!(status, StatusCode::FORBIDDEN);
            assert!(!body.contains("collides") && !body.contains("itoa"), "{body}");
        }
    })
    .await;
}

/// The agent of a node that has the Instances and runs Metrics. Each workspace is a folder here, named after its Instance.
struct Workspaces {
    root: std::path::PathBuf,
    feeds: Arc<Store>,
    /// The Instances whose workspace was read.
    scans: Mutex<Vec<u64>>,
    /// The next read of a workspace goes on once the sender is gone.
    held: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
    /// It tells no more than an agent from before did.
    older: AtomicBool,
}

impl Workspaces {
    /// Has `instance` run `commit`: the public crates, or for a release the public Composer packages and the record of the `installed` ones.
    fn deploy(&self, instance: i64, commit: &str, release: Option<&str>) {
        let root = self.root.join(instance.to_string());
        let _ = std::fs::remove_dir_all(&root);
        for folder in [".git", "vendor/composer"] {
            std::fs::create_dir_all(root.join(folder)).unwrap();
        }
        let write = |path: &str, bytes: &[u8]| std::fs::write(root.join(path), bytes).unwrap();
        match release {
            None => {
                write(".git/HEAD", commit.as_bytes());
                write("Cargo.lock", CARGO);
            }
            Some(installed) => {
                write(
                    ".orbit-release",
                    format!("commit={commit}\ninstance_id={instance}\n").as_bytes(),
                );
                write("composer.lock", COMPOSER);
                write("vendor/composer/installed.json", installed.as_bytes());
            }
        }
    }

    fn scans(&self) -> Vec<u64> {
        std::mem::take(&mut *self.scans.lock().unwrap())
    }
}

impl rpc::Handler for Workspaces {
    fn metrics_advisories(&self, query: advisories::Query) -> Result<advisories::Reply, String> {
        self.feeds.answer(&query, Utc::now())
    }

    fn metrics_advisories_assess(
        &self,
        call: advisories::Assess,
    ) -> Result<advisories::Assessment, String> {
        self.feeds.assess(&call, Utc::now())
    }

    async fn metrics_advisories_refresh(
        &self,
        _: advisories::Refresh,
    ) -> Result<Vec<advisories::Feed>, String> {
        self.feeds.refresh(Utc::now()).await;
        Ok(self.feeds.feeds(Utc::now()))
    }

    fn dependency_scan(&self, call: rpc::DependencyScan) -> Result<Inventory, String> {
        if call.branch.is_some() {
            return Err("dependencies.checkout_unusable: synthetic".into());
        }
        let root = self.root.join(call.instance_id.to_string());
        let read = |path: &str| std::fs::read(root.join(path));
        let release = call
            .production
            .then(|| format!("instance-{}-fixture", call.instance_id));
        let scan = || orbit_agent::dependencies::scan(|file| Ok(read(file.name()).ok()));
        let found = orbit_agent::dependencies::observe(release, read, scan);
        self.scans.lock().unwrap().push(call.instance_id);
        let held = self.held.lock().unwrap().take();
        if let Some(held) = held {
            let _ = held.recv();
        }
        let older = self.older.load(Ordering::Relaxed);
        found.map(|found| Inventory {
            observed: found.observed.filter(|_| !older),
            ..found
        })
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
    let feeds = Feeds::start().await;
    publish(&feeds, 0);
    let folder = tempfile::tempdir().unwrap();
    let store = Arc::new(feeds.store(folder.path()));
    let nats = live.hub.clone();
    let app = crate::app::testing_mcp_from(crate::app::testing_builder(move |state| {
        state.nats = nats.clone();
        state.subject_prefix = "alt".into();
        state.bus = Arc::new(Bus::new(nats.clone(), "alt"));
    }));
    app.scope(async || {
        let s = state(&app).await;
        enable_tasks(&s).await;
        assert_eq!(switch(&s, "metrics", "enable").await.0, StatusCode::OK);
        let project = create_project(&s).await;
        let now = Utc::now();
        db::insert_node(NODE, "10.44.0.42", &["app-dev".to_owned()], now).await.unwrap();
        let seal = Arc::new(orbit_proto::seal::SealKey::generate());
        db::record_seal_key(NODE, &seal.public()).await.unwrap();
        // The test's agent knows itself by its node's name, as one from before the identities does.
        db::node_wire::test_legacy(NODE, None).await;
        let default = instance(project, "default", false).await;
        let production = instance(project, "production", true).await;
        let feature = instance(project, "feature-x", false).await;
        let task = instance(project, "task-7-copy", false).await;
        db::set_role(NODE, "app-dev", "active", now).await.unwrap();
        db::sql(
            "INSERT INTO metrics_stack (id, node, domain, deployment, readiness)
             VALUES (1, (SELECT id FROM nodes WHERE name = ?1), 'metrics.orbit', 'd', 'ready')",
        ).unwrap().bind(NODE).statement().await.unwrap();
        let agent = Arc::new(Workspaces {
            root: folder.path().join("workspaces"), feeds: store,
            scans: Mutex::default(), held: Mutex::default(), older: AtomicBool::new(false),
        });
        let client = live.node(NODE, &node_key).await;
        let mut serving = tokio::task::JoinSet::new();
        let serve = async |serving: &mut tokio::task::JoinSet<_>| {
            let (calls, seal, agent) = (client.clone(), Arc::clone(&seal), Arc::clone(&agent));
            serving.spawn(async move { rpc::serve(calls, "alt", NODE, seal, agent).await });
            // The subscription is there once somebody answers, whatever that says.
            let subject = orbit_proto::subject::rpc("alt", NODE);
            while live.hub.request(subject.clone(), "".into()).await.is_err() {
                tokio::task::yield_now().await;
            }
        };
        serve(&mut serving).await;
        let id = |instance: i64| u64::try_from(instance).unwrap();
        let of = async |instance: i64| {
            let path = format!("/api/v1/instances/{instance}/dependencies");
            let before = operation_count().await;
            let (status, http) = call(&s, Method::GET, &path, None).await;
            let (mcp, is_error) = tool(&s, INSTANCE_TOOL, json!({"instance":instance})).await;
            assert_eq!(is_error, status != StatusCode::OK);
            assert!(is_error || mcp == http);
            assert_eq!(operation_count().await, before);
            (status, http)
        };
        let whole = r#"{"packages":[{"name":"psr/container","version":"2.0.2"},{"name":"psr/log","version":"3.0.2"}]}"#;
        let partly = r#"{"packages":[{"name":"psr/log","version":"3.0.2"}]}"#;

        // A deployment has its own Instance read, and no other.
        for instance in [default, production, feature, task] {
            assert_eq!(of(instance).await.0, StatusCode::CONFLICT);
        }
        agent.deploy(default, COMMIT, None);
        agent.deploy(production, COMMIT, Some(partly));
        end(&app, production, "deploy", COMMIT, true).await;
        assert_eq!(agent.scans(), [id(production)]);
        // Neither that nor a read has a feed checked, so the time of a request tells nothing either.
        let (status, missing) = of(production).await;
        assert_eq!(status, StatusCode::OK, "{missing}");
        assert_eq!(missing["data"]["advisory_feeds"][0]["state"], "missing");
        assert!(missing["data"]["packages"][1]["advisory_ids"].is_null());
        assert!(feeds.requests().is_empty());
        end(&app, default, "deploy", COMMIT, true).await;
        assert_eq!(agent.scans(), [id(default)]);
        let first = evidence(default).await.unwrap();
        let (composer, npm, pnpm) = ("vendor/composer/installed.json", "node_modules/.package-lock.json", "node_modules/.pnpm/lock.yaml");
        assert_eq!(first["observed"], json!({"commit":COMMIT,"release":null,"installed":[],"absent":[composer, npm, pnpm],"gone":["node_modules"]}));
        assert_eq!(first["inventory"]["lockfiles"], json!(["Cargo.lock"]));
        let released = evidence(production).await.unwrap();
        assert_eq!(released["inventory"]["lockfiles"], json!(["composer.lock"]));
        assert_eq!(released["observed"], json!({
            "commit":COMMIT, "release":format!("instance-{production}-fixture"),
            "installed":[{"manifest":"vendor/composer/installed.json","ecosystem":"composer","missing":[{"ecosystem":"composer","name":"psr/container","version":"2.0.2"}],"extra":[]}],
            "absent":[npm, pnpm], "gone":["node_modules"],
        }));

        minute().await;
        let (status, mut http) = of(default).await;
        assert_eq!(status, StatusCode::OK, "{http}");
        credit(&http, &feeds, "cargo", "current");
        http["data"].as_object_mut().unwrap().remove("advisory_feeds");
        http["data"].as_object_mut().unwrap().remove("advisory_findings").unwrap();
        assert_eq!(http, json!({"data":{
            "source":{"type":"instance","project_id":project,"instance_id":default,"branch":"main"},
            "lockfiles":["Cargo.lock"],
            "packages":[
                {"ecosystem":"cargo","name":"itoa","version":"1.0.15","advisory_ids":["RUSTSEC-2000-0001"]},
                {"ecosystem":"cargo","name":"ryu","version":"1.0.20","advisory_ids":[]},
            ]
        }}));
        let asked: Vec<_> = feeds.requests().into_iter().map(|request| (request.uri, request.body)).collect();
        assert_eq!(asked, Catalog::ALL.map(|of| (fixture::path(of).to_owned(), Vec::new())));

        // What failed, other Instances, the time and a success that comes twice have nothing read.
        end(&app, production, "deploy", NEXT_COMMIT, false).await;
        end(&app, production, "rollback", NEXT_COMMIT, false).await;
        end(&app, feature, "deploy", COMMIT, true).await;
        end(&app, task, "deploy", COMMIT, true).await;
        pass(6).await;
        hour().await;
        minute().await;
        for event in db::deployments::deployed_instances().await.unwrap() {
            orbit_hub_core::extensions::spawn_instance_deployed(event).await;
        }
        ended(&app).await;
        assert!(agent.scans().is_empty());
        assert_eq!((evidence(default).await, evidence(production).await), (Some(first.clone()), Some(released)));

        // The agent is gone once production was deployed, and both Instances sleep.
        db::sql("UPDATE instances SET power = 'asleep'").unwrap().statement().await.unwrap();
        serving.shutdown().await;
        client.flush().await.unwrap();
        agent.deploy(production, NEXT_COMMIT, Some(whole));
        end(&app, production, "deploy", NEXT_COMMIT, true).await;
        let owed = evidence(production).await.unwrap();
        assert_eq!((&owed["commit"], &owed["observed"]["commit"]), (&json!(NEXT_COMMIT), &json!(COMMIT)));
        assert_eq!((&owed["error"], &owed["waits"]), (&json!("dependencies.agent_unavailable"), &json!(1)));
        serve(&mut serving).await;
        let advisories = async |instance: i64| {
            let (status, body) = of(instance).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            packages(&body)
        };
        let named = ("psr/log".to_owned(), json!(["GHSA-composer-fixture"]));
        let stale = [("psr/container".to_owned(), Value::Null), named.clone()];
        let clean = [("psr/container".to_owned(), json!([])), named];
        assert_eq!(advisories(production).await, stale);
        assert!(agent.scans().is_empty());

        // While its retry is under way the default is deployed, and then production goes back. The late answer changes nothing.
        let (release, held) = std::sync::mpsc::channel();
        *agent.held.lock().unwrap() = Some(held);
        pass(1).await;
        let work = &crate::extensions::registry().find("tasks").unwrap().scheduled_work()[6];
        crate::extensions::schedule::tick("tasks", work).await.unwrap();
        while agent.scans.lock().unwrap().is_empty() {
            tokio::task::yield_now().await;
        }
        assert_eq!(agent.scans(), [id(production)]);
        let until = async |instance: i64, commit: &str| loop {
            let found = evidence(instance).await.unwrap();
            if found["of"] == found["deployment"] && found["commit"] == commit {
                break found;
            }
            tokio::task::yield_now().await;
        };
        agent.deploy(default, NEXT_COMMIT, None);
        let finish = async {
            until(default, NEXT_COMMIT).await;
            agent.deploy(production, COMMIT, Some(partly));
        };
        tokio::join!(begin(default, "deploy", NEXT_COMMIT, true), finish);
        begin(production, "rollback", COMMIT, true).await;
        let back = until(production, COMMIT).await;
        drop(release);
        ended(&app).await;
        assert_eq!(evidence(production).await, Some(back.clone()));
        assert_eq!(back["observed"]["commit"], COMMIT);
        assert_eq!(agent.scans(), [id(default), id(production)]);
        assert_eq!(advisories(production).await, clean);

        // After another outage that no deployment follows, the retry has only the affected one read.
        serving.shutdown().await;
        client.flush().await.unwrap();
        agent.deploy(production, NEXT_COMMIT, Some(whole));
        end(&app, production, "deploy", NEXT_COMMIT, true).await;
        serve(&mut serving).await;
        assert_eq!(advisories(production).await, stale);
        pass(1).await;
        minute().await;
        assert_eq!(agent.scans(), [id(production)]);
        assert_eq!(evidence(production).await.unwrap()["observed"]["installed"], json!([{"manifest":"vendor/composer/installed.json","ecosystem":"composer","missing":[],"extra":[]}]));
        assert_eq!(advisories(production).await, clean);

        // A release without its lockfile still has what Composer installed. None of that is locked, so no read shows it.
        agent.deploy(production, COMMIT, Some(whole));
        std::fs::remove_file(agent.root.join(format!("{production}/composer.lock"))).unwrap();
        end(&app, production, "deploy", COMMIT, true).await;
        let unlocked = evidence(production).await.unwrap();
        assert_eq!((&unlocked["inventory"]["lockfiles"], &unlocked["inventory"]["packages"]), (&json!([]), &json!([])));
        let installed = &unlocked["observed"]["installed"][0];
        assert_eq!((&installed["manifest"], &installed["missing"]), (&json!("vendor/composer/installed.json"), &json!([])));
        let extra: Vec<_> = installed["extra"].as_array().unwrap().iter().map(|package| &package["name"]).collect();
        assert_eq!(extra, ["psr/container", "psr/log"]);
        let (status, body) = of(production).await;
        assert_eq!((status, &body["data"]["lockfiles"], &body["data"]["packages"]), (StatusCode::OK, &json!([]), &json!([])));
        agent.deploy(production, NEXT_COMMIT, Some(whole));
        end(&app, production, "deploy", NEXT_COMMIT, true).await;

        // An agent from before tells nothing of the release, so nothing is proven to be clean.
        agent.older.store(true, Ordering::Relaxed);
        end(&app, production, "deploy", NEXT_COMMIT, true).await;
        assert_eq!(evidence(production).await.unwrap()["observed"], Value::Null);
        assert_eq!(advisories(production).await, stale);
        let asleep = db::sql("SELECT count(*) FROM instances WHERE power = 'asleep'").unwrap();
        assert_eq!(asleep.scalar::<i64>().await.unwrap(), Some(4));
        let wakes = db::sql("SELECT count(*) FROM operations WHERE kind LIKE '%wake%'").unwrap();
        assert_eq!(wakes.scalar::<i64>().await.unwrap(), Some(0));
    }).await;
    assert!(live.violations().is_empty(), "{:?}", live.violations());
}
