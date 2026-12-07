//! Tool family handler tests. NATS is not running, so every job that reaches the agent fails as for
//! an offline node; the agent paths are proven end to end (see `docs/api/tool`).

use std::collections::BTreeMap;

use axum::http::{Method, StatusCode};
use chrono::Utc;
use laravel::Application;
use orbit_proto::state::NodeState;
use serde_json::{Value, json};

use crate::api::tests::{TestState, assert_operations_hold_none_of, call, finished, state};
use crate::db::{self, tools as tdb};

const SHA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const FINGERPRINT: &str = "0123456789ABCDEF0123456789ABCDEF01234567";

async fn node(name: &str) {
    db::insert_node(name, "h", &[], Utc::now()).await.unwrap();
}

/// The node reports `tools` (manager → package → version).
fn report(state: &TestState, name: &str, tools: &[(&str, &str, &str)]) {
    let mut map: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    for (manager, package, version) in tools {
        map.entry(manager.to_string())
            .or_default()
            .insert(package.to_string(), version.to_string());
    }
    map.entry("apt".into()).or_default();
    state.node_states.record(
        NodeState {
            node: name.into(),
            observed_at: Utc::now(),
            roles: BTreeMap::new(),
            tools: map,
            settings: "s".into(),
        },
        Utc::now(),
    );
}

async fn post(state: &TestState, uri: &str, body: Value) -> (StatusCode, Value) {
    call(state, Method::POST, uri, Some(body)).await
}

async fn agent_tool(name: &str) -> tdb::Tool {
    tdb::find(name, "agent", "orbit-agent")
        .await
        .unwrap()
        .unwrap()
}

fn release() -> Value {
    json!({"url": "https://example.com/conn-server.tar.gz", "sha256": SHA, "source": "conn-server/conn-server"})
}

fn definition() -> Value {
    json!({
        "uris": ["https://cli.github.com/packages"],
        "suites": ["stable"],
        "components": ["main"],
        "signing_key": {"url": "https://cli.github.com/packages/githubcli-archive-keyring.gpg", "fingerprint": FINGERPRINT},
    })
}

#[laravel::test(app = crate::app::testing)]
async fn every_node_has_the_agent_tool_and_it_cannot_be_removed(app: Application) {
    let state = state(&app).await;
    node("n1").await;
    let (status, body) = call(&state, Method::GET, "/api/v1/tools?node=n1", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let agent = &body["data"][0];
    assert_eq!(agent["manager"], "agent");
    assert_eq!(agent["package"], "orbit-agent");
    assert_eq!(agent["core"], true);
    assert_eq!(agent["status"], "installed");

    let id = agent["id"].as_i64().unwrap();
    let (status, body) = call(&state, Method::DELETE, &format!("/api/v1/tools/{id}"), None).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"]["code"], "tool.core");
    let (status, body) = post(
        &state,
        "/api/v1/tools",
        json!({"node": "n1", "manager": "agent", "package": "orbit-agent"}),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"]["code"], "tool.core");
    assert_eq!(agent_tool("n1").await.status, "installed");
}

#[laravel::test(app = crate::app::testing)]
async fn install_refuses_bad_input_with_orbits_codes(app: Application) {
    let state = state(&app).await;
    node("n1").await;
    let cases = [
        (
            json!({"node": "nope", "manager": "apt", "package": "jq"}),
            StatusCode::NOT_FOUND,
            "not_found",
        ),
        (
            json!({"node": "n1", "manager": "brew", "package": "jq"}),
            StatusCode::UNPROCESSABLE_ENTITY,
            "tool.manager_unsupported",
        ),
        (
            json!({"node": "n1", "manager": "apt", "package": "J Q"}),
            StatusCode::UNPROCESSABLE_ENTITY,
            "tool.package_invalid",
        ),
        (
            json!({"node": "n1", "manager": "apt", "package": "jq", "release": release()}),
            StatusCode::UNPROCESSABLE_ENTITY,
            "tool.package_invalid",
        ),
        (
            json!({"node": "n1", "manager": "release", "package": "conn-server"}),
            StatusCode::UNPROCESSABLE_ENTITY,
            "tool.release_invalid",
        ),
        (
            json!({"node": "n1", "manager": "release", "package": "conn-server", "desired_version": "1.0",
            "release": {"url": "http://x/y.tar.gz", "sha256": SHA, "source": "x"}}),
            StatusCode::UNPROCESSABLE_ENTITY,
            "tool.release_invalid",
        ),
        (
            json!({"node": "n1", "manager": "release", "package": "conn-server", "desired_version": "1.0",
            "release": {"url": "https://x/y.tar.gz", "sha256": SHA, "source": "../x"}}),
            StatusCode::UNPROCESSABLE_ENTITY,
            "tool.release_invalid",
        ),
        (
            json!({"node": "n1", "manager": "apt", "package": "gh", "repository": "github-cli"}),
            StatusCode::UNPROCESSABLE_ENTITY,
            "tool.repository_missing",
        ),
        (
            json!({"node": "n1", "manager": "apt", "package": "jq", "version_constraint": "^1"}),
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation_failed",
        ),
    ];
    for (body, want, code) in cases {
        let (status, answer) = post(&state, "/api/v1/tools", body.clone()).await;
        assert_eq!(status, want, "{body} → {answer}");
        assert_eq!(answer["error"]["code"], code, "{body}");
    }
    assert_eq!(
        tdb::list("n1").await.unwrap().len(),
        1,
        "only the agent Tool"
    );
}

#[laravel::test(app = crate::app::testing)]
async fn install_records_the_tool_holds_the_node_and_records_the_failure(app: Application) {
    let state = state(&app).await;
    node("n1").await;
    let body = json!({"node": "n1", "manager": "release", "package": "conn-server",
        "desired_version": "2026.12.07", "release": release()});
    // While another Operation holds the node, nothing starts.
    let claim = state.node_locks.claim(&["n1".into()]).unwrap();
    let (status, answer) = post(&state, "/api/v1/tools", body.clone()).await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    assert_eq!(answer["error"]["code"], "node.busy");
    drop(claim);

    let (status, answer) = post(&state, "/api/v1/tools", body).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{answer}");
    assert_eq!(answer["data"]["kind"], "tool.install");
    let done = finished(&state, answer["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "failed");
    let tool = tdb::find("n1", "release", "conn-server")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(tool.status, "failed");
    assert_eq!(tool.failed_operation.as_deref(), Some("install"));
    assert_eq!(tool.error_code.as_deref(), Some("tool.node_offline"));
    assert_eq!(tool.desired_version.as_deref(), Some("2026.12.07"));
    assert_eq!(tool.release.as_ref().unwrap().sha256, SHA);
    // The node is free again.
    assert!(state.node_locks.claim(&["n1".into()]).is_ok());

    // A first install that failed is not updated; it is installed again.
    let (status, answer) = post(
        &state,
        &format!("/api/v1/tools/{}/update", tool.id),
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    assert_eq!(answer["error"]["code"], "tool.state_invalid");
}

#[laravel::test(app = crate::app::testing)]
async fn the_agent_version_is_set_with_update_and_needs_a_pin_without_a_unit(app: Application) {
    let state = state(&app).await;
    node("n1").await;
    let id = agent_tool("n1").await.id;
    let uri = format!("/api/v1/tools/{id}/update");
    let (status, answer) = post(&state, &uri, json!({"desired_version": "v2"})).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{answer}");
    assert_eq!(answer["error"]["code"], "tool.release_invalid");
    let mut with_unit = release();
    with_unit["unit"] = json!("orbit-agent.service");
    let (status, answer) = post(
        &state,
        &uri,
        json!({"desired_version": "v2", "release": with_unit}),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{answer}");
    assert_eq!(answer["error"]["code"], "tool.release_invalid");

    let (status, answer) = post(
        &state,
        &uri,
        json!({"desired_version": "v2", "release": release()}),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{answer}");
    assert_eq!(answer["data"]["kind"], "tool.update");
    finished(&state, answer["data"]["id"].as_str().unwrap()).await;
    let agent = agent_tool("n1").await;
    assert_eq!(agent.desired_version.as_deref(), Some("v2"));
    assert_eq!(agent.failed_operation.as_deref(), Some("update"));

    // The pin stays: a later update needs only the new parts.
    let (status, answer) = post(&state, &uri, json!({})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{answer}");
    finished(&state, answer["data"]["id"].as_str().unwrap()).await;
}

#[laravel::test(app = crate::app::testing)]
async fn a_tool_a_process_runs_is_not_removed(app: Application) {
    let state = state(&app).await;
    node("n1").await;
    let tool = tdb::insert(
        &tdb::NewTool {
            node: "n1",
            manager: "apt",
            package: "jq",
            desired_version: None,
            apt_repository_id: None,
            release: None,
            status: "installed",
            installed_version: Some("1.7"),
            owned: true,
        },
        Utc::now(),
    )
    .await
    .unwrap();
    let process = db::processes::insert_process(
        &db::processes::NewProcess {
            node: "n1".into(),
            instance_id: None,
            project_process_id: None,
            name: "p".into(),
            runtime: "systemd".into(),
            spec: serde_json::Map::new(),
            desired_state: "running".into(),
        },
        Utc::now(),
    )
    .await
    .unwrap();
    db::sql("UPDATE processes SET tool_id = ?1 WHERE id = ?2")
        .unwrap()
        .bind(tool.id)
        .bind(process.id)
        .update()
        .await
        .unwrap();
    let (_, shown) = call(
        &state,
        Method::GET,
        &format!("/api/v1/tools/{}", tool.id),
        None,
    )
    .await;
    assert_eq!(shown["data"]["processes"], json!([process.id]));
    // The agent restarts and checks the Processes that run the Tool after a change.
    let input = crate::operations::tools::input(&tool, false).await.unwrap();
    assert_eq!(
        input["processes"],
        json!([{"process_id": process.id, "name": "p"}])
    );
    let (status, answer) = call(
        &state,
        Method::DELETE,
        &format!("/api/v1/tools/{}", tool.id),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    assert_eq!(answer["error"]["code"], "tool.in_use");

    db::sql("UPDATE processes SET tool_id = NULL")
        .unwrap()
        .update()
        .await
        .unwrap();
    let (status, answer) = call(
        &state,
        Method::DELETE,
        &format!("/api/v1/tools/{}", tool.id),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{answer}");
    finished(&state, answer["data"]["id"].as_str().unwrap()).await;
    let kept = tdb::get(tool.id).await.unwrap().unwrap();
    assert_eq!(
        (kept.status.as_str(), kept.failed_operation.as_deref()),
        ("failed", Some("remove"))
    );
    // A withdrawn Tool is not converged and not installed again until its removal finishes.
    assert!(crate::converge::desired_tool(&kept).is_none());
    let (status, answer) = post(
        &state,
        "/api/v1/tools",
        json!({"node": "n1", "manager": "apt", "package": "jq"}),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    assert_eq!(answer["error"]["code"], "tool.state_invalid");
}

#[laravel::test(app = crate::app::testing)]
async fn adopt_records_ownership_from_the_newest_report(app: Application) {
    let state = state(&app).await;
    node("n1").await;
    let body = json!({"node": "n1", "manager": "apt", "package": "jq"});
    let (status, answer) = post(&state, "/api/v1/tools/adopt", body.clone()).await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    assert_eq!(answer["error"]["code"], "tool.not_observed");

    report(&state, "n1", &[("apt", "curl", "8.5")]);
    let (_, answer) = post(&state, "/api/v1/tools/adopt", body.clone()).await;
    assert_eq!(answer["error"]["code"], "tool.package_absent");

    report(&state, "n1", &[("apt", "jq", "1.7")]);
    let (_, answer) = post(
        &state,
        "/api/v1/tools/adopt",
        json!({"node": "n1", "manager": "apt", "package": "jq", "desired_version": "1.8"}),
    )
    .await;
    assert_eq!(answer["error"]["code"], "tool.installed_version_mismatch");
    let (_, answer) = post(
        &state,
        "/api/v1/tools/adopt",
        json!({"node": "n1", "manager": "release", "package": "conn-server"}),
    )
    .await;
    assert_eq!(answer["error"]["code"], "tool.adoption_unsupported");

    let (status, answer) = post(&state, "/api/v1/tools/adopt", body.clone()).await;
    assert_eq!(status, StatusCode::CREATED, "{answer}");
    let tool = &answer["data"]["tool"];
    assert_eq!(tool["outcome"], "applied");
    assert_eq!(tool["owned"], true);
    assert_eq!(tool["installed_version"], "1.7");
    assert_eq!(answer["data"]["agent"]["online"], false);
    let (_, again) = post(&state, "/api/v1/tools/adopt", body).await;
    assert_eq!(again["data"]["tool"]["outcome"], "unchanged");
    assert_eq!(again["data"]["tool"]["id"], tool["id"]);
}

#[laravel::test(app = crate::app::testing)]
async fn apt_repositories_keep_their_login_secret_and_their_rules(app: Application) {
    let state = state(&app).await;
    node("n1").await;
    let mut bad = definition();
    bad["signing_key"]["fingerprint"] = json!("abc");
    let (status, answer) = post(
        &state,
        "/api/v1/apt-repositories",
        json!({"node": "n1", "name": "github-cli", "definition": bad}),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{answer}");
    assert_eq!(answer["error"]["code"], "tool.repository_invalid");
    let (_, answer) = post(
        &state,
        "/api/v1/apt-repositories",
        json!({"node": "n1", "name": "php", "definition": definition()}),
    )
    .await;
    assert_eq!(answer["error"]["code"], "tool.repository_invalid");

    let mut with_login = definition();
    with_login["auth"] = json!({"login": "deploy", "password": "s3cret-pass"});
    let (status, answer) = post(
        &state,
        "/api/v1/apt-repositories",
        json!({"node": "n1", "name": "github-cli", "definition": with_login}),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{answer}");
    assert_eq!(answer["data"]["kind"], "tool.apt_repository_add");
    finished(&state, answer["data"]["id"].as_str().unwrap()).await;

    let (_, list) = call(
        &state,
        Method::GET,
        "/api/v1/apt-repositories?node=n1",
        None,
    )
    .await;
    let repo = &list["data"][0];
    assert_eq!(repo["name"], "github-cli");
    assert_eq!(repo["status"], "failed");
    assert_eq!(repo["definition"], definition());
    assert!(!list.to_string().contains("s3cret-pass"));
    let raw: String = db::sql("SELECT coalesce(auth, '') FROM apt_repositories")
        .unwrap()
        .scalar::<String>()
        .await
        .unwrap()
        .unwrap();
    assert!(!raw.is_empty() && !raw.contains("s3cret-pass") && !raw.contains("deploy"));
    assert_operations_hold_none_of(&["s3cret-pass"]).await;
    // The agent gets the login.
    let stored = tdb::find_repository("n1", "github-cli")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.agent_input()["auth"]["password"], "s3cret-pass");

    // Another name on the same URI and suite, or this name with another definition, conflicts.
    let (status, answer) = post(
        &state,
        "/api/v1/apt-repositories",
        json!({"node": "n1", "name": "gh-two", "definition": definition()}),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    assert_eq!(answer["error"]["code"], "tool.repository_conflict");
    let mut other = definition();
    other["suites"] = json!(["unstable"]);
    let (_, answer) = post(
        &state,
        "/api/v1/apt-repositories",
        json!({"node": "n1", "name": "github-cli", "definition": other}),
    )
    .await;
    assert_eq!(answer["error"]["code"], "tool.repository_conflict");

    // A Tool needs the repository ready; a repository a Tool uses is not removed.
    let (status, answer) = post(
        &state,
        "/api/v1/tools",
        json!({"node": "n1", "manager": "apt", "package": "gh", "repository": "github-cli"}),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    assert_eq!(answer["error"]["code"], "tool.repository_not_ready");
    tdb::set_repository_status(stored.id, "ready", None, Utc::now())
        .await
        .unwrap();
    let (status, answer) = post(
        &state,
        "/api/v1/tools",
        json!({"node": "n1", "manager": "apt", "package": "gh", "repository": "github-cli"}),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{answer}");
    finished(&state, answer["data"]["id"].as_str().unwrap()).await;
    let (status, answer) = call(
        &state,
        Method::DELETE,
        &format!("/api/v1/apt-repositories/{}", stored.id),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    assert_eq!(answer["error"]["code"], "tool.repository_in_use");

    // tool.converge publishes the repository first, with its login and owned packages.
    let gh = tdb::find("n1", "apt", "gh").await.unwrap().unwrap();
    let params = crate::operations::tools::converge_params(&[gh])
        .await
        .unwrap();
    assert_eq!(
        params["repositories"][0]["repository"]["name"],
        "github-cli"
    );
    assert_eq!(
        params["repositories"][0]["repository"]["auth"]["login"],
        "deploy"
    );
    assert_eq!(params["tools"][0]["repository_packages"], json!(["gh"]));
    assert_operations_hold_none_of(&["s3cret-pass"]).await;
}

#[laravel::test(app = crate::app::testing)]
async fn node_converge_compares_tools_and_skips_the_ones_that_match(app: Application) {
    let state = state(&app).await;
    node("n1").await;
    for (manager, package, version) in [
        ("apt", "jq", None),
        ("release", "conn-server", Some("1.2.0")),
    ] {
        tdb::insert(
            &tdb::NewTool {
                node: "n1",
                manager,
                package,
                desired_version: version,
                apt_repository_id: None,
                release: None,
                status: "installed",
                installed_version: None,
                owned: true,
            },
            Utc::now(),
        )
        .await
        .unwrap();
    }
    // The agent Tool has no pin yet, so it is not compared.
    report(
        &state,
        "n1",
        &[("apt", "jq", "1.7"), ("release", "conn-server", "1.2.0")],
    );
    let (status, body) = post(&state, "/api/v1/nodes/n1/converge", json!({})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let done = finished(&state, body["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(
        done["result"]["nodes"]["n1"]["unchanged"],
        json!(["tool:apt/jq", "tool:release/conn-server"])
    );

    // A pinned agent version the node does not run is work; the node is offline, so it fails.
    let agent = agent_tool("n1").await;
    let pin: tdb::Release = serde_json::from_value(release()).unwrap();
    tdb::set_intent(
        agent.id,
        Some("v2"),
        None,
        Some(&pin),
        "installed",
        Utc::now(),
    )
    .await
    .unwrap();
    report(
        &state,
        "n1",
        &[
            ("apt", "jq", "1.7"),
            ("release", "conn-server", "1.2.0"),
            ("agent", "orbit-agent", "v1"),
        ],
    );
    let (_, show) = call(&state, Method::GET, "/api/v1/nodes/n1", None).await;
    let items = show["data"]["drift"]["items"].as_array().unwrap();
    let agent_item = items
        .iter()
        .find(|i| i["resource"] == "agent/orbit-agent")
        .unwrap();
    assert_eq!(
        (
            agent_item["expected"].clone(),
            agent_item["observed"].clone()
        ),
        (json!("v2"), json!("v1"))
    );
    let (_, body) = post(&state, "/api/v1/nodes/n1/converge", json!({})).await;
    let done = finished(&state, body["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["error"], "n1: node is offline");

    // Converging only roles leaves the Tools out.
    let (_, body) = post(&state, "/api/v1/nodes/n1/converge", json!({"roles": []})).await;
    let done = finished(&state, body["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
}

#[laravel::test(app = crate::app::testing)]
async fn tool_converge_checks_its_selection(app: Application) {
    let state = state(&app).await;
    node("n1").await;
    node("n2").await;
    let other = agent_tool("n2").await.id;
    let (status, answer) = post(
        &state,
        "/api/v1/nodes/n1/tools/converge",
        json!({"tool_ids": [other]}),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{answer}");
    let own = agent_tool("n1").await.id;
    let (_, answer) = post(
        &state,
        "/api/v1/nodes/n1/tools/converge",
        json!({"tool_ids": [own]}),
    )
    .await;
    assert_eq!(answer["error"]["code"], "tool.release_invalid");
    let (status, answer) = post(&state, "/api/v1/nodes/n1/tools/converge", json!({})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{answer}");
    assert_eq!(answer["data"]["kind"], "tool.converge");
    assert_eq!(answer["data"]["input"], json!({"tool_ids": []}));
}

#[laravel::test(app = crate::app::testing)]
async fn scan_and_manager_list_need_an_online_node(app: Application) {
    let state = state(&app).await;
    node("n1").await;
    for uri in [
        "/api/v1/tool-inventory?node=n1",
        "/api/v1/tool-managers?node=n1",
    ] {
        let (status, answer) = call(&state, Method::GET, uri, None).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{answer}");
        assert_eq!(answer["error"]["code"], "node.unavailable");
    }
    let (status, _) = call(
        &state,
        Method::GET,
        "/api/v1/tool-inventory?node=nope",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[laravel::test(app = crate::app::testing)]
async fn an_agent_change_goes_to_one_node_first_and_stops_there_when_it_fails(app: Application) {
    let state = state(&app).await;
    let pin: tdb::Release = serde_json::from_value(release()).unwrap();
    for n in ["n1", "n2"] {
        node(n).await;
        let agent = agent_tool(n).await;
        tdb::set_intent(
            agent.id,
            Some("v2"),
            None,
            Some(&pin),
            "installed",
            Utc::now(),
        )
        .await
        .unwrap();
        report(&state, n, &[("agent", "orbit-agent", "v1")]);
    }
    // Both nodes are offline, so the first one fails; the second is never sent the change.
    let (_, body) = post(&state, "/api/v1/nodes/converge", json!({})).await;
    let done = finished(&state, body["data"]["id"].as_str().unwrap()).await;
    assert_eq!(
        done["error"],
        "n1: node is offline; n2: not converged: the agent change failed on node n1 first"
    );
}

#[laravel::test(app = crate::app::testing)]
async fn a_rolled_back_upgrade_keeps_the_previous_intent(app: Application) {
    let _state = state(&app).await;
    node("n1").await;
    let pin: tdb::Release = serde_json::from_value(release()).unwrap();
    let tool = tdb::insert(
        &tdb::NewTool {
            node: "n1",
            manager: "release",
            package: "conn-server",
            desired_version: Some("1.0"),
            apt_repository_id: None,
            release: Some(&pin),
            status: "installed",
            installed_version: Some("1.0"),
            owned: true,
        },
        Utc::now(),
    )
    .await
    .unwrap();
    let mut newer = pin.clone();
    newer.sha256 = "b".repeat(64);
    tdb::set_intent(
        tool.id,
        Some("1.1"),
        None,
        Some(&newer),
        "updating",
        Utc::now(),
    )
    .await
    .unwrap();
    tdb::restore(&tool, crate::operations::tools::ROLLED_BACK, Utc::now())
        .await
        .unwrap();
    let back = tdb::get(tool.id).await.unwrap().unwrap();
    assert_eq!(back.status, "installed");
    assert_eq!(back.desired_version.as_deref(), Some("1.0"));
    assert_eq!(back.release, Some(pin));
    assert_eq!(back.error_code.as_deref(), Some("tool.upgrade_rolled_back"));
}
