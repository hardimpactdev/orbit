//! What the Hub gives each node for its own access to the AI router, and the node's own copy of it:
//! - each node gets its own `CLIProxyAPI` client key at the router its setup names, stored encrypted and sealed to that
//!   node only;
//! - new NATS credentials bring a node a new key and end the old one;
//! - the Hub changes the router's key list without losing anyone else's change, and never leaves it empty, since an
//!   empty list turns the router's authentication off;
//! - the first node key turns that authentication on, and the Hub's own client key keeps working;
//! - a router the Hub leaves while it does not answer still loses its node keys later, also after a Hub restart;
//! - the firewall of a router's node admits the nodes that forward models and the Hub while the switch is on, and then the
//!   Hub alone until the last key there is deleted;
//! - removing a node ends its key only, also when the router is away at that moment, and a new node of the same name
//!   never gets the old key; a renamed node keeps its key;
//! - over a live broker, a node hears of each real change at once, and one that was offline starts from the complete
//!   state;
//! - a destroy ends the Instance's access on its node as soon as it is accepted, also beside a Hub at `437e9493`, which only
//!   says that an Instance changed;
//! - an agent at `60f6ad36` still gets every message it cannot do without, a node of this release reads what a Hub at
//!   `60f6ad36` sends, and nobody answers a guard request.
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
    routing::{get, post},
};
use chrono::Utc;
use futures::StreamExt as _;
use laravel::{Application, crypt::Encrypted, model::FillValue};
use nkeys::KeyPair;
use orbit_ai_forwarder::{
    Access, AccessChange, AccessState, AccessUpdate, BridgeState, CredentialClient,
    CredentialDecision, Forwarder, InstanceCredential, Upstream, access_changed, access_updates,
    connection_options, follow_access,
};
use orbit_extension::Host;
use orbit_hub_core::firewall::exposures::{Declared, Records};
use orbit_hub_core::testing::{CredentialFixture, NodeAccessFixture, SERVING_NODE};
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

/// The part of `CLIProxyAPI` the nodes' keys depend on: a key list replaced as a whole under `If-Match`, and models for
/// whoever holds a listed key, or for everyone while no key is listed.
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
    /// The end of the answer each model request waits for.
    answers: Mutex<Vec<oneshot::Sender<&'static str>>>,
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
            .route("/v1/responses", post(Self::respond))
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

    fn admits(&self, headers: &HeaderMap) -> bool {
        let keys = self.keys();
        let mut listed = keys.iter().filter(|key| !key.trim().is_empty()).peekable();
        listed.peek().is_none()
            || listed.any(|key| {
                headers
                    .get("authorization")
                    .is_some_and(|sent| *sent == format!("Bearer {key}"))
            })
    }

    async fn models(State(router): Shared, headers: HeaderMap) -> axum::response::Response {
        if router.admits(&headers) {
            Json(json!({"data": [{"id": "any-model"}]})).into_response()
        } else {
            StatusCode::UNAUTHORIZED.into_response()
        }
    }

    /// Starts an answer at once and ends it when the test says so.
    async fn respond(State(router): Shared, headers: HeaderMap) -> axum::response::Response {
        assert!(router.admits(&headers));
        let (end, ended) = oneshot::channel();
        router.answers.lock().unwrap().push(end);
        let start = futures::stream::once(std::future::ready(Ok::<_, oneshot::error::RecvError>(
            "first ",
        )));
        axum::body::Body::from_stream(start.chain(futures::stream::once(ended))).into_response()
    }

    /// Whether a model request with `key` works.
    fn serves(&self, key: &str) -> bool {
        let mut headers = HeaderMap::new();
        headers.insert("authorization", format!("Bearer {key}").parse().unwrap());
        self.admits(&headers)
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
    // The fixtures' agents talk under the node's name, as those from before the identities do.
    db::node_wire::test_legacy(name, None).await;
    seal
}

async fn encrypted(plain: &str) -> Encrypted<String> {
    FillValue::<Encrypted<String>>::fill(plain.to_owned())
        .await
        .unwrap()
}

/// Sets the AI Router up at `url`, as `ai-router:setup` records it with the management address.
async fn setup(url: &str) {
    setup_at(&format!("{url}/v8/management")).await;
}

async fn setup_at(url: &str) {
    db::sql(
        "INSERT INTO ai_router_setups (id, router_url, management_key, client_key, created_at, updated_at)
         VALUES (1, ?1, ?2, ?3, '', '')",
    )
    .unwrap()
    .bind(url)
    .bind(encrypted(MANAGEMENT).await)
    .bind(encrypted(OPERATOR).await)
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

/// Waits until the Hub accounts for `count` node keys.
async fn recorded(count: i64) {
    tokio::time::timeout(LIMIT, async {
        while node_keys().await != count {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("the Hub still accounts for other than {count} node keys"));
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
    db::transaction(async |_| {
        db::node_settings::rename(db::node_ids::require("second").await?, "renamed").await
    })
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
    assert_eq!(router.keys(), [OPERATOR, &key]);
    remove(&app, "only").await;
    until("the removed node's key is deleted", || !router.holds(&key)).await;
    assert_eq!(router.keys(), [OPERATOR]);
    assert!(!router.serves(&key) && !router.serves("anyone"));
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
        // With the Hub's own key, and in a setup that has none.
        for own in [true, false] {
            let key = if own { "management_key" } else { "NULL" };
            sql(Box::leak(
                format!("UPDATE ai_router_setups SET client_key = {key}").into_boxed_str(),
            ))
            .await;
            node(name, "10.44.0.41").await;
            hub.ensure(name).await;
            router.keys.lock().unwrap().clone_from(&left);
            router.leaves();
            remove(&app, name).await;
            assert_eq!(node_keys().await, 1, "{name}");
            router.returns().await;
            tick().await;
            assert!(!router.serves("anyone"), "{name}");
            assert_eq!(router.serves(MANAGEMENT), own, "{name}");
            let closed = |key: &String| key.starts_with("orbit-closed-");
            assert_eq!(router.keys().iter().any(closed), !own, "{name}");
            assert_eq!(node_keys().await, 0, "{name}");
        }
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

/// Whether the client key of the Hub's setup works at `router`.
async fn hub_key_works(router: &Cliproxy) -> bool {
    let key: Encrypted<String> = db::sql("SELECT client_key FROM ai_router_setups WHERE id = 1")
        .unwrap()
        .select_one()
        .await
        .unwrap()
        .unwrap()
        .try_get(0)
        .unwrap();
    router.serves(&key.into_inner())
}

/// A router without a client key lets everyone in, the Hub included. The first node key turns its authentication on. The
/// Hub's own key works through the whole life of that node key.
#[laravel::test(app = crate::app::testing)]
async fn the_hubs_key_works_from_the_first_node_key_on_an_open_router_to_its_removal(
    app: Application,
) {
    db::extensions::set("ai-router", true).await.unwrap();
    let hub = Hub::of(&app).await;
    for (n, list) in [None, Some(vec![]), Some(vec![" "])]
        .into_iter()
        .enumerate()
    {
        let (router, url) = Cliproxy::start(list.as_deref()).await;
        sql("DELETE FROM ai_router_setups").await;
        setup_at(&url).await;
        let name = format!("node-{n}");
        node(&name, "10.44.0.41").await;
        let seal = credentials(&name, &KeyPair::new_user()).await;
        let works = async |why: &str| {
            assert!(hub_key_works(&router).await, "{list:?}: {why}");
        };
        assert!(router.serves("anyone"));
        works("the open router").await;
        // Without a node key there is nothing to close it for.
        tick().await;
        assert!(router.serves("anyone"));

        hub.ensure(&name).await;
        let old = hub.key(&name, &seal).await;
        works("beside the first node key").await;
        assert!(router.serves(&old) && !router.serves("anyone") && !router.serves(""));

        let seal = credentials(&name, &KeyPair::new_user()).await;
        hub.ensure(&name).await;
        let new = hub.key(&name, &seal).await;
        works("after a rotation").await;
        assert!(router.serves(&new) && !router.serves(&old));

        db::delete_role(&name, "app-dev").await.unwrap();
        tick().await;
        assert!(!router.serves(&new) && !router.serves("anyone"));
        db::set_role(&name, "app-dev", "active", Utc::now())
            .await
            .unwrap();
        works("after the last node key ended").await;
        db::delete_role(&name, "app-dev").await.unwrap();
    }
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
async fn a_nodes_state_follows_its_instances_credentials(app: Application) {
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
        db::instances::restrict_guest(id, db::instances::RestrictedGuestOwner::Task)
            .await
            .unwrap();
        id
    };
    let state = async || (hub.fixture.state)(&*hub.host, "mac").await.unwrap();
    let (task, legacy) = (clone("task").await, clone("legacy").await);
    let listed = state().await;
    assert_eq!(listed.instances, [task, legacy].into());
    assert_eq!(listed.unissued, [(task, false), (legacy, false)].into());

    let request = json!({"request": "fetch", "instance_id": task}).to_string();
    let decision = (credentials.answer)(&*hub.host, "mac", request.as_bytes()).await;
    let CredentialDecision::Issued { credential, .. } = decision else {
        panic!("{decision:?}");
    };
    let listed = state().await;
    assert_eq!(listed.credentials[&task].digest, credential.digest());
    assert_eq!(listed.unissued, [(legacy, false)].into());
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
        Self::start_with(|_| {}).await
    }

    /// [`Self::start`] after `change` adjusts the Hub's settings.
    async fn start_with(
        change: impl Fn(&mut crate::AppState) + Clone + Send + Sync + 'static,
    ) -> Self {
        let nats_key = KeyPair::new_user();
        let live = Live::start(&[("first", &nats_key)]).await;
        let nats = live.hub.clone();
        let app = crate::app::testing_builder(move |state| {
            state.nats = nats.clone();
            state.subject_prefix = PREFIX.into();
            change(state);
        })
        .create();
        let (options, connection) =
            connection_options(nats_key.seed().unwrap(), "first", Arc::default());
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

    /// [`Self::start`] with `agent` for the node's orders.
    async fn start_with_agent(agent: &Arc<crate::bus::fake::Agent>) -> Self {
        let agent = Arc::clone(agent);
        Self::start_with(move |state| {
            state.bus = Arc::new(
                crate::bus::Bus::new(state.nats.clone(), &state.subject_prefix)
                    .with_agent(Arc::clone(&agent)),
            );
        })
        .await
    }

    /// Enrolls the node with `agent`'s seal key, and has it hold the credentials of an Instance with a Route and of its
    /// sibling.
    async fn routed_task_and_sibling(
        &self,
        agent: &Arc<crate::bus::fake::Agent>,
        url: &str,
    ) -> [(i64, InstanceCredential); 2] {
        orbit_hub_test_support::online_node(agent, "first", &["app-dev"]).await;
        db::set_nats_key("first", &self.nats_key.public_key())
            .await
            .unwrap();
        // New NATS credentials end the seal key of the earlier ones.
        db::record_seal_key("first", &agent.seal_key("first"))
            .await
            .unwrap();
        db::node_wire::test_legacy("first", None).await;
        let seal = Arc::clone(agent);
        self.follow_with(self.connection.clone(), move |sealed| {
            String::from_utf8(seal.open_sealed("first", sealed)?).ok()
        });
        let instance = async |name: &str| {
            orbit_hub_test_support::instance_on("first", name, "laravel-app", "active").await
        };
        let (task, sibling) = (instance("task").await, instance("sibling").await);
        let route = db::routes::NewRoute {
            domain: "task.orbit".into(),
            publication: "private".into(),
            node: "first".into(),
            instance_id: Some(task),
            web_root: None,
            upstream: None,
        };
        let route = db::routes::insert(&route, Utc::now())
            .await
            .unwrap()
            .unwrap();
        db::routes::set_status(route, "active", Utc::now())
            .await
            .unwrap();
        setup(url).await;
        crate::api::extensions::enable("ai-router").await.unwrap();
        until("the node's router key", || self.ready()).await;
        let held = [
            (task, self.fetch(task).await),
            (sibling, self.fetch(sibling).await),
        ];
        until("the credentials", || {
            held.iter().all(|(_, key)| self.admits(key))
        })
        .await;
        held
    }

    /// Opens the door's own forwarder on the node's copy, and answers its URL for a model request.
    async fn door(&self) -> String {
        self.door_of(&self.access).await
    }

    /// [`Self::door`] on `access`.
    async fn door_of(&self, access: &Arc<Access>) -> String {
        let verifier = CredentialClient::new(self.client.clone(), PREFIX, "first");
        let door = Forwarder::new(verifier, Arc::clone(access), || {
            Box::pin(std::future::ready(Some(BridgeState {
                models: true,
                origin: None,
                proof: "proof".into(),
            })))
        })
        .unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at = format!("http://{}/v1/responses", listener.local_addr().unwrap());
        tokio::spawn(door.serve(listener, |_| true));
        at
    }

    /// Registers the node in the Hub and follows it from now on.
    async fn enroll(&self) {
        node("first", "10.44.0.41").await;
        let seal = credentials("first", &self.nats_key).await;
        self.follow(seal, self.connection.clone());
    }

    fn follow(&self, seal: SealKey, connection: orbit_ai_forwarder::Connection) {
        self.follow_with(connection, move |sealed| {
            String::from_utf8(seal.open_sealed(sealed).ok()?).ok()
        });
    }

    fn follow_with(
        &self,
        connection: orbit_ai_forwarder::Connection,
        open: impl Fn(&str) -> Option<String> + Send + Sync + 'static,
    ) {
        let (client, access) = (self.client.clone(), Arc::clone(&self.access));
        tokio::spawn(async move {
            follow_access(&client, PREFIX, "first", connection, &access, &open).await
        });
    }

    /// Where the node sends a model request with `key`.
    fn upstream(&self, key: &InstanceCredential) -> Upstream {
        self.access.upstream(key, |_| false)
    }

    fn admits(&self, key: &InstanceCredential) -> bool {
        matches!(self.upstream(key), Upstream::Direct(_))
    }

    /// The router URL and key the node uses for an admitted request.
    fn router(&self, key: &InstanceCredential) -> Option<(String, String)> {
        match self.upstream(key) {
            Upstream::Direct(router) => Some((router.url, router.key.expose().to_owned())),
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

/// Asks for the destroy of `instance`, which starts as `status`.
async fn destroy(app: &Application, instance: i64, status: &str) -> uuid::Uuid {
    let uri = format!("/api/v1/instances/{instance}");
    let (code, body) = call(&state(app).await, Method::DELETE, &uri, None).await;
    assert_eq!(code, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["data"]["status"], status, "{body}");
    body["data"]["id"].as_str().unwrap().parse().unwrap()
}

async fn cancel(app: &Application, operation: uuid::Uuid) {
    let uri = format!("/api/v1/operations/{operation}/cancel");
    let (code, body) = call(&state(app).await, Method::POST, &uri, None).await;
    assert_eq!(code, StatusCode::ACCEPTED, "{body}");
}

/// A model request with `key` at the door [`Following::door`] opened.
async fn ask_model(at: &str, key: &InstanceCredential) -> reqwest::Response {
    let guest = orbit_http::hardened_client(LIMIT, LIMIT).build().unwrap();
    let request = guest.post(at).bearer_auth(key.expose());
    let request = request.body(r#"{"model":"any-model"}"#);
    request.send().await.unwrap()
}

/// `ai-router:setup` for `url`, through the API.
async fn post_setup(app: &Application, url: &str) -> (StatusCode, serde_json::Value) {
    post_setup_with(app, url, OPERATOR).await
}

async fn post_setup_with(
    app: &Application,
    url: &str,
    client_key: &str,
) -> (StatusCode, serde_json::Value) {
    call(
        &state(app).await,
        Method::POST,
        "/api/v1/ai-router",
        Some(json!({
            "cliproxy_url": url,
            "cliproxy_management_key": MANAGEMENT,
            "cliproxy_client_key": client_key,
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
            assert_eq!(node.upstream(&kept), Upstream::Unrouted);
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
            until("the first router ends its key", || {
                router.keys() == [OPERATOR]
            })
            .await;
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

/// A destroy ends the Instance's model access on its node before it waits for anything, while a node withdraws its Route.
/// Its sibling and the answer it already receives go on. A destroy that failed gives the access back.
#[tokio::test]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_a_destroy_ends_model_access_before_its_routes_are_withdrawn() {
    use orbit_proto::action::ROUTE_CADDY_CONVERGE;

    let refuse = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let agent = {
        let refuse = Arc::clone(&refuse);
        crate::bus::fake::Agent::new(move |kind, params| {
            if kind == ROUTE_CADDY_CONVERGE && refuse.load(std::sync::atomic::Ordering::Acquire) {
                return Err("the web server is away".into());
            }
            orbit_hub_test_support::routes::answer(kind, params)
        })
    };
    let node = Following::start_with_agent(&agent).await;
    let (router, url) = Cliproxy::start(Some(&[OPERATOR])).await;
    node.app
        .scope(async || {
            let [(task, key), (_, other)] = node.routed_task_and_sibling(&agent, &url).await;
            let at = node.door().await;
            let ask = async |key: &InstanceCredential| ask_model(&at, key).await;
            let mut running = ask(&key).await;
            assert_eq!(running.status(), StatusCode::OK);
            assert_eq!(running.chunk().await.unwrap().unwrap(), "first ");
            let reached = || router.answers.lock().unwrap().len();
            assert_eq!(reached(), 1);

            let destroy = async || destroy(&node.app, task, "running").await;
            let host = node.app.resolve::<dyn Host>().await;
            agent.hold_kind(ROUTE_CADDY_CONVERGE);
            let failing = destroy().await;
            agent.wait_for_held_receipt().await;
            // The withdrawal is under way and goes nowhere, and the node has not heard of the destroy itself.
            let revoked = Upstream::Refused(CredentialDecision::Revoked);
            assert_eq!(node.upstream(&key), revoked);
            let status = async || db::instances::get(task).await.unwrap().unwrap().status;
            assert_eq!(status().await, "destroying");
            assert!(
                agent
                    .runs()
                    .iter()
                    .all(|run| run.kind != "instance.destroy")
            );
            assert_eq!(ask(&key).await.status(), StatusCode::UNAUTHORIZED);
            assert_eq!(reached(), 1, "the refused request never reached the router");
            // Asking again does not bring it back.
            let client = CredentialClient::new(node.client.clone(), PREFIX, "first");
            let again = client.fetch(task).await;
            assert_eq!(again, CredentialDecision::InstanceDenied);
            assert_eq!(node.upstream(&key), revoked);
            assert_eq!(ask(&other).await.status(), StatusCode::OK);
            assert_eq!(reached(), 2);
            let end = router.answers.lock().unwrap().remove(0);
            end.send("last").unwrap();
            assert_eq!(running.text().await.unwrap(), "last");

            agent.hold(false);
            state(&node.app).await.bus.release_held();
            let done = host.wait_operation(failing, LIMIT).await.unwrap();
            assert_eq!(done.status, orbit_extension::OperationStatus::Failed);
            assert_eq!(status().await, "failed");
            until("a failed destroy gives the access back", || {
                node.admits(&key)
            })
            .await;

            // The retry ends it for good.
            refuse.store(false, std::sync::atomic::Ordering::Release);
            let done = host.wait_operation(destroy().await, LIMIT).await.unwrap();
            assert_eq!(
                done.status,
                orbit_extension::OperationStatus::Succeeded,
                "{done:?}"
            );
            assert!(!node.admits(&key) && node.admits(&other));
        })
        .await;
}

/// A cancelled destroy gives the Instance its model access back with the same credential, in the queue behind other work on
/// the node and while its Route is withdrawn. Once the node started the destroy, it goes on refusing.
#[tokio::test]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_a_cancelled_destroy_gives_model_access_back_unless_the_node_started_it() {
    use orbit_proto::{
        action::{INSTANCE_DESTROY, NODE_CONVERGE, ROUTE_CADDY_CONVERGE},
        rpc::{self, Call as _},
    };

    // The part of the agent that a destroy order reaches first: it refuses the Instance itself.
    let started = Arc::new(std::sync::OnceLock::new());
    let access = Arc::new(std::sync::OnceLock::<Arc<Access>>::new());
    let agent = {
        let (started, access) = (Arc::clone(&started), Arc::clone(&access));
        crate::bus::fake::Agent::new(move |kind, params| match kind {
            INSTANCE_DESTROY => {
                started.set(()).unwrap();
                let id = params["instance_id"].as_i64().unwrap();
                access.get().unwrap().evict(id);
                Err(rpc::cancelled())
            }
            rpc::CancelOrder::KIND => {
                let fenced = params["kind"] == INSTANCE_DESTROY && started.get().is_none();
                Ok(json!(if fenced {
                    rpc::CancelOrderReply::Fenced
                } else {
                    rpc::CancelOrderReply::Signaled
                }))
            }
            _ => orbit_hub_test_support::routes::answer(kind, params),
        })
    };
    let node = Following::start_with_agent(&agent).await;
    assert!(access.set(Arc::clone(&node.access)).is_ok());
    let (router, url) = Cliproxy::start(Some(&[OPERATOR])).await;
    node.app
        .scope(async || {
            let [(task, key), (sibling, _)] = node.routed_task_and_sibling(&agent, &url).await;
            let at = node.door().await;
            let s = state(&node.app).await;
            let host = node.app.resolve::<dyn Host>().await;
            let cancelled = async |operation| {
                host.wait_operation(operation, LIMIT).await.unwrap();
                let done = db::get_operation(operation).await.unwrap().unwrap();
                assert_eq!(done.status, db::Status::Cancelled, "{:?}", done.error);
                let left = db::instances::get(task).await.unwrap().unwrap();
                assert_eq!(left.status, "failed");
            };
            let refused = async || {
                until("the destroy ends the access", || !node.admits(&key)).await;
                let reached = router.answers.lock().unwrap().len();
                let answer = ask_model(&at, &key).await;
                assert_eq!(answer.status(), StatusCode::UNAUTHORIZED);
                assert_eq!(router.answers.lock().unwrap().len(), reached);
            };
            let restored = async || {
                until("the same credential works again", || node.admits(&key)).await;
                assert_eq!(ask_model(&at, &key).await.status(), StatusCode::OK);
            };

            // Behind work that has the node to itself.
            agent.hold_kind(NODE_CONVERGE);
            let uri = "/api/v1/nodes/first/converge";
            let (code, body) = call(&s, Method::POST, uri, None).await;
            assert_eq!(code, StatusCode::ACCEPTED, "{body}");
            let converge = body["data"]["id"].as_str().unwrap().parse().unwrap();
            agent.wait_for_held_receipt().await;
            let queued = destroy(&node.app, task, "queued").await;
            refused().await;
            cancel(&node.app, queued).await;
            cancelled(queued).await;
            restored().await;
            let running = db::get_operation(converge).await.unwrap().unwrap();
            assert_eq!(running.status, db::Status::Running);
            agent.hold(false);
            s.bus.release_held();
            host.wait_operation(converge, LIMIT).await.unwrap();

            // While its Route is withdrawn, before the node hears of the destroy.
            agent.hold_kind(ROUTE_CADDY_CONVERGE);
            let withdrawing = destroy(&node.app, task, "running").await;
            agent.wait_for_held_receipt().await;
            refused().await;
            cancel(&node.app, withdrawing).await;
            agent.hold(false);
            s.bus.release_held();
            cancelled(withdrawing).await;
            assert!(started.get().is_none());
            restored().await;

            // Once the node started it.
            agent.hold_kind(INSTANCE_DESTROY);
            let destroying = destroy(&node.app, task, "running").await;
            agent.wait_for_held_receipt().await;
            assert!(started.get().is_some());
            cancel(&node.app, destroying).await;
            agent.hold(false);
            s.bus.release_held();
            cancelled(destroying).await;
            // A credential issued later reaches the node after the list it fetches for the cancelled destroy.
            let credentials = node.app.resolve::<CredentialFixture>().await;
            (credentials.reissue)(&*host, sibling).await.unwrap();
            let next = node.fetch(sibling).await;
            until("the next credential", || node.admits(&next)).await;
            let revoked = Upstream::Refused(CredentialDecision::Revoked);
            assert_eq!(node.upstream(&key), revoked);
        })
        .await;
}

/// The part of a Hub at `437e9493` that a node follows, over this Hub's records: the complete state without an origin, and
/// a notice after each change of an Instance. It says nothing more about a destroy until the extension's teardown.
async fn previous_hub(node: &Following) -> Arc<Access> {
    const PREVIOUS: &str = "previous";
    let nats = node.live.hub.clone();
    let mut asked = nats
        .subscribe(orbit_ai_forwarder::access_subject(PREVIOUS, "first"))
        .await
        .unwrap();
    let mut changed = nats
        .subscribe(orbit_proto::conn::inventory_changed(PREFIX))
        .await
        .unwrap();
    nats.flush().await.unwrap();
    let host = node.app.resolve::<dyn Host>().await;
    let fixture = node.app.resolve::<NodeAccessFixture>().await;
    laravel::task::spawn(crate::realtime::run((*state(&node.app).await).clone()));
    laravel::task::spawn(async move {
        loop {
            tokio::select! {
                Some(request) = asked.next() => {
                    let mut state = (fixture.state)(&*host, "first").await.unwrap();
                    state.origin = None;
                    let state = serde_json::to_vec(&state).unwrap();
                    nats.publish(request.reply.unwrap(), state.into()).await.unwrap();
                }
                Some(_) = changed.next() => {
                    let notice = orbit_proto::conn::inventory_changed(PREVIOUS);
                    nats.publish(notice, "".into()).await.unwrap();
                }
            }
        }
    });
    let access = Arc::<Access>::default();
    let (client, held) = (node.live.hub.clone(), Arc::clone(&access));
    let connection = node.connection.clone();
    let agent = Arc::clone(state(&node.app).await.bus.agent().unwrap());
    tokio::spawn(async move {
        let open = move |sealed: &str| String::from_utf8(agent.open_sealed("first", sealed)?).ok();
        follow_access(&client, PREVIOUS, "first", connection, &held, &open).await
    });
    access
}

/// After a Hub rollback the Hub announces no revocation when it accepts a destroy. The node hears that an Instance changed
/// and asks for its state again, so it refuses the Instance while its destroy waits in the queue or for its Route, and
/// admits it again after a cancel. Its sibling and the answer it already receives go on.
#[tokio::test]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_a_node_beside_the_previous_hub_refuses_an_instance_once_its_destroy_is_accepted()
{
    use orbit_proto::action::{NODE_CONVERGE, ROUTE_CADDY_CONVERGE};

    let agent = crate::bus::fake::Agent::new(orbit_hub_test_support::routes::answer);
    let node = Following::start_with_agent(&agent).await;
    let (router, url) = Cliproxy::start(Some(&[OPERATOR])).await;
    node.app
        .scope(async || {
            let [(task, key), (_, other)] = node.routed_task_and_sibling(&agent, &url).await;
            let access = previous_hub(&node).await;
            let admits = |key| matches!(access.upstream(key, |_| false), Upstream::Direct(_));
            until("the node's state", || admits(&key) && admits(&other)).await;
            assert!(access.origin().is_none());
            let at = node.door_of(&access).await;
            let mut running = ask_model(&at, &key).await;
            assert_eq!(running.chunk().await.unwrap().unwrap(), "first ");
            let reached = || router.answers.lock().unwrap().len();
            let refused = async || {
                until("the destroy ends the access", || !admits(&key)).await;
                let before = reached();
                let answer = ask_model(&at, &key).await;
                assert_eq!(answer.status(), StatusCode::UNAUTHORIZED);
                assert_eq!(reached(), before, "the router was reached");
                assert_eq!(ask_model(&at, &other).await.status(), StatusCode::OK);
                let status = db::instances::get(task).await.unwrap().unwrap().status;
                assert_eq!(status, "destroying");
            };

            let s = state(&node.app).await;
            agent.hold_kind(NODE_CONVERGE);
            let uri = "/api/v1/nodes/first/converge";
            let (code, body) = call(&s, Method::POST, uri, None).await;
            assert_eq!(code, StatusCode::ACCEPTED, "{body}");
            agent.wait_for_held_receipt().await;
            let queued = destroy(&node.app, task, "queued").await;
            refused().await;
            cancel(&node.app, queued).await;
            until("a cancel gives the access back", || admits(&key)).await;
            agent.hold(false);
            s.bus.release_held();
            let host = node.app.resolve::<dyn Host>().await;
            let converge = body["data"]["id"].as_str().unwrap().parse().unwrap();
            host.wait_operation(converge, LIMIT).await.unwrap();

            agent.hold_kind(ROUTE_CADDY_CONVERGE);
            let withdrawing = destroy(&node.app, task, "running").await;
            agent.wait_for_held_receipt().await;
            refused().await;
            let end = router.answers.lock().unwrap().remove(0);
            end.send("last").unwrap();
            assert_eq!(running.text().await.unwrap(), "last");
            agent.hold(false);
            s.bus.release_held();
            host.wait_operation(withdrawing, LIMIT).await.unwrap();
            assert!(!admits(&key) && admits(&other));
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
                let unavailable = Upstream::Refused(CredentialDecision::Unavailable);
                assert_eq!(node.upstream(key), unavailable);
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

            // The Instance moves. The node it left stops honoring its credential.
            sql("UPDATE instances SET node = (SELECT id FROM nodes WHERE name = 'second')").await;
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

            sql("CREATE TRIGGER stopped BEFORE UPDATE ON ai_router_setups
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
            until("the first router ends its key", || {
                router.keys() == [OPERATOR]
            })
            .await;
            assert!(!next.holds(&first));
            recorded(1).await;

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
            // Holds the first write once the router is back, whichever attempt makes it.
            let (arrived, arrives) = oneshot::channel();
            let (go_on, waits) = oneshot::channel();
            *router.gate.lock().unwrap() = Some((arrived, waits));
            router.returns().await;
            let disabled = async {
                arrives.await.unwrap();
                crate::api::extensions::disable("ai-router").await.unwrap();
                go_on.send(()).unwrap();
            };
            tokio::time::timeout(LIMIT, async { tokio::join!(tick(), disabled) })
                .await
                .unwrap();
            until("the router took the key", || router.keys().len() == 2).await;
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

/// A router that does not answer while the Hub leaves it, by another address or a teardown, still accepts its node keys
/// when it is back, also that of a node removed before. The Hub ends them by itself, whichever process it is by then.
#[tokio::test]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_a_router_left_while_it_was_away_loses_its_node_keys_after_a_hub_restart() {
    use laravel::crypt::{Cipher, Encrypter};
    let live = Live::start(&[]).await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hub.db");
    let app_key = Encrypter::generate_key(Cipher::Aes256Cbc);
    // Each call is the Hub after another restart.
    let hub_process = || {
        let nats = live.hub.clone();
        let agent = crate::bus::fake::Agent::new(|_, _| Ok(json!({})));
        crate::app::testing_on_builder(&path, &app_key, agent, Arc::default(), move |state| {
            state.nats = nats.clone();
            state.subject_prefix = PREFIX.into();
        })
        .create()
    };
    let (router, url) = Cliproxy::start(Some(&["unrelated", OPERATOR])).await;
    let (next, next_url) = Cliproxy::start(Some(&["unrelated", OPERATOR])).await;

    let app = hub_process();
    let (gone, old, new) = app
        .scope(async || {
            let hub = Hub::of(&app).await;
            let (gone_seal, seal) = (
                node("gone", "10.44.0.41").await,
                node("stays", "10.44.0.42").await,
            );
            setup(&url).await;
            db::extensions::set("ai-router", true).await.unwrap();
            hub.ensure("gone").await;
            hub.ensure("stays").await;
            let gone = hub.key("gone", &gone_seal).await;
            let old = hub.key("stays", &seal).await;

            router.leaves();
            remove(&app, "gone").await;
            let (status, body) = post_setup(&app, &next_url).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            hub.ensure("stays").await;
            let (at, new) = hub.router("stays", &seal).await.unwrap();
            assert_eq!(at, next_url);
            assert_eq!(next.keys(), ["unrelated", OPERATOR, &new]);
            // The Hub knows that the first router still has them.
            assert_eq!(node_keys().await, 3);
            assert!(router.serves(&gone) && router.serves(&old));
            (gone, old, new)
        })
        .await;
    drop(app);
    router.returns().await;

    let app = hub_process();
    app.scope(async || {
        crate::extensions::reconcile_runtime("ai-router").await;
        until("the first router ends its keys", || {
            router.keys() == ["unrelated", OPERATOR]
        })
        .await;
        assert!(!router.serves(&gone) && !router.serves(&old));
        assert!(router.serves("unrelated"));
        assert_eq!(next.keys(), ["unrelated", OPERATOR, &new]);
        recorded(1).await;

        next.leaves();
        let (status, body) = call(
            &state(&app).await,
            Method::DELETE,
            "/api/v1/ai-router",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(node_keys().await, 1);
        assert!(next.serves(&new));
        // Nothing about it depends on the switch.
        crate::api::extensions::disable("ai-router").await.unwrap();
    })
    .await;
    drop(app);
    next.returns().await;

    let app = hub_process();
    app.scope(async || {
        tick().await;
        assert_eq!(next.keys(), ["unrelated", OPERATOR]);
        assert!(!next.serves(&new));
        assert_eq!(node_keys().await, 0);
    })
    .await;
}

/// Records the node `router` at the address of the fixture routers, and answers the URL of each there. `0.0.0.0` is this
/// host too, and unlike `127.0.0.1` not every node's own.
async fn on_router_node<const N: usize>(urls: [&str; N]) -> [String; N] {
    let (name, address) = ("router", "0.0.0.0");
    db::insert_node(name, address, &[], Utc::now())
        .await
        .unwrap();
    on_wireguard().await;
    urls.map(|url| url.replace("127.0.0.1", address))
}

/// Gives each node its host address on `WireGuard`.
async fn on_wireguard() {
    sql("UPDATE nodes SET wireguard_ip = host WHERE wireguard_ip IS NULL").await;
}

fn port(url: &str) -> u16 {
    url.rsplit_once(':').unwrap().1.parse().unwrap()
}

/// What the node `router` opens for the extension. None of it, reasons included, says anything of `secrets`.
async fn declared(app: &Application, secrets: &[&str]) -> Vec<Declared> {
    let s = state(app).await;
    let records = Records::load(&s, None).await.unwrap();
    let derived = records.derive(records.node("router").unwrap());
    let shown = format!("{derived:?}");
    for secret in secrets.iter().chain([&MANAGEMENT, &OPERATOR]) {
        assert!(!shown.contains(secret), "a key is in an exposure");
    }
    let mut exposures = derived.exposures;
    exposures.retain(|declared| declared.exposure.name.starts_with("ai-router-"));
    exposures
}

/// Each port of [`declared`] with the nodes it admits.
async fn admitted(app: &Application, secrets: &[&str]) -> Vec<(u16, Vec<String>)> {
    let ports = declared(app, secrets).await.into_iter().map(|declared| {
        let consumers = declared.consumers.expect("never everyone");
        (
            declared.exposure.port.get(),
            consumers.into_keys().collect(),
        )
    });
    let mut ports: Vec<_> = ports.collect();
    ports.sort_unstable();
    ports
}

fn admits(ports: &[(u16, &[&str])]) -> Vec<(u16, Vec<String>)> {
    let mut ports: Vec<_> = ports
        .iter()
        .map(|(port, names)| {
            let mut names: Vec<_> = names.iter().map(|&name| name.to_owned()).collect();
            names.sort_unstable();
            (*port, names)
        })
        .collect();
    ports.sort_unstable();
    ports
}

/// Why the node `router` opens the port of the extension, as `node:firewall-access:show` tells it.
async fn reasons(app: &Application) -> Vec<serde_json::Value> {
    let s = state(app).await;
    let uri = "/api/v1/nodes/router/firewall-access";
    let (status, shown) = call(&s, Method::GET, uri, None).await;
    assert_eq!(status, StatusCode::OK, "{shown}");
    let exposures = shown["data"]["exposures"].as_array().unwrap().iter();
    let ours = exposures.filter(|e| e["name"].as_str().unwrap().starts_with("ai-router-"));
    ours.map(|e| e["reasons"].clone()).collect()
}

/// One run of the periodic key check while a router is away.
async fn fails_to_delete() {
    let registry = crate::extensions::registry();
    let work = &registry.find("ai-router").unwrap().scheduled_work()[0];
    let error = crate::extensions::schedule::tick("ai-router", work).await;
    assert_eq!(error.unwrap_err().code, "ai_router.node_keys_unavailable");
}

/// A node key can end while the switch is off. The Hub alone keeps its way to the router until it has deleted that key there.
#[test]
fn a_disabled_router_admits_the_hub_alone_until_its_last_ended_key_is_deleted() {
    let keys = Mutex::new(Vec::new());
    let test = async || {
        let app = crate::app::testing();
        app.scope(async || {
            let (router, url) = Cliproxy::start(Some(&[OPERATOR])).await;
            let [url] = on_router_node([&url]).await;
            let (gone_seal, stays_seal) = (
                node("gone", "10.44.0.41").await,
                node("stays", "10.44.0.42").await,
            );
            for (name, address, platform) in [
                ("mac", "10.44.0.43", "macos"),
                ("plain", "10.44.0.44", "linux"),
            ] {
                db::insert_node(name, address, &[], Utc::now())
                    .await
                    .unwrap();
                db::node_settings::set_platform(name, platform)
                    .await
                    .unwrap();
            }
            on_wireguard().await;
            db::extensions::set("ai-router", true).await.unwrap();
            assert_eq!(admitted(&app, &[]).await, [], "never set up");

            setup(&url).await;
            let hub = Hub::of(&app).await;
            hub.ensure("gone").await;
            hub.ensure("stays").await;
            let gone = hub.key("gone", &gone_seal).await;
            let stays = hub.key("stays", &stays_seal).await;
            *keys.lock().unwrap() = vec![gone.clone(), stays.clone()];
            let secrets = [&*gone, &*stays];
            let on = admits(&[(port(&url), &[SERVING_NODE, "gone", "stays", "mac"])]);
            assert_eq!(admitted(&app, &secrets).await, on);
            let because = |name: &str| json!([{"kind": "record", "name": name}]);
            assert_eq!(reasons(&app).await, [because("extension ai-router")]);
            // Without a client key no node gets the router, so none sends anything there.
            sql("UPDATE ai_router_setups SET client_key = NULL").await;
            let hub_only = admits(&[(port(&url), &[SERVING_NODE])]);
            assert_eq!(admitted(&app, &secrets).await, hub_only);
            sql("UPDATE ai_router_setups SET client_key = management_key").await;
            assert_eq!(admitted(&app, &secrets).await, on);

            // The switch ends no key, so there is nothing to delete.
            db::extensions::set("ai-router", false).await.unwrap();
            assert_eq!(admitted(&app, &secrets).await, []);
            router.leaves();
            db::delete_role("gone", "app-dev").await.unwrap();
            for _ in 0..2 {
                fails_to_delete().await;
                assert_eq!(admitted(&app, &secrets).await, hub_only);
                let cleanup = because("cleanup of extension ai-router");
                assert_eq!(reasons(&app).await, [cleanup]);
            }
            assert!(router.holds(&gone));
            router.returns().await;
            tick().await;
            assert!(!router.holds(&gone) && router.holds(&stays));
            assert_eq!(admitted(&app, &secrets).await, []);
        })
        .await;
    };
    let name = "api::ai_router_nodes_tests::a_disabled_router_admits_the_hub_alone_until_its_last_ended_key_is_deleted";
    let log = super::conn_tests::captured_log(name, || {
        let runtime = tokio::runtime::Builder::new_current_thread();
        let runtime = { runtime }.enable_all().build().unwrap();
        runtime.block_on(test());
    });
    let Some(log) = log else { return };
    assert!(log.contains("CLIProxyAPI node keys could not be changed"));
    let keys = keys.into_inner().unwrap();
    assert_eq!(keys.len(), 2);
    for key in keys
        .iter()
        .map(String::as_str)
        .chain([MANAGEMENT, OPERATOR])
    {
        assert!(!log.contains(key), "a key is in the log");
    }
}

/// A router the Hub left, for another one on the same node or for none, admits the Hub alone until the last key there is
/// deleted, over failed attempts and restarts. Its successor stays as it is.
#[tokio::test]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_a_router_the_hub_left_admits_the_hub_alone_until_its_last_key_is_deleted() {
    use laravel::crypt::{Cipher, Encrypter};
    let live = Live::start(&[]).await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hub.db");
    let app_key = Encrypter::generate_key(Cipher::Aes256Cbc);
    // Each call is the Hub after another restart.
    let hub_process = || {
        let nats = live.hub.clone();
        let agent = crate::bus::fake::Agent::new(|_, _| Ok(json!({})));
        crate::app::testing_on_builder(&path, &app_key, agent, Arc::default(), move |state| {
            state.nats = nats.clone();
            state.subject_prefix = PREFIX.into();
        })
        .create()
    };
    let (router, url) = Cliproxy::start(Some(&[OPERATOR])).await;
    let (next, next_url) = Cliproxy::start(Some(&[OPERATOR])).await;
    let both = [SERVING_NODE, "dev"];

    let app = hub_process();
    let (url, next_url, old, new, after_move) = app
        .scope(async || {
            let [url, next_url] = on_router_node([&url, &next_url]).await;
            let seal = node("dev", "10.44.0.41").await;
            on_wireguard().await;
            // A router that never got a node key leaves no path behind.
            setup("http://0.0.0.0:9").await;
            db::extensions::set("ai-router", true).await.unwrap();
            assert_eq!(admitted(&app, &[]).await, admits(&[(9, &both)]));
            let (status, body) = post_setup(&app, &url).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(admitted(&app, &[]).await, admits(&[(port(&url), &both)]));

            let hub = Hub::of(&app).await;
            hub.ensure("dev").await;
            let old = hub.key("dev", &seal).await;
            router.leaves();
            let (status, body) = post_setup(&app, &next_url).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            hub.ensure("dev").await;
            let new = hub.key("dev", &seal).await;
            fails_to_delete().await;
            let after_move = admits(&[(port(&url), &[SERVING_NODE]), (port(&next_url), &both)]);
            assert_eq!(admitted(&app, &[&old, &new]).await, after_move);
            (url, next_url, old, new, after_move)
        })
        .await;
    drop(app);

    let secrets = [&*old, &*new];
    let app = hub_process();
    app.scope(async || {
        assert_eq!(admitted(&app, &secrets).await, after_move);
        fails_to_delete().await;
        assert_eq!(admitted(&app, &secrets).await, after_move);
        let successor = async || {
            let mut declared = declared(&app, &secrets).await;
            declared.retain(|declared| declared.exposure.port.get() == port(&next_url));
            declared
        };
        let before = successor().await;
        router.returns().await;
        tick().await;
        assert!(!router.holds(&old));
        let moved = admits(&[(port(&next_url), &both)]);
        assert_eq!(admitted(&app, &secrets).await, moved);
        assert_eq!(successor().await, before);

        next.leaves();
        let s = state(&app).await;
        let (status, body) = call(&s, Method::DELETE, "/api/v1/ai-router", None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        fails_to_delete().await;
        let left = admits(&[(port(&next_url), &[SERVING_NODE])]);
        assert_eq!(admitted(&app, &secrets).await, left);
        // Nothing about it depends on the switch.
        db::extensions::set("ai-router", false).await.unwrap();
        assert_eq!(admitted(&app, &secrets).await, left);
    })
    .await;
    drop(app);

    let app = hub_process();
    app.scope(async || {
        let left = admits(&[(port(&next_url), &[SERVING_NODE])]);
        assert_eq!(admitted(&app, &secrets).await, left);
        next.returns().await;
        tick().await;
        assert!(!next.holds(&new));
        assert_eq!(admitted(&app, &secrets).await, []);
    })
    .await;
    assert_ne!(url, next_url);
}

/// The Hub comes back to a router that still has keys of its first time there, with a newer management key.
#[laravel::test(app = crate::app::testing)]
async fn keys_left_at_the_router_the_hub_is_back_at_end_through_the_present_setup(
    app: Application,
) {
    let (router, url) = Cliproxy::start(Some(&["left-key", OPERATOR])).await;
    setup(&url).await;
    db::extensions::set("ai-router", true).await.unwrap();
    db::sql(
        "INSERT INTO ai_router_node_keys (nats_key, router_key, router_url, management_key, created_at)
         VALUES ('n', ?1, ?2, ?3, '')",
    )
    .unwrap()
    .bind(encrypted("left-key").await)
    .bind(&url)
    .bind(encrypted("replaced-management-key").await)
    .statement()
    .await
    .unwrap();
    let hub = Hub::of(&app).await;
    let seal = node("first", "10.44.0.41").await;
    hub.ensure("first").await;
    tick().await;
    assert_eq!(router.keys(), [OPERATOR, &hub.key("first", &seal).await]);
    assert_eq!(node_keys().await, 1);
}

/// An operator replaces the Hub's client key at the router first, and names the new one in the setup later. The Hub checks
/// its keys in between, with the revoked key still on record.
#[tokio::test]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_a_client_key_revoked_at_the_router_is_never_put_back() {
    const NEXT: &str = "operator-next-key";
    let node = Following::start().await;
    let (router, url) = Cliproxy::start(Some(&["unrelated", OPERATOR])).await;
    let replace = |keys: &[&str]| {
        *router.keys.lock().unwrap() = Some(keys.iter().map(|key| (*key).to_owned()).collect());
        *router.version.lock().unwrap() += 1;
    };
    node.app
        .scope(async || {
            let app = &node.app;
            crate::api::extensions::enable("ai-router").await.unwrap();
            let (status, body) = post_setup(app, &url).await;
            assert_eq!(status, StatusCode::OK, "{body}");

            // Without any node key there is nothing to write.
            replace(&["unrelated", NEXT]);
            tick().await;
            assert_eq!(router.keys(), ["unrelated", NEXT]);

            node.enroll().await;
            until("the node's router key", || node.ready()).await;
            let hub = Hub::of(app).await;
            let seal = self::node("second", "10.44.0.42").await;
            hub.ensure("second").await;
            let second = hub.key("second", &seal).await;
            let first = router.keys()[2].clone();
            tick().await;
            crate::extensions::reconcile_runtime("ai-router").await;
            tick().await;
            let listed = ["unrelated", NEXT, &first, &second];
            assert_eq!(router.keys(), listed);
            assert!(!router.serves(OPERATOR));
            assert!(!hub_key_works(&router).await);

            // Again with the revoked key, as a setup that only replaces the management key does, then with the new one.
            for (client_key, works) in [(OPERATOR, false), (NEXT, true)] {
                let (answer, body) = post_setup_with(app, &url, client_key).await;
                assert_eq!(answer, StatusCode::OK, "{body}");
                tick().await;
                assert_eq!(router.keys(), listed);
                assert!(!router.serves(OPERATOR));
                assert_eq!(hub_key_works(&router).await, works);
            }
            for key in listed {
                assert!(router.serves(key));
            }

            // The last node keys end on a list that holds nothing else. That closes it, and lets nobody back in.
            replace(&[&first, &second]);
            for name in ["first", "second"] {
                db::delete_role(name, "app-dev").await.unwrap();
            }
            tick().await;
            recorded(0).await;
            for key in ["anyone", OPERATOR, NEXT, &first, &second] {
                assert!(!router.serves(key));
            }
        })
        .await;
}

/// The router was open until the first node key. An operator who gives the Hub another client key in the setup alone, as
/// the open router allowed, keeps a key that works.
#[tokio::test]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_another_client_key_in_the_setup_succeeds_the_one_the_router_lists() {
    let node = Following::start().await;
    let (router, url) = Cliproxy::start(None).await;
    node.app
        .scope(async || {
            let app = &node.app;
            crate::api::extensions::enable("ai-router").await.unwrap();
            let (status, body) = post_setup(app, &url).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            let (status, body) = post_setup_with(app, &url, "second-key").await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert!(router.serves("anyone"), "nothing closes it yet");

            node.enroll().await;
            until("the node's router key", || node.ready()).await;
            assert!(router.serves("second-key") && !router.serves("anyone"));
            assert!(hub_key_works(&router).await);
            let (status, body) = post_setup_with(app, &url, "third-key").await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert!(router.serves("third-key"));
            assert!(hub_key_works(&router).await);

            // A router that cannot list it refuses the setup, so the Hub keeps the key it has.
            router.leaves();
            let (status, body) = post_setup_with(app, &url, "fourth-key").await;
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
            assert_eq!(body["error"]["code"], "ai_router.node_keys_unavailable");
            assert!(!body.to_string().contains("fourth-key"));
            *router.away.lock().unwrap() = None;
            assert!(hub_key_works(&router).await);
            assert!(!router.holds("fourth-key"));
        })
        .await;
}

/// The Hub holds no node key, and the operator of the router lists its clients. One failed request must not cost the Hub
/// its own key.
#[tokio::test]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_the_hubs_key_without_node_keys_survives_a_failed_client_key_change() {
    const NEXT: &str = "operator-next-key";
    let live = Following::start().await;
    let (router, url) = Cliproxy::start(Some(&["unrelated", OPERATOR])).await;
    live.app
        .scope(async || {
            let app = &live.app;
            crate::api::extensions::enable("ai-router").await.unwrap();
            let (status, body) = post_setup(app, &url).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert!(hub_key_works(&router).await);

            router.leaves();
            let (status, body) = post_setup_with(app, &url, NEXT).await;
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
            assert_eq!(body["error"]["code"], "ai_router.node_keys_unavailable");
            *router.away.lock().unwrap() = None;
            tick().await;
            assert_eq!(router.keys(), ["unrelated", OPERATOR]);
            assert!(hub_key_works(&router).await);

            let (status, body) = post_setup_with(app, &url, NEXT).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            tick().await;
            assert_eq!(router.keys(), ["unrelated", OPERATOR, NEXT]);
            assert_eq!(node_keys().await, 0);
            // The operator ends the old key, and it stays ended.
            *router.keys.lock().unwrap() = Some(vec!["unrelated".into(), NEXT.into()]);
            tick().await;
            assert!(!router.serves(OPERATOR));
            assert!(hub_key_works(&router).await);
        })
        .await;
}

/// A setup that is not saved grants nothing at the router: not when the snapshot bucket fails before it, and not when the
/// Hub cannot save it, or stops, after the router took the key.
#[tokio::test]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_a_client_key_whose_setup_failed_ends_at_the_router() {
    use async_nats::jetstream::{self, kv};
    const BUCKET: &str = "orbit_ai_router_snapshot";
    const NEXT: &str = "operator-next-key";
    let node = Following::start().await;
    let (router, url) = Cliproxy::start(Some(&["unrelated", OPERATOR])).await;
    node.app
        .scope(async || {
            let app = &node.app;
            crate::api::extensions::enable("ai-router").await.unwrap();
            let (status, body) = post_setup(app, &url).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            node.enroll().await;
            until("the node's router key", || node.ready()).await;
            let first = router.keys()[2].clone();
            let kept = ["unrelated", OPERATOR, &first];
            let unchanged = async |why: &str| {
                tick().await;
                recorded(1).await;
                assert_eq!(router.keys(), kept, "{why}");
                assert!(!router.serves(NEXT), "{why}");
                assert!(hub_key_works(&router).await, "{why}");
            };

            // A bucket of another shape cannot be confirmed.
            let js = jetstream::new(node.live.hub.clone());
            js.delete_key_value(BUCKET).await.unwrap();
            js.create_key_value(kv::Config {
                bucket: BUCKET.into(),
                history: 5,
                ..Default::default()
            })
            .await
            .unwrap();
            let writes = *router.version.lock().unwrap();
            let (status, body) = post_setup_with(app, &url, NEXT).await;
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
            assert_eq!(body["error"]["code"], "ai_router.snapshot_unavailable");
            assert_eq!(*router.version.lock().unwrap(), writes, "nothing was written");
            unchanged("the bucket failed").await;
            js.delete_key_value(BUCKET).await.unwrap();

            // The router takes the key, and then the Hub cannot save the setup.
            sql("CREATE TRIGGER stopped BEFORE UPDATE ON ai_router_setups
                 BEGIN SELECT RAISE(ABORT, 'stopped'); END")
            .await;
            let writes = *router.version.lock().unwrap();
            let (status, body) = post_setup_with(app, &url, NEXT).await;
            assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
            assert!(!body.to_string().contains(NEXT));
            assert!(*router.version.lock().unwrap() > writes);
            unchanged("the setup was not saved").await;
            sql("DROP TRIGGER stopped").await;

            // The router took the key, and its answer or the Hub was lost before anything else happened.
            db::sql(
                "INSERT INTO ai_router_node_keys (nats_key, router_key, created_at) VALUES ('', ?1, '')",
            )
            .unwrap()
            .bind(encrypted(NEXT).await)
            .statement()
            .await
            .unwrap();
            router.keys.lock().unwrap().as_mut().unwrap().push(NEXT.into());
            // A retry takes the attempt over.
            let (status, body) = post_setup_with(app, &url, NEXT).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            tick().await;
            assert_eq!(node_keys().await, 1);
            assert_eq!(router.keys(), ["unrelated", OPERATOR, &first, NEXT]);
            assert!(hub_key_works(&router).await);
        })
        .await;
}

/// Setting the same router up again changes nothing for a node. Every message to all nodes has each fetch its whole state,
/// so only the Hub's start, another router and the switch send one.
#[tokio::test]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_only_a_change_for_every_node_has_them_all_ask_again() {
    use futures::StreamExt as _;
    let node = Following::start().await;
    let (router, url) = Cliproxy::start(Some(&[OPERATOR])).await;
    let (_next, next_url) = Cliproxy::start(Some(&[OPERATOR])).await;
    node.app
        .scope(async || {
            let app = &node.app;
            // Announcements, updates and the nodes' own requests, in the order the broker had them.
            let mut heard = node
                .live
                .hub
                .subscribe(format!("{PREFIX}.>"))
                .await
                .unwrap();
            let mut settled = async || {
                let mut seen = [0_usize; 3];
                // A background check of the node keys can still be on its way.
                loop {
                    let next = tokio::time::timeout(Duration::from_millis(700), heard.next());
                    let Ok(message) = next.await else {
                        return seen;
                    };
                    let subject = message.unwrap().subject;
                    if subject.as_str() == access_changed(PREFIX) {
                        seen[0] += 1;
                    } else if subject.ends_with(".model_access_updates") {
                        seen[1] += 1;
                    } else if subject.ends_with(".model_access") {
                        seen[2] += 1;
                    }
                }
            };
            crate::extensions::reconcile_runtime("ai-router").await;
            assert_eq!(settled().await, [1, 0, 0], "the Hub starts");
            node.enroll().await;
            crate::api::extensions::enable("ai-router").await.unwrap();
            let (status, body) = post_setup(app, &url).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            until("the node's router key", || node.ready()).await;
            let [announced, ..] = settled().await;
            assert_eq!(announced, 1, "the Hub serves models now");

            let keys = router.keys();
            for _ in 0..2 {
                let (status, body) = post_setup(app, &url).await;
                assert_eq!(status, StatusCode::OK, "{body}");
            }
            // Neither does another client key of the Hub concern a node, nor a switch that is on already.
            let (status, body) = post_setup_with(app, &url, "operator-next-key").await;
            assert_eq!(status, StatusCode::OK, "{body}");
            crate::api::extensions::enable("ai-router").await.unwrap();
            assert_eq!(settled().await, [0, 0, 0]);
            assert!(node.ready() && router.holds(&keys[1]));

            crate::api::extensions::disable("ai-router").await.unwrap();
            until("no router is loaded", || !node.ready()).await;
            let [announced, _, asked] = settled().await;
            assert_eq!((announced, asked), (1, 1), "the switch goes off");
            crate::api::extensions::enable("ai-router").await.unwrap();
            until("the router is back", || node.ready()).await;
            assert_eq!(settled().await[0], 1, "the switch goes on");
            let (status, body) = post_setup(app, &next_url).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(settled().await[0], 1, "another router");
            assert!(node.ready());

            // A node that asks while the setup is another one gets that state. The announced one coming back is news to it.
            let hub = Hub::of(app).await;
            db::extensions::set("ai-router", false).await.unwrap();
            let state = (hub.fixture.state)(&*hub.host, "first").await.unwrap();
            assert!(state.router.is_none() && !state.router_pending);
            db::extensions::set("ai-router", true).await.unwrap();
            crate::extensions::reconcile_runtime("ai-router").await;
            assert_eq!(settled().await[0], 1);
        })
        .await;
}

/// What an agent at `60f6ad36` decodes, field by field. It has a default for the guard of a held credential and none for
/// that of an answer to its own request.
mod previous_agent {
    use std::{
        collections::{BTreeMap, BTreeSet},
        net::SocketAddr,
    };

    #[derive(serde::Deserialize)]
    pub(super) struct Held {
        pub(super) digest: String,
    }

    #[derive(serde::Deserialize)]
    pub(super) struct AccessState {
        pub(super) version: orbit_ai_forwarder::AccessVersion,
        #[serde(default)]
        pub(super) origin: Option<SocketAddr>,
        pub(super) router: Option<orbit_ai_forwarder::SealedRouter>,
        pub(super) router_pending: bool,
        pub(super) credentials: BTreeMap<i64, Held>,
        #[serde(default)]
        pub(super) unissued: BTreeMap<i64, bool>,
        pub(super) instances: BTreeSet<i64>,
    }

    #[derive(serde::Deserialize)]
    pub(super) struct AccessUpdate {
        pub(super) version: orbit_ai_forwarder::AccessVersion,
        pub(super) change: AccessChange,
    }

    #[derive(serde::Deserialize)]
    #[serde(tag = "change", rename_all = "snake_case")]
    pub(super) enum AccessChange {
        Router {},
        Issued { instance_id: i64, credential: Held },
        Revoked { instance_id: i64 },
        Resync,
    }

    #[derive(Debug, serde::Deserialize, PartialEq)]
    #[serde(tag = "decision", rename_all = "snake_case")]
    pub(super) enum CredentialDecision {
        Issued {
            instance_id: i64,
            credential: String,
            guarded: bool,
        },
        Verified {
            instance_id: i64,
            guarded: bool,
        },
        Unissued {
            instance_id: i64,
            guarded: bool,
        },
        Revoked,
        Unknown,
        InstanceDenied,
        Unavailable,
    }
}

/// An agent at `60f6ad36` beside this Hub, for a restricted task Instance that an earlier Hub guarded. It learns that the
/// node forwards models, and reads each answer, update and state. Nobody answers a guard request, and the Hub leaves the
/// earlier Hub's guard record alone.
#[tokio::test]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_an_agent_of_the_previous_release_keeps_its_models_without_any_guard() {
    use orbit_ai_forwarder::{
        CredentialRequest, access_subject, activation_subject, credential_subject,
    };
    use previous_agent::{AccessChange as Change, CredentialDecision as Decision};

    let nats_key = KeyPair::new_user();
    let live = Live::start(&[("first", &nats_key)]).await;
    let nats = live.hub.clone();
    let origin: std::net::SocketAddr = "10.44.0.1:8080".parse().unwrap();
    let app = crate::app::testing_builder(move |state| {
        state.nats = nats.clone();
        state.subject_prefix = PREFIX.into();
        state.node_http_address = Some(origin);
    })
    .create();
    let agent = async_nats::ConnectOptions::with_nkey(nats_key.seed().unwrap())
        .custom_inbox_prefix(orbit_proto::subject::inbox("first"))
        .connect(&live.url)
        .await
        .unwrap();
    let (_router, url) = Cliproxy::start(Some(&[OPERATOR])).await;
    app.scope(async || {
        node("first", "10.44.0.41").await;
        credentials("first", &nats_key).await;
        let instance = async |name: &str| {
            orbit_hub_test_support::instance_on("first", name, "laravel-app", "active").await
        };
        let (task, fresh) = (instance("task").await, instance("fresh").await);
        db::instances::restrict_guest(task, db::instances::RestrictedGuestOwner::Task)
            .await
            .unwrap();
        db::sql("INSERT INTO ai_router_guarded_instances (instance_id) VALUES (?1)")
            .unwrap()
            .bind(task)
            .statement()
            .await
            .unwrap();
        setup(&url).await;
        let mut updates = agent
            .subscribe(access_updates(PREFIX, "first"))
            .await
            .unwrap();
        agent.flush().await.unwrap();
        crate::api::extensions::enable("ai-router").await.unwrap();
        // A socket flush can finish before the broker processed the Hub's subscriptions.
        live.hub
            .request("$JS.API.INFO", Default::default())
            .await
            .unwrap();
        let ask = async |subject: String, payload: Vec<u8>| {
            let reply = tokio::time::timeout(LIMIT, agent.request(subject, payload.into()));
            reply.await.unwrap().unwrap().payload
        };
        let decide = async |request: CredentialRequest| {
            let request = serde_json::to_vec(&request).unwrap();
            let answer = ask(credential_subject(PREFIX, "first"), request).await;
            serde_json::from_slice::<Decision>(&answer).unwrap()
        };
        let mut change = async || {
            let message = tokio::time::timeout(LIMIT, updates.next()).await;
            let payload = message.unwrap().unwrap().payload;
            serde_json::from_slice::<previous_agent::AccessUpdate>(&payload).unwrap()
        };
        // Any answer says that the node forwards models.
        let active = ask(activation_subject(PREFIX, "first"), Vec::new()).await;
        assert!(active.is_empty());

        // The credential reaches it as an update first.
        let unknown = InstanceCredential::new(format!("instance-{fresh}.{}", "A".repeat(43)));
        let unissued = Decision::Unissued {
            instance_id: fresh,
            guarded: false,
        };
        let verify = CredentialRequest::Verify {
            credential: unknown,
        };
        assert_eq!(decide(verify).await, unissued);
        let decision = decide(CredentialRequest::Fetch { instance_id: task }).await;
        let Decision::Issued {
            instance_id,
            credential,
            guarded: false,
        } = decision
        else {
            panic!("{decision:?}");
        };
        assert_eq!(instance_id, task);
        let credential = InstanceCredential::new(credential);
        let update = loop {
            let update = change().await;
            if !matches!(update.change, Change::Router {} | Change::Resync) {
                break update;
            }
        };
        assert!(
            matches!(update.change, Change::Issued { instance_id, credential: held }
            if instance_id == task && held.digest == credential.digest())
        );

        // Then in its complete state, also when the record still carries the old tag.
        sql("UPDATE ai_router_instance_credentials SET guarded = 1").await;
        let verify = || CredentialRequest::Verify {
            credential: credential.clone(),
        };
        let verified = Decision::Verified {
            instance_id: task,
            guarded: false,
        };
        assert_eq!(decide(verify()).await, verified);
        let payload = ask(access_subject(PREFIX, "first"), Vec::new()).await;
        let state: previous_agent::AccessState = serde_json::from_slice(&payload).unwrap();
        assert_eq!(state.version.hub, update.version.hub);
        assert!(state.version.revision > update.version.revision);
        assert_eq!(state.origin, Some(origin));
        assert!(state.router.is_some_and(|router| router.url == url) || state.router_pending);
        assert_eq!(state.instances, [task, fresh].into());
        assert_eq!(state.credentials.len(), 1);
        assert_eq!(state.credentials[&task].digest, credential.digest());
        assert!(state.unissued.is_empty(), "only a Mac has placeholders");

        // The Hub serves no guard, and keeps none at the broker.
        for guard in ["guards", "task_guard"] {
            let subject = format!("{PREFIX}.agent.first.ai_router_{guard}");
            let error = live.hub.request(subject, Default::default()).await;
            let kind = error.unwrap_err().kind();
            assert_eq!(kind, async_nats::RequestErrorKind::NoResponders, "{guard}");
        }
        let mut streams = async_nats::jetstream::new(live.hub.clone()).stream_names();
        while let Some(stream) = streams.next().await {
            let stream = stream.unwrap();
            assert!(!stream.contains("guard"), "{stream}");
        }

        // A destroy still ends the access, and leaves the earlier Hub's record alone.
        teardown(task).await;
        let revoked = loop {
            if let Change::Revoked { instance_id } = change().await.change {
                break instance_id;
            }
        };
        assert_eq!(revoked, task);
        assert_eq!(decide(verify()).await, Decision::Revoked);
        let fetch = CredentialRequest::Fetch { instance_id: task };
        assert_eq!(decide(fetch).await, Decision::Revoked);
        let marked = db::sql("SELECT count(*) FROM ai_router_guarded_instances")
            .unwrap()
            .scalar::<i64>()
            .await
            .unwrap();
        assert_eq!(marked, Some(1));
    })
    .await;
}

/// A Hub at `60f6ad36`, played back from what it sent, answers a node of this release once, replaces a credential and goes
/// away while the broker stays up. The node keeps sending models straight to the router, however often it asks in vain. What the Hub says when it
/// is back counts at once.
#[tokio::test]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_a_node_keeps_its_way_to_the_router_while_the_hub_is_away() {
    use futures::StreamExt as _;
    let node = Following::start().await;
    let hub = &node.live.hub;
    let asked = orbit_ai_forwarder::access_subject(PREFIX, "first");
    let mut requests = hub.subscribe(asked.clone()).await.unwrap();
    hub.request("$JS.API.INFO", "".into()).await.unwrap();
    let (client, access) = (node.client.clone(), Arc::clone(&node.access));
    let connection = node.connection.clone();
    tokio::spawn(async move {
        let open = |sealed: &str| sealed.strip_prefix("sealed:").map(str::to_owned);
        follow_access(&client, PREFIX, "first", connection, &access, &open).await
    });
    let answer = async |requests: &mut async_nats::Subscriber, state: String| {
        let request = tokio::time::timeout(LIMIT, requests.next()).await;
        let reply = request.unwrap().unwrap().reply.unwrap();
        hub.publish(reply, state.into()).await.unwrap();
    };
    let recorded =
        include_str!("../../../ai-forwarder/testdata/60f6ad36/access-state.json").to_owned();
    answer(&mut requests, recorded.clone()).await;
    let [first, key] =
        ["A", "B"].map(|c| InstanceCredential::new(format!("instance-7.{}", c.repeat(43))));
    until("the recorded state", || node.admits(&first)).await;
    let origin = Some("10.44.0.1:8080".parse().unwrap());
    assert_eq!(node.access.origin(), origin);
    let issued = include_str!("../../../ai-forwarder/testdata/60f6ad36/access-issued.json");
    hub.publish(access_updates(PREFIX, "first"), issued.into())
        .await
        .unwrap();
    until("the recorded update", || node.admits(&key)).await;
    let unknown = Upstream::Refused(CredentialDecision::Unknown);
    assert_eq!(node.upstream(&first), unknown);

    requests.unsubscribe().await.unwrap();
    hub.publish(access_changed(PREFIX), "".into())
        .await
        .unwrap();
    // Longer than the pause between two attempts.
    for _ in 0..25 {
        assert!(node.admits(&key) && node.ready());
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    let mut requests = hub.subscribe(asked).await.unwrap();
    let mut back: serde_json::Value = serde_json::from_str(&recorded).unwrap();
    back["credentials"] = json!({});
    answer(&mut requests, back.to_string()).await;
    let revoked = Upstream::Refused(CredentialDecision::Revoked);
    until("the revocation", || node.upstream(&key) == revoked).await;
}

/// Whether the node on the bus gets what `ask` stands for, and its state.
async fn over_bus(agent: &orbit_bus_client::Client, node: &str) -> (bool, AccessState) {
    let node = &crate::live_bus::identity(node).await;
    let subject = |what| orbit_bus_proto::fleet::to_hub(what, node);
    let forwards = subject(orbit_proto::ask::MODEL_FORWARDING);
    let forwards = agent.call(&forwards, Vec::new().into(), LIMIT).await;
    let refused = forwards
        .as_ref()
        .err()
        .and_then(orbit_bus_client::Error::code);
    assert!(matches!(refused, None | Some(orbit_hub_core::asks::DENIED)));
    let state = subject(orbit_proto::ask::MODEL_ACCESS);
    let state = agent.call(&state, Vec::new().into(), LIMIT).await.unwrap();
    (forwards.is_ok(), serde_json::from_slice(&state).unwrap())
}

/// The broker goes away for good while models are served, and the operator switches them off and on again. Both requests wait for
/// NATS. A node on the message bus hears of each switch at once, and reads what counts then. As long as NATS runs, nobody there
/// hears of a switch before the Hub answers as it says.
#[tokio::test]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_the_switch_reaches_the_bus_while_nats_is_away() {
    use crate::live_bus::{LiveBus, eventually, identity};
    use orbit_ai_forwarder::{activation_changed, activation_subject};
    use orbit_bus_client::client::{Delivery, Event};

    let nats = crate::bus::test_nats::Nats::start().await;
    let (hub, client) = (nats.connect().await, nats.connect().await);
    let app = crate::app::testing_builder(move |state| state.nats = hub.clone()).create();
    let (_router, url) = Cliproxy::start(Some(&[OPERATOR])).await;
    app.scope(async || {
        let s = (*app.resolve::<crate::AppState>().await).clone();
        let prefix = &s.subject_prefix;
        let bus = LiveBus::serving(&s).await;
        node("first", "10.44.0.41").await;
        db::access::set_address("first", Some("10.44.0.41"))
            .await
            .unwrap();
        // A node on the bus finished its move, so NATS has it as its identity too.
        db::node_wire::test_moved("first").await;
        let id = identity("first").await;
        let agent = bus.join(&s, "first").await;
        let mut notices = agent
            .subscribe(&format!("node.{id}.notice.model-access"))
            .await
            .unwrap();
        let mut heard = async || {
            let next = async {
                while !matches!(
                    notices.next().await.unwrap(),
                    Event::Item(Delivery::Message { .. })
                ) {}
            };
            tokio::time::timeout(LIMIT, next).await.expect("no notice");
        };
        crate::api::extensions::enable("ai-router").await.unwrap();
        let (status, body) = post_setup(&app, &url).await;
        assert_eq!(status, StatusCode::OK, "{body}");

        // On NATS a node asks when it hears of the switch, and the answer is there already.
        // What the Hub told until now is out of the way first.
        s.nats.flush().await.unwrap();
        let mut switched = client.subscribe(activation_changed(prefix)).await.unwrap();
        let inbox = orbit_proto::subject::inbox(&id);
        let mut answers = client.subscribe(format!("{inbox}.>")).await.unwrap();
        client.flush().await.unwrap();
        let mut forwards = async || {
            tokio::time::timeout(LIMIT, switched.next())
                .await
                .unwrap()
                .unwrap();
            let (ask, reply) = (activation_subject(prefix, &id), format!("{inbox}.active"));
            client
                .publish_with_reply(ask, reply, "".into())
                .await
                .unwrap();
            let answer = tokio::time::timeout(Duration::from_secs(1), answers.next()).await;
            // The broker itself says when nobody listens.
            answer.is_ok_and(|answer| answer.unwrap().status.is_none())
        };
        crate::api::extensions::disable("ai-router").await.unwrap();
        assert!(!forwards().await);
        crate::api::extensions::enable("ai-router").await.unwrap();
        assert!(forwards().await);
        eventually(async || {
            let (forwards, state) = over_bus(&agent, "first").await;
            forwards && state.router.is_some()
        })
        .await;

        drop(nats);
        let down = async_nats::connection::State::Disconnected;
        eventually(async || s.nats.connection_state() == down).await;
        // What the switches before told. Nothing comes after it by itself.
        while tokio::time::timeout(Duration::from_millis(500), heard())
            .await
            .is_ok()
        {}
        let mut waiting = Vec::new();
        for on in [false, true, false] {
            waiting.push(laravel::task::spawn(async move {
                let switched = if on {
                    crate::api::extensions::enable("ai-router").await
                } else {
                    crate::api::extensions::disable("ai-router").await
                };
                switched.map(drop).map_err(|error| error.code)
            }));
            heard().await;
            let (forwards, state) = over_bus(&agent, "first").await;
            assert_eq!((forwards, state.router.is_some()), (on, on));
        }
        assert_eq!(s.nats.connection_state(), down, "NATS never came back");
        assert!(
            waiting.iter().any(|request| !request.is_finished()),
            "no switch waited for NATS"
        );
        waiting.iter().for_each(|request| request.abort());
    })
    .await;
}
