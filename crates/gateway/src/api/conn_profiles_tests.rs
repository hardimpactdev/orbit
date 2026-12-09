use axum::http::{Method, StatusCode};
use chrono::Utc;
use laravel::{
    Application,
    container::Inject,
    http::{Next, Request, Response, middleware},
};
use serde_json::{Value, json};

use super::tests::{GatewayRequests, SERVING_NODE, TestState, call, state};
use crate::{
    AppState,
    db::{self, activities, conn},
};

const PROFILES: &str = "/api/v1/conn/profiles";
const PATCH: &str = "/api/v1/conn/profiles/home/settings";
const PHONE_IP: [u8; 4] = [10, 44, 0, 12];

async fn enable(s: &TestState) {
    let (status, body) = call(s, Method::POST, "/api/v1/extensions/conn/enable", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

async fn create(s: &TestState) -> i64 {
    let (status, body) = call(s, Method::POST, PROFILES, Some(json!({"name": "home"}))).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    body["data"]["id"].as_i64().unwrap()
}

async fn tool(app: &Application, name: &str, arguments: Value) -> (Value, bool) {
    let response: Value = app
        .post("/mcp")
        .with_ip(PHONE_IP)
        .json(json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": name, "arguments": arguments}
        }))
        .await
        .json();
    let result = &response["result"];
    (
        serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap(),
        result["isError"].as_bool().unwrap(),
    )
}

async fn peer(node: &str, ip: &str, grant: &str) {
    let now = Utc::now();
    assert!(
        db::access::insert_operator_node(node, ip, "macos", now)
            .await
            .unwrap()
    );
    assert!(db::access::add_grant(node, grant, now).await.unwrap());
}

#[laravel::test(app = crate::app::testing_mcp)]
async fn conn_profile_tools_share_the_wireguard_caller_and_extension_switch(app: Application) {
    let s = state(&app).await;
    peer("phone", "10.44.0.12", SERVING_NODE).await;
    let (status, disabled) = call(&s, Method::GET, PROFILES, None).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(disabled["error"]["code"], "extension.disabled");
    let (disabled, error) = tool(&app, "conn-profile-list", json!({})).await;
    assert!(error);
    assert_eq!(disabled["error"]["code"], "extension.disabled");
    enable(&s).await;

    let unknown = app
        .get("/api/v1/conn/me")
        .with_ip([192, 0, 2, 31])
        .header("X-Forwarded-For", "10.44.0.12")
        .await;
    assert_eq!(unknown.status(), StatusCode::FORBIDDEN);
    assert_eq!(unknown.json()["error"]["code"], "peer.identity_unknown");

    let (me, error) = tool(&app, "conn-me", json!({})).await;
    assert!(!error, "{me}");
    assert_eq!(me["data"], json!({"name":"phone","profile":null}));
    let (created, error) = tool(&app, "conn-profile-create", json!({"name": "home"})).await;
    assert!(!error, "{created}");
    let profile = &created["data"];
    assert_eq!(profile["settings_version"], 1);
    let id = &profile["id"];
    let (list, error) = tool(&app, "conn-profile-list", json!({})).await;
    assert!(!error, "{list}");
    assert_eq!(list["data"], json!([profile]));

    let (binding, error) = tool(&app, "conn-me-profile", json!({"profile_id": id})).await;
    assert!(!error, "{binding}");
    assert_eq!(binding["data"], json!({"name":"phone","profile":profile}));
    let me: Value = app.get("/api/v1/conn/me").with_ip(PHONE_IP).await.json();
    assert_eq!(me, binding);
    let (_, serving) = call(&s, Method::GET, "/api/v1/conn/me", None).await;
    assert!(serving["data"]["profile"].is_null());

    let (shown, error) = tool(&app, "conn-profile-settings-show", json!({"profile": id})).await;
    assert!(!error, "{shown}");
    assert_eq!(shown["data"]["settings"], json!({"workspaces":[]}));
    let (patched, error) = tool(&app, "conn-profile-settings-patch", json!({
        "profile": "home", "sections": {"appearance": {"version": 0, "value": {"schema": 1, "mode": "dark", "contrast": 100}}}
    })).await;
    assert!(!error, "{patched}");
    assert_eq!(
        patched["data"]["sections"]["appearance"]["updated_by"],
        "phone"
    );
    assert_eq!(
        call(&s, Method::GET, PATCH, None).await,
        (StatusCode::OK, patched)
    );

    let (stale, error) = tool(
        &app,
        "conn-profile-settings-patch",
        json!({
            "profile": id, "sections": {"appearance": {"version": 0, "value": null}}
        }),
    )
    .await;
    assert!(error, "{stale}");
    assert_eq!(stale["status"], 409);
    assert_eq!(stale["error"]["code"], "conn.settings_version_conflict");
    assert_eq!(
        stale["error"]["details"],
        json!({"current_version":2,"sections":{"appearance":1}})
    );

    assert_redacted().await;
}

async fn assert_redacted() {
    let rows = activities::list(
        &activities::Filter {
            command: Some("conn:profile:settings:patch"),
            ..Default::default()
        },
        10,
    )
    .await
    .unwrap();
    assert!(!rows.is_empty());
    for row in rows {
        assert!(row.properties["input"].is_null(), "{row:?}");
        assert!(row.message.is_none(), "{row:?}");
    }
}

async fn events(s: &AppState) -> Vec<(String, Value)> {
    let mut events = Vec::new();
    crate::realtime::drain(s, |subject, bytes| {
        if subject.ends_with(".conn.profile.updated") {
            events.push((subject, serde_json::from_slice(&bytes).unwrap()));
        }
        std::future::ready(true)
    })
    .await;
    events
}

fn testing_with_outer_transaction() -> Application {
    crate::app::testing_builder(|_| {})
        .with_middleware(|middleware, _| {
            middleware.append(wrap_patch);
        })
        .create()
}

#[middleware]
async fn wrap_patch(state: Inject<AppState>, request: Request, next: Next) -> Response {
    let Some(action) = request.header("x-test-transaction").map(str::to_owned) else {
        return next.run(request).await;
    };
    let mut response = None;
    let result = db::transaction(async |_| {
        response = Some(next.run(request).await);
        assert!(
            events(&state).await.is_empty(),
            "the outer transaction is still open"
        );
        if action == "rollback" {
            return Err(laravel::Error::msg("rolled back by the test"));
        }
        Ok(())
    })
    .await;
    assert_eq!(result.is_err(), action == "rollback");
    response.unwrap()
}

#[laravel::test(app = testing_with_outer_transaction)]
async fn conn_settings_patch_is_atomic_redacted_and_queues_only_after_commit(app: Application) {
    let s = state(&app).await;
    enable(&s).await;
    let id = create(&s).await;
    let first = json!({"sections":{"devices.desktop":{
        "version":0, "value":{"schema":1,"values":{"label":"private settings fixture"}}
    }}});
    let response = app
        .request(Method::PATCH, PATCH)
        .header("x-test-transaction", "commit")
        .json(first)
        .await;
    assert_eq!(response.status(), StatusCode::OK, "{}", response.text());
    assert_eq!(response.json()["data"]["version"], 2);

    let committed = events(&s).await;
    assert_eq!(committed.len(), 1);
    assert_eq!(
        committed[0].0,
        format!("orbit.profiles.{id}.conn.profile.updated")
    );
    assert_eq!(committed[0].1["id"], id);
    assert_eq!(committed[0].1["type"], "conn.profile.updated");
    assert_eq!(committed[0].1["data"], json!({"profile_id":id,"version":2}));

    let mixed = json!({"sections":{
        "appearance":{"version":0,"value":{"schema":1,"mode":"dark","contrast":100}},
        "devices.desktop":{"version":0,"value":null}
    }});
    let (status, stale) = call(&s, Method::PATCH, PATCH, Some(mixed)).await;
    assert_eq!(status, StatusCode::CONFLICT, "{stale}");
    assert_eq!(stale["error"]["code"], "conn.settings_version_conflict");
    assert_eq!(
        stale["error"]["details"],
        json!({
            "current_version":2, "sections":{"appearance":0,"devices.desktop":1}
        })
    );
    assert!(events(&s).await.is_empty());

    let independent = json!({"sections":{"appearance":{"version":0,"value":{"schema":1,"mode":"dark","contrast":100}}}});
    let response = app
        .request(Method::PATCH, PATCH)
        .header("x-test-transaction", "rollback")
        .json(independent)
        .await;
    assert_eq!(response.status(), StatusCode::OK, "{}", response.text());
    assert_eq!(response.json()["data"]["version"], 3);
    assert!(events(&s).await.is_empty());
    let (_, shown) = call(&s, Method::GET, PATCH, None).await;
    assert_eq!(shown["data"]["version"], 2);
    assert!(shown["data"]["settings"].get("appearance").is_none());
    assert_eq!(
        shown["data"]["settings"]["devices"]["desktop"]["values"]["label"],
        "private settings fixture"
    );
    assert_redacted().await;
}

fn references(environment: &str, thread: &str) -> Value {
    json!({
        "sections": {
            "attachedThreads": {"version":0,"value":{"schema":1,"threads":[
                {"environmentId":environment,"threadId":thread}
            ]}},
            "panels": {"version":0,"value":{"schema":2,"items":[
                {"id":"tasks","driver":"orbit","name":"Tasks","orbitProject":"shop",
                 "environmentId":environment,"url":"https://shop.example.test/"}
            ]}}
        }
    })
}

#[laravel::test(app = crate::app::testing)]
async fn conn_settings_check_registered_environments_and_direct_access(app: Application) {
    let s = state(&app).await;
    enable(&s).await;
    create(&s).await;

    let now = Utc::now();
    db::insert_node("edge", "192.168.6.10", &[], now)
        .await
        .unwrap();
    let id = orbit_gateway_test_support::instance_on("edge", "shop", "laravel-app", "active").await;
    conn::reserve(id, "edge", "10.44.0.10", (3800, 3999), now)
        .await
        .unwrap()
        .unwrap();
    conn::set_environment_id(id, "env-1", now).await.unwrap();
    peer("phone", "10.44.0.12", SERVING_NODE).await;

    for environment in ["missing", "env-1"] {
        for (section, field) in [
            ("panels", "sections.panels.value.items.0.environmentId"),
            (
                "attachedThreads",
                "sections.attachedThreads.value.threads.0.environmentId",
            ),
        ] {
            let inputs = references(environment, "thread-1");
            let response = app
                .request(Method::PATCH, PATCH)
                .with_ip(PHONE_IP)
                .json(json!({"sections": {section: inputs["sections"][section]}}))
                .await;
            assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
            let body = response.json();
            assert!(body["error"]["details"][field].is_array(), "{body}");
        }
    }

    db::access::add_grant("phone", "edge", now).await.unwrap();
    let response = app
        .request(Method::PATCH, PATCH)
        .with_ip(PHONE_IP)
        .json(references("env-1", "thread-1"))
        .await;
    assert_eq!(response.status(), StatusCode::OK, "{}", response.text());

    // A caller without the edge grant can carry an unchanged thread through a merge.
    let mut carry = references("env-1", "thread-1");
    let sections = carry["sections"].as_object_mut().unwrap();
    sections.remove("panels");
    sections.get_mut("attachedThreads").unwrap()["version"] = json!(1);
    let (status, body) = call(&s, Method::PATCH, PATCH, Some(carry)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["data"]["settings"]["attachedThreads"]["threads"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    db::sql("DELETE FROM conn_environments WHERE instance_id = ?1")
        .unwrap()
        .bind(id)
        .statement()
        .await
        .unwrap();
    let (_, shown) = call(&s, Method::GET, PATCH, None).await;
    assert_eq!(
        shown["data"]["settings"]["attachedThreads"]["threads"],
        json!([])
    );
}
