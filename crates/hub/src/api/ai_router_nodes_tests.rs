//! What the Hub gives each node for its own access to the AI router, and the node's own copy of it:
//! - each node gets its own `CLIProxyAPI` client key at the router its setup names, stored encrypted and sealed to that
//!   node only;
//! - new NATS credentials bring a node a new key and end the old one;
//! - the Hub changes the router's key list without losing anyone else's change, and never leaves it empty, since an
//!   empty list turns the router's authentication off;
//! - removing a node ends its key only, also when the router is away at that moment, and a new node of the same name
//!   never gets the old key; a renamed node keeps its key;
//! - over a live broker, a node hears of each real change at once, and one that was offline starts from the complete
//!   state.
//!
//! The live tests need a `nats-server`: run them with `ORBIT_TEST_NATS_SERVER` set and `--ignored`.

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
    Access, AccessChange, AccessState, AccessUpdate, CredentialClient, CredentialDecision,
    InstanceCredential, Upstream, access_changed, access_updates, connection_options,
    follow_access,
};
use orbit_extension::Host;
use orbit_hub_core::testing::{CredentialFixture, NodeAccessFixture};
use orbit_proto::seal::SealKey;
use serde_json::json;
use tokio::{net::TcpListener, sync::oneshot};

use crate::{
    api::tests::{call, state},
    db,
    nats_auth::tests::Live,
};

const MANAGEMENT: &str = "fixture-management-key";
const OPERATOR: &str = "operator-client-key";
const LIMIT: Duration = Duration::from_secs(8);

/// The part of `CLIProxyAPI` the nodes' keys depend on: a key list replaced as a whole under `If-Match`.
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
    credentials(name, &KeyPair::new_user()).await
}

/// Gives the node NATS credentials, as `node:credentials` does, and has it report its seal key with them.
async fn credentials(name: &str, nats_key: &KeyPair) -> SealKey {
    db::set_nats_key(name, &nats_key.public_key())
        .await
        .unwrap();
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
        "INSERT INTO ai_router_setups (id, router_url, management_key, client_key, created_at, updated_at)
         VALUES (1, ?1, ?2, ?2, '', '')",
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
    fixture: laravel::container::Inject<NodeAccessFixture>,
}

impl Hub {
    async fn of(app: &Application) -> Self {
        Self {
            host: app.resolve::<dyn Host>().await,
            fixture: app.resolve::<NodeAccessFixture>().await,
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
        assert!(!format!("{router:?}").contains(std::str::from_utf8(&key).unwrap()));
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
    assert!(waiting.router_pending && waiting.router.is_none());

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

/// New NATS credentials are a new identity: whoever holds the old ones may hold the router key they brought too.
#[laravel::test(app = crate::app::testing)]
async fn new_node_credentials_rotate_the_router_key(app: Application) {
    let (router, url) = Cliproxy::start(Some(&[OPERATOR])).await;
    setup(&url).await;
    db::extensions::set("ai-router", true).await.unwrap();
    let hub = Hub::of(&app).await;
    let (old_seal, other_seal) = (
        node("first", "10.44.0.41").await,
        node("other", "10.44.0.42").await,
    );
    hub.ensure("first").await;
    hub.ensure("other").await;
    let old = hub.key("first", &old_seal).await;
    let other = hub.key("other", &other_seal).await;

    // The old key goes to nobody any more, and the node asks for its new one.
    let seal = credentials("first", &KeyPair::new_user()).await;
    let state = (hub.fixture.state)(&*hub.host, "first").await.unwrap();
    assert!(state.router.is_none() && state.router_pending);
    hub.ensure("first").await;
    let new = hub.key("first", &seal).await;
    assert_ne!(new, old);
    assert_eq!(router.keys(), [OPERATOR, &other, &new]);

    // A node that never comes back with its new credentials keeps no key at the router either.
    credentials("other", &KeyPair::new_user()).await;
    tick().await;
    assert_eq!(router.keys(), [OPERATOR, &new]);
}

/// Only nodes that forward models get a key, and a setup without a client key serves no models.
#[laravel::test(app = crate::app::testing)]
async fn a_key_goes_only_to_nodes_that_forward_models_while_the_hub_serves_them(app: Application) {
    let (_router, url) = Cliproxy::start(Some(&[OPERATOR])).await;
    let hub = Hub::of(&app).await;
    node("dev", "10.44.0.41").await;
    node("prod", "10.44.0.42").await;
    db::delete_role("prod", "app-dev").await.unwrap();
    node("mac", "10.44.0.43").await;
    db::delete_role("mac", "app-dev").await.unwrap();
    db::node_settings::set_platform("mac", "macos")
        .await
        .unwrap();
    let pending = async |node: &str| {
        let state = (hub.fixture.state)(&*hub.host, node).await.unwrap();
        assert!(state.router.is_none());
        state.router_pending
    };
    let all = async || {
        [
            pending("dev").await,
            pending("mac").await,
            pending("prod").await,
        ]
    };
    db::extensions::set("ai-router", true).await.unwrap();
    assert_eq!(all().await, [false; 3], "not set up");
    setup(&url).await;
    assert_eq!(all().await, [true, true, false]);
    let sql = async |statement: &'static str| {
        db::sql(statement).unwrap().statement().await.unwrap();
    };
    sql("UPDATE ai_router_setups SET client_key = NULL").await;
    assert_eq!(all().await, [false; 3]);
    sql("UPDATE ai_router_setups SET client_key = management_key").await;
    db::extensions::set("ai-router", false).await.unwrap();
    assert_eq!(all().await, [false; 3]);
}

/// The state lists every Instance the Hub records there. A clone that is being destroyed has no credential in it but is
/// still listed, so the node keeps it out also when the destroy fails.
#[laravel::test(app = crate::app::testing)]
async fn a_nodes_state_follows_its_instances_credentials_and_guard_tags(app: Application) {
    let hub = Hub::of(&app).await;
    let credentials = app.resolve::<CredentialFixture>().await;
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
        db::instances::restrict_guest(id).await.unwrap();
        id
    };
    let state = async || (hub.fixture.state)(&*hub.host, "mac").await.unwrap();
    let (task, legacy) = (clone("task").await, clone("legacy").await);
    let listed = state().await;
    assert_eq!(listed.instances, [task, legacy].into());
    assert_eq!(listed.unissued, [(task, true), (legacy, true)].into());

    let request = json!({"request": "fetch", "instance_id": task}).to_string();
    let decision = (credentials.answer)(&*hub.host, "mac", request.as_bytes()).await;
    let CredentialDecision::Issued { credential, .. } = decision else {
        panic!("{decision:?}");
    };
    let listed = state().await;
    let held = &listed.credentials[&task];
    assert_eq!(
        (held.digest.clone(), held.guarded),
        (credential.digest(), true)
    );
    assert_eq!(listed.unissued, [(legacy, true)].into());
    assert!(
        !serde_json::to_string(&listed)
            .unwrap()
            .contains(credential.expose())
    );

    for status in ["destroying", "failed"] {
        db::instances::set_status(task, status, Utc::now())
            .await
            .unwrap();
        let listed = state().await;
        assert_eq!(listed.instances, [task, legacy].into(), "{status}");
        assert_eq!(listed.credentials.contains_key(&task), status == "failed");
    }
    for extension in crate::extensions::registry().iter() {
        extension.teardown_instance(task).await.unwrap();
        extension.teardown_instance(legacy).await.unwrap();
    }
    let listed = state().await;
    assert!(listed.credentials.is_empty() && listed.unissued.is_empty());
    db::instances::delete(task).await.unwrap();
    assert_eq!(state().await.instances, [legacy].into());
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
        let nats = live.hub.clone();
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
        let seal = credentials("first", &self.nats_key).await;
        self.follow(seal, self.connection.clone());
    }

    fn follow(&self, seal: SealKey, connection: orbit_ai_forwarder::Connection) {
        let (client, access) = (self.client.clone(), Arc::clone(&self.access));
        tokio::spawn(async move {
            let open = move |sealed: &str| String::from_utf8(seal.open_sealed(sealed).ok()?).ok();
            follow_access(&client, PREFIX, "first", connection, &access, &open).await
        });
    }

    /// Where the node sends a model request with `key`.
    fn upstream(&self, key: &InstanceCredential) -> Upstream {
        self.access.upstream(key, |_| false)
    }

    fn admits(&self, key: &InstanceCredential) -> bool {
        matches!(self.upstream(key), Upstream::Direct { .. })
    }

    /// The router URL and key the node uses for an admitted request.
    fn router(&self, key: &InstanceCredential) -> Option<(String, String)> {
        match self.upstream(key) {
            Upstream::Direct { router, .. } => Some((router.url, router.key.expose().to_owned())),
            _ => None,
        }
    }

    fn ready(&self) -> bool {
        *self.access.ready().borrow()
    }

    async fn fetch(&self, id: i64) -> InstanceCredential {
        let client = CredentialClient::new(self.client.clone(), PREFIX, "first");
        match client.fetch(id).await {
            CredentialDecision::Issued { credential, .. } => credential,
            other => panic!("Instance {id}: {other:?}"),
        }
    }
}

/// `ai-router:setup` for `url`, through the API.
async fn post_setup(app: &Application, url: &str) -> (StatusCode, serde_json::Value) {
    call(
        &state(app).await,
        Method::POST,
        "/api/v1/ai-router",
        Some(json!({
            "cliproxy_url": url,
            "cliproxy_management_key": MANAGEMENT,
            "cliproxy_client_key": OPERATOR,
        })),
    )
    .await
}

async fn sql(statement: &'static str) {
    db::sql(statement).unwrap().statement().await.unwrap();
}

async fn teardown(id: i64) {
    for extension in crate::extensions::registry().iter() {
        extension.teardown_instance(id).await.unwrap();
    }
}

/// The whole life of a node's access: a key, issues, rotations, revocations, the switch, and another router.
#[tokio::test]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_a_node_follows_its_router_key_and_its_instances_credentials() {
    let node = Following::start().await;
    let (router, url) = Cliproxy::start(Some(&[OPERATOR])).await;
    let (next_router, next_url) = Cliproxy::start(Some(&[OPERATOR])).await;
    node.app
        .scope(async || {
            // The node is up before the Hub answers: it asks again until it does.
            node.enroll().await;
            let default =
                orbit_hub_test_support::instance_on("first", "shop", "laravel-app", "active").await;
            let task =
                orbit_hub_test_support::instance_on("first", "task", "laravel-app", "active").await;
            setup(&url).await;
            crate::api::extensions::enable("ai-router").await.unwrap();
            // The Hub makes the key after it answered, and sends it on.
            until("the node's router key", || node.ready()).await;

            // A credential works by the time the Hub has answered with it.
            let kept = node.fetch(default).await;
            let first = node.fetch(task).await;
            until("the issues reach the node", || {
                node.admits(&kept) && node.admits(&first)
            })
            .await;
            let sent = node.router(&kept).unwrap();
            assert_eq!(sent.0, url);
            assert_eq!(router.keys(), [OPERATOR, &sent.1]);

            let credentials = node.app.resolve::<CredentialFixture>().await;
            let host = node.app.resolve::<dyn Host>().await;
            (credentials.reissue)(&*host, task).await.unwrap();
            let unknown = Upstream::Refused(CredentialDecision::Unknown);
            until("a rotation ends the old one", || {
                node.upstream(&first) == unknown
            })
            .await;
            let second = node.fetch(task).await;
            until("the new one works", || node.admits(&second)).await;
            teardown(task).await;
            let revoked = Upstream::Refused(CredentialDecision::Revoked);
            until("a destroy ends it", || node.upstream(&second) == revoked).await;
            assert!(node.admits(&kept));

            // The switch takes the router away, and brings it back.
            crate::api::extensions::disable("ai-router").await.unwrap();
            until("no router is loaded", || !node.ready()).await;
            assert_eq!(node.upstream(&kept), Upstream::Relay);
            crate::api::extensions::enable("ai-router").await.unwrap();
            until("the router is back", || {
                node.router(&kept).as_ref() == Some(&sent)
            })
            .await;

            // Another router: the node's key ends at the first one, and the node moves to its new key by itself.
            let (status, body) = post_setup(&node.app, &next_url).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            until("the node uses the next router", || {
                node.router(&kept).is_some_and(|(at, _)| at == next_url)
            })
            .await;
            assert_eq!(router.keys(), [OPERATOR]);
            let moved = node.router(&kept).unwrap().1;
            assert_ne!(moved, sent.1);
            assert_eq!(next_router.keys(), [OPERATOR, &moved]);

            // The node gives up its role, and with it its key.
            db::delete_role("first", "app-dev").await.unwrap();
            tick().await;
            until("the key is gone from the node", || !node.ready()).await;
            assert_eq!(next_router.keys(), [OPERATOR]);
        })
        .await;
}

/// While the node is offline its router key is rotated, one Instance's credential replaced and another's revoked. Nothing
/// tells it. Back online, it starts from the Hub's complete state.
#[tokio::test]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_a_node_that_was_offline_stops_honoring_what_ended_meanwhile() {
    let node = Following::start().await;
    let (router, url) = Cliproxy::start(Some(&[OPERATOR])).await;
    node.app
        .scope(async || {
            // The test cuts the connection the follower sees.
            let (online, connection) = tokio::sync::watch::channel((1, true));
            self::node("first", "10.44.0.41").await;
            let seal = credentials("first", &node.nats_key).await;
            node.follow(seal, connection);
            let instance = async |name: &str| {
                orbit_hub_test_support::instance_on("first", name, "laravel-app", "active").await
            };
            let ids = [
                instance("kept").await,
                instance("rotated").await,
                instance("revoked").await,
            ];
            setup(&url).await;
            crate::api::extensions::enable("ai-router").await.unwrap();
            until("the node's router key", || node.ready()).await;
            let [kept, rotated, revoked] = [
                node.fetch(ids[0]).await,
                node.fetch(ids[1]).await,
                node.fetch(ids[2]).await,
            ];
            until("the credentials", || {
                [&kept, &rotated, &revoked]
                    .iter()
                    .all(|key| node.admits(key))
            })
            .await;
            let old = node.router(&kept).unwrap().1;

            online.send_replace((2, false));
            until("the node drops what it cannot keep current", || {
                !node.ready()
            })
            .await;
            let fixture = node.app.resolve::<CredentialFixture>().await;
            let host = node.app.resolve::<dyn Host>().await;
            (fixture.reissue)(&*host, ids[1]).await.unwrap();
            teardown(ids[2]).await;
            // Someone took the key away at the router, and the node's record went with it.
            sql("UPDATE ai_router_node_keys SET node = NULL, registered = 0").await;
            for key in [&kept, &rotated, &revoked] {
                assert_eq!(node.upstream(key), Upstream::Relay, "the Hub decides");
            }

            online.send_replace((3, true));
            until("the node is back with a new key", || {
                node.router(&kept).is_some_and(|(_, key)| key != old)
            })
            .await;
            let refused = |key, why| assert_eq!(node.upstream(key), Upstream::Refused(why));
            refused(&rotated, CredentialDecision::Unknown);
            refused(&revoked, CredentialDecision::Revoked);
            until("the old key ends at the router", || !router.holds(&old)).await;
            let current = node.fetch(ids[1]).await;
            assert!(node.admits(&current));
        })
        .await;
}

/// A node asks again after some messages and fetches credentials all the time, so a message without news would never end.
#[tokio::test]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_only_a_real_change_is_sent_and_only_to_the_node_it_concerns() {
    use futures::StreamExt as _;
    let node = Following::start().await;
    node.app
        .scope(async || {
            node.enroll().await;
            self::node("second", "10.44.0.42").await;
            let id =
                orbit_hub_test_support::instance_on("first", "shop", "laravel-app", "active").await;
            crate::extensions::reconcile_runtime("ai-router").await;
            let mut updates = node
                .live
                .hub
                .subscribe(access_updates(PREFIX, "*"))
                .await
                .unwrap();
            // The broker keeps the order, so whatever was sent arrives before this.
            let mut heard = async || {
                let last = access_updates(PREFIX, "nobody");
                node.live
                    .hub
                    .publish(last.clone(), "".into())
                    .await
                    .unwrap();
                let mut changes = Vec::new();
                loop {
                    let message = tokio::time::timeout(LIMIT, updates.next())
                        .await
                        .unwrap()
                        .unwrap();
                    if message.subject.as_str() == last {
                        return changes;
                    }
                    let to = message.subject.split('.').nth(2).unwrap().to_owned();
                    let update: AccessUpdate = serde_json::from_slice(&message.payload).unwrap();
                    changes.push((to, update.change));
                }
            };
            heard().await;
            let host = node.app.resolve::<dyn Host>().await;
            let fixture = node.app.resolve::<CredentialFixture>().await;
            let fetch = async |node: &str| {
                let request = json!({"request": "fetch", "instance_id": id}).to_string();
                let decision = (fixture.answer)(&*host, node, request.as_bytes()).await;
                assert!(matches!(decision, CredentialDecision::Issued { .. }));
            };
            let gone = AccessChange::Revoked { instance_id: id };
            fetch("first").await;
            let changes = heard().await;
            assert!(
                matches!(&changes[..], [(to, AccessChange::Issued { .. })] if to == "first"),
                "{changes:?}"
            );
            for _ in 0..3 {
                fetch("first").await;
            }
            assert_eq!(heard().await, []);

            let guard = async |body: serde_json::Value| {
                let (status, body) = call(
                    &state(&node.app).await,
                    Method::POST,
                    "/api/v1/ai-router/task-guard",
                    Some(body),
                )
                .await;
                assert_eq!(status, StatusCode::ACCEPTED, "{body}");
                let operation = body["data"]["id"].as_str().unwrap().parse().unwrap();
                host.wait_operation(operation, LIMIT).await.unwrap();
            };
            setup("http://127.0.0.1:9").await;
            db::extensions::set("ai-router", true).await.unwrap();
            for (body, sent) in [
                (
                    json!({"instance_id": id, "allowed_models": ["grok"]}),
                    Some(true),
                ),
                (json!({"instance_id": id, "allowed_models": []}), None),
                (json!({"instance_id": id, "remove": true}), Some(false)),
            ] {
                guard(body).await;
                let expected: Vec<_> = sent
                    .map(|guarded| AccessChange::Tagged {
                        instance_id: id,
                        guarded,
                    })
                    .into_iter()
                    .map(|change| ("first".to_owned(), change))
                    .collect();
                assert_eq!(heard().await, expected);
            }

            // The Instance moves. The node it left stops honoring its credential.
            sql("UPDATE instances SET node = 'second'").await;
            fetch("second").await;
            let changes = heard().await;
            assert_eq!(changes[0], ("first".to_owned(), gone.clone()));
            assert!(
                matches!(&changes[1..], [(to, AccessChange::Issued { .. })] if to == "second"),
                "{changes:?}"
            );
            teardown(id).await;
            assert_eq!(heard().await, [("second".to_owned(), gone)]);
            teardown(id).await;
            assert_eq!(heard().await, []);
        })
        .await;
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
            until("the first router", || node.ready()).await;
            let first = router.keys()[1].clone();
            let unchanged = async |why: &str| {
                let hub = Hub::of(&node.app).await;
                let state = (hub.fixture.state)(&*hub.host, "first").await.unwrap();
                assert_eq!(state.router.unwrap().url, url, "{why}");
                assert_eq!(node_keys().await, 1, "{why}");
                assert_eq!(router.keys(), [OPERATOR, &first], "{why}");
                assert_eq!(next.keys(), [OPERATOR], "{why}");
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
            assert!(!body.to_string().contains(&first));
            unchanged("a setup the Hub cannot read").await;
            sql("UPDATE ai_router_setups SET management_key = (SELECT management_key FROM kept)")
                .await;

            let (status, body) = post_setup(&node.app, &next_url).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            until("the next router has a key", || next.keys().len() == 2).await;
            assert_eq!(router.keys(), [OPERATOR]);
            assert!(!next.holds(&first));

            // A setup the Hub cannot read can still be removed, with its keys.
            sql("UPDATE ai_router_setups SET management_key = 'unreadable'").await;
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

/// The extension goes off while the router still answers the write of a new key. The node's last word is the state
/// without a router.
#[tokio::test]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_a_key_registered_while_the_extension_goes_off_never_reaches_the_node() {
    let node = Following::start().await;
    let (router, url) = Cliproxy::start(Some(&[OPERATOR])).await;
    node.app
        .scope(async || {
            node.enroll().await;
            setup(&url).await;
            router.leaves();
            crate::api::extensions::enable("ai-router").await.unwrap();
            router.returns().await;
            let (arrived, arrives) = oneshot::channel();
            let (go_on, waits) = oneshot::channel();
            *router.gate.lock().unwrap() = Some((arrived, waits));
            let disabled = async {
                arrives.await.unwrap();
                crate::api::extensions::disable("ai-router").await.unwrap();
                go_on.send(()).unwrap();
            };
            tokio::time::timeout(LIMIT, async { tokio::join!(tick(), disabled) })
                .await
                .unwrap();
            assert_eq!(router.keys().len(), 2, "the router took the key");
            let hub = Hub::of(&node.app).await;
            let state: AccessState = (hub.fixture.state)(&*hub.host, "first").await.unwrap();
            assert!(state.router.is_none() && !state.router_pending);
            assert!(!node.ready());

            crate::api::extensions::enable("ai-router").await.unwrap();
            until("the key reaches the node", || node.ready()).await;
        })
        .await;
}

/// The Hub announces itself when it starts, and answers every node whatever the switch says.
#[tokio::test]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_a_starting_hub_has_every_node_ask_again() {
    use futures::StreamExt as _;
    let node = Following::start().await;
    node.app
        .scope(async || {
            self::node("first", "10.44.0.41").await;
            let mut announced = node.client.subscribe(access_changed(PREFIX)).await.unwrap();
            node.client.flush().await.unwrap();
            crate::extensions::reconcile_runtime("ai-router").await;
            tokio::time::timeout(LIMIT, announced.next())
                .await
                .unwrap()
                .unwrap();
            let subject = orbit_ai_forwarder::access_subject(PREFIX, "first");
            let reply = node.client.request(subject, "".into()).await.unwrap();
            let state: AccessState = serde_json::from_slice(&reply.payload).unwrap();
            assert!(state.router.is_none() && !state.router_pending);
        })
        .await;
}
