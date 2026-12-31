pub use crate::db::instances::tests::{instance, project};
use crate::{
    AppState,
    db::{self, instances as idb},
};
use axum::http::{Method, StatusCode};
use chrono::Utc;
use futures::future::BoxFuture;
use laravel::{
    Application,
    config::{Env, database::ConnectionConfig},
    container::Inject,
    crypt::{Cipher, Encrypter},
    foundation::ApplicationBuilder,
    routing::Router,
    testing::TestRequest,
};
use orbit_ai_forwarder::{AccessState, CredentialDecision};
use orbit_extension::{Host, HostResult};
use serde_json::{Value, json};
use std::ops::Deref;

/// The registered Hub credential handler and rotation operation for tests without a NATS server.
pub struct CredentialFixture {
    pub answer: for<'a> fn(&'a dyn Host, &'a str, &'a [u8]) -> BoxFuture<'a, CredentialDecision>,
    pub reissue: fn(&dyn Host, i64) -> BoxFuture<'_, HostResult<()>>,
}

/// What the Hub gives a node for its own access to the AI router, for tests without a NATS server.
pub struct NodeAccessFixture {
    pub state: for<'a> fn(&'a dyn Host, &'a str) -> BoxFuture<'a, HostResult<AccessState>>,
    pub ensure_key: for<'a> fn(&'a dyn Host, &'a str) -> BoxFuture<'a, HostResult<()>>,
}

/// The bytes the AI Router's collector would have stored in `JetStream`, for tests without a NATS server.
#[derive(Debug, Default)]
pub struct SnapshotFixture(pub std::sync::Mutex<Option<Vec<u8>>>);

/// The fixture's serving node. Laravel test requests use a loopback socket peer by default.
pub const SERVING_NODE: &str = "hub-host";
pub const SERVING_IP: std::net::Ipv4Addr = std::net::Ipv4Addr::new(10, 44, 0, 7);

/// HTTP requests act as the test Hub's WireGuard peer unless a test sets another address.
pub trait HubRequests {
    fn request(&self, method: Method, uri: impl AsRef<str>) -> TestRequest;

    fn get(&self, uri: impl AsRef<str>) -> TestRequest {
        self.request(Method::GET, uri)
    }

    fn post(&self, uri: impl AsRef<str>) -> TestRequest {
        self.request(Method::POST, uri)
    }
}

impl HubRequests for Application {
    #[track_caller]
    fn request(&self, method: Method, uri: impl AsRef<str>) -> TestRequest {
        laravel::testing::MakesHttpRequests::request(self, method, uri).with_ip(SERVING_IP)
    }
}

/// OpenAPI and the router can use different names for the same path parameter.
pub fn path_shape(path: &str) -> String {
    path.split('/')
        .map(|segment| {
            if segment.starts_with('{') && segment.ends_with('}') {
                "{}"
            } else {
                segment
            }
        })
        .collect::<Vec<_>>()
        .join("/")
}

pub async fn seed_serving() -> laravel::Result<()> {
    // Fixture data has no corresponding live record event.
    db::sql(
        "INSERT INTO nodes (id, name, host, wireguard_ip, agent, created_at)
             VALUES (?4, ?1, ?2, ?2, 0, ?3) ON CONFLICT (name) DO NOTHING",
    )?
    .bind(SERVING_NODE)
    .bind(SERVING_IP.to_string())
    .bind(db::ts(Utc::now()))
    .bind(crate::node_id::NodeId::new().to_string())
    .update()
    .await?;
    Ok(())
}

pub async fn record_serving() {
    seed_serving().await.expect("seed the serving node");
}

/// Leaves the database as the release before nodes had identities left it, with every row: the next
/// [`crate::app::migrate`] upgrades it. An earlier migration that a test runs again reads node names, as it did then.
pub async fn before_node_ids() {
    let connection = laravel::db::default_connection().expect("the test database");
    connection
        .schema()
        .without_foreign_key_constraints(async |tx| {
            crate::db::node_wire::undo(tx).await?;
            crate::db::node_ids::upgrade::undo(tx).await?;
            tx.query("DELETE FROM migrations WHERE migration IN (?1, ?2)")
                .bind(crate::db::node_ids::upgrade::MIGRATION)
                .bind(crate::db::node_wire::MIGRATION)
                .statement()
                .await
                .map(drop)
        })
        .await
        .expect("undo the node identities");
}

/// Records the node `name` unless there is one: an Operation is only recorded for a node the Hub knows.
pub async fn ensure_node(name: &str) {
    db::insert_node(name, "10.0.0.1", &[], Utc::now())
        .await
        .expect("record the node");
}

/// Who the node called `name` is on NATS, or on the message bus: its identity, unless it is one from before.
pub async fn wire(name: &str) -> String {
    let token = crate::node_wire::token(name).await;
    token.expect("a recorded node")
}

/// The lock of the node called `name`.
pub async fn node_lock(name: &str) -> crate::locks::Key {
    let node = db::node_ids::require(name).await.expect("a recorded node");
    crate::locks::Key::node(node)
}

/// Seeds a private DNS answer already stored by an earlier Hub.
pub async fn seed_private_dns_record(kind: &str, name: &str, address: &str, requester: &str) {
    db::sql(
        "INSERT INTO private_dns_records (kind, name, address, requester) VALUES (?1, ?2, ?3, COALESCE((SELECT id FROM nodes WHERE name = ?4), ?4))",
    )
    .expect("prepare a private DNS fixture")
    .bind(kind)
    .bind(name)
    .bind(address)
    .bind(requester)
    .statement()
    .await
    .expect("seed a private DNS record");
}

/// A well-formed host key pin.
pub const FP: &str = "SHA256:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";

/// The Hub's state with the laravel application that serves it.
#[derive(Clone)]
pub struct TestState {
    pub app: Application,
    state: Inject<AppState>,
}

impl Deref for TestState {
    type Target = AppState;

    fn deref(&self) -> &AppState {
        &self.state
    }
}

/// The test's application and the state it serves with.
pub async fn state(app: &Application) -> TestState {
    TestState {
        app: app.clone(),
        state: app.resolve::<AppState>().await,
    }
}

/// Asserts that no stored Operation (its input, result or error) holds any of `secrets`.
pub async fn assert_operations_hold_none_of(secrets: &[&str]) {
    let rows = db::sql("SELECT params, coalesce(result, ''), coalesce(error, '') FROM operations")
        .expect("prepare the operation records query")
        .select()
        .await
        .expect("read operation records");
    assert!(!rows.is_empty(), "no Operation was recorded");
    for row in rows {
        for column in 0..3 {
            let text: String = row.try_get(column).expect("read the operation text column");
            for secret in secrets {
                assert!(
                    !text.contains(secret),
                    "an Operation holds a secret: {text}"
                );
            }
        }
    }
}

pub async fn call(
    state: &TestState,
    method: Method,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut req = state.app.request(method, uri);
    if let Some(body) = body {
        req = req.json(body);
    }
    let res = req.await;
    (
        res.status(),
        serde_json::from_str(&res.text()).unwrap_or(Value::Null),
    )
}

/// Sends `body` as it is, with `Content-Type: application/json`.
pub async fn call_raw(
    state: &TestState,
    method: Method,
    uri: &str,
    body: &'static str,
) -> (StatusCode, Value) {
    let res = state
        .app
        .request(method, uri)
        .header("content-type", "application/json")
        .body(body)
        .await;
    (
        res.status(),
        serde_json::from_str(&res.text()).unwrap_or(Value::Null),
    )
}

/// How many Operations the Hub recorded.
pub async fn operation_count() -> i64 {
    db::sql("SELECT COUNT(*) FROM operations")
        .expect("prepare the operation count query")
        .scalar()
        .await
        .expect("read the operation count")
        .expect("count returns one row")
}

/// Polls operation:show until the Operation settles.
pub async fn finished(state: &TestState, id: &str) -> Value {
    for _ in 0..100 {
        let (_, body) = call(
            state,
            Method::GET,
            &format!("/api/v1/operations/{id}"),
            None,
        )
        .await;
        if body["data"]["status"] != "running" && body["data"]["status"] != "queued" {
            return body["data"].clone();
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("operation {id} did not settle");
}
/// Records Project `slug` of `kind` with an Instance on `node` in `status`, as a finished create leaves it, with the
/// container address 10.253.0.20. Answers its id.
pub async fn instance_on(node: &str, slug: &str, kind: &str, status: &str) -> i64 {
    let f = crate::db::projects::ProjectFields {
        name: slug.into(),
        slug: slug.into(),
        code: slug.to_uppercase()[..3].into(),
        kind: kind.into(),
        repository_url: Some(format!("https://github.com/a/{slug}")),
        repository_identity: Some(format!("github.com/a/{slug}")),
        source_access: "github_app".into(),
        default_branch: Some("main".into()),
        root: Some("public".into()),
        node: None,
        instructions: None,
        mail: orbit_proto::DevelopmentMail::default(),
        php_version: Some("8.5".into()),
        bun_version: None,
    };
    let p = crate::db::projects::insert_project(&f, Utc::now())
        .await
        .expect("insert the fixture project");
    let i = idb::insert(
        &idb::NewInstance {
            project_id: p.id,
            node: node.into(),
            worker_node: None,
            name: "default".into(),
            branch: Some("main".into()),
            root: None,
            domain: None,
            source_instance_id: None,
            environment: serde_json::Map::from_iter([("APP_KEY".into(), json!("k"))]),
        },
        Utc::now(),
    )
    .await
    .expect("insert the fixture instance");
    idb::set_container(
        i.id,
        "instance-1",
        "10.253.0.20",
        "main",
        "abc1234",
        Utc::now(),
    )
    .await
    .expect("set the fixture container");
    idb::set_status(i.id, status, Utc::now())
        .await
        .expect("set the fixture instance status");
    i.id
}

/// Waits for the Operation's job to end (it fails: no node answers).
pub async fn settle(s: &TestState, op: &Value) {
    let id = op["id"].as_str().expect("the operation carries its ID");
    for _ in 0..100 {
        let (_, body) = call(s, Method::GET, &format!("/api/v1/operations/{id}"), None).await;
        if body["data"]["poll_after_seconds"].is_null() {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("operation {id} did not end");
}
/// Each secret shape a failed step's output can carry, with the secret it holds.
pub const SECRET_SHAPES: [(&str, &str); 6] = [
    ("+ TOKEN=s3cr3t-step-value", "s3cr3t-step-value"),
    (
        "> Authorization: token s3cr3t-header-value",
        "s3cr3t-header-value",
    ),
    ("curl: Bearer s3cr3tbearervalue01", "s3cr3tbearervalue01"),
    (
        "remote: ghp_0123456789abcdefghijABCDEFGHIJ",
        "ghp_0123456789abcdefghijABCDEFGHIJ",
    ),
    (
        "remote: ghs_0123456789abcdefghijABCDEFGHIJ",
        "ghs_0123456789abcdefghijABCDEFGHIJ",
    ),
    (
        "fatal: unable to access 'https://x-access-token:s3cr3t-url-value@github.com/o/r.git/'",
        "s3cr3t-url-value",
    ),
];

pub fn testing() -> Application {
    with_routes(builder(|_| {}), |_| {}).create()
}

pub fn testing_with(change: fn(&mut AppState)) -> Application {
    with_routes(builder(change), |_| {}).create()
}

fn test_app(database: ConnectionConfig) -> ApplicationBuilder {
    let env = Env::from_iter([
        ("APP_ENV", "testing".to_owned()),
        ("APP_KEY", Encrypter::generate_key(Cipher::Aes256Cbc)),
    ]);
    crate::app::configure("127.0.0.1:8080", env, database)
}

fn private_dir() -> tempfile::Builder<'static, 'static> {
    use std::os::unix::fs::PermissionsExt as _;

    let mut builder = tempfile::Builder::new();
    builder.permissions(std::fs::Permissions::from_mode(0o700));
    builder
}

fn migrated_database() -> Vec<u8> {
    let dir = private_dir().tempdir().expect("create template directory");
    let path = dir.path().join("template.db");
    let app = test_app(ConnectionConfig::new("sqlite::memory:").max_connections(1)).create();
    laravel::testing::__run(app.scope(async || {
        laravel::db::migrate().await.expect("run Hub migrations");
        db::sql("VACUUM INTO ?1")
            .expect("open Hub database")
            .bind(path.to_str().expect("UTF-8 template path"))
            .statement()
            .await
            .expect("snapshot Hub database");
    }));
    std::fs::read(path).expect("read Hub template")
}

pub fn builder(
    change: impl Fn(&mut AppState) + Clone + Send + Sync + 'static,
) -> ApplicationBuilder {
    // A router can retain the application beyond the test. The test thread owns the final cleanup.
    thread_local! {
        static ROOT: tempfile::TempDir = private_dir().tempdir().expect("create test root");
    }
    static TEMPLATE: std::sync::OnceLock<Vec<u8>> = std::sync::OnceLock::new();
    let template = TEMPLATE.get_or_init(|| {
        // The builder may already be inside Tokio. Run migrations on a separate runtime.
        std::thread::spawn(migrated_database)
            .join()
            .expect("build Hub template")
    });
    let dir = ROOT.with(|root| {
        private_dir()
            .tempdir_in(root)
            .expect("create test directory")
    });
    let path = dir.path().join("hub.db");
    std::fs::write(&path, template).expect("copy Hub template");
    test_app(crate::app::sqlite(
        path.to_str().expect("UTF-8 test database path"),
    ))
    .with_services(move |services| {
        services.instance(dir);
        let change = change.clone();
        services.singleton(move |_| {
            let change = change.clone();
            async move {
                seed_serving().await?;
                let mut state = AppState::offline().await;
                change(&mut state);
                Ok(state)
            }
        });
    })
}

pub fn with_routes(
    builder: ApplicationBuilder,
    register: fn(&mut crate::api::Api<'_>),
) -> ApplicationBuilder {
    builder.with_routing(move |routing, _| {
        routing.routes(move |route: &mut Router| {
            let mut operations = Vec::new();
            route
                .prefix("/api/v1")
                .middleware(crate::api::identify_caller)
                .group(|route| {
                    let mut api = crate::api::Api::new(route, &mut operations, "/api/v1");
                    register(&mut api);
                    crate::api::operations::routes(&mut api);
                });
        });
    })
}

/// Runs an agent-backed Hub against a persistent SQLite database for restart tests.
pub fn file_builder(
    path: &std::path::Path,
    key: &str,
    agent: std::sync::Arc<crate::bus::fake::Agent>,
) -> ApplicationBuilder {
    use std::sync::Arc;
    let env = Env::from_iter([("APP_ENV", "testing"), ("APP_KEY", key)]);
    let path = path.to_path_buf();
    crate::app::configure(
        "127.0.0.1:8080",
        env,
        crate::app::sqlite(path.to_str().expect("a UTF-8 test database path")),
    )
    .with_services(move |services| {
        services.singleton(move |_| {
            let agent = Arc::clone(&agent);
            let path = path.clone();
            async move {
                seed_serving().await?;
                let mut state = AppState::offline().await;
                state.bus = Arc::new(
                    crate::bus::Bus::new(state.nats.clone(), &state.subject_prefix)
                        .with_agent(agent),
                );
                state.presence = crate::presence::Presence::bucket_for(&path);
                Ok(state)
            }
        });
    })
}

/// Saves `pipelines` unchecked, as a release that knew other names for the built-in targets left them, and upgrades the
/// database to the present names.
pub async fn upgrade_mac_app_names(pipelines: &[crate::release_pipelines::ReleasePipeline]) {
    for pipeline in pipelines {
        crate::db::sql(
            "INSERT OR REPLACE INTO release_pipelines (id, kind, enabled, repository, config_json, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        )
        .expect("prepare pipeline")
        .bind(pipeline.id.as_str())
        .bind(pipeline.kind.as_str())
        .bind(i64::from(pipeline.enabled))
        .bind(&pipeline.source.repository)
        .bind(serde_json::to_string(pipeline).expect("encode pipeline"))
        .bind(crate::db::ts(chrono::Utc::now()))
        .statement()
        .await
        .expect("save pipeline");
    }
    before_node_ids().await;
    crate::db::sql("DELETE FROM migrations WHERE migration = '2026_12_28_110000_mac_app_names'")
        .expect("prepare migration record")
        .statement()
        .await
        .expect("forget migration");
    crate::app::migrate().await.expect("migrate");
}

/// Imports `pipelines` as a start of the Hub does from the file an operator manages.
pub async fn import_managed_pipelines(pipelines: &[crate::release_pipelines::ReleasePipeline]) {
    use crate::release_pipelines::{
        RELEASE_PIPELINES_SCHEMA_VERSION, ReleasePipelinesFile, RolloutConfig,
        import_file_from_path,
    };
    let file = ReleasePipelinesFile {
        schema: RELEASE_PIPELINES_SCHEMA_VERSION,
        rollout: RolloutConfig::default(),
        pipelines: pipelines.to_vec(),
    };
    let path = std::env::temp_dir().join(format!("pipelines-{}.toml", uuid::Uuid::new_v4()));
    std::fs::write(&path, toml::to_string(&file).expect("encode file")).expect("write file");
    let imported = import_file_from_path(&path).await;
    let _ = std::fs::remove_file(&path);
    imported.expect("import file");
}

/// How often the event counters counted an Operation of `kind` on `node`, as `operations.node` holds it, per status
/// (succeeded, failed, cancelled), and how many durations of the kind they observed.
pub async fn counted_operations(kind: &str, node: &str) -> ([u64; 3], u64) {
    let all = crate::db::counters::read().await.expect("read counters");
    let of = |status: &str| {
        let labels = [kind, node, status];
        let mut found = all.operations.iter().filter(|one| one.labels == labels);
        found.next().map_or(0, |one| one.value)
    };
    let observed = all
        .durations
        .iter()
        .find(|one| one.labels[0] == kind)
        .map_or(0, |one| *one.cumulative.last().expect("a last bucket"));
    (["succeeded", "failed", "cancelled"].map(of), observed)
}
