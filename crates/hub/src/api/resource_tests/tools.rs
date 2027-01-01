//! Tool family handler tests. NATS is not running, so every job that reaches the agent fails as for
//! an offline node; the agent paths are proven end to end (see `docs/api/tool`).

use std::collections::BTreeMap;

use axum::http::{Method, StatusCode};
use chrono::Utc;
use laravel::Application;
use orbit_proto::{Heartbeat, InstallOutcome, InstallRecord, action, state::NodeState};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::api::tests::{TestState, call, finished, state};
use crate::db::{self, tools as tdb};

const SHA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

const BINARY_SHA: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

const FINGERPRINT: &str = "0123456789ABCDEF0123456789ABCDEF01234567";

async fn node(name: &str) {
    db::insert_node(name, "h", &[], Utc::now()).await.unwrap();
}

/// The node reports `tools` (manager → package → version) while online.
fn report(state: &TestState, name: &str, tools: &[(&str, &str, &str)]) {
    let now = Utc::now();
    if !state.presence.is_online(name) {
        state
            .presence
            .test_put(crate::presence::test_beat(name), now);
    }
    let mut map: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    for (manager, package, version) in tools {
        map.entry(manager.to_string())
            .or_default()
            .insert(package.to_string(), version.to_string());
    }
    map.entry("apt".into()).or_default();
    state.node_states.record(
        NodeState {
            provider_clis: None,
            apt_auto_upgrades_disabled: None,
            fleet_root_ca_sha256: None,
            reboot_required: false,
            kernel: None,
            time: None,
            dns: None,
            wireguard_peer: None,
            wireguard: None,
            broker: None,
            dns_resolution: None,
            instance_power: Default::default(),
            remote_control: None,
            vm_observations: Default::default(),
            devices: None,
            device_settings: None,
            remote_control_terminal: None,
            remote_control_terminal_digest: None,
            vm_templates: Vec::new(),
            database_sizes: None,
            running_vm_templates: Vec::new(),
            vm_template_clis: None,
            lan_addresses: Vec::new(),
            agent: None,
            boot_id: None,
            seq: 0,
            extra_capabilities: Vec::new(),
            apple_signing_team_id: None,
            apple_signing_targets: Vec::new(),
            app_install_targets: Vec::new(),
            ios_delivery_targets: Default::default(),
            node: name.into(),
            observed_at: now,
            roles: BTreeMap::new(),
            tools: map,
            tool_names: BTreeMap::new(),
            tool_updates: BTreeMap::new(),
            tool_updates_checked_at: None,
            packages: Default::default(),
            settings: "s".into(),
            role_settings: Some(orbit_proto::RoleSettings::default().digest()),
            pki: None,
            runtimes: None,
            development_mail: None,
            conn_server: None,
            conn_server_observation: None,
            bridge_address: None,
            apt_repositories: Default::default(),
            firewall: Some(orbit_proto::firewall::FirewallState {
                mode: orbit_proto::firewall::PolicyMode::Enforce,
                detected_mode: Some(orbit_proto::firewall::PolicyMode::Enforce),
                transport_ports: Some(state.firewall_ports.transport()),
                in_sync: Some(true),
                unconfirmed: None,
                emergency_open: None,
                unsettled: Default::default(),
                revoking: false,
                ssh_ports: None,
                boot: Some(orbit_proto::firewall::BootUnitState::Enabled.into()),
                access: None,
                switch: None,
                retirement: None,
                wireguard_listen_port: None,
                applied: None,
            }),
            reserved: [
                ("caddy", "tool.package_role_owned"),
                ("openssh-server", "tool.package_protected"),
            ]
            .map(|(p, c)| (p.to_owned(), c.to_owned()))
            .into(),
        },
        now,
    );
}

async fn post(state: &TestState, uri: &str, body: Value) -> (StatusCode, Value) {
    call(state, Method::POST, uri, Some(body)).await
}

async fn agent_tool(name: &str) -> tdb::Tool {
    tdb::find(name, tdb::ORBIT_MANAGER, tdb::AGENT_PACKAGE)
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

/// The Tool orders alone: a reporting node's firewall is brought up to date beside them.
fn tool_runs(agent: &crate::bus::fake::Agent) -> Vec<crate::bus::fake::Run> {
    let mut runs = agent.runs();
    runs.retain(|run| !run.kind.starts_with("firewall."));
    runs
}

fn with_release_agent() -> Application {
    let agent = crate::bus::fake::Agent::new(|kind, params| {
        let tool = if kind == action::TOOL_CONVERGE {
            &params["tools"][0]
        } else {
            assert!(matches!(kind, action::TOOL_INSTALL | action::TOOL_UPDATE));
            params
        };
        assert_eq!(tool["manager"], "orbit");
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
    let mut observed: NodeState = state
        .node_states
        .newest(&heartbeat.node)
        .map(|(obs, _)| (*obs).clone())
        .unwrap_or_else(|| {
            serde_json::from_value(json!({
                "node": heartbeat.node,
                "observed_at": now,
                "roles": {},
                "tools": {},
                "settings": "s",
            }))
            .unwrap()
        });
    observed.observed_at = now;
    observed.agent = Some(orbit_proto::state::AgentState {
        version: heartbeat.version.clone(),
        started_at: heartbeat.started_at,
        runtime_version: heartbeat.runtime_version.clone(),
        sha256: heartbeat.sha256.clone(),
        install: heartbeat.install.clone(),
        seal_key: heartbeat.seal_key.clone(),
        ai_router_direct_ready: false,
        hub_public_key: heartbeat.hub_public_key.clone(),
        hub_url: None,
    });
    assert!(crate::presence::test_node_state_put(state, observed, now, true).await);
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
    // Its reports announce `hub_key.pin`: without the Hub's key it would have node work beside its Tools.
    hb.hub_public_key = Some(db::hub_key::public_key().await.unwrap());
    // They announce `firewall.snapshot` too: the node holds the one the Hub wants.
    let agent = state.bus.agent().unwrap();
    // As every agent that announces all of these, it says which access it confirmed.
    let firewall = orbit_hub_core::firewall::fake::Node {
        tells_access: true,
        ..Default::default()
    };
    agent.keep_firewall(name, firewall);
    put_heartbeat(state, &hb).await;
    orbit_hub_core::firewall::snapshot::deliver(state, name)
        .await
        .unwrap();
    let mut observed = state.node_states.latest(name).unwrap();
    observed.firewall.as_mut().unwrap().applied = agent.firewall(name, |f| f.applied());
    state.node_states.record(observed, Utc::now());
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
        json!(["tool:orbit/orbit-agent"])
    );
    assert_eq!(tool_runs(state.bus.agent().unwrap()).len(), 1);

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
                item["resource"] == "orbit/orbit-agent"
                    && item["observed"] == "v1"
                    && item["drift"] == json!(["tool.agent_binary_mismatch"])
            })
    );
    assert_eq!(
        agent_tool("n1").await.confirmed_agent_binary(),
        Some(BINARY_SHA)
    );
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
        .find(|i| i["resource"] == "orbit/orbit-agent")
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

    // Converging only roles on an online node leaves the Tools out.
    state
        .presence
        .test_put(crate::presence::test_beat("n1"), Utc::now());
    let (_, body) = post(&state, "/api/v1/nodes/n1/converge", json!({"roles": []})).await;
    let done = finished(&state, body["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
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
    assert_eq!(tool_runs(agent)[0].node, "n1");

    let core = agent_tool("n1").await;
    canary.install = Some(InstallRecord {
        id: Uuid::from_u128(core.id.try_into().unwrap()),
        version: "v2".into(),
        previous: "v1".into(),
        outcome: InstallOutcome::RolledBack,
        error: Some("new binary did not stay running".into()),
        error_code: Some("tool.agent_health_check_failed".into()),
        busy_reason: None,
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
    assert_eq!(tool_runs(agent).len(), 1);
    let core = agent_tool("n1").await;
    assert_eq!(core.installed_version.as_deref(), Some("v1"));
    assert_eq!(core.desired_version.as_deref(), Some("v2"));
    assert_eq!(core.status, "failed");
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
    let err = crate::api::processes::process_tool("n1", "docker", Some(&json!(jq.id)))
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
    let app = crate::app::testing_on(&dir.path().join("hub.db"), &key, Arc::clone(&agent));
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
        &dir.path().join("hub.db"),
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
