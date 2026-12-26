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
    away: Mutex<bool>,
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
        self.away
            .lock()
            .unwrap()
            .then_some(StatusCode::SERVICE_UNAVAILABLE)
    }

    async fn list(State(router): Shared, headers: HeaderMap) -> axum::response::Response {
        if let Some(refused) = router.refused(&headers) {
            return refused.into_response();
        }
        match router.keys.lock().unwrap().clone() {
            Some(keys) => (router.etag(), Json(keys)).into_response(),
            None => (StatusCode::NOT_FOUND, Json(json!({"error": "not_found"}))).into_response(),
        }
    }

    async fn config(State(router): Shared, headers: HeaderMap) -> axum::response::Response {
        assert!(router.refused(&headers).is_none());
        (router.etag(), Json(json!({"config-version": 8}))).into_response()
    }

    async fn replace(
        State(router): Shared,
        headers: HeaderMap,
        Json(keys): Json<Vec<String>>,
    ) -> axum::response::Response {
        if let Some(refused) = router.refused(&headers) {
            return refused.into_response();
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

/// Runs the extension's periodic key check.
async fn tick() {
    for extension in crate::extensions::registry().iter() {
        if extension.slug() == "ai-router" {
            for work in extension.scheduled_work() {
                (work.tick)().await.unwrap();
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

    *router.away.lock().unwrap() = true;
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

    *router.away.lock().unwrap() = false;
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

/// A node over the live broker: the real follower and the real forwarder, on the Hub's own answers.
#[tokio::test]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_a_node_follows_its_credentials_and_reaches_the_router_without_the_hub() {
    const PREFIX: &str = "alt";
    let nats_key = KeyPair::new_user();
    let live = Live::start(&[("first", &nats_key)]).await;
    let (router, url) = Cliproxy::start(Some(&[OPERATOR])).await;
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
    let access = Arc::new(Access::default());

    let (next_router, next_url) = Cliproxy::start(Some(&[OPERATOR])).await;
    let held = app
        .scope(async || {
            node("first", "10.44.0.41").await;
            db::set_nats_key("first", &nats_key.public_key())
                .await
                .unwrap();
            // New NATS credentials take the seal key along; the next heartbeat brings the node's own.
            let seal = SealKey::generate();
            db::record_seal_key("first", &seal.public()).await.unwrap();
            let default =
                orbit_hub_test_support::instance_on("first", "shop", "laravel-app", "active").await;
            let task =
                orbit_hub_test_support::instance_on("first", "task", "laravel-app", "active").await;
            // A task Instance is restricted. It has no guard and needs none.
            db::instances::restrict_guest(task).await.unwrap();
            setup(&url).await;
            let hub = Hub::of(&app).await;

            // The node is up before the Hub answers: it asks again until it does.
            let follower = {
                let (client, access) = (client.clone(), Arc::clone(&access));
                tokio::spawn(async move {
                    let open =
                        move |sealed: &str| String::from_utf8(seal.open_sealed(sealed).ok()?).ok();
                    follow(&client, PREFIX, "first", connection, &access, &open).await
                })
            };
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

            let node = CredentialClient::new(client.clone(), PREFIX, "first");
            let fetch = async |id: i64| match node.fetch(id).await {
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
            assert_eq!(node.fetch(task).await, CredentialDecision::Revoked);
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
            let s = state(&app).await;
            let (status, body) = call(
                &s,
                Method::POST,
                "/api/v1/ai-router",
                Some(json!({
                    "cliproxy_url": next_url, "cliproxy_management_key": MANAGEMENT,
                })),
            )
            .await;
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
            drop(follower);
            (default, kept)
        })
        .await;

    // The Hub and its broker are gone. The node keeps serving the Instance it has.
    drop((app, live));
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
