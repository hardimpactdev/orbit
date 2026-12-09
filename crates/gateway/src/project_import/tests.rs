use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};

use axum::{
    Json, Router,
    body::{Body, Bytes},
    extract::{Request, State},
    http::{Method, StatusCode},
    response::{IntoResponse, Response},
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::{net::TcpListener, task::JoinHandle};

use super::{
    Mode, Plan,
    apply::{self, ApplyMode, Options},
    http::Http,
    plan::{self, Snapshots},
};

mod completion;
mod production;

const COMMIT: &str = "3299c4da37b3b40b0bda289a2a8b5f8087c36a7e";
const OLD_ROOT: &str =
    "/var/lib/incus/storage-pools/orbit-instances/containers/orbit-instances_instance-";
const OP: &str = "fd922d26-10c2-4821-9cda-daee1bfabd49";

#[derive(Debug)]
struct Call {
    method: Method,
    uri: String,
    body: Bytes,
    authorization: Option<String>,
    content_type: Option<String>,
}

type Responder = dyn Fn(&Call) -> Response + Send + Sync;

#[derive(Clone)]
struct Recorder {
    calls: Arc<Mutex<Vec<Call>>>,
    respond: Arc<Responder>,
}

struct Server {
    api: String,
    calls: Arc<Mutex<Vec<Call>>>,
    task: JoinHandle<()>,
}

impl Server {
    async fn start(respond: impl Fn(&Call) -> Response + Send + Sync + 'static) -> Self {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let router = Router::new().fallback(record).with_state(Recorder {
            calls: calls.clone(),
            respond: Arc::new(respond),
        });
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api = format!("http://{}/api/v1/", listener.local_addr().unwrap());
        let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        Self { api, calls, task }
    }

    fn http(&self) -> Http {
        Http::new(&self.api, None).unwrap()
    }

    fn writes(&self) -> Vec<(String, Value)> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|c| c.method == Method::POST)
            .map(|c| {
                (
                    c.uri.clone(),
                    serde_json::from_slice(&c.body).unwrap_or(Value::Null),
                )
            })
            .collect()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn record(State(state): State<Recorder>, request: Request<Body>) -> Response {
    let (parts, body) = request.into_parts();
    let call = Call {
        method: parts.method,
        uri: parts.uri.to_string(),
        body: axum::body::to_bytes(body, 1024 * 1024).await.unwrap(),
        authorization: parts
            .headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned),
        content_type: parts
            .headers
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned),
    };
    let response = (state.respond)(&call);
    state.calls.lock().unwrap().push(call);
    response
}

fn reply(status: StatusCode, data: Value) -> Response {
    (
        status,
        Json(json!({"data": data, "meta": {"request_id": "test"}})),
    )
        .into_response()
}

fn get(data: Value) -> Response {
    reply(StatusCode::OK, data)
}

fn route(project_id: u64, domain: &str, target: u64) -> Value {
    json!({"project_id":project_id,"domain":domain,"publication":"private","targets":[{"instance_id":target}]})
}

fn old_instance() -> Value {
    json!({"id":27,"project_id":10,"name":"default","node_id":9,"status":"active","seed_commit":COMMIT,
        "checkout_path":format!("{OLD_ROOT}27/rootfs/srv/workspace")})
}

#[derive(Default)]
struct FakeSnapshots {
    names: BTreeMap<u64, String>,
    reads: Mutex<Vec<(u64, String)>>,
}

impl Snapshots for FakeSnapshots {
    async fn contains(&self, id: u64, name: &str) -> anyhow::Result<bool> {
        self.reads.lock().unwrap().push((id, name.to_owned()));
        Ok(self.names.get(&id).is_some_and(|entry| entry == name))
    }
}

fn one_snapshot() -> FakeSnapshots {
    FakeSnapshots {
        names: BTreeMap::from([(27, format!("seed-{COMMIT}"))]),
        ..FakeSnapshots::default()
    }
}

async fn plan_one(
    instance: Option<Value>,
    generic: bool,
    seeds: &FakeSnapshots,
    routes: Vec<Value>,
    processes: bool,
) -> Plan {
    plan_one_with_environment(instance, generic, seeds, routes, processes, None).await
}

async fn plan_one_with_environment(
    instance: Option<Value>,
    generic: bool,
    seeds: &FakeSnapshots,
    routes: Vec<Value>,
    processes: bool,
    environment: Option<Value>,
) -> Plan {
    let server = Server::start(move |call| {
        assert_eq!(call.method, Method::GET);
        match call.uri.as_str() {
            "/api/v1/projects" => get(json!([{"id":10,"slug":"dlf"},
                {"id":11,"slug":crate::import::SKIPPED_PROJECT}])),
            "/api/v1/nodes" => get(json!([{"id":9,"name":"beast"},{"id":17,"name":"services"}])),
            "/api/v1/routes" => get(json!(routes)),
            "/api/v1/instances" => get(json!(instance.iter().collect::<Vec<_>>())),
            "/api/v1/projects/10" if generic => get(json!({"slug":"dlf","name":"DLF","type":"generic","node_id":9,
                "repository_url":null,"source_access":"github_app","root":null})),
            "/api/v1/projects/10" => get(json!({"slug":"dlf","name":"DLF","type":"laravel-app","root":"public",
                "repository_url":"https://github.com/acme/dlf.git","source_access":"github_app","default_branch":"main"})),
            "/api/v1/projects/10/setup-steps" => get(json!([{"name":"composer","command":"composer install",
                "timeout_seconds":300,"position":1}])),
            "/api/v1/projects/10/dev-deploy-steps" => get(json!([{"name":"build","command":"npm run build",
                "timeout_seconds":300,"required":true,"inputs":["package.json"],"position":1}])),
            "/api/v1/projects/10/process-definitions" if processes => get(json!([{"name":"ssr"},{"name":"redis"}])),
            "/api/v1/projects/10/process-definitions" => get(json!([])),
            "/api/v1/projects/10/process-definitions/ssr" => {
                let mut process = json!({"name":"ssr","environments":["development"],
                    "spec":{"runtime":"systemd","command":["node"]}});
                if let Some(environment) = &environment {
                    process["spec"]["environment"] = environment.clone();
                }
                get(process)
            }
            "/api/v1/projects/10/process-definitions/redis" => get(json!({"name":"redis","environments":["development"],
                "spec":{"runtime":"docker","image":"redis"}})),
            uri => panic!("unexpected source request {uri}"),
        }
    }).await;
    plan::build(
        &server.http(),
        seeds,
        &[
            "dlf".into(),
            "unlisted".into(),
            crate::import::SKIPPED_PROJECT.into(),
        ],
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn active_container_default_with_its_seed_is_adopted() {
    let seeds = one_snapshot();
    let plan = plan_one(Some(old_instance()), false, &seeds, vec![], false).await;
    let default = &plan.projects[0].default;
    assert_eq!(default.mode, Mode::Adopt);
    assert_eq!(default.reason, None);
    assert_eq!(
        default.seed().unwrap(),
        (27, format!("seed-{COMMIT}").as_str())
    );
    assert_eq!(plan.missing, ["unlisted"]);
    assert_eq!(
        *seeds.reads.lock().unwrap(),
        [(27, format!("seed-{COMMIT}"))]
    );
}

#[tokio::test]
async fn misfit_defaults_are_fresh_with_their_reason() {
    for (field, value, reason) in [
        (
            "node_id",
            json!(17),
            "the default runs on services, not on beast",
        ),
        (
            "checkout_path",
            json!("/fast/apps/dlf/default"),
            "the default is a host checkout, not a container",
        ),
        ("status", json!("removing"), "the default is removing"),
        (
            "seed_commit",
            Value::Null,
            "the default has no seed snapshot",
        ),
    ] {
        let seeds = one_snapshot();
        let mut instance = old_instance();
        instance[field] = value;
        let result = plan_one(Some(instance), false, &seeds, vec![], false).await;
        let default = &result.projects[0].default;
        assert_eq!(default.mode, Mode::Fresh, "{field}");
        assert_eq!(default.reason.as_deref(), Some(reason), "{field}");
        assert_eq!(default.snapshot, None, "{field}");
        assert!(seeds.reads.lock().unwrap().is_empty(), "{field}");
    }
    let missing_seeds = FakeSnapshots::default();
    let result = plan_one(Some(old_instance()), false, &missing_seeds, vec![], false).await;
    let default = &result.projects[0].default;
    assert_eq!(default.mode, Mode::Fresh);
    assert_eq!(
        default.reason.as_deref(),
        Some("the default has no seed snapshot")
    );
    let result = plan_one(None, false, &one_snapshot(), vec![], false).await;
    assert_eq!(result.projects[0].default.mode, Mode::Fresh);
    assert_eq!(
        result.projects[0].default.reason.as_deref(),
        Some("the running Orbit has no default Instance")
    );
    assert_eq!(
        result.projects[0].gaps,
        ["no default Instance in the running Orbit: the default is created fresh"]
    );
}

#[tokio::test]
async fn generic_project_names_its_node_and_has_no_repository_or_instance() {
    let result = plan_one(None, true, &one_snapshot(), vec![], false).await;
    let entry = &result.projects[0];
    assert_eq!(entry.default.mode, Mode::None);
    assert_eq!(
        entry.default.reason.as_deref(),
        Some("a generic Project has no Instances")
    );
    assert!(entry.gaps.is_empty());
    assert_eq!(
        serde_json::to_value(&entry.project).unwrap(),
        json!({"slug":"dlf","name":"DLF","type":"generic","node":"beast"})
    );
}

#[tokio::test]
async fn default_keeps_its_plain_private_route_and_reports_gaps() {
    let mut story = route(10, "storybook.dlf.test", 27);
    story["web_root"] = json!("storybook");
    let mut upstream = route(10, "proxy.dlf.test", 27);
    upstream["upstream"] = json!("http://localhost:5173");
    let mut public = route(10, "public.dlf.test", 27);
    public["publication"] = json!("public");
    let result = plan_one(
        Some(old_instance()),
        false,
        &one_snapshot(),
        vec![
            route(10, "dlf.test", 27),
            story,
            upstream,
            public,
            route(10, "bookmark.dlf.test", 3417),
            route(11, "other.test", 1),
        ],
        true,
    )
    .await;
    let entry = &result.projects[0];
    assert_eq!(entry.default.mode, Mode::Adopt);
    assert_eq!(entry.default.domains, ["dlf.test"]);
    assert_eq!(
        entry.gaps,
        [
            "route storybook.dlf.test: web root 'storybook', upstream None or a public publication has no Omega form on an Instance Route; left out",
            "route proxy.dlf.test: web root None, upstream 'http://localhost:5173' or a public publication has no Omega form on an Instance Route; left out",
            "route public.dlf.test: web root None, upstream None or a public publication has no Omega form on an Instance Route; left out",
            "route bookmark.dlf.test: serves Instance 3417, which is not the default; feature and production Instances do not move",
            "process redis: runtime docker cannot run in an Instance container",
        ]
    );
    assert_eq!(entry.project.root.as_deref(), Some("public"));
    assert_eq!(entry.project.node, None);
    assert_eq!(
        serde_json::to_value(&entry.setup_steps).unwrap(),
        json!([{"name":"composer","command":"composer install","timeout_seconds":300}])
    );
    assert_eq!(
        serde_json::to_value(&entry.dev_deploy_steps).unwrap(),
        json!([{"name":"build","command":"npm run build","timeout_seconds":300,"required":true,"inputs":["package.json"]}])
    );
    assert_eq!(entry.processes.len(), 2);
    assert_eq!(
        entry.processes[0].spec.command.as_deref().unwrap(),
        ["node"]
    );
}

#[derive(Deserialize)]
struct SliceProject {
    slug: String,
    kind: String,
    node: Option<String>,
    id: Option<u64>,
    seed: Option<String>,
    placement: Option<String>,
    domains: Vec<String>,
    extra_routes: Vec<SliceRoute>,
    expected_mode: Mode,
    expected_reason: Option<String>,
    expected_gaps: Vec<String>,
}

#[derive(Deserialize)]
struct SliceRoute {
    domain: String,
    target: Option<u64>,
    web_root: Option<String>,
}

#[tokio::test]
async fn slice_four_matches_the_captured_python_decisions_per_project() {
    // Sanitized decision fields from the saved fb90dec plan. The fake reconstructs the
    // old Gateway inventory; repository URLs, commands and seed commits are synthetic.
    let captured: Vec<SliceProject> = include_str!("fixtures/slice4.jsonl")
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let mut api = BTreeMap::new();
    let mut projects = vec![json!({"id":99,"slug":"not-in-slice-four"})];
    let mut instances = Vec::new();
    let mut routes = Vec::new();
    let mut seeds = FakeSnapshots::default();
    for (index, row) in captured.iter().enumerate() {
        let id = (index + 1) as u64;
        projects.push(json!({"id":id,"slug":row.slug}));
        let repo =
            (row.kind != "generic").then(|| format!("https://github.com/acme/{}.git", row.slug));
        let node_id = match row.node.as_deref() {
            Some("beast") => Some(9),
            Some("agent") => Some(10),
            Some("mini") => Some(11),
            Some("nick") => Some(12),
            None => None,
            other => panic!("unknown node {other:?}"),
        };
        api.insert(format!("/api/v1/projects/{id}"), json!({"slug":row.slug,"name":row.slug,"type":row.kind,
            "node_id":node_id,"repository_url":repo,"root":"public","source_access":"github_app","default_branch":"main"}));
        for path in ["setup-steps", "dev-deploy-steps", "process-definitions"] {
            api.insert(format!("/api/v1/projects/{id}/{path}"), json!([]));
        }
        if let Some(instance) = row.id {
            let path = if row.placement.as_deref() == Some("host") {
                "/fast/apps/default".to_owned()
            } else {
                format!("{OLD_ROOT}{instance}/rootfs/srv/workspace")
            };
            let node = if row.placement.as_deref() == Some("services") {
                17
            } else {
                9
            };
            instances.push(json!({"name":"default","id":instance,"project_id":id,"node_id":node,"status":"active",
                "checkout_path":path,"seed_commit":row.seed}));
            if row.placement.as_deref() == Some("container") {
                seeds
                    .names
                    .insert(instance, format!("seed-{}", row.seed.as_deref().unwrap()));
            }
        }
        routes.extend(row.domains.iter().map(|d| route(id, d, row.id.unwrap())));
        for r in &row.extra_routes {
            let mut record = route(id, &r.domain, r.target.or(row.id).unwrap());
            record["web_root"] = json!(r.web_root);
            routes.push(record);
        }
    }
    api.insert("/api/v1/projects".into(), json!(projects));
    api.insert("/api/v1/instances".into(), json!(instances));
    api.insert("/api/v1/routes".into(), json!(routes));
    api.insert(
        "/api/v1/nodes".into(),
        json!([{"id":9,"name":"beast"},{"id":10,"name":"agent"},
        {"id":11,"name":"mini"},{"id":12,"name":"nick"},{"id":17,"name":"services"}]),
    );
    let server = Server::start(move |call| {
        assert_eq!(call.method, Method::GET);
        get(api
            .get(&call.uri)
            .unwrap_or_else(|| panic!("unexpected source request {}", call.uri))
            .clone())
    })
    .await;
    let plan = plan::build(&server.http(), &seeds, &[]).await.unwrap();
    assert!(plan.missing.is_empty());
    assert_eq!(plan.projects.len(), 38);
    for (entry, expected) in plan.projects.iter().zip(&captured) {
        assert_eq!(entry.slug, expected.slug);
        assert_eq!(entry.default.mode, expected.expected_mode, "{}", entry.slug);
        assert_eq!(
            entry.default.reason, expected.expected_reason,
            "{}",
            entry.slug
        );
        assert_eq!(entry.default.domains, expected.domains, "{}", entry.slug);
        assert_eq!(entry.project.node, expected.node, "{}", entry.slug);
        assert_eq!(entry.gaps, expected.expected_gaps, "{}", entry.slug);
    }
    for (mode, count) in [(Mode::Adopt, 26), (Mode::Fresh, 8), (Mode::None, 4)] {
        assert_eq!(
            plan.projects
                .iter()
                .filter(|p| p.default.mode == mode)
                .count(),
            count,
            "{mode:?}"
        );
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn snapshot_inventory_reads_the_local_unix_socket() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("incus.sock");
    let listener = tokio::net::UnixListener::bind(&path).unwrap();
    let router = Router::new().fallback(|request: Request| async move {
        assert_eq!(request.method(), Method::GET);
        assert_eq!(request.uri().path(), "/1.0/instances/instance-27/snapshots");
        assert_eq!(request.uri().query(), Some("project=orbit-instances"));
        Json(json!({"type":"sync","metadata":[format!(
            "/1.0/instances/instance-27/snapshots/seed-{COMMIT}?project=orbit-instances"
        )]}))
    });
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let inventory = plan::IncusSnapshots::at(path.to_str().unwrap());
    assert!(
        inventory
            .contains(27, &format!("seed-{COMMIT}"))
            .await
            .unwrap()
    );
    assert!(!inventory.contains(27, "seed-000").await.unwrap());
    server.abort();
}

#[test]
fn old_domains_move_to_the_destination_suffix() {
    for (domain, suffix, expected) in [
        ("dlf.test", "omega", Some("dlf.omega")),
        ("recall.orbit", "omega", Some("recall.omega")),
        (
            "storybook.conn-panel-ui.test",
            "orbit",
            Some("storybook.conn-panel-ui.orbit"),
        ),
        ("localhost", "omega", None),
    ] {
        assert_eq!(
            apply::map_domain(domain, suffix).as_deref(),
            expected,
            "{domain}"
        );
    }
}

async fn apply_plan() -> Plan {
    plan_one(
        Some(old_instance()),
        false,
        &one_snapshot(),
        vec![route(10, "dlf.test", 27)],
        true,
    )
    .await
}

fn options(archives: &std::path::Path, mode: ApplyMode) -> Options<'_> {
    Options {
        mode,
        only: &[],
        archives,
        node: "shark",
        suffix: "omega",
    }
}

#[tokio::test]
async fn dry_run_line_names_the_seed_decision_and_route() {
    let mut plan = apply_plan().await;
    let entry = &mut plan.projects[0];
    let adopted = apply::describe(entry, "omega", "shark").unwrap();
    assert!(adopted.contains("ADOPTED from instance-27/seed-3299c4da"));
    assert!(adopted.contains("Route dlf.omega"));
    entry.default.mode = Mode::Fresh;
    entry.default.reason = Some("the default is a host checkout, not a container".into());
    assert!(
        apply::describe(entry, "omega", "shark")
            .unwrap()
            .contains("FRESH (the default is a host checkout")
    );
}

#[tokio::test]
async fn a_dry_run_writes_nothing() {
    let plan = apply_plan().await;
    let server = Server::start(|call| {
        assert_eq!(call.uri, "/api/v1/projects/dlf");
        StatusCode::NOT_FOUND.into_response()
    })
    .await;
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("plan.json");
    std::fs::write(&path, "insecure prior file").unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    plan::write(&plan, &path).unwrap();
    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let restored = Plan::open(&path).unwrap();
    apply::run(
        &server.http(),
        &restored,
        options(temp.path(), ApplyMode::Dry),
    )
    .await
    .unwrap();
    let calls = server.calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].method, Method::GET);
}

fn record_reply(call: &Call) -> Response {
    match (call.method.as_str(), call.uri.as_str()) {
        ("POST", "/api/v1/projects") => reply(StatusCode::CREATED, json!({"slug":"dlf"})),
        ("GET", "/api/v1/projects/dlf/setup-steps") => get(json!([])),
        ("GET", "/api/v1/projects/dlf/dev-deploy-steps") => get(json!([{"name":"build"}])),
        ("GET", "/api/v1/projects/dlf/processes") => Json(json!({"data":[{"name":"worker"}],
            "meta":{"next_cursor":"page-2"}}))
        .into_response(),
        ("GET", "/api/v1/projects/dlf/processes?cursor=page-2") => get(json!([])),
        ("POST", "/api/v1/projects/dlf/setup-steps" | "/api/v1/projects/dlf/processes") => {
            reply(StatusCode::CREATED, json!({}))
        }
        (method, uri) => panic!("unexpected destination request {method} {uri}"),
    }
}

async fn plan_with_redacted_environment() -> Plan {
    plan_one_with_environment(
        Some(old_instance()),
        false,
        &one_snapshot(),
        vec![],
        true,
        Some(json!({"FIRST": "[REDACTED]", "SECOND": "[REDACTED]"})),
    )
    .await
}

#[tokio::test]
async fn import_plan_records_a_gap_for_each_redacted_secret() {
    let plan = plan_with_redacted_environment().await;
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("plan.json");
    plan::write(&plan, &path).unwrap();
    let saved = Plan::open(&path).unwrap();
    let gaps = &saved.projects[0].gaps;
    for key in ["FIRST", "SECOND"] {
        let gap = format!("process ssr: source redacted spec.environment.{key}");
        assert!(
            gaps.contains(&gap),
            "missing environment gap for {key}: {gaps:?}"
        );
    }
}

#[tokio::test]
async fn import_apply_waits_for_redacted_secrets_before_posting() {
    let mut plan = plan_with_redacted_environment().await;
    let server = Server::start(record_reply).await;
    let temp = tempfile::tempdir().unwrap();
    let result = apply::run(
        &server.http(),
        &plan,
        options(temp.path(), ApplyMode::Records),
    )
    .await;
    assert!(
        server.writes().is_empty(),
        "apply posted an unresolved plan"
    );
    assert!(result.is_err(), "apply accepted an unresolved plan");

    let environment = plan.projects[0].processes[0]
        .spec
        .environment
        .as_mut()
        .unwrap();
    environment.insert("FIRST".into(), "test-first".into());
    environment.insert("SECOND".into(), "test-second".into());
    apply::run(
        &server.http(),
        &plan,
        options(temp.path(), ApplyMode::Records),
    )
    .await
    .unwrap();
    let writes = server.writes();
    assert_eq!(writes[2].0, "/api/v1/projects/dlf/processes");
    assert_eq!(
        writes[2].1["spec"]["environment"],
        json!({"FIRST": "test-first", "SECOND": "test-second"})
    );
}

fn assert_record_writes(writes: &[(String, Value)]) {
    let paths = writes
        .iter()
        .map(|(path, _)| path.as_str())
        .collect::<Vec<_>>();
    assert_eq!(
        &paths[..3],
        [
            "/api/v1/projects",
            "/api/v1/projects/dlf/setup-steps",
            "/api/v1/projects/dlf/processes"
        ]
    );
    assert_eq!(
        writes[0].1["repository_url"],
        "https://github.com/acme/dlf.git"
    );
    assert_eq!(
        writes[1].1,
        json!({"name":"composer","command":"composer install","timeout_seconds":300})
    );
    assert_eq!(
        writes[2].1,
        json!({"name":"ssr","environments":["development"],
        "spec":{"runtime":"systemd","command":["node"]}})
    );
}

#[tokio::test]
async fn records_only_creates_missing_records_and_leaves_existing_steps_and_docker_gap() {
    let plan = apply_plan().await;
    let server = Server::start(|call| match (call.method.as_str(), call.uri.as_str()) {
        ("GET", "/api/v1/projects/dlf/setup-steps") => get(json!([{"name":"composer"}])),
        ("GET", "/api/v1/projects/dlf/dev-deploy-steps") => get(json!([])),
        ("POST", "/api/v1/projects/dlf/dev-deploy-steps") => reply(StatusCode::CREATED, json!({})),
        _ => record_reply(call),
    })
    .await;
    let absent = std::path::Path::new("/no-archives-needed");
    apply::run(&server.http(), &plan, options(absent, ApplyMode::Records))
        .await
        .unwrap();
    let writes = server.writes();
    assert_eq!(writes.len(), 3);
    assert_eq!(writes[0].0, "/api/v1/projects");
    assert_eq!(
        writes[1],
        (
            "/api/v1/projects/dlf/dev-deploy-steps".into(),
            json!({"name":"build","command":"npm run build","timeout_seconds":300,
                "required":true,"inputs":["package.json"]}),
        )
    );
    assert_eq!(writes[2].0, "/api/v1/projects/dlf/processes");
    assert_eq!(writes[2].1["name"], "ssr");
}

#[tokio::test]
async fn real_apply_uploads_an_archive_then_submits_its_reference_and_private_route() {
    let plan = apply_plan().await;
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(temp.path().join("dlf.tar.zst"), b"fake archive").unwrap();
    let archive_ref = json!({"name":"seed-example","sha256":"a".repeat(64),"bytes":12});
    let reference = archive_ref.clone();
    let server = Server::start(move |call| {
        assert!(call.authorization.is_none());
        match (call.method.as_str(), call.uri.as_str()) {
            ("GET", "/api/v1/instances?project=dlf") => {
                get(json!([{"id":27,"name":"feature","status":"active"}]))
            }
            ("POST", "/api/v1/seed-archives") => {
                assert_eq!(
                    call.content_type.as_deref(),
                    Some("application/octet-stream")
                );
                assert_eq!(call.body.as_ref(), b"fake archive");
                reply(StatusCode::CREATED, reference.clone())
            }
            ("POST", "/api/v1/instances") => reply(
                StatusCode::ACCEPTED,
                json!({"id":OP,"status":"succeeded",
                "result":{"container":"instance-27","seed":"seed-finished"}}),
            ),
            _ => record_reply(call),
        }
    })
    .await;
    let http = server.http();
    apply::run(&http, &plan, options(temp.path(), ApplyMode::Real))
        .await
        .unwrap();
    let writes = server.writes();
    assert_eq!(writes.len(), 5);
    assert_record_writes(&writes);
    assert_eq!(writes[3].0, "/api/v1/seed-archives");
    assert_eq!(
        writes[4],
        (
            "/api/v1/instances".into(),
            json!({"project":"dlf","node":"shark","name":"default",
        "domain":"dlf.omega","seed_archive":archive_ref})
        )
    );
}

#[tokio::test]
async fn real_apply_creates_a_fresh_default_and_retry_keeps_existing_default() {
    let mut plan = apply_plan().await;
    plan.projects[0].default.mode = Mode::Fresh;
    for existing in [false, true] {
        let server = Server::start(
            move |call| match (call.method.as_str(), call.uri.as_str()) {
                ("GET", "/api/v1/instances?project=dlf") if existing => {
                    get(json!([{"id":27,"name":"default","status":"active"}]))
                }
                ("GET", "/api/v1/instances?project=dlf") => get(json!([])),
                ("POST", "/api/v1/instances") if !existing => {
                    reply(StatusCode::ACCEPTED, json!({"id":OP,"status":"succeeded"}))
                }
                _ => record_reply(call),
            },
        )
        .await;
        apply::run(
            &server.http(),
            &plan,
            options(std::path::Path::new("/none"), ApplyMode::Real),
        )
        .await
        .unwrap();
        let writes = server.writes();
        assert_record_writes(&writes);
        if existing {
            assert_eq!(writes.len(), 3);
        } else {
            assert_eq!(writes.len(), 4);
            assert_eq!(
                writes[3].1,
                json!({"project":"dlf","node":"shark","name":"default","domain":"dlf.omega"})
            );
        }
    }
}

#[tokio::test]
async fn real_apply_rejects_an_existing_failed_default() {
    let plan = apply_plan().await;
    let server = Server::start(|call| match (call.method.as_str(), call.uri.as_str()) {
        ("GET", "/api/v1/instances?project=dlf") => {
            get(json!([{"id":27,"name":"default","status":"failed"}]))
        }
        _ => record_reply(call),
    })
    .await;
    let error = apply::run(
        &server.http(),
        &plan,
        options(std::path::Path::new("/none"), ApplyMode::Real),
    )
    .await
    .unwrap_err();
    assert_eq!(error.to_string(), "failed Projects: dlf");
    let writes = server.writes();
    assert_record_writes(&writes);
    assert_eq!(writes.len(), 3);
}

#[tokio::test]
async fn generic_records_omit_a_missing_destination_node_and_never_create_an_instance() {
    let plan = plan_one(None, true, &one_snapshot(), vec![], false).await;
    let server = Server::start(|call| match (call.method.as_str(), call.uri.as_str()) {
        ("GET", "/api/v1/nodes/beast") => StatusCode::NOT_FOUND.into_response(),
        ("GET", "/api/v1/projects/dlf/setup-steps") => get(json!([{"name":"composer"}])),
        ("GET", "/api/v1/projects/dlf/processes") => get(json!([])),
        _ => record_reply(call),
    })
    .await;
    apply::run(
        &server.http(),
        &plan,
        options(std::path::Path::new("/none"), ApplyMode::Real),
    )
    .await
    .unwrap();
    assert_eq!(
        server.writes(),
        [(
            "/api/v1/projects".into(),
            json!({"slug":"dlf","name":"DLF","type":"generic"})
        )]
    );
}

#[tokio::test]
async fn real_apply_follows_operation_events_and_fetches_the_final_http_result() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::{
        io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
        sync::Notify,
    };

    let plan = apply_plan().await;
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(temp.path().join("dlf.tar.zst"), b"seed").unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let nats_url = format!("nats://{}", listener.local_addr().unwrap());
    let first_read = Arc::new(Notify::new());
    let ready = first_read.clone();
    let nats = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let (reader, mut writer) = socket.into_split();
        let mut lines = BufReader::new(reader).lines();
        writer.write_all(b"INFO {\"server_id\":\"import-test\",\"version\":\"2.14.0\",\"proto\":1,\"max_payload\":1048576}\r\n").await.unwrap();
        let mut sid = None;
        loop {
            let line = lines.next_line().await.unwrap().unwrap();
            if let Some(connect) = line.strip_prefix("CONNECT ") {
                let connect: Value = serde_json::from_str(connect).unwrap();
                assert_eq!(connect["auth_token"], "operation-grant");
            } else if let Some(sub) = line.strip_prefix("SUB orbit.events.operation.updated ") {
                sid = Some(sub.to_owned());
            } else if line == "PING" {
                writer.write_all(b"PONG\r\n").await.unwrap();
            }
            if let Some(sid) = sid.as_deref() {
                ready.notified().await;
                for id in ["00000000-0000-0000-0000-000000000001", OP] {
                    let event =
                        json!({"type":"operation.updated","data":{"id":id,"status":"succeeded"}})
                            .to_string();
                    let wire = format!(
                        "MSG orbit.events.operation.updated {sid} {}\r\n{event}\r\n",
                        event.len()
                    );
                    writer.write_all(wire.as_bytes()).await.unwrap();
                }
                break;
            }
        }
        // Keep the connection open until the subscriber has handled both events.
        let _ = lines.next_line().await;
    });
    let count = Arc::new(AtomicUsize::new(0));
    let reads = count.clone();
    let server = Server::start(move |call| match (call.method.as_str(), call.uri.as_str()) {
        ("GET", "/api/v1/instances?project=dlf") => get(json!([])),
        ("POST", "/api/v1/seed-archives") => reply(StatusCode::CREATED, json!({"name":"seed-example","sha256":"a".repeat(64),"bytes":4})),
        ("POST", "/api/v1/instances") => reply(StatusCode::ACCEPTED, json!({"id":OP,"status":"running"})),
        ("GET", "/api/v1/realtime") => get(json!({"url":nats_url,"subject":"orbit.events.>"})),
        ("POST", "/api/v1/realtime/auth") => {
            assert!(call.authorization.is_none());
            get(json!({"token":"operation-grant","expires_at": chrono::Utc::now().timestamp() + 900}))
        }
        ("GET", path) if path == format!("/api/v1/operations/{OP}") => {
            if reads.fetch_add(1, Ordering::SeqCst) == 0 {
                first_read.notify_one();
                get(json!({"id":OP,"status":"running"}))
            } else {
                get(json!({"id":OP,"status":"succeeded","result":{"container":"example","seed":"seed-finished"}}))
            }
        }
        _ => record_reply(call),
    }).await;
    let http = server.http();
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        apply::run(&http, &plan, options(temp.path(), ApplyMode::Real)),
    )
    .await
    .expect("realtime completion should arrive")
    .unwrap();
    assert_eq!(count.load(Ordering::SeqCst), 2);
    nats.abort();
}

#[tokio::test]
async fn apply_reports_failed_projects_when_a_write_is_refused() {
    let plan = apply_plan().await;
    let server = Server::start(|call| {
        assert_eq!(call.uri, "/api/v1/projects");
        StatusCode::FORBIDDEN.into_response()
    })
    .await;
    let error = apply::run(
        &server.http(),
        &plan,
        options(std::path::Path::new("/none"), ApplyMode::Records),
    )
    .await
    .unwrap_err();
    assert_eq!(error.to_string(), "failed Projects: dlf");
    assert_eq!(server.calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn gateway_errors_omit_the_response_body() {
    let server =
        Server::start(|_| (StatusCode::FORBIDDEN, "example-sensitive-response").into_response())
            .await;
    let error = server.http().get::<Value>(&["projects"]).await.unwrap_err();
    assert_eq!(
        format!("{error:#}"),
        "Gateway /projects returned HTTP 403 Forbidden"
    );
}
