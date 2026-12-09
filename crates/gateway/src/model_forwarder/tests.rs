use std::{net::SocketAddr, time::Duration};

use axum::{
    Extension, Json, Router,
    extract::ConnectInfo,
    http::{HeaderMap, StatusCode},
    routing::{get, post},
};
use laravel::{crypt::Encrypted, model::FillValue};
use orbit_ai_forwarder::{
    Forwarder, PORT, RELAY_PATH, connection_options, container_environment, follow, node_proof,
    placeholder,
};
use serde_json::{Value, json};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::{oneshot, watch},
    time::timeout,
};

use super::*;
use crate::{db, nats_auth::tests::Live};

const NODE: &str = "model-node";
const CONTAINER: &str = "instance-93";
const KEY: &str = "fixture-cliproxy-client";
const GROK: &str = "grok-build";
const OTHER: &str = "other-model";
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

#[tokio::test]
async fn bridge_models_and_grok_follow_gateway_guard_pushes_and_reconnect() {
    let key = nkeys::KeyPair::new_user();
    let Some(live) = Live::start(&[(NODE, &key)]).await else {
        return;
    };
    // The test auth callout expects omega, and the HTTP relay checks the application's prefix.
    let prefix = "omega";
    let nats = live.gateway.clone();
    let app = crate::app::testing_builder(move |state| {
        state.nats = nats.clone();
        state.subject_prefix = prefix.into();
    })
    .create();
    app.scope(async || {
        let state = app.resolve::<AppState>().await;
        let peer: SocketAddr = "10.44.0.42:1234".parse().unwrap();
        let now = chrono::Utc::now();
        db::insert_node(NODE, "10.44.0.42", &["app-dev".into()], now).await.unwrap();
        db::access::set_address(NODE, Some("10.44.0.42")).await.unwrap();
        db::set_role(NODE, "app-dev", "active", now).await.unwrap();
        db::set_nats_key(NODE, &key.public_key()).await.unwrap();
        db::extensions::set("ai-router", true).await.unwrap();

        let upstream = bind().await;
        let upstream_addr = upstream.local_addr().unwrap();
        let upstream_http = Router::new()
            .route("/proxy/v1/models", get(async |headers: HeaderMap| {
                assert_router_key(&headers);
                Json(json!({"object": "list", "data": [{"id": GROK}, {"id": OTHER}]}))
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

        let gateway = bind().await;
        let relay_address = gateway.local_addr().unwrap();
        let router = app.clone().into_router().layer(Extension(ConnectInfo(peer)));
        let gateway = tokio::spawn(async move { axum::serve(gateway, router).await.unwrap() });

        let store = GuardStore::open(state.nats.clone(), prefix).await.unwrap();
        let model_policy = |model: &str| [(CONTAINER.to_owned(), [model.to_owned()].into())].into();
        store.replace(NODE, model_policy(GROK)).await.unwrap();
        let mut requests = state.nats.subscribe(snapshot_subject(prefix, "*")).await.unwrap();
        state.nats.flush().await.unwrap();
        let (snapshots, mut requested) = tokio::sync::mpsc::unbounded_channel();
        let service = GuardStore::open(state.nats.clone(), prefix).await.unwrap();
        let snapshots_task = laravel::task::spawn(async move {
            while let Some(request) = requests.next().await {
                answer(&state, &service, Some(relay_address), request).await.unwrap();
                snapshots.send(()).unwrap();
            }
        });

        let nats_bridge = bind().await;
        let nats_address = nats_bridge.local_addr().unwrap();
        let upstream_address = live.url.strip_prefix("nats://").unwrap().parse().unwrap();
        let (disconnect, dropped) = oneshot::channel();
        let (reconnect, resume) = oneshot::channel();
        let transport = tokio::spawn(relay_nats(nats_bridge, upstream_address, dropped, resume));

        let seed = key.seed().unwrap();
        let (options, connection) = connection_options(seed.clone(), orbit_proto::subject::inbox(NODE));
        let client = options.ignore_discovered_servers().connect(format!("nats://{nats_address}")).await.unwrap();
        let (current, mut snapshot) = watch::channel(None);
        let watcher = tokio::spawn(async move { follow(&client, prefix, NODE, connection, current).await });
        timeout(LIMIT, requested.recv()).await.unwrap().unwrap();
        timeout(LIMIT, snapshot.wait_for(|s| s.as_ref().is_some_and(|s| s.guards.revision == 1))).await.unwrap().unwrap();

        let listener = bind().await;
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let token = placeholder(&seed, CONTAINER);
        let proof = node_proof(&key, prefix, NODE).unwrap();
        let forwarder = Forwarder::new(seed, &proof, snapshot.clone()).unwrap();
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

        let web = reqwest::Client::builder().no_proxy().timeout(LIMIT).build().unwrap();
        let catalog = || web.get(format!("{origin}/v1/models")).bearer_auth(&bearer);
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
        let streamed = completion().send().await.unwrap();
        assert_eq!(streamed.status(), StatusCode::OK);
        assert_eq!(streamed.headers()["content-type"], "text/event-stream");
        assert!(streamed.text().await.unwrap().contains("data: [DONE]"));

        timeout(Duration::from_millis(900), async {
            store.replace(NODE, model_policy(OTHER)).await.unwrap();
            snapshot.wait_for(|s| s.as_ref().is_some_and(|s| s.guards.revision == 2)).await.unwrap();
        }).await.expect("a committed KV update reaches the running forwarder in under a second");
        assert!(requested.try_recv().is_err(), "a KV push needs no snapshot request");
        assert_eq!(completion().send().await.unwrap().status(), StatusCode::FORBIDDEN);

        disconnect.send(()).unwrap();
        timeout(LIMIT, snapshot.wait_for(Option::is_none)).await.unwrap().unwrap();
        assert_eq!(catalog().send().await.unwrap().status(), StatusCode::SERVICE_UNAVAILABLE);
        store.replace(NODE, model_policy(GROK)).await.unwrap();
        reconnect.send(()).unwrap();

        timeout(LIMIT, requested.recv()).await.unwrap().unwrap();
        timeout(LIMIT, snapshot.wait_for(|s| s.as_ref().is_some_and(|s| s.guards.revision == 3))).await.unwrap().unwrap();
        assert_eq!(completion().send().await.unwrap().status(), StatusCode::OK);
        assert!(requested.try_recv().is_err(), "one snapshot per NATS connection");

        for handle in [upstream.abort_handle(), gateway.abort_handle(), snapshots_task.abort_handle(),
            transport.abort_handle(), watcher.abort_handle(), http.abort_handle()] {
            handle.abort();
        }
    }).await;
}
