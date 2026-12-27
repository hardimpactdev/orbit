//! What the Hub gives each node's model forwarder, and the node's own copy of it:
//! - each node gets its own `CLIProxyAPI` client key, stored encrypted and sealed to that node only;
//! - the Hub changes the router's key list without losing anyone else's change, and never leaves it empty, since an
//!   empty list turns the router's authentication off;
//! - removing a node ends its key only, also when the router is away at that moment, and a new node of the same name
//!   never gets the old key; a renamed node keeps its key;
//! - over a live broker, a node learns of an issue, a rotation and a revocation at once, and keeps what it has while the
//!   Hub is away.
//!
//! The live test needs a `nats-server`: run it with `ORBIT_TEST_NATS_SERVER` set and `--ignored`.

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    Json, Router,
    extract::State,
    http::{HeaderMap, Method, StatusCode},
    response::IntoResponse,
    routing::get,
};
use chrono::Utc;
use laravel::{Application, crypt::Encrypted, model::FillValue};
use nkeys::KeyPair;
use orbit_ai_forwarder::{
    Access, Admission, BridgeState, CredentialClient, CredentialDecision, Forwarder,
    InstanceCredential, connection_options, follow,
};
use orbit_extension::Host;
use orbit_hub_core::testing::AiRouterFixture;
use orbit_proto::seal::SealKey;
use serde_json::json;
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::{TcpListener, TcpStream},
    sync::oneshot,
};

use crate::{
    api::tests::{call, state},
    db,
    nats_auth::tests::Live,
};

const MANAGEMENT: &str = "fixture-management-key";
const OPERATOR: &str = "operator-client-key";
const LIMIT: Duration = Duration::from_secs(8);

/// The parts of `CLIProxyAPI` the nodes' keys depend on: a key list replaced as a whole under `If-Match`, and models for
/// whoever holds a listed key.
#[derive(Default)]
struct Cliproxy {
    keys: Mutex<Option<Vec<String>>>,
    version: Mutex<u64>,
    /// A key another writer adds right before the next conditional write.
    meanwhile: Mutex<Option<String>>,
    /// How many requests it turned away since it went away. None while it answers.
    away: Mutex<Option<usize>>,
    /// A key another writer adds right after a read that found no list.
    appears: Mutex<Option<String>>,
    /// Holds the next write: tells the test that it arrived, then waits for the test to let it go on.
    gate: Mutex<Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>>,
}

type Shared = State<Arc<Cliproxy>>;

impl Cliproxy {
    async fn start(keys: Option<&[&str]>) -> (Arc<Self>, String) {
        let router = Arc::new(Self {
            keys: Mutex::new(keys.map(|keys| keys.iter().map(|key| (*key).to_owned()).collect())),
            ..Self::default()
        });
        let app = Router::new()
            .route(
                "/v8/management/config/access/api-keys",
                get(Self::list).put(Self::replace),
            )
            .route("/v8/management/config", get(Self::config))
            .route("/v1/models", get(Self::models))
            .with_state(Arc::clone(&router));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (router, url)
    }

    fn etag(&self) -> [(&'static str, String); 1] {
        [("etag", format!("\"{}\"", self.version.lock().unwrap()))]
    }

    fn refused(&self, headers: &HeaderMap) -> Option<StatusCode> {
        assert_eq!(headers["authorization"], format!("Bearer {MANAGEMENT}"));
        let mut away = self.away.lock().unwrap();
        *away.as_mut()? += 1;
        Some(StatusCode::SERVICE_UNAVAILABLE)
    }

    fn leaves(&self) {
        *self.away.lock().unwrap() = Some(0);
    }

    /// Answers again, once the Hub's own attempt in the background failed. Only a later one can succeed.
    async fn returns(&self) {
        until("the Hub tries while the router is away", || {
            self.away.lock().unwrap().is_some_and(|tries| tries > 0)
        })
        .await;
        *self.away.lock().unwrap() = None;
    }

    async fn list(State(router): Shared, headers: HeaderMap) -> axum::response::Response {
        if let Some(refused) = router.refused(&headers) {
            return refused.into_response();
        }
        let mut keys = router.keys.lock().unwrap();
        if let Some(keys) = &*keys {
            return (router.etag(), Json(keys)).into_response();
        }
        if let Some(other) = router.appears.lock().unwrap().take() {
            *keys = Some(vec![other]);
            *router.version.lock().unwrap() += 1;
        }
        (StatusCode::NOT_FOUND, Json(json!({"error": "not_found"}))).into_response()
    }

    async fn config(State(router): Shared, headers: HeaderMap) -> axum::response::Response {
        assert!(router.refused(&headers).is_none());
        let mut config = json!({"config-version": 8, "api-keys": {"codex": []}});
        if let Some(keys) = &*router.keys.lock().unwrap() {
            config["access"] = json!({"api-keys": keys});
        }
        (router.etag(), Json(config)).into_response()
    }

    async fn replace(
        State(router): Shared,
        headers: HeaderMap,
        Json(keys): Json<Vec<String>>,
    ) -> axum::response::Response {
        if let Some(refused) = router.refused(&headers) {
            return refused.into_response();
        }
        let gate = router.gate.lock().unwrap().take();
        if let Some((arrived, go_on)) = gate {
            arrived.send(()).unwrap();
            go_on.await.unwrap();
        }
        assert!(
            !keys.is_empty(),
            "an empty list turns the router's authentication off"
        );
        if let Some(other) = router.meanwhile.lock().unwrap().take() {
            router
                .keys
                .lock()
                .unwrap()
                .get_or_insert_default()
                .push(other);
            *router.version.lock().unwrap() += 1;
        }
        if headers["if-match"] != router.etag()[0].1.as_str() {
            return StatusCode::PRECONDITION_FAILED.into_response();
        }
        *router.keys.lock().unwrap() = Some(keys);
        *router.version.lock().unwrap() += 1;
        (router.etag(), Json(json!({"status": "ok"}))).into_response()
    }

    async fn models(State(router): Shared, headers: HeaderMap) -> axum::response::Response {
        let listed = router.keys().iter().any(|key| {
            headers
                .get("authorization")
                .is_some_and(|sent| *sent == format!("Bearer {key}"))
        });
        if listed {
            Json(json!({"data": [{"id": "any-model"}]})).into_response()
        } else {
            StatusCode::UNAUTHORIZED.into_response()
        }
    }

    fn keys(&self) -> Vec<String> {
        self.keys.lock().unwrap().clone().unwrap_or_default()
    }

    fn holds(&self, key: &str) -> bool {
        self.keys().iter().any(|held| held == key)
    }
}

/// A Linux `app-dev` node that reported its seal key.
async fn node(name: &str, address: &str) -> SealKey {
    let now = Utc::now();
    db::insert_node(name, address, &["app-dev".into()], now)
        .await
        .unwrap();
    db::set_role(name, "app-dev", "active", now).await.unwrap();
    let seal = SealKey::generate();
    db::record_seal_key(name, &seal.public()).await.unwrap();
    seal
}

/// Sets the AI Router up at `url`, as `ai-router:setup` records it.
async fn setup(url: &str) {
    let saved = FillValue::<Encrypted<String>>::fill(MANAGEMENT.to_owned())
        .await
        .unwrap();
    db::sql(
        "INSERT INTO ai_router_setups (id, router_url, management_key, created_at, updated_at)
         VALUES (1, ?1, ?2, '', '')",
    )
    .unwrap()
    .bind(format!("{url}/v8/management"))
    .bind(saved)
    .statement()
    .await
    .unwrap();
}

struct Hub {
    host: laravel::container::Inject<dyn Host>,
    fixture: laravel::container::Inject<AiRouterFixture>,
}

impl Hub {
    async fn of(app: &Application) -> Self {
        Self {
            host: app.resolve::<dyn Host>().await,
            fixture: app.resolve::<AiRouterFixture>().await,
        }
    }

    async fn ensure(&self, node: &str) {
        (self.fixture.ensure_key)(&*self.host, node).await.unwrap();
    }

    /// The router URL and key `node` gets with its snapshot, opened with `seal`.
    async fn router(&self, node: &str, seal: &SealKey) -> Option<(String, String)> {
        let state = (self.fixture.state)(&*self.host, node).await.unwrap();
        let router = state.router?;
        let key = seal.open_sealed(&router.sealed_key).ok()?;
        assert!(!format!("{:?}", router).contains(std::str::from_utf8(&key).unwrap()));
        Some((router.url, String::from_utf8(key).unwrap()))
    }

    async fn key(&self, node: &str, seal: &SealKey) -> String {
        self.router(node, seal).await.expect("a router key").1
    }
}

/// How many node keys the Hub still accounts for, those of nodes that left included.
async fn node_keys() -> i64 {
    db::sql("SELECT count(*) FROM ai_router_node_keys")
        .unwrap()
        .scalar()
        .await
        .unwrap()
        .unwrap()
}

/// Runs the extension's periodic key check as the Hub schedules it.
async fn tick() {
    for extension in crate::extensions::registry().iter() {
        if extension.slug() == "ai-router" {
            for work in extension.scheduled_work() {
                crate::extensions::schedule::tick("ai-router", work)
                    .await
                    .unwrap();
            }
        }
    }
}

/// Waits for a background change of the router's list.
async fn until(what: &str, done: impl Fn() -> bool) {
    tokio::time::timeout(LIMIT, async {
        while !done() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{what}"));
}

async fn remove(app: &Application, name: &str) {
    let s = state(app).await;
    let (status, body) = call(
        &s,
        Method::DELETE,
        &format!("/api/v1/nodes/{name}"),
        Some(json!({"offline": true, "force": true})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let id = body["data"]["id"].as_str().unwrap().parse().unwrap();
    let host = app.resolve::<dyn Host>().await;
    let done = host.wait_operation(id, LIMIT).await.unwrap();
    assert_eq!(
        done.status,
        orbit_extension::OperationStatus::Succeeded,
        "{done:?}"
    );
    assert!(db::get_node(name).await.unwrap().is_none());
}

#[laravel::test(app = crate::app::testing)]
async fn each_node_has_its_own_encrypted_key_and_a_removal_ends_only_that_one(app: Application) {
    let (router, url) = Cliproxy::start(Some(&[OPERATOR])).await;
    setup(&url).await;
    db::extensions::set("ai-router", true).await.unwrap();
    let (first, second) = (
        node("first", "10.44.0.41").await,
        node("second", "10.44.0.42").await,
    );
    let hub = Hub::of(&app).await;
    // Before the router has the key, the node hears that one is on its way.
    let waiting = (hub.fixture.state)(&*hub.host, "first").await.unwrap();
    assert!(waiting.models && waiting.router_pending && waiting.router.is_none());

    hub.ensure("first").await;
    // Another writer changes the list between the Hub's read and its write.
    *router.meanwhile.lock().unwrap() = Some("added-meanwhile".into());
    hub.ensure("second").await;
    let (first_url, first_key) = hub.router("first", &first).await.unwrap();
    let second_key = hub.key("second", &second).await;
    assert_eq!(first_url, url, "the node gets the router's own origin");
    assert_ne!(first_key, second_key);
    assert_eq!(
        router.keys(),
        [OPERATOR, &first_key, "added-meanwhile", &second_key]
    );
    // The key is sealed to its node, and stays the same on every sync.
    assert_eq!(hub.router("first", &second).await, None);
    hub.ensure("first").await;
    assert_eq!(hub.key("first", &first).await, first_key);

    // No column holds a key in the clear, and no answer of the API carries one.
    let stored: String = db::sql("SELECT group_concat(router_key) FROM ai_router_node_keys")
        .unwrap()
        .scalar()
        .await
        .unwrap()
        .unwrap();
    let s = state(&app).await;
    let mut public = stored;
    for path in ["/api/v1/nodes/first", "/api/v1/nodes"] {
        let (status, body) = call(&s, Method::GET, path, None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        public.push_str(&body.to_string());
    }
    for key in [&first_key, &second_key] {
        assert!(!public.contains(key.as_str()));
    }

    // A renamed node is the same node.
    db::transaction(async |_| db::node_settings::rename("second", "renamed").await)
        .await
        .unwrap();
    tick().await;
    assert_eq!(hub.key("renamed", &second).await, second_key);

    remove(&app, "first").await;
    until("the removed node's key is deleted", || {
        !router.holds(&first_key)
    })
    .await;
    assert_eq!(router.keys(), [OPERATOR, "added-meanwhile", &second_key]);
    assert_eq!(hub.key("renamed", &second).await, second_key);
}

#[laravel::test(app = crate::app::testing)]
async fn a_node_leaves_while_the_router_is_away_and_its_key_is_deleted_later(app: Application) {
    let (router, url) = Cliproxy::start(Some(&[OPERATOR])).await;
    setup(&url).await;
    db::extensions::set("ai-router", true).await.unwrap();
    let hub = Hub::of(&app).await;
    let old_seal = node("beast", "10.44.0.41").await;
    hub.ensure("beast").await;
    let old = hub.key("beast", &old_seal).await;

    router.leaves();
    remove(&app, "beast").await;
    assert!(router.holds(&old));
    // Another machine takes the name. It waits for its own key and never gets the old one.
    let seal = node("beast", "10.44.0.42").await;
    assert_eq!(hub.router("beast", &seal).await, None);
    let refused = (hub.fixture.ensure_key)(&*hub.host, "beast").await;
    let refused = refused.unwrap_err();
    assert_eq!(refused.code, "ai_router.node_keys_unavailable");
    assert!(!refused.message.contains(&old));
    assert_eq!(hub.router("beast", &seal).await, None);

    router.returns().await;
    tick().await;
    let new = hub.key("beast", &seal).await;
    assert_ne!(new, old);
    assert_eq!(router.keys(), [OPERATOR, &new]);

    // Someone deletes the key at the router. The next check puts it back.
    *router.keys.lock().unwrap() = Some(vec![OPERATOR.into()]);
    tick().await;
    assert!(router.holds(&new));

    // The node gives up `app-dev`: it runs no Instance and holds no key.
    db::delete_role("beast", "app-dev").await.unwrap();
    tick().await;
    assert_eq!(router.keys(), [OPERATOR]);
    assert_eq!(hub.router("beast", &seal).await, None);
}

/// `CLIProxyAPI` lets every client in while its key list is empty.
#[laravel::test(app = crate::app::testing)]
async fn the_last_nodes_removal_never_leaves_the_router_open(app: Application) {
    let (router, url) = Cliproxy::start(None).await;
    setup(&url).await;
    db::extensions::set("ai-router", true).await.unwrap();
    let hub = Hub::of(&app).await;
    let seal = node("only", "10.44.0.41").await;
    hub.ensure("only").await;
    let key = hub.key("only", &seal).await;
    assert_eq!(router.keys(), [key.as_str()]);
    remove(&app, "only").await;
    until("the removed node's key is deleted", || !router.holds(&key)).await;
    let left = router.keys();
    assert_eq!(left.len(), 1);
    assert!(left[0].starts_with("orbit-closed-"), "{left:?}");
}

/// The router already lost its list when the node left. The key is only settled once the router asks for keys again.
#[laravel::test(app = crate::app::testing)]
async fn a_list_that_is_already_empty_is_closed_before_a_retirement_ends(app: Application) {
    let (router, url) = Cliproxy::start(Some(&[])).await;
    setup(&url).await;
    db::extensions::set("ai-router", true).await.unwrap();
    let hub = Hub::of(&app).await;
    // An empty list, one with a blank key only, which the router ignores, and none at all.
    for (name, left) in [
        ("empty", Some(vec![])),
        ("blank", Some(vec![" ".to_owned()])),
        ("absent", None),
    ] {
        node(name, "10.44.0.41").await;
        hub.ensure(name).await;
        router.keys.lock().unwrap().clone_from(&left);
        router.leaves();
        remove(&app, name).await;
        assert_eq!(node_keys().await, 1, "{name}");
        router.returns().await;
        tick().await;
        assert!(
            router
                .keys()
                .iter()
                .any(|key| key.starts_with("orbit-closed-")),
            "{name}: {:?}",
            router.keys()
        );
        assert_eq!(node_keys().await, 0, "{name}");
    }
}

/// The version the Hub writes against must be the one its list came from.
#[laravel::test(app = crate::app::testing)]
async fn a_list_that_appears_while_the_hub_reads_keeps_its_keys(app: Application) {
    let (router, url) = Cliproxy::start(None).await;
    *router.appears.lock().unwrap() = Some("someone-elses".into());
    setup(&url).await;
    db::extensions::set("ai-router", true).await.unwrap();
    let hub = Hub::of(&app).await;
    let seal = node("first", "10.44.0.41").await;
    hub.ensure("first").await;
    let key = hub.key("first", &seal).await;
    assert_eq!(router.keys(), ["someone-elses", &key]);
}

/// Only the cleanup goes on while the switch is off: nothing is given to a node then.
#[laravel::test(app = crate::app::testing)]
async fn a_removed_nodes_key_ends_while_the_extension_is_off(app: Application) {
    let (router, url) = Cliproxy::start(Some(&[OPERATOR])).await;
    setup(&url).await;
    db::extensions::set("ai-router", true).await.unwrap();
    let hub = Hub::of(&app).await;
    let (gone, stays) = (
        node("gone", "10.44.0.41").await,
        node("stays", "10.44.0.42").await,
    );
    hub.ensure("gone").await;
    hub.ensure("stays").await;
    let gone = hub.key("gone", &gone).await;
    let kept = hub.key("stays", &stays).await;

    db::extensions::set("ai-router", false).await.unwrap();
    router.leaves();
    remove(&app, "gone").await;
    // The operator took the other node's key away meanwhile.
    *router.keys.lock().unwrap() = Some(vec![OPERATOR.into(), gone.clone()]);
    node("new", "10.44.0.43").await;
    router.returns().await;
    tick().await;
    assert_eq!(router.keys(), [OPERATOR], "the switch is off");
    hub.ensure("new").await;
    tick().await;
    assert_eq!(router.keys(), [OPERATOR], "the switch is off");

    db::extensions::set("ai-router", true).await.unwrap();
    tick().await;
    assert!(router.holds(&kept) && !router.holds(&gone));
    assert_eq!(router.keys().len(), 3);
}

/// A Mac whose only clone is being destroyed, or failed to, runs no Instance. The Hub still lists that clone, so the node
/// keeps it out, also once the next clone brings the Mac's credentials back.
#[laravel::test(app = crate::app::testing)]
async fn a_mac_keeps_its_only_clone_evicted_until_the_hub_no_longer_records_it(app: Application) {
    let (_router, url) = Cliproxy::start(Some(&[OPERATOR])).await;
    setup(&url).await;
    db::extensions::set("ai-router", true).await.unwrap();
    let hub = Hub::of(&app).await;
    node("mac", "10.44.0.41").await;
    db::delete_role("mac", "app-dev").await.unwrap();
    db::node_settings::set_platform("mac", "macos")
        .await
        .unwrap();
    let clone = async |name: &str| {
        let id = orbit_hub_test_support::instance_on("mac", name, "laravel-app", "active").await;
        db::instances::set_vm_template(id, "mac-base")
            .await
            .unwrap();
        let request = json!({"instance_id": id}).to_string();
        let decision = (hub.fixture.credential)(&*hub.host, "mac", request.as_bytes()).await;
        let CredentialDecision::Issued { credential, .. } = decision else {
            panic!("{decision:?}");
        };
        (id, credential)
    };
    let access = Access::default();
    let snapshot = async || {
        let state = (hub.fixture.state)(&*hub.host, "mac").await.unwrap();
        access.replace(state.clone(), &|_| None);
        state
    };
    let (only, key) = clone("only").await;
    snapshot().await;
    assert_eq!(access.admit(&key), Admission::Admitted(only));

    access.evict(only);
    for status in ["destroying", "failed"] {
        db::instances::set_status(only, status, Utc::now())
            .await
            .unwrap();
        let state = snapshot().await;
        assert_eq!(state.instances, [only].into(), "{status}");
        assert!(state.credentials.is_empty() && !state.router_pending);
        assert_eq!(access.admit(&key), Admission::Refused, "{status}");
    }
    let (next, next_key) = clone("next").await;
    let state = snapshot().await;
    assert!(state.credentials.contains_key(&only), "the destroy failed");
    assert_eq!(access.admit(&key), Admission::Refused);
    assert_eq!(access.admit(&next_key), Admission::Admitted(next));

    db::instances::delete(only).await.unwrap();
    assert_eq!(snapshot().await.instances, [next].into());
}

/// A live broker, a Hub on it, and node `first` that follows the Hub with its own access state.
struct Following {
    live: Live,
    app: Application,
    nats_key: KeyPair,
    client: async_nats::Client,
    connection: orbit_ai_forwarder::Connection,
    access: Arc<Access>,
}

const PREFIX: &str = "alt";

impl Following {
    async fn start() -> Self {
        let nats_key = KeyPair::new_user();
        let live = Live::start(&[("first", &nats_key)]).await;
        let nats = live.gateway.clone();
        let app = crate::app::testing_builder(move |state| {
            state.nats = nats.clone();
            state.subject_prefix = PREFIX.into();
        })
        .create();
        let (options, connection) = connection_options(
            nats_key.seed().unwrap(),
            orbit_proto::subject::inbox("first"),
            Arc::default(),
        );
        let client = options.connect(&live.url).await.unwrap();
        Self {
            live,
            app,
            nats_key,
            client,
            connection,
            access: Arc::default(),
        }
    }

    /// Registers the node in the Hub and follows it from now on.
    async fn enroll(&self) {
        node("first", "10.44.0.41").await;
        db::set_nats_key("first", &self.nats_key.public_key())
            .await
            .unwrap();
        // New NATS credentials take the seal key along; the next heartbeat brings the node's own.
        let seal = SealKey::generate();
        db::record_seal_key("first", &seal.public()).await.unwrap();
        let (client, connection, access) = (
            self.client.clone(),
            self.connection.clone(),
            Arc::clone(&self.access),
        );
        tokio::spawn(async move {
            let open = move |sealed: &str| String::from_utf8(seal.open_sealed(sealed).ok()?).ok();
            follow(&client, PREFIX, "first", connection, &access, &open).await
        });
    }

    fn router(&self) -> Option<(String, String)> {
        let router = self.access.upstreams().1?;
        Some((router.url, router.key.expose().to_owned()))
    }
}

/// `ai-router:setup` for `url`, through the API.
async fn post_setup(app: &Application, url: &str) -> (StatusCode, serde_json::Value) {
    call(
        &state(app).await,
        Method::POST,
        "/api/v1/ai-router",
        Some(json!({"cliproxy_url": url, "cliproxy_management_key": MANAGEMENT})),
    )
    .await
}

/// The Hub stops between giving up one router and forgetting its keys, or cannot read what it gives up. Either way no
/// node gets the next router's address with a key of the previous one.
#[tokio::test]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_a_router_change_is_one_step_and_carries_no_key_over() {
    let node = Following::start().await;
    let (router, url) = Cliproxy::start(Some(&[OPERATOR])).await;
    let (next, next_url) = Cliproxy::start(Some(&[OPERATOR])).await;
    node.app
        .scope(async || {
            node.enroll().await;
            setup(&url).await;
            crate::api::extensions::enable("ai-router").await.unwrap();
            until("the first router", || node.router().is_some()).await;
            let first = node.router().unwrap();
            let unchanged = async |why: &str| {
                let hub = Hub::of(&node.app).await;
                let state = (hub.fixture.state)(&*hub.host, "first").await.unwrap();
                assert_eq!(state.router.unwrap().url, url, "{why}");
                assert_eq!(node_keys().await, 1, "{why}");
                assert_eq!(router.keys(), [OPERATOR, &first.1], "{why}");
                assert_eq!(next.keys(), [OPERATOR], "{why}");
            };
            let sql = async |statement: &'static str| {
                db::sql(statement).unwrap().statement().await.unwrap();
            };

            sql("CREATE TRIGGER stopped BEFORE DELETE ON ai_router_node_keys
                 BEGIN SELECT RAISE(ABORT, 'stopped'); END")
            .await;
            let (status, body) = post_setup(&node.app, &next_url).await;
            assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
            unchanged("a change that stopped half way").await;
            sql("DROP TRIGGER stopped").await;

            sql("CREATE TABLE kept AS SELECT management_key FROM ai_router_setups").await;
            sql("UPDATE ai_router_setups SET management_key = 'unreadable'").await;
            let (status, body) = post_setup(&node.app, &next_url).await;
            assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
            assert!(!body.to_string().contains(&first.1));
            unchanged("a setup the Hub cannot read").await;
            sql("UPDATE ai_router_setups SET management_key = (SELECT management_key FROM kept)")
                .await;

            let (status, body) = post_setup(&node.app, &next_url).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            until("the next router", || {
                node.router().is_some_and(|(at, _)| at == next_url)
            })
            .await;
            assert_ne!(node.router().unwrap().1, first.1);
            assert_eq!(router.keys(), [OPERATOR]);
            assert!(!next.holds(&first.1));

            // A setup the Hub cannot read can still be removed, with its keys.
            sql("UPDATE ai_router_setups SET management_key = 'unreadable'").await;
            crate::api::extensions::enable("ai-router").await.ok();
            let (status, body) = call(
                &state(&node.app).await,
                Method::DELETE,
                "/api/v1/ai-router",
                None,
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(node_keys().await, 0);
            // Nor does a node that asked just before leave a key without a router.
            Hub::of(&node.app).await.ensure("first").await;
            assert_eq!(node_keys().await, 0);
        })
        .await;
}

/// A Mac runs Instances from its first task clone on, and its last snapshot is older than that. The router is away when
/// the clone gets its credential.
#[tokio::test]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_the_first_clone_of_a_mac_gets_its_router_after_a_failed_registration() {
    let node = Following::start().await;
    let (router, url) = Cliproxy::start(Some(&[OPERATOR])).await;
    let prefix = PREFIX;
    node.app
        .scope(async || {
            node.enroll().await;
            db::delete_role("first", "app-dev").await.unwrap();
            db::node_settings::set_platform("first", "macos")
                .await
                .unwrap();
            setup(&url).await;
            let mut models = node.access.models();
            crate::api::extensions::enable("ai-router").await.unwrap();
            tokio::time::timeout(LIMIT, models.wait_for(|on| *on == Some(true)))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(node_keys().await, 0, "a Mac without a clone needs no key");

            router.leaves();
            let clone =
                orbit_hub_test_support::instance_on("first", "task", "laravel-app", "active").await;
            db::instances::set_vm_template(clone, "mac-base")
                .await
                .unwrap();
            let mut asked = node
                .live
                .gateway
                .subscribe(orbit_ai_forwarder::access_subject(prefix, "first"))
                .await
                .unwrap();
            node.live.gateway.flush().await.unwrap();
            let credentials = CredentialClient::new(node.client.clone(), prefix, "first");
            assert!(matches!(
                credentials.fetch(clone).await,
                CredentialDecision::Issued { .. }
            ));
            // The node learns that a key is on its way, and the Hub tries to make it.
            tokio::time::timeout(LIMIT, futures::StreamExt::next(&mut asked))
                .await
                .expect("the node asks for a new snapshot")
                .unwrap();
            tokio::time::timeout(LIMIT, async {
                while node_keys().await == 0 {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            assert_eq!(node.router(), None);

            // The periodic check registers the key and sends it, before the node asks again.
            router.returns().await;
            tick().await;
            until("the key reaches the Mac", || node.router().is_some()).await;
            assert!(router.holds(&node.router().unwrap().1));
        })
        .await;
}

/// The extension goes off while the router still answers the write of a new key. The node's last word is the snapshot
/// without models.
#[tokio::test]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_a_key_registered_while_the_extension_goes_off_never_reaches_the_node() {
    use futures::StreamExt as _;
    use orbit_ai_forwarder::access_updates;
    let node = Following::start().await;
    let (router, url) = Cliproxy::start(Some(&[OPERATOR])).await;
    node.app
        .scope(async || {
            node.enroll().await;
            setup(&url).await;
            let mut models = node.access.models();
            router.leaves();
            crate::api::extensions::enable("ai-router").await.unwrap();
            router.returns().await;
            let (arrived, arrives) = oneshot::channel();
            let (go_on, waits) = oneshot::channel();
            *router.gate.lock().unwrap() = Some((arrived, waits));
            let gateway = &node.live.gateway;
            let disabled = async {
                arrives.await.unwrap();
                crate::api::extensions::disable("ai-router").await.unwrap();
                models.wait_for(|on| *on == Some(false)).await.unwrap();
                let updates = gateway.subscribe(access_updates(PREFIX, "*")).await;
                go_on.send(()).unwrap();
                updates.unwrap()
            };
            let ((), mut updates) =
                tokio::time::timeout(LIMIT, async { tokio::join!(tick(), disabled) })
                    .await
                    .unwrap();
            assert_eq!(router.keys().len(), 2, "the router took the key");
            // The broker keeps the order, so anything the check sent arrives before this.
            let last = access_updates(PREFIX, "nobody");
            gateway.publish(last.clone(), "".into()).await.unwrap();
            let update = tokio::time::timeout(LIMIT, updates.next()).await.unwrap();
            assert_eq!(update.unwrap().subject.as_str(), last);
            assert_eq!(node.router(), None);

            crate::api::extensions::enable("ai-router").await.unwrap();
            until("the key reaches the node", || node.router().is_some()).await;
            assert!(router.holds(&node.router().unwrap().1));
        })
        .await;
}

/// A node over the live broker: the real follower and the real forwarder, on the Hub's own answers.
#[tokio::test]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_a_node_follows_its_credentials_and_reaches_the_router_without_the_hub() {
    let node = Following::start().await;
    let access = Arc::clone(&node.access);
    let (router, url) = Cliproxy::start(Some(&[OPERATOR])).await;
    let (next_router, next_url) = Cliproxy::start(Some(&[OPERATOR])).await;
    let held = node
        .app
        .scope(async || {
            // The node is up before the Hub answers: it asks again until it does.
            node.enroll().await;
            let default =
                orbit_hub_test_support::instance_on("first", "shop", "laravel-app", "active").await;
            let task =
                orbit_hub_test_support::instance_on("first", "task", "laravel-app", "active").await;
            // A task Instance is restricted. It has no guard and needs none.
            db::instances::restrict_guest(task).await.unwrap();
            setup(&url).await;
            let hub = Hub::of(&node.app).await;

            let mut models = access.models();
            crate::api::extensions::enable("ai-router").await.unwrap();
            tokio::time::timeout(LIMIT, models.wait_for(|on| *on == Some(true)))
                .await
                .expect("the node's first snapshot")
                .unwrap();
            // The Hub makes the key after it answered, and sends it on.
            until("the node's router key", || access.upstreams().1.is_some()).await;
            let (_, sent) = access.upstreams();
            let sent = sent.unwrap();
            assert_eq!(sent.url, url);
            assert_eq!(router.keys(), [OPERATOR, sent.key.expose()]);

            let credentials = CredentialClient::new(node.client.clone(), PREFIX, "first");
            let fetch = async |id: i64| match credentials.fetch(id).await {
                CredentialDecision::Issued { credential, .. } => credential,
                other => panic!("Instance {id}: {other:?}"),
            };
            let is = async |what: &str, key: &InstanceCredential, expected: Admission| {
                until(what, || access.admit(key) == expected).await;
            };
            let kept = fetch(default).await;
            let first = fetch(task).await;
            is(
                "an issue reaches the node",
                &kept,
                Admission::Admitted(default),
            )
            .await;
            is(
                "an issue reaches the node",
                &first,
                Admission::Admitted(task),
            )
            .await;
            (hub.fixture.reissue)(&*hub.host, task).await.unwrap();
            is("a rotation ends the old one", &first, Admission::Refused).await;
            let second = fetch(task).await;
            is("the new one works", &second, Admission::Admitted(task)).await;
            for extension in crate::extensions::registry().iter() {
                extension.teardown_instance(task).await.unwrap();
            }
            is("a destroy ends it", &second, Admission::Refused).await;
            assert_eq!(credentials.fetch(task).await, CredentialDecision::Revoked);
            assert_eq!(access.admit(&kept), Admission::Admitted(default));

            // The switch reaches the node, and turning it on again brings everything back.
            crate::api::extensions::disable("ai-router").await.unwrap();
            until("models are off", || !access.serves_models()).await;
            assert!(access.upstreams().1.is_none());
            assert_eq!(access.admit(&kept), Admission::Admitted(default));
            crate::api::extensions::enable("ai-router").await.unwrap();
            until("the router is back", || access.upstreams().1.is_some()).await;
            assert_eq!(access.upstreams().1.unwrap(), sent);

            // Another router: the node's key ends at the first one, and the node moves to its new key by itself.
            let (status, body) = post_setup(&node.app, &next_url).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            until("the node uses the next router", || {
                access
                    .upstreams()
                    .1
                    .is_some_and(|router| router.url == next_url)
            })
            .await;
            assert_eq!(router.keys(), [OPERATOR]);
            let moved = access.upstreams().1.unwrap();
            assert_ne!(moved.key, sent.key);
            assert_eq!(next_router.keys(), [OPERATOR, moved.key.expose()]);
            (default, kept)
        })
        .await;

    // The Hub and its broker are gone. The node keeps serving the Instance it has.
    drop(node);
    let (instance, key) = held;
    let state = Arc::clone(&access);
    let forwarder = Forwarder::new(Arc::clone(&access), move || {
        let (origin, router) = state.upstreams();
        let models = state.serves_models();
        Box::pin(std::future::ready(Some(BridgeState {
            models,
            router,
            origin,
            proof: String::new(),
        })))
    })
    .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(forwarder.serve(listener, |_| true));
    let ask = async || {
        let mut guest = TcpStream::connect(address).await.unwrap();
        let request = format!(
            "GET /v1/models HTTP/1.1\r\nHost: bridge\r\nAuthorization: Bearer {}\r\nConnection: close\r\n\r\n",
            key.expose()
        );
        guest.write_all(request.as_bytes()).await.unwrap();
        let mut answer = String::new();
        guest.read_to_string(&mut answer).await.unwrap();
        answer
    };
    let answer = ask().await;
    assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
    assert!(
        answer.contains(r#"{"data":[{"id":"any-model"}]}"#),
        "{answer}"
    );
    // A destroy on the node itself needs no Hub either.
    access.evict(instance);
    assert!(ask().await.starts_with("HTTP/1.1 401"));
}
