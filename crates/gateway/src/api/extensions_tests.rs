//! The extension switch over the API and MCP, with the test-only extensions `probe` and `probe-dependent`.

use crate::api::tests::GatewayRequests;
use axum::http::{Method, StatusCode};
use laravel::Application;
use serde_json::{Map, Value, json};

use crate::api::tests::{TestState, call, state};

const E: &str = "/api/v1/extensions";

/// The switch of the extension `slug` in an `extension:list` answer.
fn switch_of(list: &Value, slug: &str) -> Value {
    list["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["name"] == slug)
        .map(|e| e["enabled"].clone())
        .unwrap_or_else(|| panic!("{slug} is not listed"))
}

fn code(body: &Value) -> &str {
    body["error"]["code"].as_str().unwrap_or_default()
}

async fn switch(s: &TestState, slug: &str, verb: &str) -> (StatusCode, Value) {
    call(s, Method::POST, &format!("{E}/{slug}/{verb}"), None).await
}

async fn mcp(s: &TestState, method: &str, params: Value) -> Value {
    let res = s
        .app
        .request(Method::POST, "/mcp")
        .json(json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}))
        .await;
    serde_json::from_str(&res.text()).unwrap()
}

async fn tool_names(s: &TestState) -> Vec<String> {
    mcp(s, "tools/list", json!({})).await["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_owned())
        .collect()
}

/// The text of a tool result, parsed, and whether it is an error.
async fn tool(s: &TestState, name: &str, arguments: Value) -> (Value, bool) {
    let reply = mcp(
        s,
        "tools/call",
        json!({"name": name, "arguments": arguments}),
    )
    .await;
    let result = &reply["result"];
    (
        serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap(),
        result["isError"].as_bool().unwrap(),
    )
}

const AI_ROUTER_PATH: &str = "/api/v1/ai-router";
const AI_ROUTER_BUCKET: &str = "orbit_ai_router_snapshot";

#[laravel::test(app = crate::app::testing_mcp)]
async fn ai_router_routes_and_tools_refuse_while_disabled(app: Application) {
    let s = state(&app).await;
    let names = tool_names(&s).await;
    for (method, name, input) in [
        (Method::POST, "ai-router-setup", Some(json!({}))),
        (Method::DELETE, "ai-router-destroy", None),
    ] {
        assert!(!names.iter().any(|listed| listed == name));
        let (status, body) = call(&s, method, AI_ROUTER_PATH, input.clone()).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(code(&body), "extension.disabled");
        let (body, is_error) = tool(&s, name, input.unwrap_or(json!({}))).await;
        assert!(is_error);
        assert_eq!(body["status"], 409);
        assert_eq!(code(&body), "extension.disabled");
    }
    assert_eq!(switch(&s, "ai-router", "enable").await.0, StatusCode::OK);
    let listed = mcp(&s, "tools/list", json!({})).await;
    let tools = listed["result"]["tools"].as_array().unwrap();
    let schema = &tools
        .iter()
        .find(|t| t["name"] == "ai-router-setup")
        .unwrap()["inputSchema"];
    assert_eq!(
        schema["required"],
        json!(["cliproxy_management_key", "cliproxy_url"])
    );
    assert_eq!(schema["properties"].as_object().unwrap().len(), 3);
    assert!(tools.iter().any(|t| t["name"] == "ai-router-destroy"));
}

#[tokio::test]
async fn ai_router_setup_and_destroy_manage_the_nats_kv_bucket() {
    use crate::db::{self, Encrypted};

    let Some(server) = crate::nats_auth::tests::Live::boot().await else {
        return;
    };
    let js = async_nats::jetstream::new(server.gateway.clone());
    let nats = server.gateway.clone();
    let app = crate::app::testing_mcp_with(move |state| state.nats = nats.clone());
    app.scope(async || {
        let s = state(&app).await;
        assert_eq!(switch(&s, "ai-router", "enable").await.0, StatusCode::OK);
        let (status, body) = call(
            &s,
            Method::POST,
            AI_ROUTER_PATH,
            Some(json!({
                "cliproxy_url": "https://cliproxy.example.test/",
                "cliproxy_management_key": "initial-management-secret",
                "cliproxy_client_key": "initial-client-secret"
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body["data"],
            json!({
                "enabled": true,
                "hostname": format!("collector.ai-router.{}", s.domain_suffix),
                "collected_at": null
            })
        );
        let bucket = js.get_key_value(AI_ROUTER_BUCKET).await.unwrap();
        bucket.put("snapshot", "fixture".into()).await.unwrap();

        let (repeated, is_error) = tool(
            &s,
            "ai-router-setup",
            json!({
                "cliproxy_url": "https://cliproxy.example.test/",
                "cliproxy_management_key": "replaced-management-secret"
            }),
        )
        .await;
        assert!(!is_error, "{repeated}");
        assert_eq!(repeated, body);
        assert_eq!(
            bucket.get("snapshot").await.unwrap().unwrap().as_ref(),
            b"fixture"
        );

        let row = db::sql(
            "SELECT router_url, management_key, client_key FROM ai_router_setups WHERE id = 1",
        )
        .unwrap()
        .select_one()
        .await
        .unwrap()
        .unwrap();
        assert_eq!(
            row.try_get::<String>(0).unwrap(),
            "https://cliproxy.example.test"
        );
        for (index, secret) in [
            (1, "replaced-management-secret"),
            (2, "initial-client-secret"),
        ] {
            assert_ne!(row.try_get::<String>(index).unwrap(), secret);
            assert_eq!(
                row.try_get::<Encrypted<String>>(index)
                    .unwrap()
                    .into_inner(),
                secret
            );
        }
        let attempts = db::activities::list(
            &db::activities::Filter {
                command: Some("ai-router:setup"),
                ..Default::default()
            },
            10,
        )
        .await
        .unwrap();
        assert_eq!(attempts.len(), 2);
        assert!(attempts.iter().all(|row| row.properties["input"].is_null()));

        assert_eq!(switch(&s, "ai-router", "disable").await.0, StatusCode::OK);
        assert_eq!(
            bucket.get("snapshot").await.unwrap().unwrap().as_ref(),
            b"fixture"
        );
        assert_eq!(switch(&s, "ai-router", "enable").await.0, StatusCode::OK);
        let (destroyed, is_error) = tool(&s, "ai-router-destroy", json!({})).await;
        assert!(!is_error, "{destroyed}");
        assert_eq!(destroyed["data"]["enabled"], false);
        assert!(js.get_key_value(AI_ROUTER_BUCKET).await.is_err());
        let remaining: Option<i64> = db::sql("SELECT id FROM ai_router_setups")
            .unwrap()
            .scalar()
            .await
            .unwrap();
        assert_eq!(remaining, None);

        let (status, repeated) = call(&s, Method::DELETE, AI_ROUTER_PATH, None).await;
        assert_eq!(status, StatusCode::OK, "{repeated}");
        assert_eq!(repeated, destroyed);
    })
    .await;
}

#[tokio::test]
async fn ai_router_collector_publishes_refreshes_and_cancels() {
    use std::{
        sync::{
            Arc,
            atomic::{AtomicBool, AtomicU64, Ordering},
        },
        time::Duration,
    };

    use axum::{
        Json, Router,
        body::{Body, Bytes},
        extract::{Query, State},
        http::HeaderMap,
        response::{IntoResponse, Response},
        routing::{get, post},
    };
    use futures::{StreamExt as _, stream};
    use tokio::{
        sync::{mpsc, oneshot},
        time::timeout,
    };

    const LIMIT: Duration = Duration::from_secs(5);
    const KEY: &str = "fixture-management-secret";
    const CLIENT: &str = "fixture-client-secret";
    const TOKEN: &str = "fixture-oauth-secret";

    #[derive(Clone)]
    struct Mock {
        block: Arc<AtomicBool>,
        used: Arc<AtomicU64>,
        blocked: mpsc::UnboundedSender<oneshot::Receiver<()>>,
    }

    fn authorized(headers: &HeaderMap) {
        assert_eq!(headers["authorization"], format!("Bearer {KEY}"));
    }

    async fn auth_files(State(mock): State<Mock>, headers: HeaderMap) -> Response {
        authorized(&headers);
        if mock.block.load(Ordering::SeqCst) {
            let (closed, observe) = oneshot::channel();
            mock.blocked.send(observe).unwrap();
            return Body::from_stream(stream::once(async move {
                let _closed = closed;
                std::future::pending::<Result<Bytes, std::convert::Infallible>>().await
            }))
            .into_response();
        }
        Json(json!({"files": [{
            "name": "nick codex.json", "auth_index": "codex-1", "provider": "OpenAI",
            "email": "nick@example.test", "access_token": TOKEN, "status_message": TOKEN,
            "id_token": {"chatgpt_account_id": "codex-upstream", "private": TOKEN}
        }]}))
        .into_response()
    }

    async fn models(
        headers: HeaderMap,
        Query(query): Query<std::collections::BTreeMap<String, String>>,
    ) -> Json<Value> {
        authorized(&headers);
        assert_eq!(query["name"], "nick codex.json");
        Json(json!({"models": [{"id": "gpt-5.2", "owned_by": "OpenAI", "key": TOKEN}]}))
    }

    async fn quota(
        State(mock): State<Mock>,
        headers: HeaderMap,
        Json(call): Json<Value>,
    ) -> Json<Value> {
        authorized(&headers);
        assert_eq!(call["auth_index"], "codex-1");
        assert_eq!(call["header"]["Authorization"], "Bearer $TOKEN$");
        assert_eq!(call["header"]["ChatGPT-Account-Id"], "codex-upstream");
        assert_eq!(call["url"], "https://chatgpt.com/backend-api/wham/usage");
        Json(
            json!({"status_code": 200, "body": json!({"rate_limit": {"primary_window": {
            "limit_window_seconds": 18_000, "used_percent": mock.used.load(Ordering::SeqCst)
        }}, "token": TOKEN}).to_string()}),
        )
    }

    let Some(server) = crate::nats_auth::tests::Live::boot().await else {
        return;
    };
    let (blocked, mut requests) = mpsc::unbounded_channel();
    let mock = Mock {
        block: Arc::default(),
        used: Arc::new(AtomicU64::new(25)),
        blocked,
    };
    let router = Router::new()
        .route("/proxy/v0/management/auth-files", get(auth_files))
        .route("/proxy/v0/management/auth-files/models", get(models))
        .route("/proxy/v0/management/api-call", post(quota))
        .with_state(mock.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let input = json!({
        "cliproxy_url": format!("http://{}/proxy", listener.local_addr().unwrap()),
        "cliproxy_management_key": KEY,
        "cliproxy_client_key": CLIENT,
    });
    let upstream = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    let js = async_nats::jetstream::new(server.gateway.clone());
    let nats = server.gateway.clone();
    let app = crate::app::testing_mcp_with(move |state| state.nats = nats.clone());
    app.scope(async || {
        let s = state(&app).await;
        let setup = async || {
            let (status, body) = call(&s, Method::POST, AI_ROUTER_PATH, Some(input.clone())).await;
            assert_eq!(status, StatusCode::OK, "{body}");
        };
        assert_eq!(switch(&s, "ai-router", "enable").await.0, StatusCode::OK);
        setup().await;
        let bucket = js.get_key_value(AI_ROUTER_BUCKET).await.unwrap();
        let mut updates = bucket.watch_with_history("snapshot").await.unwrap();
        let mut snapshot = async || {
            let entry = timeout(LIMIT, updates.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            let raw = std::str::from_utf8(&entry.value).unwrap();
            for secret in [KEY, CLIENT, TOKEN, "codex-upstream"] {
                assert!(!raw.contains(secret));
            }
            serde_json::from_slice::<Value>(&entry.value).unwrap()
        };
        let first = snapshot().await;
        assert_eq!(first["accounts"][0]["id"], "codex-1");
        assert_eq!(first["accounts"][0]["windows"][0]["used_percent"], 25.);
        assert_eq!(first["providers"][0]["provider"], "codex");
        assert_eq!(
            first["models"],
            json!([{"id": "gpt-5.2", "provider": "codex"}])
        );
        assert_eq!(first["offered"], json!({"codex": ["gpt-5.2"]}));
        assert!(first["collected_at"].is_string());

        mock.used.store(60, Ordering::SeqCst);
        setup().await; // Same config, so this must wake the existing worker between ticks.
        let second = snapshot().await;
        assert_eq!(second["accounts"][0]["windows"][0]["used_percent"], 60.);

        mock.block.store(true, Ordering::SeqCst);
        setup().await;
        let superseded = timeout(LIMIT, requests.recv()).await.unwrap().unwrap();
        setup().await;
        assert!(
            timeout(LIMIT, superseded).await.unwrap().is_err(),
            "setup preempts the preceding refresh"
        );
        let disabled = timeout(LIMIT, requests.recv()).await.unwrap().unwrap();
        assert_eq!(
            timeout(LIMIT, switch(&s, "ai-router", "disable"))
                .await
                .unwrap()
                .0,
            StatusCode::OK
        );
        assert!(
            timeout(LIMIT, disabled).await.unwrap().is_err(),
            "disable cancels the HTTP response"
        );
        let retained = bucket.get("snapshot").await.unwrap().unwrap();
        assert_eq!(serde_json::from_slice::<Value>(&retained).unwrap(), second);

        // Enabling with persisted setup starts a fresh worker without another setup call.
        assert_eq!(switch(&s, "ai-router", "enable").await.0, StatusCode::OK);
        let destroyed = timeout(LIMIT, requests.recv()).await.unwrap().unwrap();
        let (status, body) = timeout(LIMIT, call(&s, Method::DELETE, AI_ROUTER_PATH, None))
            .await
            .unwrap();
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(
            timeout(LIMIT, destroyed).await.unwrap().is_err(),
            "destroy cancels the HTTP response"
        );
        assert!(js.get_key_value(AI_ROUTER_BUCKET).await.is_err());
    })
    .await;
    upstream.abort();
}

#[laravel::test(app = crate::app::testing)]
async fn the_list_shows_every_extension_and_a_new_install_starts_with_all_off(app: Application) {
    let s = state(&app).await;
    let (status, body) = call(&s, Method::GET, E, None).await;
    assert_eq!(status, StatusCode::OK);
    let probes: Vec<_> = body["data"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["name"].as_str().unwrap().starts_with("probe"))
        .cloned()
        .collect();
    assert!(
        body["data"]
            .as_array()
            .unwrap()
            .iter()
            .all(|e| e["enabled"] == false),
        "{body}"
    );
    assert_eq!(
        Value::Array(probes),
        json!([
            {"name": "probe", "description": "A test extension that exercises the switch and Gateway hooks.",
             "dependencies": [], "enabled": false},
            {"name": "probe-dependent", "description": "A test extension that needs the probe extension.",
             "dependencies": ["probe"], "enabled": false},
        ])
    );
}

#[laravel::test(app = crate::app::testing)]
async fn enable_and_disable_turn_one_extension_on_and_off(app: Application) {
    let s = state(&app).await;
    let (status, body) = switch(&s, "probe", "enable").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"], json!({"name": "probe", "enabled": true}));
    // Enabling an enabled extension succeeds and leaves it on.
    assert_eq!(switch(&s, "probe", "enable").await.0, StatusCode::OK);
    let (_, list) = call(&s, Method::GET, E, None).await;
    assert_eq!(switch_of(&list, "probe"), true);
    assert_eq!(switch_of(&list, "probe-dependent"), false);

    let (status, body) = switch(&s, "probe", "disable").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"], json!({"name": "probe", "enabled": false}));
    assert_eq!(switch(&s, "probe", "disable").await.0, StatusCode::OK);
    let (_, list) = call(&s, Method::GET, E, None).await;
    assert_eq!(switch_of(&list, "probe"), false);
}

#[laravel::test(app = crate::app::testing)]
async fn an_unknown_extension_is_a_validation_failure(app: Application) {
    let s = state(&app).await;
    let (status, body) = switch(&s, "nope", "enable").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(code(&body), "validation.failed");
    assert_eq!(
        switch(&s, "nope", "disable").await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
}

#[laravel::test(app = crate::app::testing)]
async fn enabling_refuses_while_a_dependency_is_off(app: Application) {
    let s = state(&app).await;
    let (status, body) = switch(&s, "probe-dependent", "enable").await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(code(&body), "extension.dependency_disabled");
    assert_eq!(
        body["error"]["details"],
        json!({"extension": "probe-dependent", "dependency": "probe"})
    );
    let (_, list) = call(&s, Method::GET, E, None).await;
    assert_eq!(
        switch_of(&list, "probe-dependent"),
        false,
        "the switch stays off"
    );

    switch(&s, "probe", "enable").await;
    assert_eq!(
        switch(&s, "probe-dependent", "enable").await.0,
        StatusCode::OK
    );
}

#[laravel::test(app = crate::app::testing)]
async fn disabling_refuses_while_an_enabled_extension_depends_on_it(app: Application) {
    let s = state(&app).await;
    switch(&s, "probe", "enable").await;
    switch(&s, "probe-dependent", "enable").await;
    let (status, body) = switch(&s, "probe", "disable").await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(code(&body), "extension.required");
    assert_eq!(
        body["error"]["details"],
        json!({"extension": "probe", "required_by": "probe-dependent"})
    );
    let (_, list) = call(&s, Method::GET, E, None).await;
    assert_eq!(switch_of(&list, "probe"), true, "the switch stays on");

    switch(&s, "probe-dependent", "disable").await;
    assert_eq!(switch(&s, "probe", "disable").await.0, StatusCode::OK);
}

#[laravel::test(app = crate::app::testing)]
async fn a_disabled_extensions_routes_refuse_and_stay_registered(app: Application) {
    let s = state(&app).await;
    let (status, body) = call(&s, Method::GET, "/api/v1/probe", None).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(code(&body), "extension.disabled");

    switch(&s, "probe", "enable").await;
    let (status, body) = call(&s, Method::GET, "/api/v1/probe", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"], json!({"pong": true}));

    switch(&s, "probe", "disable").await;
    assert_eq!(
        call(&s, Method::GET, "/api/v1/probe", None).await.0,
        StatusCode::CONFLICT
    );
}

#[laravel::test(app = crate::app::testing)]
async fn an_extensions_routes_require_a_known_peer(app: Application) {
    let res = app.get("/api/v1/probe").with_ip([10, 44, 0, 99]).await;
    assert_eq!(res.status(), StatusCode::FORBIDDEN);
}

#[laravel::test(app = crate::app::testing_mcp)]
async fn a_disabled_extensions_tools_leave_the_list_and_refuse(app: Application) {
    let s = state(&app).await;
    let names = tool_names(&s).await;
    assert!(names.contains(&"extension-list".to_owned()), "{names:?}");
    assert!(!names.contains(&"probe-ping".to_owned()), "{names:?}");
    let (body, is_error) = tool(&s, "probe-ping", json!({})).await;
    assert!(is_error);
    assert_eq!(body["status"], 409);
    assert_eq!(code(&body), "extension.disabled");
    let rows = crate::db::activities::list(
        &crate::db::activities::Filter {
            command: Some("probe:ping"),
            ..Default::default()
        },
        10,
    )
    .await
    .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].properties["path"], "/api/v1/probe");
    assert_eq!(rows[0].error_code.as_deref(), Some("extension.disabled"));

    let (_, is_error) = tool(&s, "extension-enable", json!({"extension": "probe"})).await;
    assert!(!is_error);
    assert!(tool_names(&s).await.contains(&"probe-ping".to_owned()));
    let (body, is_error) = tool(&s, "probe-ping", json!({})).await;
    assert!(!is_error);
    assert_eq!(body["data"], json!({"pong": true}));
}

#[laravel::test(app = crate::app::testing_mcp)]
async fn the_extension_tools_return_the_apis_answers(app: Application) {
    let s = state(&app).await;
    let (_, api) = call(&s, Method::GET, E, None).await;
    let (body, is_error) = tool(&s, "extension-list", json!({})).await;
    assert!(!is_error);
    assert_eq!(body["data"], api["data"]);
    assert_eq!(switch_of(&body, "probe"), false);
    let (body, is_error) = tool(
        &s,
        "extension-enable",
        json!({"extension": "probe-dependent"}),
    )
    .await;
    assert!(is_error);
    assert_eq!(body["status"], 409);
    assert_eq!(code(&body), "extension.dependency_disabled");
    let (body, is_error) = tool(&s, "extension-disable", json!({})).await;
    assert!(is_error);
    assert_eq!(code(&body), "validation.failed");
}

#[laravel::test(app = crate::app::testing)]
async fn mcp_answers_initialize_unknown_tools_and_methods(app: Application) {
    let s = state(&app).await;
    let reply = mcp(&s, "initialize", json!({"protocolVersion": "2025-06-18"})).await;
    assert_eq!(reply["result"]["protocolVersion"], "2025-06-18");
    let reply = mcp(&s, "tools/call", json!({"name": "nope"})).await;
    assert_eq!(reply["error"]["code"], -32602);
    let reply = mcp(&s, "nope", json!({})).await;
    assert_eq!(reply["error"]["code"], -32601);
    let res = app
        .post("/mcp")
        .with_ip([10, 44, 0, 99])
        .json(json!({}))
        .await;
    assert_eq!(res.status(), StatusCode::FORBIDDEN);
}

#[laravel::test(app = crate::app::testing)]
async fn disabling_keeps_the_switch_table_free_of_the_extension(app: Application) {
    let s = state(&app).await;
    switch(&s, "probe", "enable").await;
    assert_eq!(crate::db::extensions::enabled().await.unwrap(), ["probe"]);
    switch(&s, "probe", "disable").await;
    assert!(crate::db::extensions::enabled().await.unwrap().is_empty());
}

const PROJECT: &str = "/api/v1/projects/probe-project";

async fn create_project(s: &TestState) -> i64 {
    let (status, body) = call(
        s,
        Method::POST,
        "/api/v1/projects",
        Some(json!({
            "slug": "probe-project",
            "type": "laravel-app",
            "repository_url": "https://github.com/acme/probe-project.git",
            "root": "public",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    body["data"]["id"].as_i64().unwrap()
}

async fn patch_project(s: &TestState, fields: Value) -> (StatusCode, Value) {
    call(s, Method::PATCH, PROJECT, Some(fields)).await
}

async fn probe_events(s: &TestState) -> Vec<(String, Value)> {
    let mut events = Vec::new();
    crate::realtime::drain(s, |subject, bytes| {
        if subject.ends_with(".probe.setting_changed") {
            events.push((subject, serde_json::from_slice(&bytes).unwrap()));
        }
        std::future::ready(true)
    })
    .await;
    events
}

#[laravel::test(app = crate::app::testing)]
async fn probe_project_settings_migrate_while_disabled_and_follow_the_switch(app: Application) {
    let s = state(&app).await;
    let id = create_project(&s).await;
    let table: i64 =
        crate::db::sql("SELECT COUNT(*) FROM probe_project_settings WHERE project_id = ?1")
            .unwrap()
            .bind(id)
            .scalar()
            .await
            .unwrap()
            .unwrap();
    assert_eq!(table, 0, "the table exists before the switch is enabled");

    let (status, body) = patch_project(&s, json!({"probe_setting": "saved"})).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(code(&body), "extension.disabled");
    assert!(body["data"].get("probe_setting").is_none());

    assert_eq!(switch(&s, "probe", "enable").await.0, StatusCode::OK);
    let (_, default) = call(&s, Method::GET, PROJECT, None).await;
    assert_eq!(default["data"].get("probe_setting"), Some(&Value::Null));

    let (status, body) =
        patch_project(&s, json!({"name": "Changed", "probe_setting": "saved"})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["name"], "Changed");
    assert_eq!(body["data"]["probe_setting"], "saved");

    assert_eq!(switch(&s, "probe", "disable").await.0, StatusCode::OK);
    let (_, hidden) = call(&s, Method::GET, PROJECT, None).await;
    assert!(hidden["data"].get("probe_setting").is_none());
    assert_eq!(switch(&s, "probe", "enable").await.0, StatusCode::OK);
    let (_, restored) = call(&s, Method::GET, PROJECT, None).await;
    assert_eq!(restored["data"]["probe_setting"], "saved");
}

#[laravel::test(app = crate::app::testing)]
async fn probe_live_events_wait_for_commit_and_discard_refused_updates(app: Application) {
    let s = state(&app).await;
    let id = create_project(&s).await;
    assert_eq!(switch(&s, "probe", "enable").await.0, StatusCode::OK);

    let owner = crate::extensions::registry()
        .project_setting_owner("probe_setting")
        .unwrap();
    crate::api::transaction(async || {
        owner
            .update_project_settings(
                id,
                Map::from_iter([("probe_setting".into(), json!("saved"))]),
            )
            .await?;
        assert!(
            probe_events(&s).await.is_empty(),
            "the outbox is empty inside the transaction"
        );
        Ok(())
    })
    .await
    .unwrap();

    let mut committed = probe_events(&s).await;
    assert_eq!(committed.len(), 1);
    let (subject, event) = committed.pop().unwrap();
    assert_eq!(subject, "orbit.events.probe.setting_changed");
    assert_eq!(event["type"], "probe.setting_changed");
    assert_eq!(event["id"], id);
    assert_eq!(event["data"], json!({"value": "saved"}));
    assert!(event["at"].is_string());

    let (status, body) = patch_project(
        &s,
        json!({"name": "Should roll back", "probe_setting": "reject"}),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(code(&body), "probe.setting_refused");
    assert_eq!(body["error"]["details"], json!({"project_id": id}));
    assert!(
        probe_events(&s).await.is_empty(),
        "a rollback emits no extension event"
    );
    let (_, project) = call(&s, Method::GET, PROJECT, None).await;
    assert_ne!(project["data"]["name"], "Should roll back");
    assert_eq!(project["data"]["probe_setting"], "saved");

    assert_eq!(
        patch_project(&s, json!({"probe_setting": "profile"}))
            .await
            .0,
        StatusCode::OK
    );
    let events = probe_events(&s).await;
    assert_eq!(events.len(), 1);
    assert_eq!(
        events[0].0,
        format!("orbit.profiles.{id}.probe.setting_changed")
    );
}

#[laravel::test(app = crate::app::testing)]
async fn probe_destroy_hook_runs_while_disabled_and_rolls_back_its_own_writes(app: Application) {
    let s = state(&app).await;
    let id = create_project(&s).await;
    assert_eq!(switch(&s, "probe", "enable").await.0, StatusCode::OK);
    assert_eq!(
        patch_project(&s, json!({"probe_setting": "held"})).await.0,
        StatusCode::OK
    );
    assert_eq!(switch(&s, "probe", "disable").await.0, StatusCode::OK);

    let (status, body) = call(&s, Method::DELETE, PROJECT, None).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(code(&body), "probe.project_held");
    assert_eq!(body["error"]["details"], json!({"project_id": id}));

    assert_eq!(switch(&s, "probe", "enable").await.0, StatusCode::OK);
    let (status, project) = call(&s, Method::GET, PROJECT, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(project["data"]["probe_setting"], "held");
    assert_eq!(
        patch_project(&s, json!({"probe_setting": "released"}))
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(switch(&s, "probe", "disable").await.0, StatusCode::OK);
    assert_eq!(
        call(&s, Method::DELETE, PROJECT, None).await.0,
        StatusCode::OK
    );
    assert_eq!(
        call(&s, Method::GET, PROJECT, None).await.0,
        StatusCode::NOT_FOUND
    );
}

#[laravel::test(app = crate::app::testing_mcp)]
async fn probe_http_and_mcp_get_the_same_authenticated_caller(app: Application) {
    let s = state(&app).await;
    assert_eq!(switch(&s, "probe", "enable").await.0, StatusCode::OK);
    let now = chrono::Utc::now();
    crate::db::insert_node("operator", "ssh.example.com", &[], now)
        .await
        .unwrap();
    crate::db::access::set_address("operator", Some("10.44.0.40"))
        .await
        .unwrap();
    crate::db::access::add_grant("operator", crate::api::tests::SERVING_NODE, now)
        .await
        .unwrap();

    let rpc = json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": "probe-caller"},
    });
    let response = app
        .get("/api/v1/probe/caller")
        .with_ip([10, 44, 0, 40])
        .await;
    assert_eq!(response.status(), StatusCode::OK, "{}", response.text());
    let http: Value = serde_json::from_str(&response.text()).unwrap();
    assert_eq!(http["data"], json!({"node": "operator", "online": false}));

    let reply = app
        .post("/mcp")
        .with_ip([10, 44, 0, 40])
        .json(rpc.clone())
        .await;
    assert_eq!(reply.status(), StatusCode::OK, "{}", reply.text());
    let reply: Value = serde_json::from_str(&reply.text()).unwrap();
    assert_eq!(reply["result"]["isError"], false);
    let mcp: Value =
        serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(mcp, http);

    let http = app
        .get("/api/v1/probe/caller")
        .with_ip([10, 44, 0, 41])
        .await;
    let mcp = app.post("/mcp").with_ip([10, 44, 0, 41]).json(rpc).await;
    assert_eq!(http.status(), StatusCode::FORBIDDEN);
    assert_eq!(mcp.status(), StatusCode::FORBIDDEN);
    let error: Value = serde_json::from_str(&http.text()).unwrap();
    assert_eq!(code(&error), "peer.identity_unknown");
    assert_eq!(mcp.text(), http.text());
}

#[laravel::test(app = crate::app::testing)]
async fn probe_committed_settings_are_published_to_real_nats(app: Application) {
    use futures::StreamExt as _;

    let Some(server) = crate::nats_auth::tests::Live::start(&[]).await else {
        return;
    };
    let s = state(&app).await;
    let id = create_project(&s).await;
    assert_eq!(switch(&s, "probe", "enable").await.0, StatusCode::OK);

    let topic = "omega.events.probe.setting_changed";
    let client = server.realtime().await;
    let mut subscription = client.subscribe(topic).await.unwrap();
    client.flush().await.unwrap();

    let mut publisher = (*s).clone();
    publisher.nats = server.gateway.clone();
    publisher.subject_prefix = "omega".into();
    let publisher = tokio::spawn(crate::realtime::run(publisher));

    assert_eq!(
        patch_project(&s, json!({"probe_setting": "published"}))
            .await
            .0,
        StatusCode::OK
    );
    let received = tokio::time::timeout(std::time::Duration::from_secs(5), subscription.next())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(received.subject.as_str(), topic);
    let event: Value = serde_json::from_slice(&received.payload).unwrap();
    assert_eq!(event["id"], id);
    assert_eq!(event["data"]["value"], "published");
    publisher.abort();
    assert!(publisher.await.unwrap_err().is_cancelled());
}
