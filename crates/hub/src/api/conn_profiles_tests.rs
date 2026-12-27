use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
};

use axum::http::{Method, StatusCode};
use chrono::Utc;
use futures::future::BoxFuture;
use laravel::{
    Application,
    container::Inject,
    http::{Next, Request, Response, middleware},
};
use laravel_database::db::migrations::Migrator;
use serde_json::{Value, json};

use super::tests::{HubRequests, SERVING_NODE, TestState, call, state};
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
    let id = orbit_hub_test_support::instance_on("edge", "shop", "laravel-app", "active").await;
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
    // The caller has no edge grant, so its own view leaves the carried thread out; the phone still sees it.
    assert_eq!(
        body["data"]["settings"]["attachedThreads"]["threads"],
        json!([])
    );
    let shown = app.get(PATCH).with_ip(PHONE_IP).await.json();
    assert_eq!(
        shown["data"]["settings"]["attachedThreads"]["threads"]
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

const LAPTOP_IP: [u8; 4] = [10, 44, 0, 13];

async fn as_laptop(
    app: &Application,
    method: Method,
    path: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let request = app.request(method, path).with_ip(LAPTOP_IP);
    let response = match body {
        Some(body) => request.json(body).await,
        None => request.await,
    };
    (response.status(), response.json())
}

async fn as_phone(
    app: &Application,
    method: Method,
    path: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let request = app.request(method, path).with_ip(PHONE_IP);
    let response = match body {
        Some(body) => request.json(body).await,
        None => request.await,
    };
    (response.status(), response.json())
}

/// A Conn environment `environment` served by a new node `node`.
async fn environment(node: &str, address: &str, project: &str, environment: &str) {
    let now = Utc::now();
    db::insert_node(node, address, &[], now).await.unwrap();
    let id = orbit_hub_test_support::instance_on(node, project, "laravel-app", "active").await;
    let ip = format!("10.44.0.{}", 20 + id);
    conn::reserve(id, node, &ip, (3800, 3999), now)
        .await
        .unwrap()
        .unwrap();
    conn::set_environment_id(id, environment, now)
        .await
        .unwrap();
}

fn thread_ids(body: &Value) -> Vec<String> {
    body["data"]["settings"]["attachedThreads"]["threads"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| {
            format!(
                "{}/{}",
                t["environmentId"].as_str().unwrap(),
                t["threadId"].as_str().unwrap()
            )
        })
        .collect()
}

#[laravel::test(app = crate::app::testing)]
async fn a_restricted_device_uses_only_its_own_profile_and_sees_only_threads_it_may_open(
    app: Application,
) {
    let s = state(&app).await;
    enable(&s).await;
    environment("edge", "192.168.6.10", "shop", "env-edge").await;
    environment("far", "192.168.6.11", "blog", "env-far").await;
    // The phone is a Hub admin with grants to both servers; the laptop reaches only edge.
    peer("phone", "10.44.0.12", SERVING_NODE).await;
    let now = Utc::now();
    db::access::add_grant("phone", "edge", now).await.unwrap();
    db::access::add_grant("phone", "far", now).await.unwrap();
    peer("laptop", "10.44.0.13", "edge").await;

    let (status, home) =
        as_phone(&app, Method::POST, PROFILES, Some(json!({"name": "home"}))).await;
    assert_eq!(status, StatusCode::CREATED, "{home}");
    let home = home["data"]["id"].as_i64().unwrap();
    let (status, work) =
        as_phone(&app, Method::POST, PROFILES, Some(json!({"name": "work"}))).await;
    assert_eq!(status, StatusCode::CREATED, "{work}");
    let work = work["data"]["id"].as_i64().unwrap();

    // The laptop can neither list, create nor bind itself to a profile.
    for (method, path, body) in [
        (Method::GET, PROFILES, None),
        (Method::POST, PROFILES, Some(json!({"name": "mine"}))),
        (
            Method::PUT,
            "/api/v1/conn/me/profile",
            Some(json!({"profile_id": home})),
        ),
    ] {
        let (status, body) = as_laptop(&app, method.clone(), path, body).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {path}: {body}");
        assert_eq!(body["error"]["code"], "node_access.required", "{body}");
    }

    // The admin binds the laptop and itself to home.
    let (status, bound) = as_phone(
        &app,
        Method::PUT,
        "/api/v1/conn/me/profile",
        Some(json!({"profile_id": home, "node": "laptop"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{bound}");
    assert_eq!(bound["data"]["name"], "laptop");
    assert_eq!(bound["data"]["profile"]["id"], home);
    let (status, body) = as_phone(
        &app,
        Method::PUT,
        "/api/v1/conn/me/profile",
        Some(json!({"profile_id": home, "node": "ghost"})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let (status, body) = as_phone(
        &app,
        Method::PUT,
        "/api/v1/conn/me/profile",
        Some(json!({"profile_id": home})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // The laptop confirms its binding but cannot move itself or another node to another profile.
    let (status, me) = as_laptop(&app, Method::GET, "/api/v1/conn/me", None).await;
    assert_eq!(status, StatusCode::OK, "{me}");
    assert_eq!(me["data"]["profile"]["id"], home);
    let (status, body) = as_laptop(
        &app,
        Method::PUT,
        "/api/v1/conn/me/profile",
        Some(json!({"profile_id": home})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    for body in [
        json!({"profile_id": work}),
        json!({"profile_id": home, "node": "phone"}),
    ] {
        let (status, refused) =
            as_laptop(&app, Method::PUT, "/api/v1/conn/me/profile", Some(body)).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{refused}");
        assert_eq!(refused["error"]["code"], "node_access.required");
    }

    // The laptop cannot read or patch a profile it is not bound to, nor learn whether one exists.
    let appearance = json!({"sections": {"appearance": {"version": 0, "value": {"schema": 1, "mode": "dark", "contrast": 100}}}});
    for key in [work.to_string(), "work".to_owned(), "missing".to_owned()] {
        let path = format!("{PROFILES}/{key}/settings");
        for (method, body) in [
            (Method::GET, None),
            (Method::PATCH, Some(appearance.clone())),
        ] {
            let (status, refused) = as_laptop(&app, method.clone(), &path, body).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{method} {path}: {refused}");
            assert_eq!(refused["error"]["code"], "node_access.required");
        }
    }

    // The admin attaches threads on both servers to the shared profile.
    let both = json!({"sections": {"attachedThreads": {"version": 0, "value": {"schema": 1, "threads": [
        {"environmentId": "env-edge", "threadId": "t-edge"},
        {"environmentId": "env-far", "threadId": "t-far"}
    ]}}}});
    let (status, shown) = as_phone(&app, Method::PATCH, PATCH, Some(both)).await;
    assert_eq!(status, StatusCode::OK, "{shown}");
    assert_eq!(thread_ids(&shown), ["env-edge/t-edge", "env-far/t-far"]);

    // The laptop sees only the thread on edge, by name or by id.
    for key in ["home".to_owned(), home.to_string()] {
        let (status, shown) = as_laptop(
            &app,
            Method::GET,
            &format!("{PROFILES}/{key}/settings"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{shown}");
        assert_eq!(thread_ids(&shown), ["env-edge/t-edge"]);
    }

    // Saving its view keeps the thread it could not see, and it cannot add one on far.
    let (status, refused) = as_laptop(&app, Method::PATCH, PATCH, Some(json!({"sections": {"attachedThreads": {"version": 1, "value": {"schema": 1, "threads": [
        {"environmentId": "env-far", "threadId": "t-new"}
    ]}}}}))).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
    let (status, saved) = as_laptop(&app, Method::PATCH, PATCH, Some(json!({"sections": {"attachedThreads": {"version": 1, "value": {"schema": 1, "threads": [
        {"environmentId": "env-edge", "threadId": "t-edge"},
        {"environmentId": "env-edge", "threadId": "t-edge-2"}
    ]}}}}))).await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    assert_eq!(thread_ids(&saved), ["env-edge/t-edge", "env-edge/t-edge-2"]);
    let (_, shown) = as_phone(&app, Method::GET, PATCH, None).await;
    assert_eq!(
        thread_ids(&shown),
        ["env-edge/t-edge", "env-edge/t-edge-2", "env-far/t-far"]
    );

    // The admin still lists every profile and reads any of them.
    let (status, list) = as_phone(&app, Method::GET, PROFILES, None).await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(list["data"].as_array().unwrap().len(), 2);
    let (status, _) = as_phone(
        &app,
        Method::GET,
        &format!("{PROFILES}/work/settings"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}

/// The bound and unbound `GET /conn/me` answers in `contracts/conn-me.json`, which Conn's `OrbitProfileClient` tests
/// decode too. Only the profile's `updated_at` differs per run; it must keep the fixture's RFC 3339 form.
#[laravel::test(app = crate::app::testing)]
async fn conn_me_answers_match_the_shared_contract_fixture(app: Application) {
    let fixture: Value =
        serde_json::from_str(include_str!("../../../../contracts/conn-me.json")).unwrap();
    let s = state(&app).await;
    peer("phone", "10.44.0.12", SERVING_NODE).await;
    enable(&s).await;

    let (status, unbound) = as_phone(&app, Method::GET, "/api/v1/conn/me", None).await;
    assert_eq!(status, StatusCode::OK, "{unbound}");
    assert_eq!(unbound, fixture["unbound"], "unbound /conn/me");

    let (status, created) =
        as_phone(&app, Method::POST, PROFILES, Some(json!({"name": "home"}))).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let profile = &created["data"]["id"];
    let (status, mut bound) = as_phone(
        &app,
        Method::PUT,
        "/api/v1/conn/me/profile",
        Some(json!({"profile_id": profile})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{bound}");
    let (status, mut me) = as_phone(&app, Method::GET, "/api/v1/conn/me", None).await;
    assert_eq!(status, StatusCode::OK, "{me}");
    assert_eq!(
        me, bound,
        "PUT /conn/me/profile answers what GET /conn/me reads"
    );

    let expected = fixture["bound"]["data"]["profile"]["updated_at"]
        .as_str()
        .unwrap();
    for answer in [&mut bound, &mut me] {
        let updated_at = answer["data"]["profile"]["updated_at"].take();
        let updated_at = updated_at.as_str().expect("updated_at is a string");
        chrono::DateTime::parse_from_rfc3339(updated_at).expect("updated_at is RFC 3339");
        assert_eq!(
            updated_at.len(),
            expected.len(),
            "{updated_at} has the fixture's precision"
        );
        assert!(
            updated_at.ends_with("+00:00"),
            "{updated_at} is UTC with an offset"
        );
        answer["data"]["profile"]["updated_at"] = json!(expected);
    }
    assert_eq!(me, fixture["bound"], "bound /conn/me");
}

/// `docs/openapi.json` requires exactly the fields the `contracts/conn-me.json` answers carry, so a client generated
/// from the document decodes them without optional fields. `GET /conn/me` names the `ConnMe` schema its definition
/// derives (a nullable `profile`); `PUT /conn/me/profile` keeps its hand-written `oneOf`.
#[test]
fn conn_me_document_requires_the_contract_fields() {
    let fixture: Value =
        serde_json::from_str(include_str!("../../../../contracts/conn-me.json")).unwrap();
    let openapi: Value =
        serde_json::from_str(include_str!("../../../../docs/openapi.json")).unwrap();
    let sorted = |value: &Value| {
        let mut names: Vec<String> = match value {
            Value::Object(fields) => fields.keys().cloned().collect(),
            Value::Array(names) => names
                .iter()
                .map(|name| name.as_str().unwrap().to_owned())
                .collect(),
            other => panic!("{other} names no fields"),
        };
        names.sort_unstable();
        names
    };
    let resolve = |schema: &Value| -> Value {
        match schema["$ref"].as_str() {
            Some(uri) => openapi
                .pointer(uri.strip_prefix('#').unwrap())
                .unwrap_or_else(|| panic!("{uri} resolves"))
                .clone(),
            None => schema.clone(),
        }
    };
    for (path, method) in [
        ("/api/v1/conn/me", "get"),
        ("/api/v1/conn/me/profile", "put"),
    ] {
        let data = resolve(
            &openapi["paths"][path][method]["responses"]["200"]["content"]["application/json"]["schema"]
                ["properties"]["data"],
        );
        assert_eq!(
            sorted(&data["required"]),
            sorted(&fixture["bound"]["data"]),
            "{method} {path}"
        );
        let profile = &data["properties"]["profile"];
        let (bound, nullable) = match profile.get("oneOf") {
            Some(one_of) => (one_of[0].clone(), one_of[1] == json!({"type": "null"})),
            None => (
                profile.clone(),
                profile["type"] == json!(["object", "null"]),
            ),
        };
        assert_eq!(
            sorted(&bound["required"]),
            sorted(&fixture["bound"]["data"]["profile"]),
            "{method} {path} profile"
        );
        assert!(
            nullable,
            "{method} {path}: an unbound node has a null profile"
        );
    }
}

/// Replaces each `updated_at` in `answer` with the fixture's, after checking it has the fixture's RFC 3339 UTC form.
fn pin_updated_at(answer: &mut Value, expected: &str) {
    match answer {
        Value::Object(fields) => {
            for (name, value) in fields.iter_mut() {
                if name == "updated_at" {
                    let actual = value.as_str().expect("updated_at is a string");
                    chrono::DateTime::parse_from_rfc3339(actual).expect("updated_at is RFC 3339");
                    assert_eq!(
                        actual.len(),
                        expected.len(),
                        "{actual} has the fixture's precision"
                    );
                    assert!(actual.ends_with("+00:00"), "{actual} is UTC with an offset");
                    *value = json!(expected);
                } else {
                    pin_updated_at(value, expected);
                }
            }
        }
        Value::Array(items) => items
            .iter_mut()
            .for_each(|item| pin_updated_at(item, expected)),
        _ => {}
    }
}

/// `contracts/conn-profiles.json` holds the profile and settings answers Conn's clients decode. Orbit's handlers
/// answer exactly these to the fixture's requests.
#[laravel::test(app = crate::app::testing)]
async fn conn_profile_answers_match_the_shared_contract_fixture(app: Application) {
    let fixture: Value =
        serde_json::from_str(include_str!("../../../../contracts/conn-profiles.json")).unwrap();
    let expected = fixture["create"]["answer"]["data"]["updated_at"]
        .as_str()
        .unwrap();
    let s = state(&app).await;
    peer("phone", "10.44.0.12", SERVING_NODE).await;
    enable(&s).await;

    let settings = format!("{PROFILES}/1/settings");
    for (name, method, path) in [
        ("create", Method::POST, PROFILES),
        ("list", Method::GET, PROFILES),
        ("settings_show", Method::GET, settings.as_str()),
        ("settings_patch", Method::PATCH, settings.as_str()),
        ("settings_conflict", Method::PATCH, settings.as_str()),
        ("thread_tabs_patch", Method::PATCH, settings.as_str()),
    ] {
        let case = &fixture[name];
        let body = case.get("request").cloned();
        let (status, mut answer) = as_phone(&app, method, path, body).await;
        assert_eq!(
            u64::from(status.as_u16()),
            case["status"].as_u64().unwrap(),
            "{name}: {answer}"
        );
        pin_updated_at(&mut answer, expected);
        assert_eq!(answer, case["answer"], "{name}");
    }
}

/// Thread tabs keep the settings' own semantics: one optional section per profile, its version, its notice, and all or
/// nothing on a refusal.
#[laravel::test(app = crate::app::testing)]
async fn thread_tabs_settings_round_trip(app: Application) {
    const OFFICE: &str = "/api/v1/conn/profiles/office/settings";
    let s = state(&app).await;
    enable(&s).await;
    let id = create(&s).await;
    let (status, body) = call(&s, Method::POST, PROFILES, Some(json!({"name": "office"}))).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let patch = |section: &str, version: i64, value: Value| json!({"sections": {section: {"version": version, "value": value}}});

    // An absent section stays absent through an older client's writes.
    let appearance = json!({"schema": 1, "mode": "dark", "contrast": 100});
    let (status, body) = call(
        &s,
        Method::PATCH,
        PATCH,
        Some(patch("appearance", 0, appearance.clone())),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body["data"]["settings"].get("threadTabs").is_none());
    events(&s).await;

    // One thread id on two environments is two threads. The add-on is configured nowhere on this Hub.
    let fixture: Value =
        serde_json::from_str(include_str!("../../../../contracts/conn-profiles.json")).unwrap();
    let mut tabs =
        fixture["thread_tabs_patch"]["request"]["sections"]["threadTabs"]["value"].clone();
    let mut elsewhere = tabs["threads"][0].clone();
    elsewhere["environmentId"] = json!("env-2");
    elsewhere["selected"] = json!("files");
    tabs["threads"].as_array_mut().unwrap().push(elsewhere);
    let (status, body) = call(
        &s,
        Method::PATCH,
        PATCH,
        Some(patch("threadTabs", 0, tabs.clone())),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["settings"]["threadTabs"], tabs);
    let notices = events(&s).await;
    assert_eq!(notices.len(), 1);
    assert_eq!(
        notices[0].1["data"],
        json!({"profile_id": id, "version": 3})
    );

    // The same thread in another profile is its own.
    let mut office = tabs.clone();
    office["threads"].as_array_mut().unwrap().truncate(1);
    office["threads"][0]["selected"] = json!("terminal");
    let (status, body) = call(
        &s,
        Method::PATCH,
        OFFICE,
        Some(patch("threadTabs", 0, office.clone())),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    events(&s).await;

    // A stale or unsafe write changes nothing, the valid section beside it included, and sends no notice.
    let before = call(&s, Method::GET, PATCH, None).await;
    let (status, stale) = call(
        &s,
        Method::PATCH,
        PATCH,
        Some(patch("threadTabs", 0, office.clone())),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{stale}");
    assert_eq!(
        stale["error"]["details"],
        json!({"current_version": 3, "sections": {"threadTabs": 1}})
    );
    let mut unsafe_tabs = tabs.clone();
    unsafe_tabs["threads"][0]["tabs"][0]["destination"]["url"] =
        json!("https://app.example.test/?token=synthetic-marker");
    let mut unselected = tabs.clone();
    unselected["threads"][1]["selected"] = json!("synthetic-marker");
    let mut twice = tabs.clone();
    twice["threads"][1]["environmentId"] = json!("env-1");
    let mut large = tabs.clone();
    large["threads"][0]["tabs"] = json!(
        (0..101)
            .map(|n| json!({"id": format!("tab-{n}"), "kind": "browser"}))
            .collect::<Vec<_>>()
    );
    let mut unsafe_link = tabs.clone();
    unsafe_link["threads"][0]["tabs"][0]["destination"]["url"] =
        json!("https://app.example.test/reset?reset%5Fkey=synthetic-marker");
    let mut unsafe_query = tabs.clone();
    unsafe_query["threads"][0]["tabs"][5]["destination"]["route"] =
        json!("/run?query=SELECT%20synthetic-marker");
    let mut unsafe_thread = tabs.clone();
    unsafe_thread["threads"][0]["threadId"] = json!("https://sam:synthetic-marker@example.test/");
    let mut unsafe_environment = tabs.clone();
    unsafe_environment["threads"][1]["environmentId"] = json!("token=synthetic-marker");
    // Over 32 KiB only through its nulls, which the Hub would store.
    let nulls = json!({"schema": 1, "threads": [{"environmentId": "env", "threadId": "t", "tabs":
        (0..100).map(|n| json!({"id": format!("{n:080}"), "kind": "browser", "title": "x".repeat(200),
            "destination": null})).collect::<Vec<_>>()
    }]});
    let mut numbered_key = tabs.clone();
    numbered_key["threads"][0]["tabs"][0]["destination"]["url"] =
        json!("https://app.example.test/console?api%4Bey1=synthetic-marker");
    let mut joined_name = tabs.clone();
    joined_name["threads"][1]["tabs"][5]["destination"]["route"] =
        json!("/sign-in?codeverifier=synthetic-marker");
    let mut unsafe_title = tabs.clone();
    unsafe_title["threads"][0]["tabs"][0]["title"] = json!("Console apiKey1=synthetic-marker");
    let mut labelled_thread = tabs.clone();
    labelled_thread["threads"][0]["threadId"] = json!("apiKey1:synthetic-marker");
    for (value, at) in [
        (unsafe_tabs, "threads.0"),
        (numbered_key, "threads.0"),
        (joined_name, "threads.1"),
        (unsafe_title, "threads.0"),
        (labelled_thread, "threads.0"),
        (unsafe_link, "threads.0"),
        (unsafe_query, "threads.0"),
        (unsafe_thread, "threads.0"),
        (unsafe_environment, "threads.1"),
        (nulls, "threads.0"),
        (unselected, "threads.1.selected"),
        (twice, "threads.1"),
        (large, "threads.0.tabs"),
    ] {
        let mut body = patch("threadTabs", 1, value);
        body["sections"]["appearance"] = json!({"version": 1, "value": null});
        let (status, refused) = call(&s, Method::PATCH, PATCH, Some(body)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
        assert!(
            refused["error"]["details"]
                .get(format!("sections.threadTabs.value.{at}"))
                .is_some(),
            "{refused}"
        );
        assert!(!refused.to_string().contains("synthetic-marker"));
    }
    assert_eq!(call(&s, Method::GET, PATCH, None).await, before);
    assert!(events(&s).await.is_empty());

    // An older client's write leaves the section alone. Null removes it and keeps its version counting.
    let (_, body) = call(
        &s,
        Method::PATCH,
        PATCH,
        Some(patch("appearance", 1, appearance)),
    )
    .await;
    assert_eq!(body["data"]["settings"]["threadTabs"], tabs);
    assert_eq!(body["data"]["sections"]["threadTabs"]["version"], 1);
    let (_, body) = call(
        &s,
        Method::PATCH,
        PATCH,
        Some(patch("threadTabs", 1, Value::Null)),
    )
    .await;
    assert!(
        body["data"]["settings"].get("threadTabs").is_none(),
        "{body}"
    );
    assert_eq!(body["data"]["sections"]["threadTabs"]["version"], 2);
    let (_, body) = call(&s, Method::GET, OFFICE, None).await;
    assert_eq!(body["data"]["settings"]["threadTabs"], office);
    assert_redacted().await;
}

/// Stores a profile's settings, document version and section versions as an older Hub wrote them.
async fn store_profile(id: i64, settings: Value, version: i64, section_meta: Value) {
    db::sql(
        "UPDATE conn_profiles SET settings = ?2, settings_version = ?3, section_meta = ?4 WHERE id = ?1",
    )
    .unwrap()
    .bind(id)
    .bind(settings.to_string())
    .bind(version)
    .bind(section_meta.to_string())
    .statement()
    .await
    .unwrap();
}

const DROP_BUILTIN_PANELS: &str = "2026_12_19_950000_conn_drop_builtin_panels";

/// Runs the conn extension's `conn_drop_builtin_panels` migration again, as the Hub runs it when it starts, on the
/// profiles stored since, and answers the `conn_profiles` rows it changed.
async fn drop_stored_builtin_panels() -> Vec<i64> {
    let before = profile_rows().await;
    db::sql("DELETE FROM migrations WHERE migration = ?1")
        .unwrap()
        .bind(DROP_BUILTIN_PANELS)
        .statement()
        .await
        .unwrap();
    let ran = Migrator {
        connection: laravel::db::default_connection().unwrap(),
        migrations: &crate::extensions::registry().migrations(),
    }
    .migrate(|_| ())
    .await
    .unwrap();
    assert_eq!(ran, 1, "only the dropped migration runs again");
    let after = profile_rows().await;
    after
        .iter()
        .filter(|row| !before.contains(row))
        .map(|row| row.0)
        .collect()
}

async fn profile_rows() -> Vec<(i64, String, i64, String, String)> {
    db::sql("SELECT id, settings, settings_version, section_meta, updated_at FROM conn_profiles ORDER BY id")
        .unwrap()
        .select()
        .await
        .unwrap()
        .iter()
        .map(|r| {
            (
                r.try_get(0).unwrap(),
                r.try_get(1).unwrap(),
                r.try_get(2).unwrap(),
                r.try_get(3).unwrap(),
                r.try_get(4).unwrap(),
            )
        })
        .collect()
}

/// Profiles stored with `driver: "builtin"` panel rows lose those rows once, with a new `panels` and document version
/// so bound devices refresh. Patches then refuse the rows, keep version conflicts, and accept unrelated edits.
#[laravel::test(app = crate::app::testing)]
async fn conn_profiles_lose_stored_builtin_panels_once_and_refuse_them_after(app: Application) {
    let s = state(&app).await;
    peer("phone", "10.44.0.12", SERVING_NODE).await;
    enable(&s).await;
    let home = create(&s).await;
    let mut ids = vec![home];
    for name in ["office", "plain"] {
        let (status, body) = call(&s, Method::POST, PROFILES, Some(json!({"name": name}))).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        ids.push(body["data"]["id"].as_i64().unwrap());
    }
    let (office, plain) = (ids[1], ids[2]);
    let (status, bound) = as_phone(
        &app,
        Method::PUT,
        "/api/v1/conn/me/profile",
        Some(json!({"profile_id": home})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{bound}");

    let tasks = json!({"id": "tasks", "driver": "orbit", "name": "Tasks", "orbitProject": "orbit",
        "url": "https://tasks.example.com/", "custom": {"kept": true}});
    let appearance = json!({"schema": 1, "mode": "dark", "contrast": 100,
        "themes": {"dark": {"id": "nord", "source": "builtin"}}});
    let written =
        json!({"version": 3, "updated_at": "2026-12-01T00:00:00+00:00", "updated_by": "phone"});
    store_profile(
        home,
        json!({"workspaces": [], "appearance": appearance, "panels": {"schema": 2, "items": [
            {"id": "files", "driver": "builtin", "enabled": true}, tasks, {"id": "git", "driver": "builtin"}
        ]}}),
        5,
        json!({"panels": written, "appearance": {"version": 1, "updated_at": "2026-12-01T00:00:00+00:00",
            "updated_by": "phone"}}),
    )
    .await;
    store_profile(
        office,
        json!({"workspaces": [], "panels": {"schema": 2, "items": [{"id": "files", "driver": "builtin"}]}}),
        2,
        json!({"panels": written}),
    )
    .await;
    let shown = |id: i64| {
        let s = &s;
        async move {
            let (status, body) =
                call(s, Method::GET, &format!("{PROFILES}/{id}/settings"), None).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            body["data"].clone()
        }
    };
    let plain_before = shown(plain).await;

    assert_eq!(drop_stored_builtin_panels().await, [home, office]);

    let migrated = shown(home).await;
    assert_eq!(migrated["version"], 6);
    assert_eq!(
        migrated["settings"],
        json!({"workspaces": [], "appearance": appearance, "panels": {"schema": 2, "items": [tasks]}})
    );
    let panels = &migrated["sections"]["panels"];
    assert_eq!(panels["version"], 4);
    assert!(panels["updated_by"].is_null(), "{panels}");
    assert_eq!(panels["updated_at"], migrated["updated_at"]);
    assert_ne!(panels["updated_at"], written["updated_at"]);
    assert_eq!(migrated["sections"]["appearance"]["version"], 1);
    assert_eq!(migrated["sections"]["appearance"]["updated_by"], "phone");

    // An all-builtin list is left empty, and the empty list passes the section's checks again.
    let emptied = shown(office).await;
    assert_eq!(emptied["version"], 3);
    assert_eq!(
        emptied["settings"]["panels"],
        json!({"schema": 2, "items": []})
    );
    assert_eq!(emptied["sections"]["panels"]["version"], 4);
    assert_eq!(shown(plain).await, plain_before);

    // The node binding stays.
    let (status, me) = as_phone(&app, Method::GET, "/api/v1/conn/me", None).await;
    assert_eq!(status, StatusCode::OK, "{me}");
    assert_eq!(me["data"]["profile"]["id"], home);

    // Running it again changes nothing.
    assert!(drop_stored_builtin_panels().await.is_empty());
    assert_eq!(shown(home).await, migrated);
    assert_eq!(shown(office).await, emptied);

    let path = |id: i64| format!("{PROFILES}/{id}/settings");
    let (status, resubmitted) = call(
        &s,
        Method::PATCH,
        &path(office),
        Some(json!({"sections": {"panels": {"version": 4, "value": {"schema": 2, "items": []}}}})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{resubmitted}");

    // A client that resubmits a builtin row is refused, and nothing is written.
    let (status, refused) = call(
        &s,
        Method::PATCH,
        &path(home),
        Some(
            json!({"sections": {"panels": {"version": 4, "value": {"schema": 2, "items": [
                {"id": "files", "driver": "builtin"}, tasks
            ]}}}}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
    assert_eq!(refused["error"]["code"], "validation.failed");
    let details = refused["error"]["details"].as_object().unwrap();
    assert_eq!(
        details.keys().collect::<Vec<_>>(),
        ["sections.panels.value.items.0.driver"],
        "{refused}"
    );
    assert_eq!(shown(home).await, migrated);

    // A client that read the panels before the migration retries from the new version.
    let (status, stale) = call(
        &s,
        Method::PATCH,
        &path(home),
        Some(json!({"sections": {"panels": {"version": 3, "value": {"schema": 2, "items": []}}}})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{stale}");
    assert_eq!(stale["error"]["code"], "conn.settings_version_conflict");
    assert_eq!(
        stale["error"]["details"],
        json!({"current_version": 6, "sections": {"panels": 4}})
    );
    assert_eq!(shown(home).await, migrated);

    // An unrelated edit goes through and leaves the migrated panels as they are.
    let (status, edited) = as_phone(
        &app,
        Method::PATCH,
        &path(home),
        Some(json!({"sections": {"workspaces": {"version": 0, "value": [
            {"id": "w1", "name": "Work", "color": "blue", "icon": null}
        ]}}})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{edited}");
    assert_eq!(edited["data"]["version"], 7);
    assert_eq!(
        edited["data"]["settings"]["panels"],
        migrated["settings"]["panels"]
    );
    assert_eq!(edited["data"]["sections"]["panels"]["version"], 4);
}

/// How the next extension transaction meets a lost database connection, and how often one ran its work.
#[derive(Default)]
struct Faults {
    drop_before: AtomicBool,
    lose_acknowledgement: AtomicBool,
    runs: AtomicUsize,
}

/// The Hub's transactions with [`Faults`].
struct FaultyTransactions(Arc<Faults>);

fn lost_connection() -> laravel::Error {
    let lost = std::io::Error::from(std::io::ErrorKind::ConnectionReset);
    laravel::Error::from(laravel::db::DatabaseError::Io(lost))
}

impl orbit_extension::Transactions for FaultyTransactions {
    fn transaction<'a>(
        &'a self,
        work: BoxFuture<'a, laravel::Result<()>>,
    ) -> BoxFuture<'a, laravel::Result<()>> {
        Box::pin(async move {
            if self.0.drop_before.swap(false, SeqCst) {
                laravel::db::default_connection()?.disconnect();
            }
            let lose = self.0.lose_acknowledgement.swap(false, SeqCst);
            db::transaction(async move |_| {
                self.0.runs.fetch_add(1, SeqCst);
                work.await?;
                if lose {
                    // Runs once the commit is durable: the caller hears of a lost connection instead.
                    laravel::db::after_commit(|| async { Err(lost_connection()) }).await?;
                }
                Ok(())
            })
            .await
        })
    }
}

fn testing_with_faults() -> Application {
    crate::app::testing_builder(|_| {})
        .with_services(|services| {
            services.singleton(|_| async { Ok(Faults::default()) });
            services.singleton_as(|app| async move {
                let faults = app.resolve::<Faults>().await?;
                Ok(Arc::new(FaultyTransactions(faults)) as Arc<dyn orbit_extension::Transactions>)
            });
        })
        .create()
}

/// `laravel-rust` runs a query again when its connection drops, but never a transaction. A settings patch whose
/// connection drops before it starts applies once. One that commits and loses its acknowledgement answers an error,
/// keeps its one write and one event, and a repeat of it is refused by the version it names.
#[laravel::test(app = testing_with_faults)]
async fn reconnect_does_not_repeat_effect(app: Application) {
    assert!(
        laravel::db::is_lost_connection(&lost_connection()),
        "the error Laravel runs a query again on"
    );
    let s = state(&app).await;
    enable(&s).await;
    create(&s).await;
    events(&s).await;
    let faults = app.resolve::<Faults>().await;
    let stored = async || -> (i64, i64) {
        let row = db::sql("SELECT COUNT(*), MAX(settings_version) FROM conn_profiles")
            .unwrap()
            .select_one()
            .await
            .unwrap()
            .unwrap();
        (row.try_get(0).unwrap(), row.try_get(1).unwrap())
    };
    let patch = |version: i64, contrast: i64| {
        json!({"sections": {"appearance": {
            "version": version, "value": {"schema": 1, "mode": "dark", "contrast": contrast}
        }}})
    };

    faults.runs.store(0, SeqCst);
    faults.drop_before.store(true, SeqCst);
    let (status, body) = call(&s, Method::PATCH, PATCH, Some(patch(0, 100))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(faults.runs.load(SeqCst), 1);
    assert_eq!(stored().await, (1, 2));
    assert_eq!(events(&s).await.len(), 1);

    faults.lose_acknowledgement.store(true, SeqCst);
    let (status, body) = call(&s, Method::PATCH, PATCH, Some(patch(1, 90))).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_eq!(body["error"]["code"], "internal");
    assert!(body.get("data").is_none(), "{body}");
    assert_eq!(faults.runs.load(SeqCst), 2, "the work did not run again");
    assert_eq!(stored().await, (1, 3), "the committed write stays, once");
    let sent = events(&s).await;
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0].1["data"]["version"], 3);

    let (status, body) = call(&s, Method::PATCH, PATCH, Some(patch(1, 90))).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"]["code"], "conn.settings_version_conflict");
    assert_eq!(stored().await, (1, 3));
    assert!(events(&s).await.is_empty());
}
