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
    report_with_files(state, name, tools, BTreeMap::new(), Utc::now());
}

fn report_with_files(
    state: &TestState,
    name: &str,
    tools: &[(&str, &str, &str)],
    apt_files: BTreeMap<String, String>,
    observed_at: chrono::DateTime<Utc>,
) {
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
            observed_at,
            roles: BTreeMap::new(),
            tools: map,
            settings: "s".into(),
            reserved: [
                ("caddy", "tool.package_role_owned"),
                ("openssh-server", "tool.package_protected"),
            ]
            .map(|(p, c)| (p.to_owned(), c.to_owned()))
            .into(),
            apt_files,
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
            json!({"node": "n1", "manager": "apt", "package": "jq", "version_constraint": 1}),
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
            version_constraint: None,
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
    db::processes::set_state(process.id, "active", None, None, Utc::now())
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
                version_constraint: None,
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
            version_constraint: None,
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
    tdb::restore(
        tool.id,
        &tool.intent(),
        crate::operations::tools::ROLLED_BACK,
        Utc::now(),
    )
    .await
    .unwrap();
    let back = tdb::get(tool.id).await.unwrap().unwrap();
    assert_eq!(back.status, "installed");
    assert_eq!(back.desired_version.as_deref(), Some("1.0"));
    assert_eq!(back.release, Some(pin));
    assert_eq!(back.error_code.as_deref(), Some("tool.upgrade_rolled_back"));
}

/// An apt Tool on `node`, installed and owned.
async fn owned(node: &str, package: &str, constraint: Option<&str>) -> tdb::Tool {
    tdb::insert(
        &tdb::NewTool {
            node,
            manager: "apt",
            package,
            desired_version: None,
            version_constraint: constraint,
            apt_repository_id: None,
            release: None,
            status: "installed",
            installed_version: Some("1.7.1-3"),
            owned: true,
        },
        Utc::now(),
    )
    .await
    .unwrap()
}

#[laravel::test(app = crate::app::testing)]
async fn a_tool_never_writes_a_package_the_node_reserves(app: Application) {
    let state = state(&app).await;
    node("n1").await;
    report(
        &state,
        "n1",
        &[
            ("apt", "caddy", "2.11.7"),
            ("apt", "openssh-server", "1:10.0p1-5"),
        ],
    );
    let install = |package: &str| json!({"node": "n1", "manager": "apt", "package": package});
    for (package, code) in [
        ("caddy", "tool.package_role_owned"),
        ("openssh-server", "tool.package_protected"),
    ] {
        let (status, answer) = post(&state, "/api/v1/tools", install(package)).await;
        assert_eq!(status, StatusCode::CONFLICT, "{answer}");
        assert_eq!(answer["error"]["code"], code);
        assert!(
            tdb::find("n1", "apt", package).await.unwrap().is_none(),
            "no record"
        );
    }
    // Adopting: a role's package is the role's; a host package is not adoptable (Orbit's codes).
    let (_, answer) = post(&state, "/api/v1/tools/adopt", install("caddy")).await;
    assert_eq!(answer["error"]["code"], "tool.package_role_owned");
    let (_, answer) = post(&state, "/api/v1/tools/adopt", install("openssh-server")).await;
    assert_eq!(answer["error"]["code"], "tool.adoption_unsupported");
    // A record made before the role took the package: never updated, and its removal only gives it up.
    let caddy = owned("n1", "caddy", None).await;
    let (status, answer) = post(
        &state,
        &format!("/api/v1/tools/{}/update", caddy.id),
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    assert_eq!(answer["error"]["code"], "tool.package_role_owned");
    let (status, answer) = call(
        &state,
        Method::DELETE,
        &format!("/api/v1/tools/{}", caddy.id),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{answer}");
    finished(&state, answer["data"]["id"].as_str().unwrap()).await;
    let kept = tdb::get(caddy.id).await.unwrap().unwrap();
    assert!(
        !kept.owned,
        "the agent is told the package is not Orbit's to remove"
    );
    // Other packages are a Tool's.
    let (status, answer) = post(&state, "/api/v1/tools", install("ripgrep")).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{answer}");
    finished(&state, answer["data"]["id"].as_str().unwrap()).await;
}

#[laravel::test(app = crate::app::testing)]
async fn a_constraint_is_checked_kept_and_sent(app: Application) {
    let state = state(&app).await;
    node("n1").await;
    let cases = [
        (
            json!({"version_constraint": "^1 ||"}),
            "tool.constraint_invalid",
        ),
        (
            json!({"version_constraint": "^1.8", "desired_version": "1.7.1-3"}),
            "tool.version_constraint_blocked",
        ),
        (
            json!({"version_constraint": "^1", "desired_version": "1:9.6p1-3"}),
            "tool.version_constraint_blocked",
        ),
    ];
    for (extra, code) in cases {
        let mut body = json!({"node": "n1", "manager": "apt", "package": "jq"});
        body.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let (status, answer) = post(&state, "/api/v1/tools", body).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{answer}");
        assert_eq!(answer["error"]["code"], code);
    }
    let (_, answer) = post(
        &state,
        "/api/v1/tools",
        json!({"node": "n1", "manager": "release", "package": "conn-server", "desired_version": "1.0.0",
            "release": release(), "version_constraint": "^1"}),
    )
    .await;
    assert_eq!(answer["error"]["code"], "tool.constraint_invalid");

    let (status, answer) = post(
        &state,
        "/api/v1/tools",
        json!({"node": "n1", "manager": "apt", "package": "jq", "version_constraint": "^1.7"}),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{answer}");
    finished(&state, answer["data"]["id"].as_str().unwrap()).await;
    let jq = tdb::find("n1", "apt", "jq").await.unwrap().unwrap();
    assert_eq!(jq.version_constraint.as_deref(), Some("^1.7"));
    let input = crate::operations::tools::input(&jq, false).await.unwrap();
    assert_eq!(input["version_constraint"], "^1.7");
    assert!(
        crate::converge::desired_tool(&jq)
            .unwrap()
            .version_constraint
            .is_some()
    );
    // Another constraint on the same Tool conflicts; leaving it out keeps it.
    let (status, answer) = post(
        &state,
        "/api/v1/tools",
        json!({"node": "n1", "manager": "apt", "package": "jq", "version_constraint": "^2"}),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    assert_eq!(answer["error"]["code"], "tool.constraint_conflict");

    // An update's exact version stays inside the Tool's constraint.
    let held = owned("n1", "ripgrep", Some("^14")).await;
    let (status, answer) = post(
        &state,
        &format!("/api/v1/tools/{}/update", held.id),
        json!({"desired_version": "15.0.0-1"}),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{answer}");
    assert_eq!(answer["error"]["code"], "tool.version_constraint_blocked");

    // Adopting checks the installed version against the constraint.
    report(
        &state,
        "n1",
        &[("apt", "fd-find", "9.0.0-1"), ("apt", "bat", "1:9.6p1-3")],
    );
    let adopt = |package: &str, constraint: &str| json!({"node": "n1", "manager": "apt", "package": package, "version_constraint": constraint});
    let (_, answer) = post(&state, "/api/v1/tools/adopt", adopt("fd-find", "^8")).await;
    assert_eq!(
        answer["error"]["code"],
        "tool.installed_version_constraint_violated"
    );
    let (_, answer) = post(&state, "/api/v1/tools/adopt", adopt("bat", "^9")).await;
    assert_eq!(
        answer["error"]["code"],
        "tool.installed_version_unparseable"
    );
    let (status, answer) = post(&state, "/api/v1/tools/adopt", adopt("fd-find", "^9")).await;
    assert_eq!(status, StatusCode::CREATED, "{answer}");
    assert_eq!(answer["data"]["tool"]["version_constraint"], "^9");
}

#[laravel::test(app = crate::app::testing)]
async fn a_process_names_the_tool_it_runs_on_its_node(app: Application) {
    let state = state(&app).await;
    node("n1").await;
    node("n2").await;
    let jq = owned("n1", "jq", None).await;
    let other = owned("n2", "ripgrep", None).await;
    let create = |name: &str, tool: Value| {
        json!({"target_type": "node", "target_id": "n1", "name": name, "runtime": "systemd",
            "command": ["/usr/bin/jq"], "start": false, "tool": tool})
    };
    for (tool, why) in [
        (json!(other.id), "on node n2"),
        (json!("ripgrep"), "has no Tool ripgrep"),
        (json!(agent_tool("n1").await.id), "agent Tool"),
        (json!(true), "a Tool id or package"),
    ] {
        let (status, answer) = post(&state, "/api/v1/processes", create("bad", tool)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{answer}");
        assert!(answer.to_string().contains(why), "{why}: {answer}");
    }
    let err = crate::api::tools::process_tool("n1", "docker", Some(&json!(jq.id)))
        .await
        .unwrap_err();
    assert!(format!("{err:?}").contains("docker"), "{err:?}");

    let (status, answer) = post(&state, "/api/v1/processes", create("by-id", json!(jq.id))).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{answer}");
    let by_id = answer["data"]["input"]["process"].as_i64().unwrap();
    let (status, answer) = post(
        &state,
        "/api/v1/processes",
        create("by-package", json!("jq")),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{answer}");
    let by_package = answer["data"]["input"]["process"].as_i64().unwrap();
    assert_eq!(tdb::process_tool(by_id).await.unwrap(), Some(jq.id));
    assert_eq!(tdb::process_tool(by_package).await.unwrap(), Some(jq.id));
    assert_eq!(
        tdb::dependents(jq.id).await.unwrap(),
        vec![by_id, by_package]
    );
}

#[laravel::test(app = crate::app::testing)]
async fn a_tool_write_sends_each_process_health_check(app: Application) {
    let _state = state(&app).await;
    node("n1").await;
    let jq = owned("n1", "jq", None).await;
    let spec = json!({"command": ["/usr/bin/jq"], "health_check": {"command": ["/usr/bin/true"], "timeout_seconds": 5}});
    let p = db::processes::insert_process(
        &db::processes::NewProcess {
            node: "n1".into(),
            instance_id: None,
            project_process_id: None,
            name: "checked".into(),
            runtime: "systemd".into(),
            spec: spec.as_object().unwrap().clone(),
            desired_state: "running".into(),
        },
        Utc::now(),
    )
    .await
    .unwrap();
    db::processes::set_state(p.id, "active", None, None, Utc::now())
        .await
        .unwrap();
    tdb::set_process_tool(p.id, Some(jq.id)).await.unwrap();
    let input = crate::operations::tools::input(&jq, false).await.unwrap();
    assert_eq!(
        input["processes"],
        json!([{"process_id": p.id, "name": "checked",
            "health_check": {"command": ["/usr/bin/true"], "timeout_seconds": 5}}])
    );
}

#[laravel::test(app = crate::app::testing)]
async fn dependent_processes_skips_stopped_failed_and_sleeping_dependents(app: Application) {
    let state = state(&app).await;
    node("n1").await;
    let jq = owned("n1", "jq", None).await;
    let now = Utc::now();

    let awake_inst =
        crate::api::instances::tests::instance_on("n1", "awake", "laravel-app", "active").await;
    let asleep_inst =
        crate::api::instances::tests::instance_on("n1", "sleepy", "laravel-app", "active").await;
    db::instances::set_power(asleep_inst, db::instances::power::ASLEEP, now)
        .await
        .unwrap();
    let failed_inst =
        crate::api::instances::tests::instance_on("n1", "broken", "laravel-app", "failed").await;

    let add_proc = async |instance_id: Option<i64>, name: &str, desired: &str, status: &str| {
        let p = db::processes::insert_process(
            &db::processes::NewProcess {
                node: "n1".into(),
                instance_id,
                project_process_id: None,
                name: name.into(),
                runtime: "systemd".into(),
                spec: serde_json::Map::new(),
                desired_state: desired.into(),
            },
            now,
        )
        .await
        .unwrap();
        if status != "creating" {
            db::processes::set_state(p.id, status, None, None, now)
                .await
                .unwrap();
        }
        tdb::set_process_tool(p.id, Some(jq.id)).await.unwrap();
        p.id
    };

    let node_running = add_proc(None, "node-run", "running", "active").await;
    let node_stopped = add_proc(None, "node-stop", "stopped", "active").await;
    let node_failed = add_proc(None, "node-fail", "running", "failed").await;
    let node_creating = add_proc(None, "node-new", "running", "creating").await;
    let inst_awake = add_proc(Some(awake_inst), "inst-run", "running", "active").await;
    let inst_asleep = add_proc(Some(asleep_inst), "inst-sleep", "running", "active").await;
    let inst_failed = add_proc(Some(failed_inst), "inst-fail", "running", "active").await;

    // Only active, desired-running node Processes and Processes on active awake Instances are sent.
    let input = crate::operations::tools::input(&jq, false).await.unwrap();
    assert_eq!(
        input["processes"],
        json!([
            {"process_id": node_running, "name": "node-run"},
            {"process_id": inst_awake, "name": "inst-run", "instance_id": awake_inst},
        ])
    );

    // tool:show and tool:remove still account for every dependent Process, whatever its state.
    let all = vec![
        node_running,
        node_stopped,
        node_failed,
        node_creating,
        inst_awake,
        inst_asleep,
        inst_failed,
    ];
    assert_eq!(tdb::dependents(jq.id).await.unwrap(), all);
    let (status, answer) = call(
        &state,
        Method::DELETE,
        &format!("/api/v1/tools/{}", jq.id),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    assert_eq!(answer["error"]["code"], "tool.in_use");

    // Waking the sleeping Instance includes its Process again.
    db::instances::set_power(asleep_inst, db::instances::power::AWAKE, now)
        .await
        .unwrap();
    let input = crate::operations::tools::input(&jq, false).await.unwrap();
    assert_eq!(
        input["processes"],
        json!([
            {"process_id": node_running, "name": "node-run"},
            {"process_id": inst_awake, "name": "inst-run", "instance_id": awake_inst},
            {"process_id": inst_asleep, "name": "inst-sleep", "instance_id": asleep_inst},
        ])
    );
}

#[laravel::test(app = crate::app::testing)]
async fn tool_converge_refuses_withdrawn_and_removing_tool_ids(app: Application) {
    let state = state(&app).await;
    node("n1").await;
    let kept = owned("n1", "ripgrep", None).await;
    let withdrawn = owned("n1", "jq", None).await;
    let removing = owned("n1", "curl", None).await;

    // Simulate a failed tool:remove (withdrawn) and an in-flight removal.
    tdb::set_failed(withdrawn.id, "remove", "tool.package_held", Utc::now())
        .await
        .unwrap();
    tdb::set_status(removing.id, "removing", Utc::now())
        .await
        .unwrap();

    for ids in [
        json!([withdrawn.id]),
        json!([removing.id]),
        json!([kept.id, withdrawn.id]),
    ] {
        let (status, answer) = post(
            &state,
            "/api/v1/nodes/n1/tools/converge",
            json!({"tool_ids": ids}),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{ids} -> {answer}"
        );
        assert_eq!(answer["error"]["code"], "tool.scope_invalid", "{ids}");
    }

    // The failed-removal Tool stays withdrawn and is not revived.
    let still = tdb::get(withdrawn.id).await.unwrap().unwrap();
    assert_eq!(still.status, "failed");
    assert_eq!(still.failed_operation.as_deref(), Some("remove"));
    assert_eq!(still.error_code.as_deref(), Some("tool.package_held"));

    // Default converge skips both withdrawn and removing Tools and only selects the desired Tool.
    let (status, answer) = post(&state, "/api/v1/nodes/n1/tools/converge", json!({})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{answer}");
    assert_eq!(answer["data"]["input"], json!({"tool_ids": [kept.id]}));
    finished(&state, answer["data"]["id"].as_str().unwrap()).await;
}

#[test]
fn retrying_a_failed_tool_update_rolls_back_to_the_last_confirmed_intent() {
    use laravel::crypt::{Cipher, Encrypter};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    static CALLS: AtomicUsize = AtomicUsize::new(0);
    CALLS.store(0, Ordering::SeqCst);
    fn answer(kind: &str, _params: &Value) -> Result<Value, String> {
        if kind == orbit_proto::action::TOOL_UPDATE {
            return match CALLS.fetch_add(1, Ordering::SeqCst) {
                0 => Err("tool.download_failed: transient mirror error".into()),
                _ => Err("tool.upgrade_rolled_back: process svc failed check".into()),
            };
        }
        Ok(json!({}))
    }
    let agent = crate::bus::fake::Agent::new(answer);

    let dir = tempfile::tempdir().unwrap();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let app = crate::app::testing_on(&dir.path().join("gateway.db"), &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let s = state(&app).await;
        let now = Utc::now();
        db::insert_node("n1", "10.0.0.1", &[], now).await.unwrap();
        db::record_seal_key("n1", &agent.seal_key("n1"))
            .await
            .unwrap();
        db::record_heartbeat("n1", "0.1.0", now).await.unwrap();

        let pin_1_0: tdb::Release = serde_json::from_value(release()).unwrap();
        let mut pin_1_1 = pin_1_0.clone();
        pin_1_1.sha256 = "b".repeat(64);
        let tool = tdb::insert(
            &tdb::NewTool {
                node: "n1",
                manager: "release",
                package: "conn-server",
                desired_version: Some("1.0.0"),
                version_constraint: None,
                apt_repository_id: None,
                release: Some(&pin_1_0),
                status: "installed",
                installed_version: Some("1.0.0"),
                owned: true,
            },
            now,
        )
        .await
        .unwrap();

        // 1. First update to 1.1.0 fails with a non-rollback error: DB holds failed intent 1.1.0.
        let uri = format!("/api/v1/tools/{}/update", tool.id);
        let (status, answer) = post(
            &s,
            &uri,
            json!({"desired_version": "1.1.0", "release": pin_1_1}),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{answer}");
        let op1 = finished(&s, answer["data"]["id"].as_str().unwrap()).await;
        assert_eq!(op1["status"], "failed");
        let after_first = tdb::get(tool.id).await.unwrap().unwrap();
        assert_eq!(after_first.status, "failed");
        assert_eq!(after_first.desired_version.as_deref(), Some("1.1.0"));
        assert_eq!(after_first.installed_version.as_deref(), Some("1.0.0"));

        // 2. Retrying the failed update captures 1.0.0 (not 1.1.0) as the rollback target.
        let (status, answer) = post(&s, &uri, json!({})).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{answer}");
        assert_eq!(
            answer["data"]["input"]["previous"]["desired_version"],
            json!("1.0.0")
        );
        assert_eq!(
            answer["data"]["input"]["previous"]["release"]["sha256"],
            json!(SHA)
        );
        let op2 = finished(&s, answer["data"]["id"].as_str().unwrap()).await;
        assert_eq!(op2["status"], "failed");

        // On tool.upgrade_rolled_back, restore puts back 1.0.0 and its pin, so there is no drift.
        let restored = tdb::get(tool.id).await.unwrap().unwrap();
        assert_eq!(restored.status, "installed");
        assert_eq!(restored.desired_version.as_deref(), Some("1.0.0"));
        assert_eq!(restored.release, Some(pin_1_0));
        assert_eq!(restored.installed_version.as_deref(), Some("1.0.0"));
        assert_eq!(
            restored.error_code.as_deref(),
            Some("tool.upgrade_rolled_back")
        );

        report(&s, "n1", &[("release", "conn-server", "1.0.0")]);
        let (status, conv) = post(&s, "/api/v1/nodes/n1/converge", json!({})).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{conv}");
        let done = finished(&s, conv["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert_eq!(
            done["result"]["nodes"]["n1"]["unchanged"],
            json!(["tool:release/conn-server"])
        );

        // 3. A failed-update row with no confirmed_intent (e.g. from before this migration) never
        //    captures its failed intent as the rollback target.
        let legacy = tdb::insert(
            &tdb::NewTool {
                node: "n1",
                manager: "release",
                package: "other-svc",
                desired_version: Some("1.1.0"),
                version_constraint: None,
                apt_repository_id: None,
                release: Some(&pin_1_1),
                status: "failed",
                installed_version: Some("1.0.0"),
                owned: true,
            },
            now,
        )
        .await
        .unwrap();
        tdb::set_failed(legacy.id, "update", "tool.download_failed", now)
            .await
            .unwrap();
        let (status, answer) = post(
            &s,
            &format!("/api/v1/tools/{}/update", legacy.id),
            json!({}),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{answer}");
        assert_eq!(answer["data"]["input"]["previous"], Value::Null);
        finished(&s, answer["data"]["id"].as_str().unwrap()).await;
        let after_legacy = tdb::get(legacy.id).await.unwrap().unwrap();
        assert_eq!(after_legacy.status, "failed");
        assert_eq!(
            after_legacy.error_code.as_deref(),
            Some("tool.upgrade_rolled_back")
        );
    }));
}

#[laravel::test(app = crate::app::testing)]
async fn node_and_manager_eligibility_refuses_unmanaged_and_unsupported_platforms(
    app: Application,
) {
    let state = state(&app).await;
    node("ipad").await;
    db::node_settings::set_platform("ipad", "ipados")
        .await
        .unwrap();
    node("mac").await;
    db::node_settings::set_platform("mac", "macos")
        .await
        .unwrap();

    // iPadOS is ineligible for managed Tools (`tool.node_unmanaged`, 409) across all Tool writes.
    let (status, answer) = post(
        &state,
        "/api/v1/tools",
        json!({"node": "ipad", "manager": "apt", "package": "jq"}),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    assert_eq!(answer["error"]["code"], "tool.node_unmanaged");

    let (status, answer) = post(
        &state,
        "/api/v1/tools/adopt",
        json!({"node": "ipad", "manager": "apt", "package": "jq"}),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    assert_eq!(answer["error"]["code"], "tool.node_unmanaged");

    let (status, answer) = post(&state, "/api/v1/nodes/ipad/tools/converge", json!({})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    assert_eq!(answer["error"]["code"], "tool.node_unmanaged");

    let (status, answer) = post(
        &state,
        "/api/v1/apt-repositories",
        json!({"node": "ipad", "name": "github-cli", "definition": definition()}),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    assert_eq!(answer["error"]["code"], "tool.node_unmanaged");

    let ipad_tool = owned("ipad", "jq", None).await;
    let (status, answer) = post(
        &state,
        &format!("/api/v1/tools/{}/update", ipad_tool.id),
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    assert_eq!(answer["error"]["code"], "tool.node_unmanaged");
    let (status, answer) = call(
        &state,
        Method::DELETE,
        &format!("/api/v1/tools/{}", ipad_tool.id),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    assert_eq!(answer["error"]["code"], "tool.node_unmanaged");

    // macOS passes node eligibility, but apt, release and agent only run on Linux (`tool.manager_unsupported`, 422).
    for body in [
        json!({"node": "mac", "manager": "apt", "package": "jq"}),
        json!({"node": "mac", "manager": "release", "package": "conn-server", "desired_version": "1.0", "release": release()}),
    ] {
        let (status, answer) = post(&state, "/api/v1/tools", body.clone()).await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{body} -> {answer}"
        );
        assert_eq!(answer["error"]["code"], "tool.manager_unsupported");
    }
    let mac_agent = agent_tool("mac").await;
    let (status, answer) = post(
        &state,
        &format!("/api/v1/tools/{}/update", mac_agent.id),
        json!({"desired_version": "v2", "release": release()}),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{answer}");
    assert_eq!(answer["error"]["code"], "tool.manager_unsupported");

    let (status, answer) = post(
        &state,
        "/api/v1/apt-repositories",
        json!({"node": "mac", "name": "github-cli", "definition": definition()}),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{answer}");
    assert_eq!(answer["error"]["code"], "tool.manager_unsupported");
}

#[laravel::test(app = crate::app::testing)]
async fn retry_matrix_enforces_which_states_each_verb_may_retry(app: Application) {
    let state = state(&app).await;
    node("n1").await;
    let now = Utc::now();
    report(
        &state,
        "n1",
        &[
            ("apt", "failed-upd", "1.0"),
            ("apt", "failed-ins", "1.0"),
            ("apt", "withdrawn-pkg", "1.0"),
            ("apt", "updating-pkg", "1.0"),
            ("apt", "installing-pkg", "1.0"),
            ("apt", "unowned-pkg", "1.0"),
        ],
    );

    // 1. Failed update: install is refused (`tool.state_invalid`), while update/adopt/remove are allowed.
    let failed_upd = owned("n1", "failed-upd", None).await;
    tdb::set_failed(failed_upd.id, "update", "tool.manager_failed", now)
        .await
        .unwrap();
    let (status, answer) = post(
        &state,
        "/api/v1/tools",
        json!({"node": "n1", "manager": "apt", "package": "failed-upd"}),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    assert_eq!(answer["error"]["code"], "tool.state_invalid");
    let (status, answer) = post(
        &state,
        "/api/v1/tools/adopt",
        json!({"node": "n1", "manager": "apt", "package": "failed-upd"}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{answer}");

    // 2. Failed install: update is refused, while adopt/install/remove are allowed.
    let failed_ins = tdb::insert(
        &tdb::NewTool {
            node: "n1",
            manager: "apt",
            package: "failed-ins",
            desired_version: None,
            version_constraint: None,
            apt_repository_id: None,
            release: None,
            status: "failed",
            installed_version: None,
            owned: false,
        },
        now,
    )
    .await
    .unwrap();
    tdb::set_failed(failed_ins.id, "install", "tool.manager_failed", now)
        .await
        .unwrap();
    let (status, answer) = post(
        &state,
        &format!("/api/v1/tools/{}/update", failed_ins.id),
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    assert_eq!(answer["error"]["code"], "tool.state_invalid");
    let (status, answer) = post(
        &state,
        "/api/v1/tools/adopt",
        json!({"node": "n1", "manager": "apt", "package": "failed-ins"}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{answer}");

    // 3. Withdrawn (failed remove): install, update and adopt are all refused.
    let withdrawn = owned("n1", "withdrawn-pkg", None).await;
    tdb::set_failed(withdrawn.id, "remove", "tool.package_held", now)
        .await
        .unwrap();
    for (uri, body) in [
        (
            "/api/v1/tools".to_owned(),
            json!({"node": "n1", "manager": "apt", "package": "withdrawn-pkg"}),
        ),
        (format!("/api/v1/tools/{}/update", withdrawn.id), json!({})),
        (
            "/api/v1/tools/adopt".to_owned(),
            json!({"node": "n1", "manager": "apt", "package": "withdrawn-pkg"}),
        ),
    ] {
        let (status, answer) = post(&state, &uri, body).await;
        assert_eq!(status, StatusCode::CONFLICT, "{uri} -> {answer}");
        assert_eq!(answer["error"]["code"], "tool.state_invalid", "{uri}");
    }

    // 4. Updating (in-progress/idle): install, update, adopt and remove are all refused.
    let updating = owned("n1", "updating-pkg", None).await;
    tdb::set_status(updating.id, "updating", now).await.unwrap();
    for (uri, body) in [
        (
            "/api/v1/tools".to_owned(),
            json!({"node": "n1", "manager": "apt", "package": "updating-pkg"}),
        ),
        (format!("/api/v1/tools/{}/update", updating.id), json!({})),
        (
            "/api/v1/tools/adopt".to_owned(),
            json!({"node": "n1", "manager": "apt", "package": "updating-pkg"}),
        ),
    ] {
        let (status, answer) = post(&state, &uri, body).await;
        assert_eq!(status, StatusCode::CONFLICT, "{uri} -> {answer}");
        assert_eq!(answer["error"]["code"], "tool.state_invalid", "{uri}");
    }
    let (status, answer) = call(
        &state,
        Method::DELETE,
        &format!("/api/v1/tools/{}", updating.id),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    assert_eq!(answer["error"]["code"], "tool.state_invalid");

    // 5. Installing (idle interrupted first install): update is refused, adopt is allowed.
    let installing = tdb::insert(
        &tdb::NewTool {
            node: "n1",
            manager: "apt",
            package: "installing-pkg",
            desired_version: None,
            version_constraint: None,
            apt_repository_id: None,
            release: None,
            status: "installing",
            installed_version: None,
            owned: false,
        },
        now,
    )
    .await
    .unwrap();
    let (status, answer) = post(
        &state,
        &format!("/api/v1/tools/{}/update", installing.id),
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    assert_eq!(answer["error"]["code"], "tool.state_invalid");
    let (status, answer) = post(
        &state,
        "/api/v1/tools/adopt",
        json!({"node": "n1", "manager": "apt", "package": "installing-pkg"}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{answer}");

    // 6. Installed but unowned: update is refused (`tool.state_invalid`).
    let unowned = tdb::insert(
        &tdb::NewTool {
            node: "n1",
            manager: "apt",
            package: "unowned-pkg",
            desired_version: None,
            version_constraint: None,
            apt_repository_id: None,
            release: None,
            status: "installed",
            installed_version: Some("1.0"),
            owned: false,
        },
        now,
    )
    .await
    .unwrap();
    let (status, answer) = post(
        &state,
        &format!("/api/v1/tools/{}/update", unowned.id),
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    assert_eq!(answer["error"]["code"], "tool.state_invalid");
}

#[laravel::test(app = crate::app::testing)]
async fn remove_refuses_unsettled_removals_with_orbits_code(app: Application) {
    let state = state(&app).await;
    node("n1").await;
    let now = Utc::now();

    // 1. A Tool left in `removing` refuses retry with `tool.removal_unsettled`.
    let stuck = owned("n1", "jq", None).await;
    tdb::set_status(stuck.id, "removing", now).await.unwrap();
    let (status, answer) = call(
        &state,
        Method::DELETE,
        &format!("/api/v1/tools/{}", stuck.id),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    assert_eq!(answer["error"]["code"], "tool.removal_unsettled");

    // 2. A Tool with an open running `tool.remove` Operation refuses with `tool.removal_unsettled`.
    let open = owned("n1", "curl", None).await;
    let open_op = db::Operation {
        id: uuid::Uuid::new_v4(),
        node: "n1".into(),
        kind: crate::operations::tools::REMOVE.into(),
        input: json!({"tool_id": open.id, "manager": "apt", "package": "curl"}),
        status: db::Status::Running,
        result: None,
        error: None,
        created_at: now,
        finished_at: None,
    };
    db::insert_operation(&open_op).await.unwrap();
    let (status, answer) = call(
        &state,
        Method::DELETE,
        &format!("/api/v1/tools/{}", open.id),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    assert_eq!(answer["error"]["code"], "tool.removal_unsettled");

    // 3. A timed-out `tool.remove` (`operation.timed_out`) refuses retry while outcome is unknown,
    //    and also while the package is still reported present.
    let timed_out = owned("n1", "ripgrep", None).await;
    let failed_at = now - chrono::TimeDelta::seconds(5);
    tdb::set_failed(timed_out.id, "remove", "operation.timed_out", failed_at)
        .await
        .unwrap();
    let (status, answer) = call(
        &state,
        Method::DELETE,
        &format!("/api/v1/tools/{}", timed_out.id),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    assert_eq!(answer["error"]["code"], "tool.removal_unsettled");

    report_with_files(
        &state,
        "n1",
        &[("apt", "ripgrep", "14.1.0")],
        BTreeMap::new(),
        now,
    );
    let (status, answer) = call(
        &state,
        Method::DELETE,
        &format!("/api/v1/tools/{}", timed_out.id),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    assert_eq!(answer["error"]["code"], "tool.removal_unsettled");

    // Once a post-timeout report confirms the package is absent, retry relinquishes ownership and runs.
    report_with_files(&state, "n1", &[], BTreeMap::new(), now);
    let (status, answer) = call(
        &state,
        Method::DELETE,
        &format!("/api/v1/tools/{}", timed_out.id),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{answer}");
    finished(&state, answer["data"]["id"].as_str().unwrap()).await;
    let after = tdb::get(timed_out.id).await.unwrap().unwrap();
    assert!(
        !after.owned,
        "timed-out removal confirmed absent relinquishes ownership"
    );

    // 4. A settled failure (`tool.package_held`) is still immediately retryable.
    let held = owned("n1", "fd-find", None).await;
    tdb::set_failed(held.id, "remove", "tool.package_held", now)
        .await
        .unwrap();
    let (status, answer) = call(
        &state,
        Method::DELETE,
        &format!("/api/v1/tools/{}", held.id),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{answer}");
    finished(&state, answer["data"]["id"].as_str().unwrap()).await;
}

/// Builds a minimal valid OpenPGP binary primary public-key packet (tag 6, old-format 1-byte length)
/// for version 4 (SHA-1 fingerprint) or version 6 (SHA-256 fingerprint) and returns (packet_bytes, fingerprint_hex).
fn openpgp_key_packet(version: u8, payload: &[u8]) -> (Vec<u8>, String) {
    let mut body = Vec::with_capacity(1 + payload.len());
    body.push(version);
    body.extend_from_slice(payload);
    // Old-format packet header: bit 7 = 1, tag 6 (0110 << 2 = 0x18), 1-byte length (00) => 0x98.
    let mut packet = Vec::with_capacity(2 + body.len());
    packet.push(0x98);
    packet.push(u8::try_from(body.len()).unwrap());
    packet.extend_from_slice(&body);
    let fp = match version {
        4 => {
            let mut h = sha1_smol::Sha1::new();
            h.update(&[0x99]);
            h.update(&u16::try_from(body.len()).unwrap().to_be_bytes());
            h.update(&body);
            data_encoding::HEXUPPER.encode(&h.digest().bytes())
        }
        6 => {
            use sha2::{Digest as _, Sha256};
            let mut h = Sha256::new();
            h.update([0x9B]);
            h.update(u32::try_from(body.len()).unwrap().to_be_bytes());
            h.update(&body);
            data_encoding::HEXUPPER.encode(&h.finalize())
        }
        _ => unreachable!(),
    };
    (packet, fp)
}

#[laravel::test(app = crate::app::testing)]
async fn adopt_with_repository_verifies_apt_sources_and_openpgp_keyring(app: Application) {
    use base64::Engine as _;

    let state = state(&app).await;
    node("n1").await;
    let now = Utc::now();

    let (v4_key, v4_fp) = openpgp_key_packet(4, b"example-v4-key-material");
    let (other_key, _) = openpgp_key_packet(4, b"different-v4-key-material");
    let mut def = definition();
    def["signing_key"]["fingerprint"] = json!(v4_fp);
    let repo = tdb::upsert_repository("n1", "github-cli", &def, None, now)
        .await
        .unwrap();
    tdb::set_repository_status(repo.id, "ready", None, now)
        .await
        .unwrap();

    let src_path = "/etc/apt/sources.list.d/orbit-github-cli.sources";
    let key_path = "/etc/apt/keyrings/orbit-github-cli.gpg";
    let valid_sources = "Types: deb\nURIs: https://cli.github.com/packages\nSuites: stable\nComponents: main\nSigned-By: /etc/apt/keyrings/orbit-github-cli.gpg\n";
    let b64 = |bytes: &[u8]| base64::engine::general_purpose::STANDARD.encode(bytes);
    let adopt_body =
        json!({"node": "n1", "manager": "apt", "package": "gh", "repository": "github-cli"});

    // 1. Missing source/keyring files -> 409 tool.repository_adoption_mismatch.
    report_with_files(
        &state,
        "n1",
        &[("apt", "gh", "2.60.0")],
        BTreeMap::new(),
        now,
    );
    let (status, answer) = post(&state, "/api/v1/tools/adopt", adopt_body.clone()).await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    assert_eq!(answer["error"]["code"], "tool.repository_adoption_mismatch");

    // 2. Wrong .sources content -> mismatch.
    report_with_files(
        &state,
        "n1",
        &[("apt", "gh", "2.60.0")],
        BTreeMap::from([
            (
                src_path.into(),
                b64(b"Types: deb\nURIs: https://evil.example\n"),
            ),
            (key_path.into(), b64(&v4_key)),
        ]),
        now,
    );
    let (status, answer) = post(&state, "/api/v1/tools/adopt", adopt_body.clone()).await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    assert_eq!(answer["error"]["code"], "tool.repository_adoption_mismatch");

    // 3. Keyring with a different primary key -> mismatch.
    report_with_files(
        &state,
        "n1",
        &[("apt", "gh", "2.60.0")],
        BTreeMap::from([
            (src_path.into(), b64(valid_sources.as_bytes())),
            (key_path.into(), b64(&other_key)),
        ]),
        now,
    );
    let (status, answer) = post(&state, "/api/v1/tools/adopt", adopt_body.clone()).await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    assert_eq!(answer["error"]["code"], "tool.repository_adoption_mismatch");

    // 4. Keyring with an extra primary key alongside the admitted one -> mismatch.
    let mut two_keys = v4_key.clone();
    two_keys.extend_from_slice(&other_key);
    report_with_files(
        &state,
        "n1",
        &[("apt", "gh", "2.60.0")],
        BTreeMap::from([
            (src_path.into(), b64(valid_sources.as_bytes())),
            (key_path.into(), b64(&two_keys)),
        ]),
        now,
    );
    let (status, answer) = post(&state, "/api/v1/tools/adopt", adopt_body.clone()).await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    assert_eq!(answer["error"]["code"], "tool.repository_adoption_mismatch");

    // 5. Exact matching .sources and v4 OpenPGP keyring -> 201 Created.
    report_with_files(
        &state,
        "n1",
        &[("apt", "gh", "2.60.0")],
        BTreeMap::from([
            (src_path.into(), b64(valid_sources.as_bytes())),
            (key_path.into(), b64(&v4_key)),
        ]),
        now,
    );
    let (status, answer) = post(&state, "/api/v1/tools/adopt", adopt_body).await;
    assert_eq!(status, StatusCode::CREATED, "{answer}");
    assert_eq!(answer["data"]["tool"]["repository"], "github-cli");

    // 6. OpenPGP v6 (64-char SHA-256 fingerprint) with explicit architectures also verifies cleanly.
    let (v6_key, v6_fp) = openpgp_key_packet(6, b"example-v6-key-material");
    let def_v6 = json!({
        "uris": ["https://apt.example.com/v6"],
        "suites": ["noble"],
        "components": ["main"],
        "architectures": ["amd64", "arm64"],
        "signing_key": {"url": "https://apt.example.com/v6/key.gpg", "fingerprint": v6_fp},
    });
    let repo_v6 = tdb::upsert_repository("n1", "v6-repo", &def_v6, None, now)
        .await
        .unwrap();
    tdb::set_repository_status(repo_v6.id, "ready", None, now)
        .await
        .unwrap();
    let v6_sources = "Types: deb\nURIs: https://apt.example.com/v6\nSuites: noble\nComponents: main\nArchitectures: amd64 arm64\nSigned-By: /etc/apt/keyrings/orbit-v6-repo.gpg\n";
    report_with_files(
        &state,
        "n1",
        &[("apt", "v6-tool", "1.0.0")],
        BTreeMap::from([
            (
                "/etc/apt/sources.list.d/orbit-v6-repo.sources".into(),
                b64(v6_sources.as_bytes()),
            ),
            ("/etc/apt/keyrings/orbit-v6-repo.gpg".into(), b64(&v6_key)),
        ]),
        now,
    );
    let (status, answer) = post(
        &state,
        "/api/v1/tools/adopt",
        json!({"node": "n1", "manager": "apt", "package": "v6-tool", "repository": "v6-repo"}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{answer}");
    assert_eq!(answer["data"]["tool"]["repository"], "v6-repo");
}
