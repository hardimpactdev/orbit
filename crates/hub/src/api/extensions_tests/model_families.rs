use std::{sync::Arc, time::Duration};

use axum::{Json, Router, routing::get};
use futures::StreamExt as _;
use tokio::time::timeout;

use super::*;

const PATH: &str = "/api/v1/ai-router/models";
const RELEASE: &str = "/api/v1/ai-router/models/release";
const FIXTURE: &str = include_str!("../../../../../contracts/ai-router-models.json");

#[laravel::test(app = crate::app::testing_mcp)]
async fn model_family_operator_admission_and_setup(app: Application) {
    let s = state(&app).await;
    let cases: Value = serde_json::from_str(FIXTURE).unwrap();
    let pin = cases["pin"]["request"].clone();
    // Pinning and releasing share the body's shape, the admission and the refusals.
    let changes = [(Method::PATCH, PATH), (Method::POST, RELEASE)];
    for (method, path) in changes.clone() {
        let (status, reply) = call(&s, method, path, Some(pin.clone())).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(code(&reply), "extension.disabled");
    }
    assert_eq!(switch(&s, "ai-router", "enable").await.0, StatusCode::OK);
    crate::db::access::insert_operator_node("reader", "10.44.0.12", "macos", chrono::Utc::now())
        .await
        .unwrap();
    for (method, path) in changes {
        let response = app
            .request(method.clone(), path)
            .with_ip([192, 0, 2, 31])
            .json(pin.clone())
            .await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert_eq!(response.json(), cases["forbidden"]["answer"]);
        let denied = app
            .request(method.clone(), path)
            .with_ip([10, 44, 0, 12])
            .json(pin.clone())
            .await;
        assert_eq!(denied.status(), StatusCode::FORBIDDEN);
        assert_eq!(denied.json()["error"]["code"], "node_access.required");
        assert_eq!(
            call(&s, method, path, Some(pin.clone())).await,
            (StatusCode::CONFLICT, cases["disabled"]["answer"].clone())
        );
    }
    assert!(
        !tool_names(&s)
            .await
            .iter()
            .any(|name| name == "ai-router-model-pin" || name == "ai-router-model-release")
    );
}

#[tokio::test]
async fn model_family_command_dispatches_get_pin_and_clear_through_http() {
    let cases: Value = serde_json::from_str(FIXTURE).unwrap();
    let router = Router::new().route(
        PATH,
        get(|| async {
            let cases: Value = serde_json::from_str(FIXTURE).unwrap();
            Json(cases["list"]["answer"].clone())
        })
        .patch(|Json(request): Json<Value>| async move {
            let cases: Value = serde_json::from_str(FIXTURE).unwrap();
            for case in ["pin", "clear"] {
                if request == cases[case]["request"] {
                    return (StatusCode::OK, Json(cases[case]["answer"].clone()));
                }
            }
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({"error":"private-error"})),
            )
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let upstream = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("unused.sqlite");
    let run = async |args: &[&str]| {
        let args = std::iter::once(url.as_str())
            .chain(args.iter().copied())
            .map(std::ffi::OsString::from)
            .collect();
        let db = path.clone();
        tokio::task::spawn_blocking(move || {
            let command = crate::offline_command("ai-router-models".as_ref()).unwrap();
            crate::run_offline_command(command, &db, args)
        })
        .await
        .unwrap()
    };
    for (case, args) in [
        ("list", &[][..]),
        ("pin", &["pin", "codex", "astra", "gpt-6.3-astra"]),
        ("clear", &["clear", "codex", "astra"]),
    ] {
        let output = run(args).await.unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&output).unwrap(),
            cases[case]["answer"]["catalog"]
        );
    }
    let error = run(&["pin", "codex", "astra", "private-argument"])
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("422") && !error.contains("private"));
    assert!(!path.exists());
    upstream.abort();
}

#[tokio::test]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_model_family_pin_refresh_replay_and_refusals() {
    use axum::extract::State;
    use std::sync::atomic::{AtomicU8, Ordering};
    const LIMIT: Duration = Duration::from_secs(10);
    let phase = Arc::new(AtomicU8::new(0));
    let failed = Arc::new(tokio::sync::Notify::new());
    let notify = Arc::clone(&failed);
    let router = Router::new()
        .route("/v8/management/credentials", get(|State(state): State<Arc<AtomicU8>>| async move {
            let renamed = state.load(Ordering::SeqCst) >= 2;
            Json(json!({"files":[{"name":"private.json", "provider":"codex",
                "email":(!renamed).then_some("private@example.test"), "label":renamed.then_some("codex"),
                "account_id":"private-account", "access_token":"private-token"}]}))
        }))
        .route("/v8/management/credentials/models", get(move |State(state): State<Arc<AtomicU8>>| async move {
            let mut rows = vec![
                json!({"id":"gpt-6.3-astra","display_name":"GPT-6.3 Astra","token":"private-token"}),
                json!({"id":"private-account"}),
                json!({"id":"other","owned_by":"private-account"}),
                json!({"id":"other","display_name":"Astra sk-ant-private"}),
            ];
            let stage = state.load(Ordering::SeqCst);
            if stage == 4 {
                notify.notify_one();
                return Json(json!({"error":"private-error"}));
            }
            if stage == 3 { rows.clear(); }
            if stage != 0 { rows.push(json!({"id":"gpt-6.10-astra","display_name":"GPT-6.10 Astra"})); }
            Json(json!({"models":rows}))
        }))
        .route("/v8/management/routing/model-definitions/codex", get(|| async {
            Json(json!({"channel":"codex", "models":[
                {"id":"gpt-6.10-astra", "context_length":272_000, "thinking":{"levels":["low","high"]},
                    "config":{"override_header":{"authorization":"private-token"}}},
                {"id":"gpt-6.3-astra", "thinking":{"levels":["low","medium"]}}
            ]}))
        }))
        .with_state(phase.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let upstream = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let agent_key = nkeys::KeyPair::new_user();
    let server = crate::nats_auth::tests::Live::start(&[("peer", &agent_key)]).await;
    let agent = server.node("peer", &agent_key).await;
    let mut calls = agent
        .subscribe(orbit_proto::subject::rpc("alt", "peer"))
        .await
        .unwrap();
    agent.flush().await.unwrap();
    let seal = orbit_proto::seal::SealKey::generate();
    let nats = server.hub.clone();
    let js = async_nats::jetstream::new(nats.clone());
    let app = crate::app::testing_mcp_with(move |state| {
        state.nats = nats.clone();
        state.bus = Arc::new(crate::bus::Bus::new(nats.clone(), "alt"));
    });
    app.scope(async || {
        let s = state(&app).await;
        let now = chrono::Utc::now();
        crate::db::insert_node("peer", "192.0.2.11", &[], now)
            .await
            .unwrap();
        crate::db::record_seal_key("peer", &seal.public())
            .await
            .unwrap();
        // The test's agent knows itself by its node's name, as one from before the identities does.
        crate::db::node_wire::test_legacy("peer", None).await;
        crate::db::conn::upsert_node_env(
            "peer",
            "host",
            "host",
            "https://peer.test",
            "synthetic-admin",
            None,
            None,
            now,
        )
        .await
        .unwrap();
        s.presence.test_put(crate::presence::test_beat("peer"), now);
        let mut receipt = async |revision: u64| {
            let msg = timeout(LIMIT, calls.next()).await.unwrap().unwrap();
            let order: orbit_proto::Order = serde_json::from_slice(&msg.payload).unwrap();
            assert_eq!(order.kind, orbit_proto::rpc::kind::MODEL_CATALOG_DELIVER);
            let params = order.open("peer", &seal).unwrap();
            assert!(!params.to_string().contains("private"));
            assert!(!params.to_string().contains("synthetic-admin"));
            assert_eq!(params["environment_id"], "host");
            assert_eq!(params["catalog"]["revision"], revision);
            let ack = json!({"ok":{"revision":revision, "applied":true}});
            agent
                .publish(msg.reply.unwrap(), ack.to_string().into())
                .await
                .unwrap();
        };
        let cases: Value = serde_json::from_str(FIXTURE).unwrap();
        let setup = async || {
            let (status, _) = call(
                &s,
                Method::POST,
                AI_ROUTER_PATH,
                Some(json!({
                    "cliproxy_url": url, "cliproxy_management_key":"private-management"
                })),
            )
            .await;
            assert_eq!(status, StatusCode::OK);
        };
        let patch = async |request: Value| call(&s, Method::PATCH, PATH, Some(request)).await;
        let release = async |request: Value| call(&s, Method::POST, RELEASE, Some(request)).await;
        assert_eq!(switch(&s, "ai-router", "enable").await.0, StatusCode::OK);
        setup().await;
        let bucket = js.get_key_value(AI_ROUTER_BUCKET).await.unwrap();
        let mut events = bucket.watch_with_history("catalog").await.unwrap();
        let mut next = async |revision: u64| {
            let entry = timeout(LIMIT, events.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            let catalog: Value = serde_json::from_slice(&entry.value).unwrap();
            assert!(!catalog.to_string().contains("private"));
            assert_eq!(catalog["revision"], revision);
            let (status, body) = call(&s, Method::GET, PATH, None).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(body["catalog"], catalog);
            assert!(!body.to_string().contains("private"));
            body
        };
        // A family that appears for the first time waits for its first release.
        assert!(next(1).await["catalog"]["families"][0]["effective"].is_null());
        receipt(1).await;
        let released = release(cases["pin"]["request"].clone()).await;
        assert_eq!(released.0, StatusCode::OK);
        assert_eq!(next(2).await, released.1);
        receipt(2).await;
        phase.store(1, Ordering::SeqCst);
        setup().await;
        let held = next(3).await;
        assert_eq!(
            held["catalog"]["families"],
            cases["held"]["answer"]["catalog"]["families"]
        );
        receipt(3).await;
        let released = release(cases["release"]["request"].clone()).await;
        assert_eq!(released.0, StatusCode::OK);
        assert_eq!(next(4).await, released.1);
        assert_eq!(
            released.1["catalog"]["families"],
            cases["release"]["answer"]["catalog"]["families"]
        );
        assert_eq!(
            released.1["released"],
            cases["release"]["answer"]["released"]
        );
        receipt(4).await;
        // A repeat publishes nothing: the next event below is the pin's.
        assert_eq!(release(cases["release"]["request"].clone()).await, released);
        let pin = cases["pin"]["request"].clone();
        let pinned = patch(pin.clone()).await;
        assert_eq!(pinned.0, StatusCode::OK);
        assert_eq!(next(5).await, pinned.1);
        let models = &pinned.1["catalog"]["models"];
        assert_eq!(models[0]["id"], "gpt-6.10-astra");
        assert_eq!(models[0]["effort_levels"], json!(["low", "high"]));
        assert_eq!(models[0]["context_window"], 272_000);
        assert_eq!(models[1]["id"], "gpt-6.3-astra");
        assert_eq!(models[1]["effort_levels"], json!(["low", "medium"]));
        assert!(models[1].get("context_window").is_none());
        receipt(5).await;
        assert_eq!(patch(pin).await, pinned);
        for request in [
            cases["invalid"]["request"].clone(),
            json!({"provider":"codex","family":"astra"}),
            json!({"provider":"codex","family":"terra","model":"gpt-6.3-astra"}),
            json!({"provider":"codex","family":"astra","model":"private-argument"}),
            json!({"provider":"claude","family":"astra","model":null}),
            json!({"provider":"codex","family":"astra","model":null,"token":"private-token"}),
        ] {
            for (status, body) in [patch(request.clone()).await, release(request).await] {
                assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
                assert_eq!(code(&body), "validation.failed");
                assert!(!body.to_string().contains("private"));
            }
        }
        assert_eq!(call(&s, Method::GET, PATH, None).await, pinned);
        // Change just the account label on restart. The next public event must
        // still be the missing member, with no intermediate refresh or repeat pin.
        assert_eq!(switch(&s, "ai-router", "disable").await.0, StatusCode::OK);
        phase.store(2, Ordering::SeqCst);
        let snapshot_key = "snapshot";
        let mut snapshots = bucket.watch(snapshot_key).await.unwrap();
        assert_eq!(switch(&s, "ai-router", "enable").await.0, StatusCode::OK);
        // Starting the collector replays the pin even with no new public event.
        receipt(5).await;
        let refreshed = timeout(LIMIT, snapshots.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let stored: Value = serde_json::from_slice(&refreshed.value).unwrap();
        assert_eq!(stored["accounts"][0]["label"], "codex");
        assert_eq!(stored["catalog"], pinned.1["catalog"]);
        assert_eq!(call(&s, Method::GET, PATH, None).await, pinned);
        phase.store(3, Ordering::SeqCst);
        setup().await;
        let missing = next(6).await;
        receipt(6).await;
        assert_eq!(
            missing["catalog"]["families"],
            cases["unavailable"]["answer"]["catalog"]["families"]
        );
        phase.store(4, Ordering::SeqCst);
        setup().await;
        timeout(LIMIT, failed.notified()).await.unwrap();
        assert_eq!(switch(&s, "ai-router", "disable").await.0, StatusCode::OK);
        let retained = bucket.get("catalog").await.unwrap().unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&retained).unwrap(),
            missing["catalog"]
        );
        assert_eq!(switch(&s, "ai-router", "enable").await.0, StatusCode::OK);
        assert_eq!(call(&s, Method::GET, PATH, None).await.1, missing);
        receipt(6).await;
        let cleared = patch(cases["clear"]["request"].clone()).await;
        assert_eq!(cleared.0, StatusCode::OK);
        assert_eq!(next(7).await, cleared.1);
        receipt(7).await;
        assert_eq!(
            cleared.1["catalog"]["families"],
            cases["clear"]["answer"]["catalog"]["families"]
        );
        let mut replay = bucket.watch_with_history("catalog").await.unwrap();
        let last = timeout(LIMIT, replay.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&last.value).unwrap(),
            cleared.1["catalog"]
        );
        // A pre-catalog snapshot must be safe to read and pin even while the
        // management endpoint is down and cannot refresh its unfiltered rows.
        let old = json!({
            "collected_at":"2026-12-22T00:00:00Z", "accounts":[], "providers":[],
            "models":[
                {"provider":"codex","id":"gpt-6.3-astra","canonical_id":"private@example.test"},
                {"provider":"codex","id":"gpt-6.10-astra"},
                {"provider":"codex","id":"private@example.test"},
                {"provider":"private@example.test","id":"other"}
            ],
            "offered":{"codex":["gpt-6.3-astra","gpt-6.10-astra","private@example.test"]}
        });
        bucket
            .put(snapshot_key, old.to_string().into())
            .await
            .unwrap();
        let (status, before) = call(&s, Method::GET, PATH, None).await;
        assert_eq!(status, StatusCode::OK);
        assert!(!before.to_string().contains("private"));
        assert_eq!(before["data"].as_array().unwrap().len(), 2);
        let (status, upgraded) = patch(cases["pin"]["request"].clone()).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            upgraded["catalog"]["families"][0]["effective"],
            "gpt-6.3-astra"
        );
        assert_eq!(next(1).await, upgraded);
        let retained = bucket.get("catalog").await.unwrap().unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&retained).unwrap(),
            upgraded["catalog"]
        );
        assert_eq!(
            call(&s, Method::DELETE, AI_ROUTER_PATH, None).await.0,
            StatusCode::OK
        );
    })
    .await;
    upstream.abort();
}
