//! Tool family handler tests. NATS is not running, so every job that reaches the agent fails as for
//! an offline node; the agent paths are proven end to end (see `docs/api/tool`).

use std::collections::BTreeMap;

use axum::http::{Method, StatusCode};
use chrono::Utc;
use laravel::Application;
use orbit_proto::{Heartbeat, InstallOutcome, InstallRecord, action, state::NodeState};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::api::tests::{TestState, assert_operations_hold_none_of, call, finished, state};
use crate::db::{self, tools as tdb};

const SHA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const BINARY_SHA: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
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
            wireguard_peer: None,
            instance_power: Default::default(),
            metrics: None,
            node: name.into(),
            observed_at: Utc::now(),
            roles: BTreeMap::new(),
            tools: map,
            settings: "s".into(),
            role_settings: Some(orbit_proto::RoleSettings::default().digest()),
            pki: None,
            bridge_address: None,
            apt_repositories: Default::default(),
            firewall: Some(orbit_proto::firewall::FirewallState {
                mode: orbit_proto::firewall::PolicyMode::Enforce,
                detected_mode: Some(orbit_proto::firewall::PolicyMode::Enforce),
                transport_ports: Some(state.firewall_ports.transport()),
                in_sync: Some(true),
            }),
            reserved: [
                ("caddy", "tool.package_role_owned"),
                ("openssh-server", "tool.package_protected"),
            ]
            .map(|(p, c)| (p.to_owned(), c.to_owned()))
            .into(),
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
async fn list_requires_the_node_query_parameter(app: Application) {
    let state = state(&app).await;
    let (status, body) = call(&state, Method::GET, "/api/v1/tools", None).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["code"], "validation.failed");
    assert!(
        body["error"]["details"]["query"][0]
            .as_str()
            .is_some_and(|message| message.contains("missing field `node`")),
        "{body}"
    );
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
        json!({"node": "n1", "manager": "agent", "package": "orbit-agent", "enabled": false}),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"]["code"], "tool.core");
    let (status, body) = post(
        &state,
        &format!("/api/v1/tools/{id}/update"),
        json!({"enabled": false}),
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
            "validation.failed",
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
    let claim = state
        .locks
        .try_claim_all(crate::locks::ResourceKind::Node, &["n1".into()])
        .unwrap();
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
    assert!(
        state
            .locks
            .try_claim_all(crate::locks::ResourceKind::Node, &["n1".into()])
            .is_ok()
    );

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

fn with_release_agent() -> Application {
    let agent = crate::bus::fake::Agent::new(|kind, params| {
        let tool = if kind == action::TOOL_CONVERGE {
            &params["tools"][0]
        } else {
            assert!(matches!(kind, action::TOOL_INSTALL | action::TOOL_UPDATE));
            params
        };
        assert_eq!(tool["manager"], "agent");
        assert_eq!(tool["package"], "orbit-agent");
        assert_eq!(tool["package_owned"], true);
        assert_eq!(tool["release"]["sha256"], SHA);
        assert!(tool["release"].get("unit").is_none());
        let mut result = json!({
            "id": tool["id"], "status": "installed", "outcome": "unchanged",
            "installed_version": tool["desired_version"],
            "source_sha256": SHA, "binary_sha256": BINARY_SHA,
        });
        if tool["desired_version"] == "v2" {
            result = json!({
                "id": tool["id"], "status": "swapping", "outcome": "applied",
                "installed_version": "v1", "source_sha256": SHA,
                "install_id": Uuid::from_u128(tool["id"].as_u64().unwrap().into()),
            });
        }
        Ok(if kind == action::TOOL_CONVERGE {
            json!({"tools": [result]})
        } else {
            result
        })
    });
    crate::app::testing_builder(move |state| {
        state.bus = std::sync::Arc::new(
            crate::bus::Bus::new(state.nats.clone(), &state.subject_prefix)
                .with_agent(agent.clone()),
        );
    })
    .create()
}

async fn put_heartbeat(state: &TestState, heartbeat: &Heartbeat) {
    let now = Utc::now();
    assert!(
        crate::presence::take_put(
            state,
            &heartbeat.node,
            &serde_json::to_vec(heartbeat).unwrap(),
            now,
            now,
        )
        .await
        .is_some()
    );
}

async fn release_node(state: &TestState, name: &str, version: &str) -> Heartbeat {
    node(name).await;
    db::set_nats_key(name, &format!("key-{name}"))
        .await
        .unwrap();
    report(state, name, &[]);
    let mut hb = crate::presence::test_beat(name);
    hb.seal_key = state.bus.agent().unwrap().seal_key(name);
    hb.runtime_version = Some(version.into());
    hb.sha256 = Some(BINARY_SHA.into());
    put_heartbeat(state, &hb).await;
    hb
}

#[laravel::test(app = with_release_agent)]
async fn install_confirms_the_agent_pin_and_tracks_runtime_drift_by_node(app: Application) {
    let state = state(&app).await;
    let mut hb = release_node(&state, "n1", "v1").await;
    release_node(&state, "n2", "v3").await;
    let core = agent_tool("n1").await;
    assert_eq!(core.installed_version.as_deref(), Some("v1"));
    assert!(core.desired_version.is_none());
    assert_eq!(
        agent_tool("n2").await.installed_version.as_deref(),
        Some("v3")
    );

    let (status, reply) = post(
        &state,
        "/api/v1/tools",
        json!({"node": "n1", "manager": "agent", "package": "orbit-agent",
               "desired_version": "v1", "release": release()}),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    let done = finished(&state, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(done["result"]["outcome"], "unchanged");
    let confirmed = agent_tool("n1").await;
    assert_eq!(confirmed.id, core.id);
    assert_eq!(confirmed.confirmed_agent_binary(), Some(BINARY_SHA));
    assert!(agent_tool("n2").await.desired_version.is_none());

    let (_, reply) = post(&state, "/api/v1/nodes/n1/converge", json!({})).await;
    let done = finished(&state, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(
        done["result"]["nodes"]["n1"]["unchanged"],
        json!(["tool:agent/orbit-agent"])
    );
    assert_eq!(state.bus.agent().unwrap().runs().len(), 1);

    hb.sha256 = Some(SHA.into());
    put_heartbeat(&state, &hb).await;
    let (_, shown) = call(&state, Method::GET, "/api/v1/nodes/n1", None).await;
    assert_eq!(shown["data"]["health"], "drifted");
    assert!(
        shown["data"]["drift"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| {
                item["resource"] == "agent/orbit-agent"
                    && item["observed"] == "v1"
                    && item["drift"] == json!(["tool.agent_binary_mismatch"])
            })
    );
    assert_eq!(
        agent_tool("n1").await.confirmed_agent_binary(),
        Some(BINARY_SHA)
    );
}

#[laravel::test(app = with_release_agent)]
async fn agent_update_records_the_version_and_binary_after_the_swap_is_confirmed(app: Application) {
    let state = state(&app).await;
    let mut hb = release_node(&state, "n1", "v1").await;
    let core = agent_tool("n1").await;
    let agent = state.bus.agent().unwrap();
    agent.hold_kind(action::TOOL_UPDATE);
    let (status, reply) = post(
        &state,
        &format!("/api/v1/tools/{}/update", core.id),
        json!({"desired_version": "v2", "release": release()}),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    agent.wait_for_held_receipt().await;
    hb.runtime_version = Some("v2".into());
    hb.install = Some(InstallRecord {
        id: Uuid::from_u128(core.id.try_into().unwrap()),
        version: "v2".into(),
        previous: "v1".into(),
        outcome: InstallOutcome::Swapping,
        error: None,
        error_code: None,
        at: Utc::now(),
    });
    put_heartbeat(&state, &hb).await;
    assert_eq!(
        agent_tool("n1").await.installed_version.as_deref(),
        Some("v1")
    );

    hb.install.as_mut().unwrap().outcome = InstallOutcome::Installed;
    put_heartbeat(&state, &hb).await;
    state.bus.release_held();
    let done = finished(&state, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(done["result"]["binary_sha256"], BINARY_SHA);
    let core = agent_tool("n1").await;
    assert_eq!(core.installed_version.as_deref(), Some("v2"));
    assert_eq!(core.confirmed_agent_binary(), Some(BINARY_SHA));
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
    db::sql("UPDATE processes SET tool_id = ?1, status = 'active' WHERE id = ?2")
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
    let mut heartbeat = crate::presence::test_beat("n1");
    heartbeat.runtime_version = Some("v1".into());
    state.presence.test_put(heartbeat, Utc::now());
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
    state.presence.forget("n1");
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

#[laravel::test(app = with_release_agent)]
async fn agent_converge_holds_other_nodes_after_a_canary_rollback(app: Application) {
    let state = state(&app).await;
    let pin: tdb::Release = serde_json::from_value(release()).unwrap();
    let mut canary = release_node(&state, "n1", "v1").await;
    release_node(&state, "n2", "v1").await;
    for n in ["n1", "n2"] {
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
    }
    let agent = state.bus.agent().unwrap();
    agent.hold_kind(action::TOOL_CONVERGE);
    let (_, body) = post(
        &state,
        "/api/v1/nodes/converge",
        json!({"nodes": ["n1", "n2"]}),
    )
    .await;
    agent.wait_for_held_receipt().await;
    assert_eq!(agent.runs()[0].node, "n1");

    let core = agent_tool("n1").await;
    canary.install = Some(InstallRecord {
        id: Uuid::from_u128(core.id.try_into().unwrap()),
        version: "v2".into(),
        previous: "v1".into(),
        outcome: InstallOutcome::RolledBack,
        error: Some("new binary did not stay running".into()),
        error_code: Some("tool.agent_health_check_failed".into()),
        at: Utc::now(),
    });
    put_heartbeat(&state, &canary).await;
    state.bus.release_held();

    let done = finished(&state, body["data"]["id"].as_str().unwrap()).await;
    assert_eq!(
        done["error_code"], "tool.agent_health_check_failed",
        "{done}"
    );
    assert!(
        done["error"]
            .as_str()
            .unwrap()
            .contains("n2: not converged")
    );
    assert_eq!(agent.runs().len(), 1);
    let core = agent_tool("n1").await;
    assert_eq!(core.installed_version.as_deref(), Some("v1"));
    assert_eq!(core.desired_version.as_deref(), Some("v2"));
    assert_eq!(core.status, "failed");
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
    let s = state(&app).await;
    node("n1").await;
    let jq = owned("n1", "jq", None).await;
    let hc = json!({"command": ["/usr/bin/true"], "timeout_seconds": 5});
    let (status, res) = call(
        &s,
        Method::POST,
        "/api/v1/processes",
        Some(json!({
            "target_type": "node",
            "target_id": "n1",
            "name": "checked",
            "runtime": "systemd",
            "command": ["/usr/bin/jq"],
            "tool": jq.id,
            "health_check": hc,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    let pid = res["data"]["input"]["process"].as_i64().unwrap();
    // The create ends first (the node is offline), so its outcome never overwrites the state set here.
    finished(&s, res["data"]["id"].as_str().unwrap()).await;
    db::processes::set_state(pid, "active", None, None, Utc::now())
        .await
        .unwrap();
    let input = crate::operations::tools::input(&jq, false).await.unwrap();
    assert_eq!(
        input["processes"],
        json!([{"process_id": pid, "name": "checked",
            "health_check": {"command": ["/usr/bin/true"], "timeout_seconds": 5}}])
    );
}

#[laravel::test(app = crate::app::testing)]
async fn dependent_processes_are_live_ones_with_production_flavor(app: Application) {
    let _state = state(&app).await;
    node("n1").await;
    let jq = owned("n1", "jq", None).await;
    let project = crate::db::instances::tests::project("shop").await;
    let now = Utc::now();

    let dev = db::instances::insert(
        &db::instances::NewInstance {
            project_id: project,
            node: "n1".into(),
            name: "dev".into(),
            branch: Some("main".into()),
            root: None,
            domain: None,
            source_instance_id: None,
            environment: Default::default(),
        },
        now,
    )
    .await
    .unwrap();
    let prod_live = db::instances::insert(
        &db::instances::NewInstance {
            project_id: project,
            node: "n1".into(),
            name: "prod-live".into(),
            branch: Some("main".into()),
            root: None,
            domain: None,
            source_instance_id: None,
            environment: Default::default(),
        },
        now,
    )
    .await
    .unwrap();
    let sha = "a".repeat(40);
    db::instances::set_production(prod_live.id, dev.id, "main", &sha, now)
        .await
        .unwrap();
    db::instances::set_release(
        prod_live.id,
        &db::instances::Release {
            container: Some("instance-2-aaaaaaaaaaaa"),
            address: Some("10.253.0.9"),
            live: Some(&sha),
            old: None,
            artifact: None,
        },
        now,
    )
    .await
    .unwrap();
    let prod_pending = db::instances::insert(
        &db::instances::NewInstance {
            project_id: project,
            node: "n1".into(),
            name: "prod-pending".into(),
            branch: Some("main".into()),
            root: None,
            domain: None,
            source_instance_id: None,
            environment: Default::default(),
        },
        now,
    )
    .await
    .unwrap();
    db::instances::set_production(prod_pending.id, dev.id, "main", &sha, now)
        .await
        .unwrap();

    let asleep = db::instances::insert(
        &db::instances::NewInstance {
            project_id: project,
            node: "n1".into(),
            name: "asleep".into(),
            branch: Some("main".into()),
            root: None,
            domain: None,
            source_instance_id: None,
            environment: Default::default(),
        },
        now,
    )
    .await
    .unwrap();
    let broken = db::instances::insert(
        &db::instances::NewInstance {
            project_id: project,
            node: "n1".into(),
            name: "broken".into(),
            branch: Some("main".into()),
            root: None,
            domain: None,
            source_instance_id: None,
            environment: Default::default(),
        },
        now,
    )
    .await
    .unwrap();
    for i in [dev.id, prod_live.id, prod_pending.id, asleep.id] {
        db::instances::set_status(i, db::instances::status::ACTIVE, now)
            .await
            .unwrap();
    }
    db::instances::set_status(broken.id, db::instances::status::FAILED, now)
        .await
        .unwrap();
    db::instances::set_power(asleep.id, db::instances::power::ASLEEP, now)
        .await
        .unwrap();

    let mut ids = Vec::new();
    // (name, Instance, status, desired state): only the first two restart with the Tool.
    for (name, instance_id, status, desired) in [
        ("dev-worker", Some(dev.id), "active", "running"),
        ("prod-live-worker", Some(prod_live.id), "active", "running"),
        (
            "prod-pending-worker",
            Some(prod_pending.id),
            "active",
            "running",
        ),
        ("asleep-worker", Some(asleep.id), "active", "running"),
        ("broken-worker", Some(broken.id), "active", "running"),
        ("stopped-worker", None, "active", "stopped"),
        ("failed-worker", None, "failed", "running"),
        ("creating-worker", None, "creating", "running"),
    ] {
        let p = db::processes::insert_process(
            &db::processes::NewProcess {
                node: "n1".into(),
                instance_id,
                project_process_id: None,
                name: name.into(),
                runtime: "systemd".into(),
                spec: json!({"command": ["/usr/bin/jq"]})
                    .as_object()
                    .unwrap()
                    .clone(),
                desired_state: "running".into(),
            },
            now,
        )
        .await
        .unwrap();
        db::processes::set_state(p.id, status, Some(desired), None, now)
            .await
            .unwrap();
        tdb::set_process_tool(p.id, Some(jq.id)).await.unwrap();
        ids.push(p.id);
    }

    let input = crate::operations::tools::input(&jq, false).await.unwrap();
    assert_eq!(
        input["processes"],
        json!([
            {"process_id": ids[0], "name": "dev-worker", "instance_id": dev.id},
            {"process_id": ids[1], "name": "prod-live-worker", "instance_id": prod_live.id, "flavor": "production"},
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

    let planned =
        crate::operations::tools::tools_by_id("n1", &[kept.id, withdrawn.id, removing.id])
            .await
            .unwrap();
    assert_eq!(planned.iter().map(|t| t.id).collect::<Vec<_>>(), [kept.id]);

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
    fn answer(kind: &str, _params: &Value) -> Result<Value, orbit_proto::ActionError> {
        if kind == orbit_proto::action::TOOL_UPDATE {
            return match CALLS.fetch_add(1, Ordering::SeqCst) {
                0 => Err(orbit_proto::ActionError::coded(
                    "tool.download_failed",
                    "transient mirror error",
                )),
                _ => Err(orbit_proto::ActionError::coded(
                    "tool.upgrade_rolled_back",
                    "process svc failed check",
                )),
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
        crate::presence::test_seen("n1", "0.1.0", now)
            .await
            .unwrap();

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

        db::sql("UPDATE tools SET confirmed_intent = NULL WHERE id = ?1")
            .unwrap()
            .bind(tool.id)
            .update()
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

    for uri in [
        "/api/v1/tool-inventory?node=ipad",
        "/api/v1/tool-managers?node=ipad",
    ] {
        let (status, answer) = call(&state, Method::GET, uri, None).await;
        assert_eq!(status, StatusCode::CONFLICT, "{answer}");
        assert_eq!(answer["error"]["code"], "tool.node_unmanaged");
    }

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

    let mac_tool = owned("mac", "jq", None).await;
    let (status, answer) = post(
        &state,
        "/api/v1/nodes/mac/tools/converge",
        json!({"tool_ids": [mac_tool.id]}),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{answer}");
    assert_eq!(answer["error"]["code"], "tool.manager_unsupported");

    let repo = tdb::upsert_repository("mac", "github-cli", &definition(), None, Utc::now())
        .await
        .unwrap();
    let (status, answer) = call(
        &state,
        Method::DELETE,
        &format!("/api/v1/apt-repositories/{}", repo.id),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{answer}");
    assert_eq!(answer["error"]["code"], "tool.manager_unsupported");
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
        error_code: None,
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

    report(&state, "n1", &[("apt", "ripgrep", "14.1.0")]);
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
    report(&state, "n1", &[]);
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

#[laravel::test(app = crate::app::testing)]
async fn invalid_apt_auth_is_rejected_before_it_is_recorded(app: Application) {
    let state = state(&app).await;
    node("n1").await;
    const SENTINEL: &str = "example-test-value";
    for (field, invalid) in [
        ("password", format!("{SENTINEL} with spaces")),
        ("password", format!("{SENTINEL}\t")),
        ("login", format!("{SENTINEL}\0")),
        ("password", SENTINEL.repeat(35)),
    ] {
        let mut def = definition();
        def["auth"] = json!({"login": "user", "password": "valid"});
        def["auth"][field] = json!(invalid);
        let (status, body) = post(
            &state,
            "/api/v1/apt-repositories",
            json!({"node": "n1", "name": "github-cli", "definition": def}),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body["error"]["code"], "tool.repository_invalid");
        assert!(!body.to_string().contains(SENTINEL));
    }
    assert!(tdb::list_repositories("n1").await.unwrap().is_empty());
    assert!(db::running_operations().await.unwrap().is_empty());
}

#[laravel::test(app = crate::app::testing)]
async fn repository_adoption_requires_observed_source_and_key(app: Application) {
    use orbit_proto::state::AptRepositoryState;
    use sha2::{Digest, Sha256};

    let state = state(&app).await;
    node("n1").await;
    let repo = tdb::upsert_repository("n1", "github-cli", &definition(), None, Utc::now())
        .await
        .unwrap();
    tdb::set_repository_status(repo.id, "ready", None, Utc::now())
        .await
        .unwrap();
    let input =
        json!({"node": "n1", "manager": "apt", "package": "gh", "repository": "github-cli"});
    report(&state, "n1", &[("apt", "gh", "2.0")]);

    let (status, body) = post(&state, "/api/v1/tools/adopt", input.clone()).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"]["code"], "tool.repository_adoption_mismatch");

    let sources = "Types: deb\nURIs: https://cli.github.com/packages\nSuites: stable\nComponents: main\nSigned-By: /etc/apt/keyrings/orbit-github-cli.gpg\n";
    let mut observed = state.node_states.fresh("n1", Utc::now()).unwrap();
    for (digest, key, expected) in [
        ("wrong-source".to_owned(), FINGERPRINT, StatusCode::CONFLICT),
        (
            format!("{:x}", Sha256::digest(sources)),
            "wrong-key",
            StatusCode::CONFLICT,
        ),
        (
            format!("{:x}", Sha256::digest(sources)),
            FINGERPRINT,
            StatusCode::CREATED,
        ),
    ] {
        observed.observed_at = Utc::now();
        observed.apt_repositories.insert(
            "github-cli".to_owned(),
            AptRepositoryState {
                sources_sha256: digest,
                primary_fingerprint: key.to_owned(),
            },
        );
        state.node_states.record(observed.clone(), Utc::now());
        let (status, body) = post(&state, "/api/v1/tools/adopt", input.clone()).await;
        assert_eq!(status, expected, "{body}");
        if expected == StatusCode::CONFLICT {
            assert_eq!(body["error"]["code"], "tool.repository_adoption_mismatch");
        } else {
            assert_eq!(body["data"]["tool"]["repository"], "github-cli");
        }
    }
}

#[laravel::test(app = crate::app::testing)]
async fn failed_tool_writes_can_only_be_retried_by_their_verb(app: Application) {
    let state = state(&app).await;
    node("n1").await;
    let tool = owned("n1", "jq", None).await;
    let install = json!({"node": "n1", "manager": "apt", "package": "jq"});
    let update = format!("/api/v1/tools/{}/update", tool.id);

    tdb::set_failed(tool.id, "update", "tool.download_failed", Utc::now())
        .await
        .unwrap();
    let (status, body) = post(&state, "/api/v1/tools", install.clone()).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"]["code"], "tool.state_invalid");

    tdb::set_failed(tool.id, "install", "tool.download_failed", Utc::now())
        .await
        .unwrap();
    let (status, body) = post(&state, &update, json!({})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"]["code"], "tool.state_invalid");

    tdb::set_failed(tool.id, "remove", "tool.package_held", Utc::now())
        .await
        .unwrap();
    for (uri, payload) in [
        ("/api/v1/tools", install.clone()),
        ("/api/v1/tools/adopt", install),
        (&update, json!({})),
    ] {
        let (status, body) = post(&state, uri, payload).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["error"]["code"], "tool.state_invalid");
    }
}

#[test]
fn tool_converge_records_repository_outcomes_and_moves_only_confirmed_pins() {
    fn reply(kind: &str, params: &Value) -> Result<Value, orbit_proto::ActionError> {
        assert_eq!(kind, orbit_proto::action::TOOL_CONVERGE);
        let tool = &params["tools"][0];
        assert_eq!(tool["repository"]["name"], "new");
        assert_eq!(tool["previous_repository"]["repository"]["name"], "old");
        assert_eq!(tool["previous_repository"]["packages"], json!([]));
        assert_eq!(params["repositories"][0]["packages"], json!([]));
        Ok(json!({
            "repositories": [
                {"name": "new", "status": "ready", "key_changed": false},
                {"name": "broken", "status": "failed", "error_code": "tool.repository_unavailable"},
                {"name": "unused", "status": "removed"}
            ],
            "tools": [{
                "id": tool["id"], "package": "gh", "manager": "apt",
                "status": "installed", "outcome": "applied", "installed_version": "1.0"
            }]
        }))
    }

    let dir = tempfile::tempdir().unwrap();
    let key = laravel::crypt::Encrypter::generate_key(laravel::crypt::Cipher::Aes256Cbc);
    let agent = crate::bus::fake::Agent::new(reply);
    let app = crate::app::testing_on(
        &dir.path().join("gateway.db"),
        &key,
        std::sync::Arc::clone(&agent),
    );
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        node("n1").await;
        db::record_seal_key("n1", &agent.seal_key("n1"))
            .await
            .unwrap();
        let now = Utc::now();
        let old = tdb::upsert_repository("n1", "old", &definition(), None, now)
            .await
            .unwrap();
        let new = tdb::upsert_repository("n1", "new", &definition(), None, now)
            .await
            .unwrap();
        let broken = tdb::upsert_repository("n1", "broken", &definition(), None, now)
            .await
            .unwrap();
        let unused = tdb::upsert_repository("n1", "unused", &definition(), None, now)
            .await
            .unwrap();
        tdb::set_repository_status(new.id, "failed", Some("tool.repository_failed"), now)
            .await
            .unwrap();

        let tool = tdb::insert(
            &tdb::NewTool {
                node: "n1",
                manager: "apt",
                package: "gh",
                desired_version: Some("1.0"),
                version_constraint: None,
                apt_repository_id: Some(old.id),
                release: None,
                status: "installed",
                installed_version: Some("1.0"),
                owned: true,
            },
            now,
        )
        .await
        .unwrap();
        tdb::set_intent(tool.id, Some("1.0"), Some(new.id), None, "updating", now)
            .await
            .unwrap();
        let tool = tdb::get(tool.id).await.unwrap().unwrap();
        assert_eq!(
            tdb::repository_packages(old.id, None).await.unwrap(),
            ["gh"]
        );
        assert_eq!(
            tdb::get_repository(old.id)
                .await
                .unwrap()
                .unwrap()
                .tool_count,
            1
        );
        let state = state(&app).await;
        let error =
            crate::operations::tools::converge_tools(&state, "n1", &[tool], "tool-proof".into())
                .await
                .unwrap_err();
        assert_eq!(error.code(), "tool.converge_failed");
        let applied = tdb::get_repository(new.id).await.unwrap().unwrap();
        assert_eq!(applied.status, "ready");
        assert_eq!(applied.error_code, None);
        let failed = tdb::get_repository(broken.id).await.unwrap().unwrap();
        assert_eq!(failed.status, "failed");
        assert_eq!(
            failed.error_code.as_deref(),
            Some("tool.repository_unavailable")
        );
        assert!(tdb::get_repository(unused.id).await.unwrap().is_none());
        assert_eq!(
            tdb::repository_packages(new.id, None).await.unwrap(),
            ["gh"]
        );
        assert_eq!(
            tdb::get_repository(old.id)
                .await
                .unwrap()
                .unwrap()
                .tool_count,
            0
        );
    }));
}
