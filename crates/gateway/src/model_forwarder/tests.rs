use std::{net::SocketAddr, time::Duration};

use axum::{
    Extension, Json, Router,
    body::{Body, Bytes},
    extract::{ConnectInfo, DefaultBodyLimit, RawQuery},
    http::{HeaderMap, Method, StatusCode, header},
    routing::{get, post},
};
use futures::{FutureExt as _, StreamExt as _};
use laravel::{crypt::Encrypted, model::FillValue};
use orbit_ai_forwarder::{
    Forwarder, GuardStore, PORT, RELAY_PATH, TaskGuardClient, activation_changed,
    activation_subject, connection_options, container_environment, follow, node_proof, placeholder,
    snapshot_subject,
};
use serde_json::{Value, json};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::{oneshot, watch},
    time::timeout,
};
use tower::ServiceExt as _;

use super::*;
use crate::{api::tests::GatewayRequests as _, db, nats_auth::tests::Live};

const NODE: &str = "model-node";
const PROD_NODE: &str = "prod-node";
const KEY: &str = "fixture-cliproxy-client";
const GROK: &str = "grok-build";
const OTHER: &str = "other-model";
const CODEX_QUERY: &str = "client_version=0.177.1";
const LIMIT: Duration = Duration::from_secs(8);

async fn bind() -> TcpListener {
    TcpListener::bind("127.0.0.1:0").await.unwrap()
}

/// Establish one actual NATS connection, then pause dialing until a KV update has happened offline.
async fn relay_nats(
    listener: TcpListener,
    upstream: SocketAddr,
    disconnect: oneshot::Receiver<()>,
    resume: oneshot::Receiver<()>,
) {
    let (mut client, _) = listener.accept().await.unwrap();
    let mut server = TcpStream::connect(upstream).await.unwrap();
    tokio::select! {
        result = tokio::io::copy_bidirectional(&mut client, &mut server) => {
            panic!("NATS disconnected early: {result:?}");
        }
        result = disconnect => result.unwrap(),
    }
    drop((client, server));
    resume.await.unwrap();
    let (mut client, _) = listener.accept().await.unwrap();
    let mut server = TcpStream::connect(upstream).await.unwrap();
    tokio::io::copy_bidirectional(&mut client, &mut server)
        .await
        .unwrap();
}

fn assert_router_key(headers: &HeaderMap) {
    assert_eq!(headers["authorization"], format!("Bearer {KEY}"));
    assert!(!headers.contains_key(NODE_PROOF));
}

async fn expect_operation(app: &laravel::Application, operation: &Value, kind: &str) {
    assert_eq!(operation["kind"], kind, "{operation}");
    let id = operation["id"].as_str().unwrap().parse().unwrap();
    let host = app.resolve::<dyn orbit_extension::Host>().await;
    let done = host.wait_operation(id, LIMIT).await.unwrap();
    assert_eq!(
        done.status,
        orbit_extension::OperationStatus::Succeeded,
        "{done:?}"
    );
}

#[tokio::test]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_bridge_models_and_grok_follow_gateway_guard_pushes_and_reconnect() {
    let key = nkeys::KeyPair::new_user();
    let prod_key = nkeys::KeyPair::new_user();
    let live = Live::start(&[(NODE, &key), (PROD_NODE, &prod_key)]).await;
    // The test auth callout expects alt, and the HTTP relay checks the application's prefix.
    let prefix = "alt";
    let nats = live.gateway.clone();
    let gateway = bind().await;
    let relay_address = gateway.local_addr().unwrap();
    let app = crate::app::testing_mcp_with(move |state| {
        state.nats = nats.clone();
        state.subject_prefix = prefix.into();
        state.node_http_address = Some(relay_address);
        let agent = crate::bus::fake::Agent::new(|kind, _| {
            assert_eq!(kind, orbit_proto::action::INSTANCE_DESTROY);
            Ok(json!({"removed": true}))
        });
        state.bus =
            std::sync::Arc::new(crate::bus::Bus::new(nats.clone(), prefix).with_agent(agent));
    });
    app.scope(async || {
        let state = app.resolve::<AppState>().await;
        let peer: SocketAddr = "10.44.0.42:1234".parse().unwrap();
        let now = chrono::Utc::now();
        db::insert_node(NODE, "10.44.0.42", &["app-dev".into()], now).await.unwrap();
        db::access::set_address(NODE, Some("10.44.0.42")).await.unwrap();
        db::set_role(NODE, "app-dev", "active", now).await.unwrap();
        db::set_nats_key(NODE, &key.public_key()).await.unwrap();
        crate::presence::test_seen(NODE, "0.1.0", now).await.unwrap();
        db::record_seal_key(NODE, &state.bus.agent().unwrap().seal_key(NODE)).await.unwrap();
        db::insert_node(PROD_NODE, "10.44.0.43", &["app-prod".into()], now).await.unwrap();
        db::access::set_address(PROD_NODE, Some("10.44.0.43")).await.unwrap();
        db::set_role(PROD_NODE, "app-prod", "active", now).await.unwrap();
        db::set_nats_key(PROD_NODE, &prod_key.public_key()).await.unwrap();
        crate::presence::test_seen(PROD_NODE, "0.1.0", now).await.unwrap();
        let instance_id = orbit_gateway_test_support::instance_on(NODE, "task-guard", "laravel-app", "active").await;
        let container = format!("instance-{instance_id}");

        let upstream = bind().await;
        let upstream_addr = upstream.local_addr().unwrap();
        let upstream_http = Router::new()
            .route("/proxy/v1/models", get(async |headers: HeaderMap, RawQuery(query): RawQuery| {
                assert_router_key(&headers);
                // Codex asks for its own catalogue format with its version.
                Json(match query.as_deref() {
                    None => json!({"object": "list", "data": [{"id": GROK}, {"id": OTHER}]}),
                    Some(CODEX_QUERY) => json!({"models": [
                        {"slug": GROK, "display_name": "Grok"},
                        {"slug": OTHER, "display_name": "Other"},
                    ]}),
                    Some(other) => panic!("unexpected model list query {other}"),
                })
            }))
            .route("/proxy/v1/chat/completions", post(async |headers: HeaderMap, Json(body): Json<Value>| {
                assert_router_key(&headers);
                assert_eq!(body["model"], GROK);
                (
                    [("content-type", "text/event-stream")],
                    "data: {\"model\":\"grok-build\"}\n\ndata: [DONE]\n\n",
                )
            }));
        let upstream = tokio::spawn(async move { axum::serve(upstream, upstream_http).await.unwrap() });
        let saved = FillValue::<Encrypted<String>>::fill(KEY.to_owned()).await.unwrap();
        db::sql("INSERT INTO ai_router_setups (id, router_url, management_key, client_key, created_at, updated_at)
                VALUES (1, ?1, ?2, ?2, '', '')").unwrap()
            .bind(format!("http://{upstream_addr}/proxy")).bind(saved)
            .statement().await.unwrap();

        let router = app.clone().into_router().layer(Extension(ConnectInfo(peer)));
        let gateway = tokio::spawn(async move { axum::serve(gateway, router).await.unwrap() });

        let store = GuardStore::open(state.nats.clone(), prefix).await.unwrap();
        let model_policy = |model: &str| [(container.clone(), [model.to_owned()].into())].into();
        store.replace(NODE, model_policy(GROK)).await.unwrap();
        let config_client = async_nats::ConnectOptions::with_nkey(key.seed().unwrap())
            .custom_inbox_prefix(orbit_proto::subject::inbox(NODE))
            .connect(&live.url).await.unwrap();
        let assert_inactive = || async {
            for topic in [snapshot_subject(prefix, NODE), activation_subject(prefix, NODE)] {
                let error = config_client.request(topic, Bytes::new()).await.unwrap_err();
                assert_eq!(error.kind(), async_nats::RequestErrorKind::NoResponders);
            }
        };
        // The Gateway publishes on another connection. Wait for the broker to
        // register the subscription and observe each reconciliation separately.
        let mut updates = config_client.subscribe(activation_changed(prefix)).await.unwrap();
        Live::node_synced(&config_client, NODE).await;
        crate::extensions::reconcile_runtime("ai-router").await;
        timeout(LIMIT, updates.next()).await.unwrap().unwrap();
        assert_inactive().await;
        crate::api::extensions::enable("ai-router").await.unwrap();
        timeout(LIMIT, updates.next()).await.unwrap().unwrap();
        config_client.request(activation_subject(prefix, NODE), Bytes::new()).await.unwrap();
        let prod_client = async_nats::ConnectOptions::with_nkey(prod_key.seed().unwrap())
            .custom_inbox_prefix(orbit_proto::subject::inbox(PROD_NODE))
            .connect(&live.url).await.unwrap();
        for topic in [
            activation_subject(prefix, PROD_NODE),
            snapshot_subject(prefix, PROD_NODE),
        ] {
            assert!(
                timeout(Duration::from_millis(400), prod_client.request(topic, Bytes::new()))
                    .await
                    .is_err(),
                "non-app-dev node must not receive AI Router activation or guard snapshots"
            );
        }

        let mut requested = live.gateway.subscribe(snapshot_subject(prefix, NODE)).await.unwrap();
        // Confirm this subscription before the forwarder sends its one initial request.
        live.gateway.request("$JS.API.INFO", Bytes::new()).await.unwrap();
        let nats_bridge = bind().await;
        let nats_address = nats_bridge.local_addr().unwrap();
        let upstream_address = live.url.strip_prefix("nats://").unwrap().parse().unwrap();
        let (disconnect, dropped) = oneshot::channel();
        let (reconnect, resume) = oneshot::channel();
        let transport = tokio::spawn(relay_nats(nats_bridge, upstream_address, dropped, resume));

        let seed = key.seed().unwrap();
        let (options, connection) = connection_options(
            seed.clone(),
            orbit_proto::subject::inbox(NODE),
            std::sync::Arc::default(),
        );
        let client = options.ignore_discovered_servers().connect(format!("nats://{nats_address}")).await.unwrap();
        let task_guards = TaskGuardClient::new(client.clone(), prefix, NODE);
        let (current, mut snapshot) = watch::channel(None);
        let watcher = tokio::spawn(async move { follow(&client, prefix, NODE, connection, current).await });
        timeout(LIMIT, requested.next()).await.unwrap().unwrap();
        timeout(LIMIT, snapshot.wait_for(|s| s.as_ref().is_some_and(|s| s.guards.revision == 1))).await.unwrap().unwrap();

        let listener = bind().await;
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let token = placeholder(&seed, &container);
        let proof = node_proof(&key, prefix, NODE).unwrap();
        let forwarder = Forwarder::new(seed, &proof, snapshot.clone(), task_guards).unwrap();
        let http = tokio::spawn(forwarder.serve(listener, |ip| ip.is_loopback()));

        let env = container_environment("10.253.7.1".parse().unwrap(), &token);
        assert!(env.contains(&format!("GROK_MODELS_BASE_URL=http://10.253.7.1:{PORT}/v1")));
        assert!(!env.contains("XAI_API_KEY"));
        assert!(!env.contains(KEY));
        let command = env.lines().find_map(|line| line.strip_prefix("GROK_AUTH_PROVIDER_COMMAND='"))
            .unwrap().strip_suffix('\'').unwrap();
        let variable = env.lines().find_map(|line| line.strip_prefix("ROUTER_TOKEN=")).unwrap();
        let auth = std::process::Command::new("/bin/sh").args(["-c", command])
            .env("ROUTER_TOKEN", variable).output().unwrap();
        assert!(auth.status.success());
        let bearer = String::from_utf8(auth.stdout).unwrap();
        assert_eq!(bearer, token);

        #[expect(clippy::disallowed_methods, reason = "loopback test HTTP client")]
        let web = reqwest::Client::builder()
            .no_proxy()
            .timeout(LIMIT)
            .build()
            .unwrap();
        let catalog = || web.get(format!("{origin}/v1/models")).bearer_auth(&bearer);
        let codex_catalog = || web.get(format!("{origin}/v1/models?{CODEX_QUERY}")).bearer_auth(&bearer);
        let completion = || web.post(format!("{origin}/v1/chat/completions")).bearer_auth(&bearer)
            .json(&json!({"model": GROK, "stream": true, "messages": []}));

        let wrong_key = web
            .get(format!("{origin}/v1/models"))
            .bearer_auth("wrong")
            .send()
            .await
            .unwrap();
        assert_eq!(wrong_key.status(), StatusCode::UNAUTHORIZED);
        let direct = web.get(format!("http://{relay_address}{RELAY_PATH}/v1/models"))
            .bearer_auth(&bearer).send().await.unwrap();
        assert_eq!(direct.status(), StatusCode::FORBIDDEN);
        let received = catalog().send().await.unwrap();
        assert_eq!(received.status(), StatusCode::OK);
        assert_eq!(received.json::<Value>().await.unwrap(), json!({"object": "list", "data": [{"id": GROK}]}));
        let codex = codex_catalog().send().await.unwrap();
        assert_eq!(codex.status(), StatusCode::OK);
        assert_eq!(
            codex.json::<Value>().await.unwrap(),
            json!({"models": [{"slug": GROK, "display_name": "Grok"}]}),
            "the node filters Codex's catalogue by slug"
        );
        let other_query = web.get(format!("{origin}/v1/models?limit=5")).bearer_auth(&bearer).send().await.unwrap();
        assert_eq!(other_query.status(), StatusCode::NOT_FOUND);
        let streamed = completion().send().await.unwrap();
        assert_eq!(streamed.status(), StatusCode::OK);
        assert_eq!(streamed.headers()["content-type"], "text/event-stream");
        assert!(streamed.text().await.unwrap().contains("data: [DONE]"));

        timeout(Duration::from_millis(900), async {
            store.replace(NODE, model_policy(OTHER)).await.unwrap();
            snapshot.wait_for(|s| s.as_ref().is_some_and(|s| s.guards.revision == 2)).await.unwrap();
        }).await.expect("a committed KV update reaches the running forwarder in under a second");
        assert!(requested.next().now_or_never().is_none(), "a KV push needs no snapshot request");
        assert_eq!(completion().send().await.unwrap().status(), StatusCode::FORBIDDEN);

        disconnect.send(()).unwrap();
        timeout(LIMIT, snapshot.wait_for(Option::is_none)).await.unwrap().unwrap();
        assert_eq!(catalog().send().await.unwrap().status(), StatusCode::SERVICE_UNAVAILABLE);
        store.replace(NODE, model_policy(GROK)).await.unwrap();
        reconnect.send(()).unwrap();

        timeout(LIMIT, requested.next()).await.unwrap().unwrap();
        timeout(LIMIT, snapshot.wait_for(|s| s.as_ref().is_some_and(|s| s.guards.revision == 3))).await.unwrap().unwrap();
        assert_eq!(completion().send().await.unwrap().status(), StatusCode::OK);
        assert!(requested.next().now_or_never().is_none(), "one snapshot per NATS connection");

        store.replace(NODE, Default::default()).await.unwrap();
        timeout(LIMIT, snapshot.wait_for(|s| s.as_ref().is_some_and(|s| s.guards.revision == 4))).await.unwrap().unwrap();
        const GUARD_PATH: &str = "/api/v1/ai-router/task-guard";
        const GUARD_KIND: &str = "ai_router.task_guard";
        let kv = async_nats::jetstream::new(state.nats.clone())
            .get_key_value(orbit_ai_forwarder::bucket(prefix)).await.unwrap();
        let guard_key = format!("task.{container}");
        let write = app.request(Method::POST, GUARD_PATH).json(json!({
            "instance_id": instance_id, "allowed_models": [GROK], "max_requests": 1,
        })).await;
        assert_eq!(write.status(), StatusCode::ACCEPTED, "{}", write.text());
        expect_operation(&app, &serde_json::from_str::<Value>(&write.text()).unwrap()["data"], GUARD_KIND).await;
        let stored = |payload: Bytes| serde_json::from_slice::<Value>(&payload).unwrap();
        assert_eq!(stored(kv.get(&guard_key).await.unwrap().unwrap()), json!({
            "guard": {"allowed_models": [GROK], "max_requests": 1}, "requests": 0,
        }));
        assert_eq!(catalog().send().await.unwrap().json::<Value>().await.unwrap()["data"], json!([{"id": GROK}]));
        let (first, second) = tokio::join!(completion().send(), completion().send());
        let mut statuses = [first.unwrap().status(), second.unwrap().status()];
        statuses.sort_unstable();
        assert_eq!(statuses, [StatusCode::OK, StatusCode::TOO_MANY_REQUESTS]);

        let patch = app.request(Method::POST, "/mcp").json(json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {
                "name": "ai-router-task-guard", "arguments": {
                    "instance_id": instance_id, "allowed_models": [OTHER], "max_requests": 1,
                },
            },
        })).await;
        let answer: Value = serde_json::from_str(&patch.text()).unwrap();
        assert_eq!(answer["result"]["isError"], false, "{answer}");
        let body: Value = serde_json::from_str(answer["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        expect_operation(&app, &body["operation"], GUARD_KIND).await;
        assert_eq!(stored(kv.get(&guard_key).await.unwrap().unwrap()), json!({
            "guard": {"allowed_models": [OTHER], "max_requests": 1}, "requests": 1,
        }));
        assert_eq!(completion().send().await.unwrap().status(), StatusCode::FORBIDDEN);
        assert_eq!(catalog().send().await.unwrap().json::<Value>().await.unwrap()["data"], json!([{"id": OTHER}]));
        assert_eq!(
            codex_catalog().send().await.unwrap().json::<Value>().await.unwrap()["models"],
            json!([{"slug": OTHER, "display_name": "Other"}]),
            "a task guard filters Codex's catalogue too"
        );
        let exhausted = completion().json(&json!({"model": OTHER})).send().await.unwrap();
        assert_eq!(exhausted.status(), StatusCode::TOO_MANY_REQUESTS);

        for _ in 0..2 {
            let removal = app.request(Method::POST, GUARD_PATH).json(json!({
                "instance_id": instance_id, "remove": true,
            })).await;
            assert_eq!(removal.status(), StatusCode::ACCEPTED, "{}", removal.text());
            expect_operation(&app, &serde_json::from_str::<Value>(&removal.text()).unwrap()["data"], GUARD_KIND).await;
            assert!(kv.get(&guard_key).await.unwrap().is_none());
        }
        assert_eq!(completion().send().await.unwrap().status(), StatusCode::OK);
        let write = app.request(Method::POST, GUARD_PATH).json(json!({
            "instance_id": instance_id, "allowed_models": [],
        })).await;
        assert_eq!(write.status(), StatusCode::ACCEPTED, "{}", write.text());
        expect_operation(&app, &serde_json::from_str::<Value>(&write.text()).unwrap()["data"], GUARD_KIND).await;
        assert!(kv.get(&guard_key).await.unwrap().is_some());
        let teardown = app.request(Method::DELETE, format!("/api/v1/instances/{instance_id}")).await;
        assert_eq!(teardown.status(), StatusCode::ACCEPTED, "{}", teardown.text());
        expect_operation(&app, &serde_json::from_str::<Value>(&teardown.text()).unwrap()["data"], "instance.destroy").await;
        assert!(kv.get(&guard_key).await.unwrap().is_none());
        assert!(db::instances::get(instance_id).await.unwrap().is_none());
        assert_eq!(completion().send().await.unwrap().status(), StatusCode::FORBIDDEN);

        requested.unsubscribe().await.unwrap();
        live.gateway.flush().await.unwrap();
        crate::api::extensions::disable("ai-router").await.unwrap();
        timeout(LIMIT, updates.next()).await.unwrap().unwrap();
        assert_inactive().await;
        crate::api::extensions::enable("ai-router").await.unwrap();
        timeout(LIMIT, updates.next()).await.unwrap().unwrap();
        config_client.request(activation_subject(prefix, NODE), Bytes::new()).await.unwrap();
        let response = app.request(axum::http::Method::DELETE, "/api/v1/ai-router").await;
        assert_eq!(response.status(), StatusCode::OK, "{}", response.text());
        timeout(LIMIT, updates.next()).await.unwrap().unwrap();
        assert_inactive().await;

        for handle in [upstream.abort_handle(), gateway.abort_handle(),
            transport.abort_handle(), watcher.abort_handle(), http.abort_handle()] {
            handle.abort();
        }
    }).await;
}

/// Registers `name` with `platform` and a nats key, optionally holding the active `app-dev` role, and signs its proof.
async fn register(name: &str, platform: &str, app_dev: bool) -> String {
    let key = nkeys::KeyPair::new_user();
    let now = chrono::Utc::now();
    let roles: Vec<String> = if app_dev {
        vec!["app-dev".into()]
    } else {
        vec![]
    };
    db::insert_node(name, "10.44.0.50", &roles, now)
        .await
        .unwrap();
    db::sql("UPDATE nodes SET platform = ?2 WHERE name = ?1")
        .unwrap()
        .bind(name)
        .bind(platform)
        .statement()
        .await
        .unwrap();
    if app_dev {
        db::set_role(name, "app-dev", "active", now).await.unwrap();
    }
    db::set_nats_key(name, &key.public_key()).await.unwrap();
    orbit_ai_forwarder::node_proof(&key, "alt", name).unwrap()
}

async fn relay_post(body: Bytes, content_length: usize) -> (StatusCode, Option<Bytes>) {
    let listener = bind().await;
    let upstream = listener.local_addr().unwrap();
    let (capture, received) = watch::channel(None);
    let fake = Router::new()
        .route(
            "/proxy/v1/responses",
            post(async move |body: Bytes| {
                capture.send(Some(body)).unwrap();
                StatusCode::CREATED
            }),
        )
        .layer(DefaultBodyLimit::disable());
    let server = tokio::spawn(async move { axum::serve(listener, fake).await.unwrap() });

    let app = crate::app::testing_with(|state| state.subject_prefix = "alt".into());
    let peer: SocketAddr = "10.44.0.50:1234".parse().unwrap();
    let proof = app
        .scope(async || {
            let proof = register(NODE, "linux", true).await;
            db::access::set_address(NODE, Some(&peer.ip().to_string()))
                .await
                .unwrap();
            db::extensions::set("ai-router", true).await.unwrap();
            let saved = FillValue::<Encrypted<String>>::fill(KEY.to_owned())
                .await
                .unwrap();
            db::sql(
                "INSERT INTO ai_router_setups
                 (id, router_url, management_key, client_key, created_at, updated_at)
                 VALUES (1, ?1, ?2, ?2, '', '')",
            )
            .unwrap()
            .bind(format!("http://{upstream}/proxy"))
            .bind(saved)
            .statement()
            .await
            .unwrap();
            proof
        })
        .await;
    let request = axum::http::Request::post(format!("{RELAY_PATH}/v1/responses"))
        .header(NODE_PROOF, proof)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::CONTENT_LENGTH, content_length)
        .body(Body::from(body))
        .unwrap();
    let response = app
        .into_router()
        .layer(Extension(ConnectInfo(peer)))
        .oneshot(request)
        .await
        .unwrap();
    server.abort();
    (response.status(), received.borrow().clone())
}

async fn assert_relayed(body: Bytes) {
    let (status, received) = relay_post(body.clone(), body.len()).await;
    assert_eq!(status, StatusCode::CREATED);
    assert!(
        received == Some(body),
        "upstream must receive the original bytes"
    );
}

fn model_body(size: usize) -> Bytes {
    let mut body = vec![b' '; size];
    let json = br#"{"model":"test","input":"hello"}"#;
    body[..json.len()].copy_from_slice(json);
    Bytes::from(body)
}

#[tokio::test]
async fn relay_body_above_default_reaches_upstream_unchanged() {
    assert_relayed(model_body(3 * 1024 * 1024)).await;
}

#[tokio::test]
async fn relay_body_accepts_exactly_32_mib() {
    assert_relayed(model_body(32 * 1024 * 1024)).await;
}

#[tokio::test]
async fn relay_body_over_32_mib_is_refused_before_forwarding() {
    let (status, received) = relay_post(Bytes::new(), 32 * 1024 * 1024 + 1).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert!(received.is_none(), "oversized request reached the upstream");
}

#[tokio::test]
async fn relay_body_small_post_still_passes_through() {
    assert_relayed(model_body(64)).await;
}

#[tokio::test]
async fn a_macos_runner_without_app_dev_is_admitted_but_an_unroled_linux_node_is_refused() {
    let app = crate::app::testing();
    app.scope(async || {
        let mac = register("mac-runner", "macos", false).await;
        admit("alt", "mac-runner", &mac).await.unwrap();

        let linux = register("linux-plain", "linux", false).await;
        let refusal = admit("alt", "linux-plain", &linux).await.unwrap_err();
        assert_eq!(refusal.status, 403);

        let dev = register("linux-dev", "linux", true).await;
        admit("alt", "linux-dev", &dev).await.unwrap();

        // A macOS node still needs a valid proof for its own key.
        let refusal = admit("alt", "mac-runner", &dev).await.unwrap_err();
        assert_eq!(refusal.status, 403);
    })
    .await;
}
