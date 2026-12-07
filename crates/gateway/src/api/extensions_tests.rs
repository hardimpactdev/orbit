//! The extension switch over the API and MCP, with the test-only extensions `probe` and `probe-dependent`.

use axum::http::{Method, StatusCode};
use laravel::Application;
use laravel::testing::MakesHttpRequests;
use serde_json::{Value, json};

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
        .token("t")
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
            {"name": "probe", "description": "A test extension with one route and one MCP tool.",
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
    assert_eq!(code(&body), "validation_failed");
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
async fn an_extensions_routes_still_need_the_token(app: Application) {
    let res = app.request(Method::GET, "/api/v1/probe").await;
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
}

#[laravel::test(app = crate::app::testing)]
async fn a_disabled_extensions_tools_leave_the_list_and_refuse(app: Application) {
    let s = state(&app).await;
    let names = tool_names(&s).await;
    assert!(names.contains(&"extension-list".to_owned()), "{names:?}");
    assert!(!names.contains(&"probe-ping".to_owned()), "{names:?}");
    let (body, is_error) = tool(&s, "probe-ping", json!({})).await;
    assert!(is_error);
    assert_eq!(body["status"], 409);
    assert_eq!(code(&body), "extension.disabled");

    let (_, is_error) = tool(&s, "extension-enable", json!({"extension": "probe"})).await;
    assert!(!is_error);
    assert!(tool_names(&s).await.contains(&"probe-ping".to_owned()));
    let (body, is_error) = tool(&s, "probe-ping", json!({})).await;
    assert!(!is_error);
    assert_eq!(body["data"], json!({"pong": true}));
}

#[laravel::test(app = crate::app::testing)]
async fn the_extension_tools_return_the_apis_answers(app: Application) {
    let s = state(&app).await;
    let (body, is_error) = tool(&s, "extension-list", json!({})).await;
    assert!(!is_error);
    assert_eq!(body["data"][0]["name"], "probe");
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
    assert_eq!(code(&body), "validation_failed");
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
    let res = app.request(Method::POST, "/mcp").json(json!({})).await;
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
}

#[laravel::test(app = crate::app::testing)]
async fn disabling_keeps_the_switch_table_free_of_the_extension(app: Application) {
    let s = state(&app).await;
    switch(&s, "probe", "enable").await;
    assert_eq!(crate::db::extensions::enabled().await.unwrap(), ["probe"]);
    switch(&s, "probe", "disable").await;
    assert!(crate::db::extensions::enabled().await.unwrap().is_empty());
}

#[laravel::test(app = crate::app::testing)]
async fn the_conn_extension_serves_profiles_behind_its_switch(app: Application) {
    let s = state(&app).await;
    let (status, body) = call(&s, Method::GET, "/api/v1/conn/profiles", None).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(code(&body), "extension.disabled");
    assert!(
        !tool_names(&s)
            .await
            .contains(&"conn-profile-list".to_owned())
    );

    switch(&s, "conn", "enable").await;
    let (status, body) = call(
        &s,
        Method::POST,
        "/api/v1/conn/profiles",
        Some(json!({"name": "home"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (body, is_error) = tool(&s, "conn-profile-list", json!({})).await;
    assert!(!is_error, "{body}");
    assert_eq!(body["data"][0]["name"], "home");
    // A request without a known calling node cannot read or bind its own profile.
    let (body, is_error) = tool(&s, "conn-me", json!({})).await;
    assert!(is_error);
    assert_eq!(code(&body), "peer.identity_unknown");
}
