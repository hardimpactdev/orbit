//! The six profile endpoints over HTTP, and their MCP tools.

use axum::http::{Method, StatusCode};
use laravel::Application;
use laravel::testing::MakesHttpRequests;
use orbit_extension::{Caller, Tool};
use serde_json::{Value, json};

use crate::testing::{node, project};

const P: &str = "/api/v1/conn/profiles";

async fn call(
    app: &Application,
    as_node: Option<&str>,
    method: Method,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut request = app.request(method, uri);
    if let Some(node) = as_node {
        request = request.header("x-test-node", node);
    }
    if let Some(body) = body {
        request = request.json(body);
    }
    let response = request.await;
    (
        response.status(),
        serde_json::from_str(&response.text()).unwrap_or(Value::Null),
    )
}

async fn create(app: &Application, name: &str) -> i64 {
    let (status, body) = call(
        app,
        Some("mac"),
        Method::POST,
        P,
        Some(json!({"name": name})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    body["data"]["id"].as_i64().unwrap()
}

async fn patch(app: &Application, by: &str, profile: i64, sections: Value) -> (StatusCode, Value) {
    call(
        app,
        Some(by),
        Method::PATCH,
        &format!("{P}/{profile}/settings"),
        Some(json!({ "sections": sections })),
    )
    .await
}

async fn show(app: &Application, profile: &str) -> Value {
    let (status, body) = call(
        app,
        Some("mac"),
        Method::GET,
        &format!("{P}/{profile}/settings"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["data"].clone()
}

fn code(body: &Value) -> &str {
    body["error"]["code"].as_str().unwrap_or_default()
}

fn appearance(mode: &str) -> Value {
    json!({"schema": 1, "mode": mode, "contrast": 100})
}

#[laravel::test(app = crate::testing::app)]
async fn a_new_profile_starts_with_no_workspaces_at_version_one(app: Application) {
    let id = create(&app, "home").await;
    let (_, body) = call(&app, Some("mac"), Method::GET, P, None).await;
    assert_eq!(body["data"][0]["name"], "home");
    assert_eq!(body["data"][0]["settings_version"], 1);
    let settings = show(&app, &id.to_string()).await;
    assert_eq!(settings["profile_id"], id);
    assert_eq!(settings["version"], 1);
    assert_eq!(settings["settings"], json!({"workspaces": []}));
    assert_eq!(settings["sections"], json!({}));
    assert_eq!(
        show(&app, "home").await,
        settings,
        "a profile is found by name too"
    );
}

#[laravel::test(app = crate::testing::app)]
async fn profiles_list_by_name(app: Application) {
    create(&app, "work").await;
    create(&app, "home").await;
    let (status, body) = call(&app, Some("mac"), Method::GET, P, None).await;
    assert_eq!(status, StatusCode::OK);
    let names: Vec<_> = body["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["name"].clone())
        .collect();
    assert_eq!(names, [json!("home"), json!("work")]);
}

#[laravel::test(app = crate::testing::app)]
async fn a_profile_name_is_unique_and_not_blank(app: Application) {
    create(&app, "home").await;
    for name in [
        json!("home"),
        json!(" "),
        json!("x".repeat(101)),
        Value::Null,
    ] {
        let (status, body) = call(
            &app,
            Some("mac"),
            Method::POST,
            P,
            Some(json!({"name": name})),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{name}: {body}");
        assert_eq!(code(&body), "validation_failed");
        assert!(
            body["error"]["details"]["errors"]["name"].is_array(),
            "{body}"
        );
    }
}

#[laravel::test(app = crate::testing::app)]
async fn an_unknown_profile_is_not_found(app: Application) {
    let (status, body) = call(
        &app,
        Some("mac"),
        Method::GET,
        &format!("{P}/nope/settings"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(code(&body), "not_found");
    let (status, _) = patch(
        &app,
        "mac",
        9,
        json!({"appearance": {"version": 0, "value": appearance("dark")}}),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[laravel::test(app = crate::testing::app)]
async fn me_is_the_calling_node_and_the_profile_it_binds_to(app: Application) {
    node("mac").await;
    let home = create(&app, "home").await;
    let work = create(&app, "work").await;
    let (status, body) = call(&app, Some("mac"), Method::GET, "/api/v1/conn/me", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"], json!({"name": "mac", "profile": null}));

    let (status, body) = call(
        &app,
        Some("mac"),
        Method::PUT,
        "/api/v1/conn/me/profile",
        Some(json!({"profile_id": home})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["profile"]["name"], "home");
    // A node belongs to one profile: binding again replaces the binding.
    call(
        &app,
        Some("mac"),
        Method::PUT,
        "/api/v1/conn/me/profile",
        Some(json!({"profile_id": work})),
    )
    .await;
    let (_, body) = call(&app, Some("mac"), Method::GET, "/api/v1/conn/me", None).await;
    assert_eq!(body["data"]["profile"]["id"], work);

    let (status, body) = call(
        &app,
        Some("mac"),
        Method::PUT,
        "/api/v1/conn/me/profile",
        Some(json!({"profile_id": 99})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(body["error"]["details"]["errors"]["profile_id"].is_array());
    let (status, _) = call(
        &app,
        Some("mac"),
        Method::PUT,
        "/api/v1/conn/me/profile",
        Some(json!({"profile_id": "1"})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[laravel::test(app = crate::testing::app)]
async fn a_binding_goes_with_its_node(app: Application) {
    node("mac").await;
    let home = create(&app, "home").await;
    call(
        &app,
        Some("mac"),
        Method::PUT,
        "/api/v1/conn/me/profile",
        Some(json!({"profile_id": home})),
    )
    .await;
    laravel::db::default_connection()
        .unwrap()
        .query("DELETE FROM nodes WHERE name = 'mac'")
        .statement()
        .await
        .unwrap();
    let rows = laravel::db::default_connection()
        .unwrap()
        .query("SELECT count(*) FROM conn_profile_bindings")
        .scalar::<i64>()
        .await
        .unwrap();
    assert_eq!(rows, Some(0));
}

#[laravel::test(app = crate::testing::app)]
async fn a_caller_the_gateway_does_not_know_is_refused(app: Application) {
    let id = create(&app, "home").await;
    let (status, body) = call(&app, None, Method::GET, "/api/v1/conn/me", None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(code(&body), "peer.identity_unknown");
    let (status, _) = call(
        &app,
        None,
        Method::PUT,
        "/api/v1/conn/me/profile",
        Some(json!({"profile_id": id})),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = call(
        &app,
        None,
        Method::PATCH,
        &format!("{P}/{id}/settings"),
        Some(json!({"sections": {"appearance": {"version": 0, "value": appearance("dark")}}})),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[laravel::test(app = crate::testing::app)]
async fn a_patch_moves_each_written_section_and_the_document_to_their_next_version(
    app: Application,
) {
    node("mac").await;
    let id = create(&app, "home").await;
    let (status, body) = patch(
        &app,
        "mac",
        id,
        json!({"appearance": {"version": 0, "value": appearance("dark")}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let data = &body["data"];
    assert_eq!(data["version"], 2);
    assert_eq!(data["settings"]["appearance"], appearance("dark"));
    assert_eq!(
        data["settings"]["workspaces"],
        json!([]),
        "other sections stay"
    );
    assert_eq!(data["sections"]["appearance"]["version"], 1);
    assert_eq!(data["sections"]["appearance"]["updated_by"], "mac");
    assert!(data["sections"]["appearance"]["updated_at"].is_string());
    assert_eq!(show(&app, "home").await, *data);
}

#[laravel::test(app = crate::testing::app)]
async fn devices_that_change_different_sections_never_conflict(app: Application) {
    node("mac").await;
    node("iphone").await;
    let id = create(&app, "home").await;
    let (status, _) = patch(
        &app,
        "mac",
        id,
        json!({"appearance": {"version": 0, "value": appearance("dark")}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, body) = patch(
        &app,
        "iphone",
        id,
        json!({"devices.iphone": {"version": 0, "value": {"schema": 1, "values": {"fontSize": 15}}}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["version"], 3);
    assert_eq!(
        body["data"]["settings"]["devices"]["iphone"]["values"]["fontSize"],
        15
    );
    assert_eq!(
        body["data"]["sections"]["devices.iphone"]["updated_by"],
        "iphone"
    );
    assert_eq!(body["data"]["sections"]["appearance"]["updated_by"], "mac");
}

#[laravel::test(app = crate::testing::app)]
async fn a_stale_section_refuses_the_whole_patch(app: Application) {
    node("mac").await;
    let id = create(&app, "home").await;
    patch(
        &app,
        "mac",
        id,
        json!({"appearance": {"version": 0, "value": appearance("dark")}}),
    )
    .await;
    let before = show(&app, "home").await;
    let (status, body) = patch(
        &app,
        "mac",
        id,
        json!({
            "appearance": {"version": 0, "value": appearance("light")},
            "workspaces": {"version": 0, "value": [{"id": "w", "name": "W", "color": "red", "icon": null}]},
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(code(&body), "conn.settings_version_conflict");
    assert_eq!(
        body["error"]["details"],
        json!({"current_version": 2, "sections": {"appearance": 1, "workspaces": 0}})
    );
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("appearance")
    );
    assert_eq!(show(&app, "home").await, before, "nothing was written");
}

#[laravel::test(app = crate::testing::app)]
async fn null_removes_a_section_and_empties_the_hidden_threads(app: Application) {
    node("mac").await;
    let id = create(&app, "home").await;
    let threads = json!({"schema": 1, "threads": [{"environmentId": "e1", "threadId": "t1"}]});
    let (status, _) = patch(
        &app,
        "mac",
        id,
        json!({
            "appearance": {"version": 0, "value": appearance("dark")},
            "sidebarHiddenThreads": {"version": 0, "value": threads},
            "attachedThreads": {"version": 0, "value": threads},
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, body) = patch(
        &app,
        "mac",
        id,
        json!({
            "appearance": {"version": 1, "value": null},
            "sidebarHiddenThreads": {"version": 1, "value": null},
            "attachedThreads": {"version": 1, "value": null},
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let settings = &body["data"]["settings"];
    assert!(settings.get("appearance").is_none());
    assert!(settings.get("attachedThreads").is_none());
    assert_eq!(
        settings["sidebarHiddenThreads"],
        json!({"schema": 1, "threads": []})
    );
    assert_eq!(
        body["data"]["sections"]["appearance"]["version"], 2,
        "a removal is a write"
    );

    let (status, body) = patch(
        &app,
        "mac",
        id,
        json!({"workspaces": {"version": 0, "value": null}}),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(body["error"]["details"]["errors"]["sections.workspaces.value"].is_array());
}

#[laravel::test(app = crate::testing::app)]
async fn a_patch_names_known_sections_with_a_version_and_a_value(app: Application) {
    node("mac").await;
    let id = create(&app, "home").await;
    for (sections, path) in [
        (json!({"theme": {"version": 0, "value": 1}}), "sections"),
        (json!({"devices": {"version": 0, "value": {}}}), "sections"),
        (json!({}), "sections"),
        (
            json!({"appearance": {"value": appearance("dark")}}),
            "sections.appearance.version",
        ),
        (
            json!({"appearance": {"version": -1, "value": appearance("dark")}}),
            "sections.appearance.version",
        ),
        (
            json!({"appearance": {"version": "0", "value": appearance("dark")}}),
            "sections.appearance.version",
        ),
        (
            json!({"appearance": {"version": 0}}),
            "sections.appearance.value",
        ),
        (
            json!({"appearance": {"version": 0, "value": ""}}),
            "sections.appearance.value",
        ),
        (
            json!({"appearance": {"version": 0, "value": appearance("dark"), "extra": 1}}),
            "sections.appearance.extra",
        ),
    ] {
        let (status, body) = patch(&app, "mac", id, sections.clone()).await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{sections}: {body}"
        );
        assert!(
            body["error"]["details"]["errors"][path].is_array(),
            "{sections}: {body}"
        );
    }
    let nine: serde_json::Map<String, Value> = (0..9)
        .map(|i| {
            (
                format!("devices.d{i}x"),
                json!({"version": 0, "value": null}),
            )
        })
        .collect();
    let (status, _) = patch(&app, "mac", id, Value::Object(nine)).await;
    assert_eq!(
        status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "at most 8 device types per patch"
    );
    assert_eq!(
        show(&app, "home").await["version"],
        1,
        "no refused patch wrote"
    );
}

#[laravel::test(app = crate::testing::app)]
async fn panels_are_a_section_and_an_orbit_panel_names_a_project(app: Application) {
    node("mac").await;
    let id = create(&app, "home").await;
    let panel = json!({"id": "tasks", "driver": "orbit", "name": "Tasks", "orbitProject": "orbit",
                       "url": "https://tasks.example.com/", "x-conn": {"kept": [1, 2]}});
    let sections = json!({"panels": {"version": 0, "value": {"schema": 2, "items": [panel]}}});
    let (status, body) = patch(&app, "mac", id, sections.clone()).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        body["error"]["details"]["errors"]["sections.panels.value.items.0.orbitProject"].is_array(),
        "{body}"
    );

    project("orbit").await;
    let (status, body) = patch(&app, "mac", id, sections).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["data"]["settings"]["panels"],
        json!({"schema": 2, "items": [panel]}),
        "extra fields round-trip"
    );
    assert_eq!(body["data"]["sections"]["panels"]["version"], 1);

    let dev = json!({"id": "dev", "driver": "orbit", "name": "Dev", "orbitProject": "orbit",
                     "dev": {"node": "sabre", "path": "/src", "url": "http://localhost:5173"}});
    let (status, body) = patch(
        &app,
        "mac",
        id,
        json!({"panels": {"version": 1, "value": {"schema": 2, "items": [dev]}}}),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        body["error"]["details"]["errors"]["sections.panels.value.items.0.dev.node"].is_array(),
        "{body}"
    );
}

#[laravel::test(app = crate::testing::app)]
async fn a_section_writer_that_is_gone_shows_as_null(app: Application) {
    node("old").await;
    let id = create(&app, "home").await;
    patch(
        &app,
        "old",
        id,
        json!({"appearance": {"version": 0, "value": appearance("dark")}}),
    )
    .await;
    laravel::db::default_connection()
        .unwrap()
        .query("DELETE FROM nodes WHERE name = 'old'")
        .statement()
        .await
        .unwrap();
    assert_eq!(
        show(&app, "home").await["sections"]["appearance"]["updated_by"],
        Value::Null
    );
}

fn tool(name: &str) -> Tool {
    crate::tools().into_iter().find(|t| t.name == name).unwrap()
}

async fn run(
    name: &str,
    as_node: Option<&str>,
    arguments: Value,
) -> Result<Value, orbit_extension::Refusal> {
    Caller::scope(
        as_node.map(|n| Caller(n.to_owned())),
        (tool(name).call)(arguments),
    )
    .await
}

#[laravel::test(app = crate::testing::app)]
async fn the_mcp_tools_run_the_same_operations_as_the_caller(_app: Application) {
    node("mac").await;
    let created = run("conn-profile-create", Some("mac"), json!({"name": "home"}))
        .await
        .unwrap();
    let id = created["data"]["id"].as_i64().unwrap();
    assert_eq!(
        run("conn-profile-list", Some("mac"), json!({}))
            .await
            .unwrap()["data"][0]["id"],
        id
    );

    let refused = run("conn-me", None, json!({})).await.unwrap_err();
    assert_eq!(refused.code, "peer.identity_unknown");
    run("conn-me-profile", Some("mac"), json!({"profile_id": id}))
        .await
        .unwrap();
    assert_eq!(
        run("conn-me", Some("mac"), json!({})).await.unwrap()["data"]["profile"]["id"],
        id
    );

    let patched = run(
        "conn-profile-settings-patch",
        Some("mac"),
        json!({"profile": "home", "sections": {"appearance": {"version": 0, "value": appearance("dark")}}}),
    )
    .await
    .unwrap();
    assert_eq!(
        patched["data"]["sections"]["appearance"]["updated_by"],
        "mac"
    );
    let conflict = run(
        "conn-profile-settings-patch",
        Some("mac"),
        json!({"profile": id, "sections": {"appearance": {"version": 0, "value": appearance("light")}}}),
    )
    .await
    .unwrap_err();
    assert_eq!(conflict.code, "conn.settings_version_conflict");
    assert_eq!(conflict.details.unwrap()["sections"]["appearance"], 1);
    let shown = run(
        "conn-profile-settings-show",
        Some("mac"),
        json!({"profile": id}),
    )
    .await
    .unwrap();
    assert_eq!(shown, patched);
    assert!(tool("conn-me").read_only && !tool("conn-profile-settings-patch").read_only);
}
