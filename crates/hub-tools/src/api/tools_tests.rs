//! Tool family handler tests. NATS is not running, so a job that reaches the agent fails as for an offline node
//! unless the test's app has a fake agent; the agent itself is proven end to end (see `docs/api/tool`).

use std::collections::BTreeMap;

use axum::http::{Method, StatusCode};
use chrono::Utc;
use laravel::Application;
use orbit_proto::{
    ActionError, Heartbeat, InstallOutcome, InstallRecord, action, state::NodeState,
};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::api::tests::{
    TestState, assert_operations_hold_none_of, call, finished, online_node, state,
};
use crate::bus::{Bus, fake::Agent};
use crate::db::{self, tools as tdb};

const SHA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

const BINARY_SHA: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

const FINGERPRINT: &str = "0123456789ABCDEF0123456789ABCDEF01234567";

async fn node(name: &str) {
    db::insert_node(name, "h", &[], Utc::now()).await.unwrap();
}

/// The node reports `tools` (manager → package → version) while online.
fn report(state: &TestState, name: &str, tools: &[(&str, &str, &str)]) {
    let mut map: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    for (manager, package, version) in tools {
        map.entry(manager.to_string())
            .or_default()
            .insert(package.to_string(), version.to_string());
    }
    map.entry("apt".into()).or_default();
    let now = Utc::now();
    state
        .presence
        .test_put(crate::presence::test_beat(name), now);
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

/// What an agent reports as installed when a Mac has exactly the packages of `tools`.
fn packages(
    tools: &BTreeMap<String, BTreeMap<String, String>>,
) -> BTreeMap<String, BTreeMap<String, Vec<String>>> {
    let versions = |tools: &BTreeMap<String, String>| {
        let all = tools.iter();
        all.map(|(name, version)| (name.clone(), vec![version.clone()]))
            .collect()
    };
    tools
        .iter()
        .map(|(manager, tools)| (manager.clone(), versions(tools)))
        .collect()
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
    assert_eq!(agent["manager"], "orbit");
    assert_eq!(agent["package"], "orbit-agent");
    assert_eq!(agent["core"], true);
    assert_eq!(agent["status"], "installed");

    let id = agent["id"].as_i64().unwrap();
    let (status, body) = call(&state, Method::DELETE, &format!("/api/v1/tools/{id}"), None).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"]["code"], "tool.core");
    for manager in ["orbit", "agent"] {
        let (status, body) = post(
            &state,
            "/api/v1/tools",
            json!({"node": "n1", "manager": manager, "package": "orbit-agent", "enabled": false}),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{manager}: {body}");
        assert_eq!(body["error"]["code"], "tool.core");
    }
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
            json!({"node": "n1", "manager": "agent", "package": "orbit-agent"}),
            StatusCode::UNPROCESSABLE_ENTITY,
            "tool.release_invalid",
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
    assert_eq!(crate::api::tests::operation_count().await, 0);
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
        .try_claim([orbit_hub_core::testing::node_lock("n1").await])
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
            .try_claim([orbit_hub_core::testing::node_lock("n1").await])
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

const DARWIN_COMMIT: &str = "cccccccccccccccccccccccccccccccccccccccc";
const OTHER_DARWIN_COMMIT: &str = "dddddddddddddddddddddddddddddddddddddddd";

fn testing_with_darwin_verifier() -> Application {
    use orbit_hub_core::release_assets::{
        AssetOrigin, DARWIN_ASSET_NOT_READY, Platform, VerifiedDarwinPin,
    };

    crate::app::testing_builder(|state| {
        state.hooks.verify_darwin_agent_pin = Some(|_, version, release| {
            let version = version.to_owned();
            let release = release.clone();
            Box::pin(async move {
                if version != DARWIN_COMMIT {
                    return Err(crate::api::ApiError::conflict(
                        DARWIN_ASSET_NOT_READY,
                        "No verified retained signed macOS agent build is ready for this commit.",
                    ));
                }
                let origin = AssetOrigin::configured().expect("configured test origin");
                let expected = origin.pin(DARWIN_COMMIT, Platform::DarwinArm64, SHA.into());
                if release != expected {
                    return Err(crate::api::ApiError::new(
                        StatusCode::UNPROCESSABLE_ENTITY,
                        "tool.release_invalid",
                        "macOS agent release.sha256 does not match the verified retained signed archive",
                    ));
                }
                Ok(VerifiedDarwinPin {
                    commit: DARWIN_COMMIT.into(),
                    release: expected,
                    archive_bytes: 128,
                    binary_sha256: BINARY_SHA.into(),
                    binary_bytes: 64,
                })
            })
        });
    })
    .with_config(|config, _| {
        config.set(AssetOrigin::parse("https://hub.orbit").expect("test origin"));
    })
    .create()
}

/// Without a wired Darwin verification hook, macOS agent admission fails closed as not-ready.
#[laravel::test(app = crate::app::testing_with_origin)]
async fn darwin_agent_pin_fails_closed_without_verifier(app: Application) {
    use orbit_hub_core::release_assets::DARWIN_ASSET_NOT_READY;

    let state = state(&app).await;
    db::access::insert_operator_node("mac1", "10.44.0.6", "macos", Utc::now())
        .await
        .unwrap();
    db::enable_node_agent("mac1", "UMACKEY").await.unwrap();
    let id = agent_tool("mac1").await.id;
    let uri = format!("/api/v1/tools/{id}/update");
    let (status, answer) = post(
        &state,
        &uri,
        json!({
            "desired_version": DARWIN_COMMIT,
            "release": {
                "url": format!(
                    "https://hub.orbit/api/v1/hub/agent-assets/{DARWIN_COMMIT}/download?platform=darwin-arm64"
                ),
                "sha256": SHA,
                "source": "orbit-agent",
            }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    assert_eq!(answer["error"]["code"], DARWIN_ASSET_NOT_READY);
}

fn testing_without_origin_with_agent() -> Application {
    let agent = crate::bus::fake::Agent::new(|kind, params| {
        let tool = if kind == action::TOOL_CONVERGE {
            &params["tools"][0]
        } else {
            params
        };
        let result = json!({
            "id": tool["id"], "status": "installed", "outcome": "unchanged",
            "installed_version": tool["desired_version"],
            "source_sha256": tool["release"]["sha256"], "binary_sha256": BINARY_SHA,
        });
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

/// Dispatch fails closed on macOS when `AssetOrigin` is missing, while Linux stays unaffected.
#[laravel::test(app = testing_without_origin_with_agent)]
async fn darwin_dispatch_rejects_missing_asset_origin_and_preserves_linux(app: Application) {
    let state = state(&app).await;
    let agent = state.bus.agent().unwrap();

    db::access::insert_operator_node("mac1", "10.44.0.6", "macos", Utc::now())
        .await
        .unwrap();
    db::enable_node_agent("mac1", "UMACKEY").await.unwrap();
    db::record_seal_key("mac1", &agent.seal_key("mac1"))
        .await
        .unwrap();
    crate::presence::test_heartbeat("mac1", Utc::now())
        .await
        .unwrap();

    let mac_tool = agent_tool("mac1").await;
    let legacy = tdb::Release {
        url: "https://evil.example/unsigned-darwin.tar.gz".into(),
        sha256: SHA.into(),
        source: "orbit-agent".into(),
        unit: None,
        manifest: None,
    };
    tdb::set_intent(
        mac_tool.id,
        Some(DARWIN_COMMIT),
        None,
        Some(&legacy),
        "installed",
        Utc::now(),
    )
    .await
    .unwrap();
    let mac_tool = tdb::get(mac_tool.id).await.unwrap().unwrap();
    let held = vec![orbit_hub_core::testing::node_lock("mac1").await];

    let err = crate::operations::tools::write_held(&state, &mac_tool, "update", &held)
        .await
        .unwrap_err();
    assert_eq!(err.code(), "hub.agent_assets_disabled");
    let err = crate::operations::tools::converge_tools(
        &state,
        "mac1",
        std::slice::from_ref(&mac_tool),
        "darwin-no-origin".into(),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code(), "hub.agent_assets_disabled");
    assert!(
        agent.runs().is_empty(),
        "no order may be dispatched to macOS when AssetOrigin is missing"
    );

    // Linux agent dispatch continues to work without AssetOrigin.
    let _hb = release_node(&state, "n1", "v1").await;
    let linux_tool = agent_tool("n1").await;
    let linux_release: tdb::Release = serde_json::from_value(release()).unwrap();
    tdb::set_intent(
        linux_tool.id,
        Some("v1"),
        None,
        Some(&linux_release),
        "installed",
        Utc::now(),
    )
    .await
    .unwrap();
    let linux_tool = tdb::get(linux_tool.id).await.unwrap().unwrap();
    let linux_held = vec![orbit_hub_core::testing::node_lock("n1").await];
    crate::operations::tools::write_held(&state, &linux_tool, "update", &linux_held)
        .await
        .unwrap();
    // The Linux node's first report also brings its firewall up to date.
    let mut tools = agent.runs();
    tools.retain(|run| !run.kind.starts_with("firewall."));
    assert_eq!(tools.len(), 1);
}

fn testing_with_darwin_verifier_and_agent() -> Application {
    use orbit_hub_core::release_assets::{
        AssetOrigin, DARWIN_ASSET_NOT_READY, Platform, VerifiedDarwinPin,
    };

    let agent = crate::bus::fake::Agent::new(|kind, params| {
        let tool = if kind == action::TOOL_CONVERGE {
            &params["tools"][0]
        } else {
            params
        };
        let result = json!({
            "id": tool["id"], "status": "installed", "outcome": "unchanged",
            "installed_version": tool["desired_version"],
            "source_sha256": tool["release"]["sha256"], "binary_sha256": BINARY_SHA,
        });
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
        state.hooks.verify_darwin_agent_pin = Some(|_, version, release| {
            let version = version.to_owned();
            let release = release.clone();
            Box::pin(async move {
                let origin = AssetOrigin::configured().expect("configured test origin");
                let expected = origin.pin(DARWIN_COMMIT, Platform::DarwinArm64, SHA.into());
                if version != DARWIN_COMMIT {
                    return Err(crate::api::ApiError::conflict(
                        DARWIN_ASSET_NOT_READY,
                        "No verified retained signed macOS agent build is ready for this commit.",
                    ));
                }
                if release != expected {
                    return Err(crate::api::ApiError::new(
                        StatusCode::UNPROCESSABLE_ENTITY,
                        "tool.release_invalid",
                        "macOS agent pin mismatch",
                    ));
                }
                Ok(VerifiedDarwinPin {
                    commit: DARWIN_COMMIT.into(),
                    release: expected,
                    archive_bytes: 128,
                    binary_sha256: BINARY_SHA.into(),
                    binary_bytes: 64,
                })
            })
        });
    })
    .with_config(|config, _| {
        config.set(AssetOrigin::parse("https://hub.orbit").expect("test origin"));
    })
    .create()
}

/// Dispatch protects macOS even against a pre-existing legacy pin in SQLite, and dispatches a
/// node-bound grant URL only for a verified retained signed Darwin pin.
#[laravel::test(app = testing_with_darwin_verifier_and_agent)]
async fn darwin_dispatch_blocks_legacy_pin_and_signs_node_bound_verified_pin(app: Application) {
    use orbit_hub_core::release_assets::{AssetOrigin, Platform};

    let state = state(&app).await;
    let agent = state.bus.agent().unwrap();
    db::access::insert_operator_node("mac1", "10.44.0.6", "macos", Utc::now())
        .await
        .unwrap();
    db::enable_node_agent("mac1", "UMACKEY").await.unwrap();
    db::record_seal_key("mac1", &agent.seal_key("mac1"))
        .await
        .unwrap();
    crate::presence::test_heartbeat("mac1", Utc::now())
        .await
        .unwrap();

    let tool_id = agent_tool("mac1").await.id;
    let legacy = tdb::Release {
        url: "https://evil.example/unsigned-darwin.tar.gz".into(),
        sha256: SHA.into(),
        source: "orbit-agent".into(),
        unit: None,
        manifest: None,
    };
    tdb::set_intent(
        tool_id,
        Some(DARWIN_COMMIT),
        None,
        Some(&legacy),
        "installed",
        Utc::now(),
    )
    .await
    .unwrap();
    let legacy_tool = tdb::get(tool_id).await.unwrap().unwrap();
    let held = vec![orbit_hub_core::testing::node_lock("mac1").await];

    let err = crate::operations::tools::write_held(&state, &legacy_tool, "update", &held)
        .await
        .unwrap_err();
    assert_eq!(err.code(), "tool.release_invalid");
    let err = crate::operations::tools::converge_tools(
        &state,
        "mac1",
        std::slice::from_ref(&legacy_tool),
        "darwin-legacy".into(),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code(), "tool.release_invalid");
    assert!(agent.runs().is_empty());

    // Valid verified pin dispatches with a node-bound grant and confirms BINARY_SHA.
    let valid_pin =
        AssetOrigin::configured()
            .unwrap()
            .pin(DARWIN_COMMIT, Platform::DarwinArm64, SHA.into());
    tdb::set_intent(
        tool_id,
        Some(DARWIN_COMMIT),
        None,
        Some(&valid_pin),
        "installed",
        Utc::now(),
    )
    .await
    .unwrap();
    let valid_tool = tdb::get(tool_id).await.unwrap().unwrap();
    crate::operations::tools::write_held(&state, &valid_tool, "update", &held)
        .await
        .unwrap();
    let runs = agent.runs();
    assert_eq!(runs.len(), 1);
    let url = runs[0].params["release"]["url"].as_str().unwrap();
    assert!(url.contains("platform=darwin-arm64"));
    assert!(url.contains("node=mac1"));
}

/// macOS agent pins require a 40-char commit, the configured Hub `darwin-arm64` download URL
/// for that commit, `source = "orbit-agent"`, and a verified retained signed archive; Linux agent
/// pins keep their existing URL rules, and `release` Tools admit no query at all.
#[laravel::test(app = testing_with_darwin_verifier)]
async fn agent_pins_enforce_verified_darwin_pins_and_preserve_linux(app: Application) {
    use orbit_hub_core::release_assets::DARWIN_ASSET_NOT_READY;

    let state = state(&app).await;
    db::access::insert_operator_node("mac1", "10.44.0.6", "macos", Utc::now())
        .await
        .unwrap();
    db::enable_node_agent("mac1", "UMACKEY").await.unwrap();
    db::access::insert_operator_node("mac2", "10.44.0.9", "macos", Utc::now())
        .await
        .unwrap();
    db::enable_node_agent("mac2", "UMACKEY2").await.unwrap();

    let download = format!("https://hub.orbit/api/v1/hub/agent-assets/{DARWIN_COMMIT}/download");
    let darwin_pin = |version: &str, query: &str, sha: &str, source: &str| {
        json!({"desired_version": version, "release":
            {"url": format!("{download}{query}"), "sha256": sha, "source": source}})
    };
    let id = agent_tool("mac1").await.id;
    let uri = format!("/api/v1/tools/{id}/update");

    // Unsupported direct pins on macOS are rejected: non-40-char version, Linux/other queries,
    // external URL, wrong commit in URL, wrong source, wrong/binary digest.
    for bad in [
        darwin_pin("v2", "?platform=darwin-arm64", SHA, "orbit-agent"),
        darwin_pin(DARWIN_COMMIT, "", SHA, "orbit-agent"),
        darwin_pin(DARWIN_COMMIT, "?platform=linux-x86_64", SHA, "orbit-agent"),
        darwin_pin(
            DARWIN_COMMIT,
            "?platform=darwin-arm64&extra=1",
            SHA,
            "orbit-agent",
        ),
        darwin_pin(DARWIN_COMMIT, "?platform=bogus", SHA, "orbit-agent"),
        darwin_pin(DARWIN_COMMIT, "?foo=bar", SHA, "orbit-agent"),
        darwin_pin(
            DARWIN_COMMIT,
            "?platform=darwin-arm64",
            SHA,
            "bin/orbit-agent",
        ),
        darwin_pin(
            DARWIN_COMMIT,
            "?platform=darwin-arm64",
            BINARY_SHA,
            "orbit-agent",
        ),
        json!({"desired_version": DARWIN_COMMIT, "release": {
            "url": format!(
                "https://evil.example/api/v1/hub/agent-assets/{DARWIN_COMMIT}/download?platform=darwin-arm64"
            ),
            "sha256": SHA, "source": "orbit-agent"}}),
        json!({"desired_version": DARWIN_COMMIT, "release": {
            "url": format!(
                "https://hub.orbit/api/v1/hub/agent-assets/{OTHER_DARWIN_COMMIT}/download?platform=darwin-arm64"
            ),
            "sha256": SHA, "source": "orbit-agent"}}),
    ] {
        let (status, answer) = post(&state, &uri, bad.clone()).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{bad}: {answer}");
        assert_eq!(answer["error"]["code"], "tool.release_invalid", "{bad}");
    }

    // Missing/unretained commit returns identifiable not-ready status.
    let (status, answer) = post(
        &state,
        &uri,
        json!({"desired_version": OTHER_DARWIN_COMMIT, "release": {
            "url": format!(
                "https://hub.orbit/api/v1/hub/agent-assets/{OTHER_DARWIN_COMMIT}/download?platform=darwin-arm64"
            ),
            "sha256": SHA, "source": "orbit-agent"}}),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    assert_eq!(answer["error"]["code"], DARWIN_ASSET_NOT_READY);

    // A valid verified Darwin pin is admitted on both tool:install and tool:update.
    let mut install = darwin_pin(DARWIN_COMMIT, "?platform=darwin-arm64", SHA, "orbit-agent");
    install["node"] = json!("mac2");
    install["manager"] = json!("agent");
    install["package"] = json!("orbit-agent");
    let (status, answer) = post(&state, "/api/v1/tools", install).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{answer}");
    finished(&state, answer["data"]["id"].as_str().unwrap()).await;

    let (status, answer) = post(
        &state,
        &uri,
        darwin_pin(DARWIN_COMMIT, "?platform=darwin-arm64", SHA, "orbit-agent"),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{answer}");
    finished(&state, answer["data"]["id"].as_str().unwrap()).await;
    assert_eq!(
        agent_tool("mac1").await.release.unwrap().url,
        format!("{download}?platform=darwin-arm64")
    );

    // An empty update keeps and re-verifies the stored valid darwin pin.
    let (status, answer) = call(&state, Method::POST, &uri, None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{answer}");
    finished(&state, answer["data"]["id"].as_str().unwrap()).await;

    // A pre-existing unsigned/arbitrary stored pin on macOS cannot bypass update or converge,
    // while read-only tool reads and non-agent macOS tools keep working.
    let legacy = tdb::Release {
        url: "https://evil.example/unsigned-orbit-agent.tar.gz".into(),
        sha256: SHA.into(),
        source: "orbit-agent".into(),
        unit: None,
        manifest: None,
    };
    tdb::set_intent(
        id,
        Some(DARWIN_COMMIT),
        None,
        Some(&legacy),
        "installed",
        Utc::now(),
    )
    .await
    .unwrap();
    let (status, shown) = call(&state, Method::GET, &format!("/api/v1/tools/{id}"), None).await;
    assert_eq!(status, StatusCode::OK, "{shown}");
    let (status, listed) = call(&state, Method::GET, "/api/v1/tools?node=mac1", None).await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    let (status, answer) = call(&state, Method::POST, &uri, None).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{answer}");
    assert_eq!(answer["error"]["code"], "tool.release_invalid");
    let (status, answer) = post(
        &state,
        "/api/v1/nodes/mac1/tools/converge",
        json!({"tool_ids": [id]}),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{answer}");
    assert_eq!(answer["error"]["code"], "tool.release_invalid");
    let (status, answer) = call(
        &state,
        Method::POST,
        "/api/v1/nodes/mac1/tools/converge",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{answer}");
    assert_eq!(answer["error"]["code"], "tool.release_invalid");

    // Non-agent macOS tools still converge when selected explicitly.
    let brew = tdb::insert(
        &tdb::NewTool {
            node: "mac1",
            manager: "brew",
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
    let (status, answer) = post(
        &state,
        "/api/v1/nodes/mac1/tools/converge",
        json!({"tool_ids": [brew.id]}),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{answer}");
    finished(&state, answer["data"]["id"].as_str().unwrap()).await;

    // Existing Linux agent pins still accept Hub Linux pins and direct HTTPS URLs.
    node("n1").await;
    let linux_id = agent_tool("n1").await.id;
    let linux_uri = format!("/api/v1/tools/{linux_id}/update");
    for good in [
        darwin_pin("v2", "", SHA, "orbit-agent"),
        darwin_pin("v2", "?platform=linux-x86_64", SHA, "orbit-agent"),
        json!({"desired_version": "v2", "release": release()}),
    ] {
        let (status, answer) = post(&state, &linux_uri, good.clone()).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{good}: {answer}");
        finished(&state, answer["data"]["id"].as_str().unwrap()).await;
    }

    // A release Tool admits no query at all, the agent-asset download included.
    for query in ["?platform=darwin-arm64", "?foo=bar"] {
        let mut install = darwin_pin("v2", query, SHA, "orbit-agent");
        install["node"] = json!("n1");
        install["manager"] = json!("release");
        install["package"] = json!("conn-server");
        let (status, answer) = post(&state, "/api/v1/tools", install).await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{query}: {answer}"
        );
        assert_eq!(answer["error"]["code"], "tool.release_invalid", "{query}");
    }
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
    put_heartbeat(state, &hb).await;
    hb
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
        busy_reason: None,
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
    assert_eq!(answer["data"]["agent"]["online"], true);
    let (_, again) = post(&state, "/api/v1/tools/adopt", body.clone()).await;
    assert_eq!(again["data"]["tool"]["outcome"], "unchanged");
    assert_eq!(again["data"]["tool"]["id"], tool["id"]);

    // An older (>75 s) state report still allows adoption while the node is online.
    let quiet_at = Utc::now() - chrono::TimeDelta::minutes(10);
    let mut old_report = state.node_states.latest("n1").unwrap();
    old_report.observed_at = quiet_at;
    state.node_states.record(old_report, quiet_at);
    let (status, quiet_adopt) = post(&state, "/api/v1/tools/adopt", body.clone()).await;
    assert_eq!(status, StatusCode::CREATED, "{quiet_adopt}");
    assert_eq!(quiet_adopt["data"]["tool"]["outcome"], "unchanged");

    // Once the node is offline, adopt refuses with tool.not_observed while reserved checks still apply.
    state
        .presence
        .test_put(crate::presence::test_beat("n1"), quiet_at);
    let (status, offline_adopt) = post(&state, "/api/v1/tools/adopt", body).await;
    assert_eq!(status, StatusCode::CONFLICT, "{offline_adopt}");
    assert_eq!(offline_adopt["error"]["code"], "tool.not_observed");
    let (status, offline_reserved) = post(
        &state,
        "/api/v1/tools/adopt",
        json!({"node": "n1", "manager": "apt", "package": "caddy"}),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{offline_reserved}");
    assert_eq!(offline_reserved["error"]["code"], "tool.package_role_owned");
    let (status, unknown) = post(
        &state,
        "/api/v1/tools/adopt",
        json!({"node": "no-such-node", "manager": "apt", "package": "tree"}),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{unknown}");
    assert_eq!(unknown["error"]["code"], "not_found");
    assert_eq!(crate::api::tests::operation_count().await, 0);
}

#[laravel::test(app = crate::app::testing)]
async fn an_apt_repository_shows_its_record_without_its_login(app: Application) {
    let state = state(&app).await;
    node("n1").await;
    let auth = json!({"login": "deploy", "password": "s3cret-pass"});
    let repo = tdb::upsert_repository("n1", "github-cli", &definition(), Some(auth), Utc::now())
        .await
        .unwrap();
    let uri = format!("/api/v1/apt-repositories/{}", repo.id);
    let show = async |uri: &str| call(&state, Method::GET, uri, None).await;
    let (status, shown) = show(&uri).await;
    assert_eq!(status, StatusCode::OK, "{shown}");
    assert_eq!(shown["data"]["id"], repo.id);
    assert_eq!(shown["data"]["node"], "n1");
    assert_eq!(shown["data"]["name"], "github-cli");
    assert_eq!(shown["data"]["definition"], definition());
    assert_eq!(shown["data"]["tool_count"], 0);
    assert!(shown["data"]["definition"].get("auth").is_none());
    assert!(!shown.to_string().contains("s3cret-pass"));

    let (status, invalid) = show("/api/v1/apt-repositories/not-an-id").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{invalid}");
    assert_eq!(invalid["error"]["code"], "validation.failed");
    tdb::delete_repository(repo.id).await.unwrap();
    for uri in ["/api/v1/apt-repositories/999999", uri.as_str()] {
        let (status, missing) = show(uri).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{uri}: {missing}");
        assert_eq!(missing["error"]["code"], "not_found", "{uri}");
    }
    assert_eq!(crate::api::tests::operation_count().await, 0);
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

/// An agent that answers each Tool read and removal, or refuses it on the node `broken`.
fn with_tool_agent() -> Application {
    crate::app::testing_builder(|state| {
        let agent = Agent::new_with_node(|node, kind, _| {
            if node == "broken" {
                return Err(ActionError::coded("tool.package_held", "dpkg is locked"));
            }
            Ok(match kind {
                orbit_proto::rpc::kind::TOOL_SCAN => json!({"managers": [
                    {"manager": "apt", "scan_state": "complete", "scope": "system",
                     "release": "Ubuntu 26.04",
                     "packages": [
                        {"name": "jq", "version": "1.7.1-3", "installed": [
                            {"version": "1.7.1-3", "architecture": "amd64", "provenance": [{"origin": "http://archive.ubuntu.com/ubuntu", "channel": "resolute/main"}],
                             "candidate": {"version": "1.8.1-1", "checked_at": "2027-01-01T06:00:00Z"}},
                            {"version": "1.6-1", "architecture": "i386"}]},
                        {"name": "ripgrep", "version": "14.1.1-1", "installed": [
                            {"version": "14.1.1-1", "architecture": "amd64",
                             "candidate": {"version": "15.0.0-1", "checked_at": "2027-01-01T06:00:00Z"}}]},
                     ]},
                    {"manager": "brew", "scan_state": "not_observed"},
                ]}),
                action::TOOL_MANAGER_LIST => {
                    json!({"managers": [{"manager": "apt", "writable": true}]})
                }
                _ => json!({"status": "removed"}),
            })
        });
        state.bus = std::sync::Arc::new(
            Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent),
        );
    })
    .create()
}

/// The agent's `(node, kind, params)` so far.
fn sent(agent: &Agent) -> Vec<(String, String, Value)> {
    agent
        .runs()
        .into_iter()
        .map(|run| (run.node, run.kind, run.params))
        .collect()
}

#[laravel::test(app = with_tool_agent)]
async fn scan_and_manager_list_answer_what_the_agent_reports(app: Application) {
    let state = state(&app).await;
    let agent = state.bus.agent().unwrap().clone();
    online_node(&agent, "n1", &[]).await;
    online_node(&agent, "broken", &[]).await;
    let get = async |uri: &str| call(&state, Method::GET, uri, None).await;

    let managed = tdb::insert(
        &tdb::NewTool {
            node: "n1",
            manager: "apt",
            package: "ripgrep",
            desired_version: Some("14.1.1-1"),
            version_constraint: None,
            apt_repository_id: None,
            release: None,
            status: "installed",
            installed_version: Some("14.1.1-1"),
            owned: true,
        },
        Utc::now(),
    )
    .await
    .unwrap();
    tdb::set_pinned(managed.id, true).await.unwrap();
    let before = tdb::get(managed.id).await.unwrap().unwrap();

    let (status, scan) = get("/api/v1/tool-inventory?node=n1").await;
    assert_eq!(status, StatusCode::OK, "{scan}");
    let installed = json!([
        {"version": "1.7.1-3", "architecture": "amd64", "release": "Ubuntu 26.04",
         "provenance": [{"origin": "http://archive.ubuntu.com/ubuntu", "channel": "resolute/main"}],
         "candidate": {"version": "1.8.1-1", "checked_at": "2027-01-01T06:00:00Z"}},
        {"version": "1.6-1", "architecture": "i386", "release": "Ubuntu 26.04"},
    ]);
    assert_eq!(scan["data"]["node"], "n1");
    let apt = &scan["data"]["managers"][0];
    assert_eq!(
        (&apt["manager"], &apt["scan_state"], &apt["scope"]),
        (&json!("apt"), &json!("complete"), &json!("system"))
    );
    assert_eq!(
        apt["packages"][0],
        json!({"name": "jq", "version": "1.7.1-3", "installed": installed})
    );
    assert_eq!(
        scan["data"]["managers"][1],
        json!({"manager": "brew", "scan_state": "not_observed"})
    );
    let (status, managers) = get("/api/v1/tool-managers?node=n1").await;
    assert_eq!(status, StatusCode::OK, "{managers}");
    assert_eq!(
        managers["data"],
        json!({"node": "n1", "managers": [{"manager": "apt", "writable": true}]})
    );

    // Scanned again, and read through each view: one record for the package, which is no Tool.
    let (_, scan) = get("/api/v1/tool-inventory?node=n1").await;
    let (status, observed) = get("/api/v1/tools?node=n1&observed=true").await;
    assert_eq!(status, StatusCode::OK, "{observed}");
    let rows = observed["data"].as_array().unwrap();
    assert_eq!(rows.len(), 3, "the agent, ripgrep and jq once: {observed}");
    let jq = rows.iter().find(|row| row["package"] == "jq").unwrap();
    assert_eq!(
        (
            &jq["managed"],
            &jq["owned"],
            &jq["pinned"],
            &jq["status"],
            &jq["failed_operation"]
        ),
        (
            &json!(false),
            &json!(false),
            &json!(false),
            &json!("observed"),
            &Value::Null
        )
    );
    assert_eq!(
        (&jq["installed_version"], &jq["available_version"]),
        (&json!("1.7.1-3"), &json!("1.8.1-1"))
    );
    assert_eq!(
        jq["observation"],
        json!({"observed_at": scan["data"]["observed_at"], "installed": installed})
    );
    let uri = format!("/api/v1/tools/{}", jq["id"]);
    let (status, mut shown) = get(&uri).await;
    assert_eq!(status, StatusCode::OK, "{shown}");
    assert_eq!(
        shown["data"].as_object_mut().unwrap().remove("processes"),
        Some(json!([]))
    );
    // No extension is part of this Hub, so nobody keeps findings. The Tool is shown all the same.
    let findings = shown["data"].as_object_mut().unwrap();
    assert_eq!(findings.remove("advisory_findings"), Some(Value::Null));
    assert_eq!(shown["data"], *jq);

    // Without `observed` only Tools are listed. The scan changed nothing of the pinned one but what was seen.
    let (_, tools) = get("/api/v1/tools?node=n1").await;
    let tools = tools["data"].as_array().unwrap();
    assert_eq!(tools.len(), 2);
    assert!(tools.iter().all(|tool| tool["managed"] == true));
    let after = tdb::get(managed.id).await.unwrap().unwrap();
    assert_eq!(after.available_version.as_deref(), Some("15.0.0-1"));
    assert_eq!(
        after,
        tdb::Tool {
            available_version: after.available_version.clone(),
            updates_checked_at: after.updates_checked_at,
            observation: after.observation.clone(),
            ..before
        }
    );

    // No write takes the observed package for a Tool.
    for (method, path, body) in [
        (Method::PATCH, uri.clone(), Some(json!({"pinned": true}))),
        (Method::POST, format!("{uri}/update"), Some(json!({}))),
        (Method::DELETE, uri.clone(), None),
    ] {
        let (status, refused) = call(&state, method, &path, body).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}: {refused}");
        let message = refused["error"]["message"].as_str().unwrap();
        assert!(message.contains("only observed"), "{refused}");
    }

    for (path, code) in [
        ("tool-inventory", "tool.scan_failed"),
        ("tool-managers", "tool.manager_list_failed"),
    ] {
        let (status, failed) = get(&format!("/api/v1/{path}?node=broken")).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY, "{path}: {failed}");
        assert_eq!(failed["error"]["code"], code);
        let message = failed["error"]["message"].as_str().unwrap();
        assert!(message.contains("dpkg is locked"), "{failed}");
    }

    let orders = [
        ("n1", "tool.scan"),
        ("n1", "tool.manager_list"),
        ("n1", "tool.scan"),
        ("broken", "tool.scan"),
        ("broken", "tool.manager_list"),
    ]
    .map(|(node, kind)| (node.to_owned(), kind.to_owned(), json!({})));
    assert_eq!(sent(&agent), orders);
    // They register no Tool and record no Operation.
    assert!(tdb::find("n1", "apt", "jq").await.unwrap().is_none());
    assert_eq!(crate::api::tests::operation_count().await, 0);
}

/// A removal forgets its record once the agent confirms it, and keeps a failed one with the agent's code.
#[laravel::test(app = with_tool_agent)]
async fn removals_send_one_order_and_settle_with_its_reply(app: Application) {
    let state = state(&app).await;
    let agent = state.bus.agent().unwrap().clone();
    let remove = async |uri: String, kind: &str| {
        let (status, answer) = call(&state, Method::DELETE, &uri, None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{answer}");
        assert_eq!(answer["data"]["kind"], kind);
        finished(&state, answer["data"]["id"].as_str().unwrap()).await
    };
    for node in ["n1", "broken"] {
        online_node(&agent, node, &[]).await;
        let fails = node == "broken";
        let tool = owned(node, "jq", None).await;
        let auth = json!({"login": "deploy", "password": "s3cret-pass"});
        let repo =
            tdb::upsert_repository(node, "github-cli", &definition(), Some(auth), Utc::now())
                .await
                .unwrap();
        let before = agent.runs().len();
        let tool_done = remove(format!("/api/v1/tools/{}", tool.id), "tool.remove").await;
        let repo_done = remove(
            format!("/api/v1/apt-repositories/{}", repo.id),
            "tool.apt_repository_remove",
        )
        .await;

        let orders = &sent(&agent)[before..];
        assert_eq!(orders.len(), 2, "{orders:?}");
        assert_eq!(
            (orders[0].0.as_str(), orders[0].1.as_str()),
            (node, action::TOOL_REMOVE)
        );
        assert_eq!(orders[0].2["id"], tool.id);
        assert_eq!(orders[0].2["manager"], "apt");
        assert_eq!(orders[0].2["package"], "jq");
        assert_eq!(orders[0].2["package_owned"], true);
        // The agent removes a repository by its name; the order carries no login.
        assert_eq!(
            orders[1],
            (
                node.to_owned(),
                action::TOOL_APT_REPOSITORY_REMOVE.to_owned(),
                json!({"name": "github-cli"})
            )
        );

        let (tool, repo) = (
            tdb::get(tool.id).await.unwrap(),
            tdb::get_repository(repo.id).await.unwrap(),
        );
        for done in [&tool_done, &repo_done] {
            if fails {
                assert_eq!(done["status"], "failed", "{done}");
                assert_eq!(done["error_code"], "tool.package_held", "{done}");
            } else {
                assert_eq!(done["status"], "succeeded", "{done}");
                assert_eq!(done["result"], json!({"status": "removed"}));
            }
        }
        if fails {
            let (tool, repo) = (tool.unwrap(), repo.unwrap());
            assert_eq!(
                (tool.status.as_str(), tool.error_code.as_deref()),
                ("failed", Some("tool.package_held"))
            );
            assert_eq!(repo.status, "failed");
        } else {
            assert!(tool.is_none() && repo.is_none());
        }
    }
    assert_operations_hold_none_of(&["s3cret-pass"]).await;
}

/// An offline node gets no order: the removal fails and the repository stays for a retry.
#[laravel::test(app = with_tool_agent)]
async fn an_offline_apt_repository_removal_fails_and_can_be_retried(app: Application) {
    let state = state(&app).await;
    let agent = state.bus.agent().unwrap().clone();
    node("n1").await;
    let repo = tdb::upsert_repository("n1", "github-cli", &definition(), None, Utc::now())
        .await
        .unwrap();
    let uri = format!("/api/v1/apt-repositories/{}", repo.id);
    let remove = async || {
        let (status, answer) = call(&state, Method::DELETE, &uri, None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{answer}");
        finished(&state, answer["data"]["id"].as_str().unwrap()).await
    };
    let done = remove().await;
    assert_eq!(done["status"], "failed", "{done}");
    assert_eq!(done["error_code"], "tool.node_offline", "{done}");
    assert!(agent.runs().is_empty());
    let kept = tdb::get_repository(repo.id).await.unwrap().unwrap();
    assert_eq!(kept.status, "failed");

    online_node(&agent, "n1", &[]).await;
    let done = remove().await;
    assert_eq!(done["status"], "succeeded", "{done}");
    let (status, _) = call(&state, Method::GET, &uri, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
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
async fn dependent_processes_are_live_ones_with_production_flavor(app: Application) {
    let _state = state(&app).await;
    node("n1").await;
    let jq = owned("n1", "jq", None).await;
    let project = orbit_hub_test_support::project("shop").await;
    let now = Utc::now();

    let dev = db::instances::insert(
        &db::instances::NewInstance {
            project_id: project,
            node: "n1".into(),
            worker_node: None,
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
            worker_node: None,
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
            worker_node: None,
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
            worker_node: None,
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
            worker_node: None,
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

#[laravel::test(app = testing_with_darwin_verifier)]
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

    // macOS passes node eligibility, but apt and release only run on Linux (`tool.manager_unsupported`, 422).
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
    // The agent runs on macOS too, so its Tool takes a verified signed Darwin pin there.
    let mac_agent = agent_tool("mac").await;
    let darwin_release = json!({
        "url": format!(
            "https://hub.orbit/api/v1/hub/agent-assets/{DARWIN_COMMIT}/download?platform=darwin-arm64"
        ),
        "sha256": SHA,
        "source": "orbit-agent",
    });
    let (status, answer) = post(
        &state,
        &format!("/api/v1/tools/{}/update", mac_agent.id),
        json!({"desired_version": DARWIN_COMMIT, "release": darwin_release}),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{answer}");
    assert_eq!(
        agent_tool("mac").await.desired_version.as_deref(),
        Some(DARWIN_COMMIT)
    );
    // The accepted update holds node `mac` until it settles; wait so the next refusals do not see `node.busy`.
    finished(&state, answer["data"]["id"].as_str().unwrap()).await;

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
    let mut done_open = open_op;
    done_open.status = db::Status::Succeeded;
    done_open.finished_at = Some(now);
    db::finish_operation(&done_open).await.unwrap();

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

    // Once a post-timeout report confirms the package is absent, retry relinquishes ownership and runs —
    // even if that report is older than 75 s while online — but refuses while offline.
    report(&state, "n1", &[]);
    let old_post_timeout = failed_at + chrono::TimeDelta::seconds(1);
    let mut old_absent = state.node_states.latest("n1").unwrap();
    old_absent.observed_at = old_post_timeout;
    state
        .node_states
        .record(old_absent, now - chrono::TimeDelta::minutes(10));
    state.presence.test_put(
        crate::presence::test_beat("n1"),
        now - chrono::TimeDelta::minutes(10),
    );
    let (status, offline_retry) = call(
        &state,
        Method::DELETE,
        &format!("/api/v1/tools/{}", timed_out.id),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{offline_retry}");
    assert_eq!(offline_retry["error"]["code"], "tool.removal_unsettled");

    state
        .presence
        .test_put(crate::presence::test_beat("n1"), Utc::now());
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
    let mut observed = state.node_states.latest("n1").unwrap();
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

#[laravel::test(app = crate::app::testing)]
async fn macos_nodes_adopt_and_manage_mas_and_brew_tools(app: Application) {
    let state = state(&app).await;
    node("linux1").await;
    db::access::insert_operator_node("mac1", "10.44.0.6", "macos", Utc::now())
        .await
        .unwrap();
    db::enable_node_agent("mac1", "UMACKEY").await.unwrap();

    // Platform gating: mas on Linux and apt on macOS are refused.
    let (status, body) = post(
        &state,
        "/api/v1/tools",
        json!({"node": "linux1", "manager": "mas", "package": "1663047912"}),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["code"], "tool.manager_unsupported");

    let (status, body) = post(
        &state,
        "/api/v1/tools",
        json!({"node": "mac1", "manager": "apt", "package": "jq"}),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["code"], "tool.manager_unsupported");

    // Invalid mas IDs (zero or non-numeric) are refused.
    for bad in ["0", "bear"] {
        let (status, body) = post(
            &state,
            "/api/v1/tools",
            json!({"node": "mac1", "manager": "mas", "package": bad}),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{bad}: {body}");
        assert_eq!(body["error"]["code"], "tool.package_invalid");
    }

    // Adopting observed macOS packages across all supported managers succeeds and records ownership.
    report(
        &state,
        "mac1",
        &[
            ("mas", "1663047912", "5.10.5"),
            ("brew", "postgresql@17", "17.2"),
            ("composer", "laravel/pint", "1.27.0"),
            ("bun", "@google/gemini-cli", "0.40.1"),
            ("vp", "@anthropic-ai/claude-code", "2.1.322"),
            ("uv", "ruff", "0.17.0"),
            ("cargo", "cargo-deny", "0.20.2"),
            ("pnpm", "@hardimpactdev/liftoff-vue", "link:../vue"),
            ("npm", "corepack", "0.36.0"),
        ],
    );
    let (status, body) = post(
        &state,
        "/api/v1/tools/adopt",
        json!({"node": "mac1", "manager": "mas", "package": "1663047912"}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["data"]["tool"]["manager"], "mas");
    assert_eq!(body["data"]["tool"]["package"], "1663047912");
    assert_eq!(body["data"]["tool"]["installed_version"], "5.10.5");

    let (status, body) = post(
        &state,
        "/api/v1/tools/adopt",
        json!({"node": "mac1", "manager": "brew", "package": "postgresql@17"}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["data"]["tool"]["package"], "postgresql@17");

    let (status, body) = post(
        &state,
        "/api/v1/tools/adopt",
        json!({"node": "mac1", "manager": "composer", "package": "laravel/pint"}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["data"]["tool"]["manager"], "composer");
    assert_eq!(body["data"]["tool"]["package"], "laravel/pint");

    let (status, body) = post(
        &state,
        "/api/v1/tools/adopt",
        json!({"node": "mac1", "manager": "bun", "package": "@google/gemini-cli"}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["data"]["tool"]["manager"], "bun");
    assert_eq!(body["data"]["tool"]["package"], "@google/gemini-cli");

    for (mgr, pkg) in [
        ("vp", "@anthropic-ai/claude-code"),
        ("uv", "ruff"),
        ("cargo", "cargo-deny"),
        ("pnpm", "@hardimpactdev/liftoff-vue"),
        ("npm", "corepack"),
    ] {
        let (status, body) = post(
            &state,
            "/api/v1/tools/adopt",
            json!({"node": "mac1", "manager": mgr, "package": pkg}),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{mgr}/{pkg}: {body}");
        assert_eq!(body["data"]["tool"]["manager"], mgr);
        assert_eq!(body["data"]["tool"]["package"], pkg);
    }

    for (mgr, bad) in [
        ("composer", "no-vendor"),
        ("bun", "@missing-pkg"),
        ("vp", "@missing-pkg"),
        ("uv", "../bad"),
        ("cargo", "1bad"),
        ("pnpm", "-bad"),
        ("npm", "BadUpper"),
    ] {
        let (status, body) = post(
            &state,
            "/api/v1/tools",
            json!({"node": "mac1", "manager": mgr, "package": bad}),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{mgr}/{bad}: {body}"
        );
        assert_eq!(body["error"]["code"], "tool.package_invalid");
    }

    // Installing a new mas app starts a tool.install Operation.
    let (status, body) = post(
        &state,
        "/api/v1/tools",
        json!({"node": "mac1", "manager": "mas", "package": "1091189122"}),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["data"]["kind"], "tool.install");
    let _ = finished(&state, body["data"]["id"].as_str().unwrap()).await;

    // Observing packages refreshes already-adopted tools' versions and display names without
    // auto-adopting unadopted packages (`gh`) or deleting rows.
    let observed = BTreeMap::from([
        (
            "brew".to_owned(),
            BTreeMap::from([
                ("postgresql@17".to_owned(), "17.4".to_owned()),
                ("gh".to_owned(), "2.68.0".to_owned()),
            ]),
        ),
        (
            "mas".to_owned(),
            BTreeMap::from([("1663047912".to_owned(), "5.10.8".to_owned())]),
        ),
    ]);
    let names = BTreeMap::from([(
        "mas".to_owned(),
        BTreeMap::from([("1663047912".to_owned(), "Screens 5".to_owned())]),
    )]);
    let checked_at = Utc::now();
    let updates = BTreeMap::from([
        ("brew".to_owned(), BTreeMap::new()),
        (
            "mas".to_owned(),
            BTreeMap::from([(
                "1663047912".to_owned(),
                orbit_proto::state::ToolUpdateState {
                    available_version: Some("5.11.0".to_owned()),
                    needs_quit: true,
                    ..Default::default()
                },
            )]),
        ),
    ]);
    assert!(
        tdb::refresh_macos_observed(
            "mac1",
            &observed,
            &packages(&observed),
            &names,
            &updates,
            Some(checked_at),
            Utc::now()
        )
        .await
        .unwrap()
    );
    let (_, list) = call(&state, Method::GET, "/api/v1/tools?node=mac1", None).await;
    let rows = list["data"].as_array().unwrap();
    let screens = rows.iter().find(|r| r["package"] == "1663047912").unwrap();
    assert_eq!(screens["display_name"], "Screens 5");
    assert_eq!(screens["installed_version"], "5.10.8");
    assert_eq!(screens["available_version"], "5.11.0");
    assert_eq!(screens["needs_quit"], true);
    assert!(screens["updates_checked_at"].is_string());
    let pg = rows
        .iter()
        .find(|r| r["package"] == "postgresql@17")
        .unwrap();
    assert!(pg["available_version"].is_null());
    assert_eq!(pg["needs_quit"], false);
    assert!(pg["updates_checked_at"].is_string());

    // A no-op periodic check advances updates_checked_at without reporting a visible change.
    let later = checked_at + chrono::Duration::minutes(30);
    assert!(
        !tdb::refresh_macos_observed(
            "mac1",
            &observed,
            &packages(&observed),
            &names,
            &updates,
            Some(later),
            later
        )
        .await
        .unwrap()
    );

    // Omitting a manager (`mas`) from tool_updates preserves its last-known update availability.
    let brew_only = BTreeMap::from([("brew".to_owned(), BTreeMap::new())]);
    assert!(
        !tdb::refresh_macos_observed(
            "mac1",
            &observed,
            &packages(&observed),
            &names,
            &brew_only,
            Some(later + chrono::Duration::minutes(5)),
            later + chrono::Duration::minutes(5),
        )
        .await
        .unwrap()
    );
    let (_, list) = call(&state, Method::GET, "/api/v1/tools?node=mac1", None).await;
    let rows = list["data"].as_array().unwrap();
    let screens = rows.iter().find(|r| r["package"] == "1663047912").unwrap();
    assert_eq!(screens["available_version"], "5.11.0");
    assert_eq!(screens["needs_quit"], true);

    // Clearing the update when `mas` checks clean resets available_version and needs_quit.
    let all_clean = BTreeMap::from([
        ("brew".to_owned(), BTreeMap::new()),
        ("mas".to_owned(), BTreeMap::new()),
    ]);
    assert!(
        tdb::refresh_macos_observed(
            "mac1",
            &observed,
            &packages(&observed),
            &names,
            &all_clean,
            Some(later + chrono::Duration::minutes(10)),
            later + chrono::Duration::minutes(10),
        )
        .await
        .unwrap()
    );
    let (_, list) = call(&state, Method::GET, "/api/v1/tools?node=mac1", None).await;
    let rows = list["data"].as_array().unwrap();
    let screens = rows.iter().find(|r| r["package"] == "1663047912").unwrap();
    assert!(screens["available_version"].is_null());
    assert_eq!(screens["needs_quit"], false);

    // If a package is upgraded externally to the cached available_version before the next upstream
    // check, available_version and needs_quit clear immediately even with the stale updates map.
    let mut upgraded_observed = observed.clone();
    upgraded_observed
        .get_mut("mas")
        .unwrap()
        .insert("1663047912".to_owned(), "5.11.0".to_owned());
    assert!(
        tdb::refresh_macos_observed(
            "mac1",
            &upgraded_observed,
            &packages(&upgraded_observed),
            &names,
            &updates,
            Some(later + chrono::Duration::minutes(12)),
            later + chrono::Duration::minutes(12),
        )
        .await
        .unwrap()
    );
    let (_, list) = call(&state, Method::GET, "/api/v1/tools?node=mac1", None).await;
    let rows = list["data"].as_array().unwrap();
    let screens = rows.iter().find(|r| r["package"] == "1663047912").unwrap();
    assert_eq!(screens["installed_version"], "5.11.0");
    assert!(screens["available_version"].is_null());
    assert_eq!(screens["needs_quit"], false);
    // Unadopted `gh` must stay out of managed tools. It is only observed, and once.
    assert!(!rows.iter().any(|r| r["package"] == "gh"));
    let (_, list) = call(
        &state,
        Method::GET,
        "/api/v1/tools?node=mac1&observed=true",
        None,
    )
    .await;
    let gh: Vec<_> = list["data"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["package"] == "gh")
        .collect();
    assert_eq!(gh.len(), 1);
    assert_eq!(
        (&gh[0]["managed"], &gh[0]["installed_version"]),
        (&json!(false), &json!("2.68.0"))
    );
    // Failed install of 1091189122 is unowned and stays excluded from managed inventory.
    let inv = orbit_hub_core::managed::inventory("mac1").await.unwrap();
    let pkgs: Vec<(&str, &str)> = inv
        .tools
        .iter()
        .map(|t| (t.manager.as_str(), t.package.as_str()))
        .collect();
    assert!(pkgs.contains(&("mas", "1663047912")));
    assert!(pkgs.contains(&("brew", "postgresql@17")));
    assert!(!pkgs.contains(&("brew", "gh")));
    assert!(!pkgs.contains(&("mas", "1091189122")));
    assert!(inv.processes.is_empty());
}

#[laravel::test(app = crate::app::testing)]
async fn macos_nodes_refresh_failed_update_availability_only(app: Application) {
    let _state = state(&app).await;
    let now = Utc::now();
    db::access::insert_operator_node("mac1", "10.44.0.6", "macos", now)
        .await
        .unwrap();
    let package = "1663047912";
    let tool = tdb::insert(
        &tdb::NewTool {
            node: "mac1",
            manager: "mas",
            package,
            desired_version: None,
            version_constraint: None,
            apt_repository_id: None,
            release: None,
            status: "installed",
            installed_version: Some("5.10.8"),
            owned: true,
        },
        now,
    )
    .await
    .unwrap();
    tdb::set_display_name(tool.id, Some("Screens 5"))
        .await
        .unwrap();
    tdb::set_update_availability(tool.id, Some("5.10.9"), true, Some(now))
        .await
        .unwrap();
    tdb::set_failed(tool.id, "update", "tool.update_failed", now)
        .await
        .unwrap();
    // What the node says of the package is kept beside the Tool, whatever state the Tool is in.
    let current = async || {
        let mut tool = tdb::get(tool.id).await.unwrap().unwrap();
        let seen = tool.observation.take();
        (tool, seen)
    };
    let mut expected = current().await.0;

    // The observed version matches the cached offer, but only brew checked for updates.
    let observed = BTreeMap::from([(
        "mas".into(),
        BTreeMap::from([(package.into(), "5.10.9".into())]),
    )]);
    let names = BTreeMap::from([(
        "mas".into(),
        BTreeMap::from([(package.into(), "Screens".into())]),
    )]);
    let refresh = async |tools, updates, at| {
        tdb::refresh_macos_observed(
            "mac1",
            tools,
            &packages(tools),
            &names,
            updates,
            Some(at),
            at,
        )
        .await
        .unwrap()
    };
    let brew_only = BTreeMap::from([("brew".into(), BTreeMap::new())]);
    let later = now + chrono::Duration::minutes(5);
    assert!(!refresh(&observed, &brew_only, later).await);
    assert_eq!(current().await.0, expected);

    let updates = BTreeMap::from([(
        "mas".into(),
        BTreeMap::from([(
            package.into(),
            orbit_proto::state::ToolUpdateState {
                available_version: Some("5.10.10".into()),
                needs_quit: false,
                ..Default::default()
            },
        )]),
    )]);
    let missing = BTreeMap::from([("mas".into(), BTreeMap::new())]);
    assert!(!refresh(&missing, &updates, later).await);
    assert_eq!(current().await.0, expected);

    let checked = later + chrono::Duration::minutes(5);
    assert!(refresh(&observed, &updates, checked).await);
    let seen = current().await.1.unwrap();
    assert_eq!(seen.installed[0].version, "5.10.9");
    let candidate = seen.installed[0]
        .candidate
        .as_ref()
        .unwrap()
        .as_ref()
        .unwrap();
    assert_eq!(
        (candidate.version.as_str(), candidate.checked_at),
        ("5.10.10", Some(checked))
    );
    expected.available_version = Some("5.10.10".into());
    expected.updates_checked_at = Some(checked);
    assert_eq!(current().await.0, expected);

    let repeated = checked + chrono::Duration::minutes(5);
    assert!(!refresh(&observed, &updates, repeated).await);
    expected.updates_checked_at = Some(repeated);
    assert_eq!(current().await.0, expected);

    let all_clean = BTreeMap::from([
        ("brew".into(), BTreeMap::new()),
        ("mas".into(), BTreeMap::new()),
    ]);
    let clean = repeated + chrono::Duration::minutes(5);
    assert!(refresh(&observed, &all_clean, clean).await);
    expected.available_version = None;
    expected.updates_checked_at = Some(clean);
    assert_eq!(current().await.0, expected);

    // Only owned update failures are eligible for the new offer.
    for (operation, owned) in [("install", true), ("remove", true), ("update", false)] {
        tdb::set_failed(tool.id, operation, "tool.node_offline", clean)
            .await
            .unwrap();
        if !owned {
            tdb::relinquish(tool.id).await.unwrap();
        }
        let before = current().await.0;
        let next = clean + chrono::Duration::minutes(5);
        assert!(
            !refresh(&observed, &updates, next).await,
            "{operation}, owned={owned}"
        );
        assert_eq!(current().await.0, before);
    }
}

/// A macOS pin is admitted only for the managers that install an exact version, and only as an exact version.
#[test]
fn macos_pins_are_admitted_only_for_exact_version_managers() {
    let code = |manager: &str, version: Option<&str>| {
        super::check_pin(manager, "example-pkg", version, None)
            .err()
            .map(|error| error.code.to_owned())
    };
    for manager in ["npm", "pnpm", "bun", "vp"] {
        assert_eq!(code(manager, Some("1.2.3")), None, "{manager}");
        assert_eq!(
            code(manager, Some("^1.2")).as_deref(),
            Some("tool.package_invalid"),
            "{manager}"
        );
    }
    for manager in ["brew", "brew-cask", "mas", "composer", "uv", "cargo"] {
        assert_eq!(code(manager, None), None, "{manager}");
        assert_eq!(
            code(manager, Some("1.2.3")).as_deref(),
            Some("tool.package_invalid"),
            "{manager}"
        );
    }
    // apt keeps its Debian versions.
    assert_eq!(code("apt", Some("1:9.6p1-3")), None);
}

#[laravel::test(app = crate::app::testing)]
async fn orbit_manager_normalizes_agent_alias_and_rejects_non_core_and_adopt(app: Application) {
    let state = state(&app).await;
    node("n1").await;

    // Non-core packages under either "orbit" or deprecated "agent" are rejected on POST /tools.
    for manager in ["orbit", "agent"] {
        let (status, answer) = post(
            &state,
            "/api/v1/tools",
            json!({
                "node": "n1",
                "manager": manager,
                "package": "example-app",
                "desired_version": "v1",
                "release": release(),
            }),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{manager}: {answer}"
        );
        assert_eq!(answer["error"]["code"], "tool.package_invalid");
    }

    // POST /tools/adopt refuses both core ("orbit"/"agent" + "orbit-agent") and non-core Orbit packages.
    for (manager, package, expected_code) in [
        ("orbit", "orbit-agent", "tool.core"),
        ("agent", "orbit-agent", "tool.core"),
        ("orbit", "example-app", "tool.adoption_unsupported"),
        ("agent", "example-app", "tool.adoption_unsupported"),
    ] {
        let (status, answer) = post(
            &state,
            "/api/v1/tools/adopt",
            json!({"node": "n1", "manager": manager, "package": package}),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::CONFLICT,
            "{manager}/{package}: {answer}"
        );
        assert_eq!(answer["error"]["code"], expected_code);
    }

    // Both "orbit" and deprecated alias "agent" target the single normalized ("orbit", "orbit-agent") Tool.
    let core_id = agent_tool("n1").await.id;
    for manager in ["orbit", "agent"] {
        let (status, answer) = post(
            &state,
            "/api/v1/tools",
            json!({
                "node": "n1",
                "manager": manager,
                "package": "orbit-agent",
                "desired_version": "v2",
                "release": release(),
            }),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{manager}: {answer}");
        finished(&state, answer["data"]["id"].as_str().unwrap()).await;
    }
    let tools = tdb::list("n1").await.unwrap();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].id, core_id);
    assert_eq!(tools[0].manager, tdb::ORBIT_MANAGER);
    assert_eq!(tools[0].package, tdb::AGENT_PACKAGE);
}

#[tokio::test]
async fn declarative_orbit_macos_app_enroll_update_and_remove() {
    use orbit_hub_core::release_pipelines::{
        NodeSelector, PipelineKind, PipelineSigning, PipelineSource, PipelineStorage,
        ReleasePipeline, upsert_release_pipeline,
    };
    use orbit_proto::macos_signing::TargetId;
    use std::sync::{Arc, Mutex};

    let wake_calls: Arc<Mutex<Vec<bool>>> = Arc::new(Mutex::new(Vec::new()));
    let wake_calls_c = Arc::clone(&wake_calls);
    let app = crate::app::testing_builder(move |state| {
        let wake_calls_inner = Arc::clone(&wake_calls_c);
        state.orbit_app_delivery_wake = Some(Arc::new(move |_state, force| {
            wake_calls_inner.lock().unwrap().push(force);
        }));
    })
    .create();

    app.scope(async || {
        orbit_hub_core::app::migrate().await.unwrap();
        let state = state(&app).await;

        let now = Utc::now();
        db::access::insert_operator_node("mac-dev", "10.44.0.35", "macos", now)
            .await
            .unwrap();
        db::enable_node_agent("mac-dev", "UMACDEVKEY")
            .await
            .unwrap();

        // Unknown Orbit macOS app packages, also the ones the built-in apps had before, are rejected with 422
        // tool.package_invalid.
        for package in ["unknown-app", "commander", "station"] {
            let (status, answer) = post(
                &state,
                "/api/v1/tools",
                json!({
                    "node": "mac-dev",
                    "manager": "orbit",
                    "package": package,
                }),
            )
            .await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{answer}");
            assert_eq!(answer["error"]["code"], "tool.package_invalid", "{package}");
        }

        // Supplying desired_version or release on a declarative Orbit macOS app is rejected.
        let (status, answer) = post(
            &state,
            "/api/v1/tools",
            json!({
                "node": "mac-dev",
                "manager": "orbit",
                "package": "conn",
                "desired_version": "1.0.0",
            }),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{answer}");
        assert_eq!(answer["error"]["code"], "tool.package_invalid");

        // Built-in `conn` enrolls declaratively without NATS and wakes delivery with force = true.
        let (status, answer) = post(
            &state,
            "/api/v1/tools",
            json!({
                "node": "mac-dev",
                "manager": "orbit",
                "package": "conn",
            }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{answer}");
        let cmd_id = answer["data"]["id"].as_i64().unwrap();
        assert_eq!(answer["data"]["manager"], "orbit");
        assert_eq!(answer["data"]["package"], "conn");
        assert_eq!(answer["data"]["display_name"], "Conn for Mac");
        assert_eq!(answer["data"]["status"], "pending");
        assert_eq!(answer["data"]["owned"], true);
        assert_eq!(*wake_calls.lock().unwrap(), vec![true]);

        // External enabled `macos_app` pipeline enrolls via pipeline `id` and stores canonical `effective_package()`.
        let pipeline = ReleasePipeline {
            id: TargetId::parse("sample-pipe").unwrap(),
            kind: PipelineKind::MacosApp,
            enabled: true,
            package: Some("sample-app".into()),
            display_name: Some("Sample App".into()),
            source: PipelineSource {
                repository: "example/sample-app".into(),
                branch: "main".into(),
                workflow_path: ".github/workflows/release.yml".into(),
                gate_jobs: vec![],
                build_job: "build".into(),
                attest_job: "attest".into(),
                verify_job: "verify".into(),
                verify_steps: vec!["verify".into()],
                verified_artifact_prefix: "sample-".into(),
                stage_artifact_prefix: None,
                unpinned_bootstrap_step: None,
                build_job_implies_signing_intent: true,
                build_after_checks_verdict: true,
                allowed_build_runner_labels: vec![],
                max_inner_payload_bytes: None,
            },
            signing: Some(PipelineSigning {
                target_id: TargetId::parse("sample-pipe").unwrap(),
                node_selector: NodeSelector::default(),
                commit_plist_key: None,
                helpers: vec![],
                identifier: None,
            }),
            storage: Some(PipelineStorage {
                artifact_key: "macos/sample-app".into(),
                archive_filename: "sample-app-macos-arm64.zip".into(),
                max_releases: Some(3),
            }),
            delivery: None,
            ios_delivery: None,
        };
        upsert_release_pipeline(&pipeline).await.unwrap();

        let (status, answer) = post(
            &state,
            "/api/v1/tools",
            json!({
                "node": "mac-dev",
                "manager": "orbit",
                "package": "sample-pipe",
            }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{answer}");
        let ext_id = answer["data"]["id"].as_i64().unwrap();
        assert_eq!(answer["data"]["package"], "sample-app");
        assert_eq!(answer["data"]["display_name"], "Sample App");
        assert_eq!(wake_calls.lock().unwrap().len(), 2);

        // Simulate failed update + cooldown timestamp, then POST /tools/{id}/update resets attempts/cooldown and wakes with force = true.
        let c1 = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        tdb::mark_orbit_app_installed(ext_id, c1, None, false, now)
            .await
            .unwrap();
        tdb::mark_orbit_app_failed(
            ext_id,
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            "update",
            "macos_app_install.download_failed",
            now,
        )
        .await
        .unwrap();
        let (status, answer) =
            post(&state, &format!("/api/v1/tools/{ext_id}/update"), json!({})).await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        assert_eq!(answer["data"]["status"], "installed");
        let refreshed = tdb::get(ext_id).await.unwrap().unwrap();
        assert_eq!(refreshed.delivery_attempts, 0);
        assert!(refreshed.installed_at.is_none());
        assert_eq!(*wake_calls.lock().unwrap(), vec![true, true, true]);

        // Unpinning a macOS Orbit app wakes macOS delivery with force = false (matching iOS unpin symmetry).
        let (status, answer) = call(
            &state,
            Method::PATCH,
            &format!("/api/v1/tools/{cmd_id}"),
            Some(json!({"pinned": true})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        assert_eq!(wake_calls.lock().unwrap().len(), 3);
        let (status, answer) = call(
            &state,
            Method::PATCH,
            &format!("/api/v1/tools/{cmd_id}"),
            Some(json!({"pinned": false})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        assert_eq!(*wake_calls.lock().unwrap(), vec![true, true, true, false]);

        // `tool:converge` explicitly targeting an Orbit app refuses with 422 tool.scope_invalid.
        let (status, answer) = post(
            &state,
            "/api/v1/nodes/mac-dev/tools/converge",
            json!({"tool_ids": [cmd_id]}),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{answer}");
        assert_eq!(answer["error"]["code"], "tool.scope_invalid");

        // DELETE /tools/{id} refuses with 409 tool.state_invalid while delivery is in flight (`installing`/`updating`).
        let c2 = "cccccccccccccccccccccccccccccccccccccccc";
        assert!(
            tdb::claim_orbit_app_delivery(ext_id, c2, false, now)
                .await
                .unwrap()
        );
        assert_eq!(tdb::get(ext_id).await.unwrap().unwrap().status, "updating");
        let (status, answer) = call(
            &state,
            Method::DELETE,
            &format!("/api/v1/tools/{ext_id}"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{answer}");
        assert_eq!(answer["error"]["code"], "tool.state_invalid");
        assert!(tdb::get(ext_id).await.unwrap().is_some());

        // Once settled back to installed, DELETE /tools/{id} un-enrolls declaratively without calling NATS TOOL_REMOVE.
        tdb::mark_orbit_app_installed(ext_id, c2, None, false, now)
            .await
            .unwrap();
        let (status, answer) = call(
            &state,
            Method::DELETE,
            &format!("/api/v1/tools/{ext_id}"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        assert_eq!(answer["data"]["deleted"], true);
        assert!(tdb::get(ext_id).await.unwrap().is_none());

        // `resolve_orbit_macos_app` matches `delivery.target_id` aliases AND honors disabled built-in overrides.
        use orbit_hub_core::release_pipelines::PipelineDelivery;
        use orbit_proto::macos_app_install::MacAppInstallScope;
        let target_alias_pipeline = ReleasePipeline {
            id: TargetId::parse("alias-pipe").unwrap(),
            kind: PipelineKind::MacosApp,
            enabled: true,
            package: Some("canonical-pkg".into()),
            display_name: Some("Alias App".into()),
            source: pipeline.source.clone(),
            signing: pipeline.signing.clone(),
            storage: pipeline.storage.clone(),
            delivery: Some(PipelineDelivery {
                enabled: true,
                target_id: TargetId::parse("alias-target").unwrap(),
                scope: MacAppInstallScope::Applications,
                node_selector: NodeSelector::default(),
                restart_if_running: false,
            }),
            ios_delivery: None,
        };
        upsert_release_pipeline(&target_alias_pipeline)
            .await
            .unwrap();
        let (status, answer) = post(
            &state,
            "/api/v1/tools",
            json!({
                "node": "mac-dev",
                "manager": "orbit",
                "package": "alias-target",
            }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{answer}");
        assert_eq!(answer["data"]["package"], "canonical-pkg");
        assert_eq!(answer["data"]["display_name"], "Alias App");

        // A disabled built-in override an earlier release saved as `station` blocks enrolling `"conn_server"` after the
        // upgrade. Nobody can save one under that name any more.
        let disabled_conn_server = ReleasePipeline {
            id: TargetId::parse("conn-server-override").unwrap(),
            kind: PipelineKind::MacosApp,
            enabled: true,
            package: Some("conn-server-custom".into()),
            display_name: None,
            source: pipeline.source,
            signing: pipeline.signing,
            storage: pipeline.storage,
            delivery: Some(PipelineDelivery {
                enabled: false,
                target_id: TargetId::parse("station").unwrap(),
                scope: MacAppInstallScope::Applications,
                node_selector: NodeSelector::default(),
                restart_if_running: false,
            }),
            ios_delivery: None,
        };
        assert!(
            upsert_release_pipeline(&disabled_conn_server)
                .await
                .is_err()
        );
        // A pipeline that delivers Conn for Mac under a former id finds the present Tool, whether or not it names a package.
        let former_conn = ReleasePipeline {
            id: TargetId::parse("commander").unwrap(),
            package: Some("commander".into()),
            delivery: disabled_conn_server
                .delivery
                .clone()
                .map(|delivery| PipelineDelivery {
                    enabled: true,
                    target_id: TargetId::parse("conn").unwrap(),
                    ..delivery
                }),
            ..disabled_conn_server.clone()
        };
        let implicit_conn = ReleasePipeline {
            package: None,
            ..former_conn.clone()
        };
        orbit_hub_core::testing::upgrade_mac_app_names(&[
            disabled_conn_server.clone(),
            former_conn,
        ])
        .await;
        orbit_hub_core::testing::import_managed_pipelines(&[
            disabled_conn_server.clone(),
            implicit_conn,
        ])
        .await;
        for package in ["conn_server", "station"] {
            let (status, answer) = post(
                &state,
                "/api/v1/tools",
                json!({
                    "node": "mac-dev",
                    "manager": "orbit",
                    "package": package,
                }),
            )
            .await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{answer}");
            assert_eq!(answer["error"]["code"], "tool.package_invalid", "{package}");
        }
        let (_, answer) = post(
            &state,
            "/api/v1/tools",
            json!({
                "node": "mac-dev",
                "manager": "orbit",
                "package": "conn",
            }),
        )
        .await;
        assert_eq!(answer["data"]["id"], cmd_id, "{answer}");
        let packages: Vec<String> = tdb::list_orbit_apps()
            .await
            .unwrap()
            .into_iter()
            .map(|tool| tool.package)
            .collect();
        assert_eq!(packages, ["canonical-pkg", "conn"]);

        // An operator renamed the pipeline `server-mac` and kept its package. The disabled original has no say in whose
        // rows those are: enrolling Conn Server finds the pinned one.
        orbit_hub_core::release_pipelines::delete_release_pipeline("conn-server-override")
            .await
            .unwrap();
        let delivers = disabled_conn_server
            .delivery
            .clone()
            .map(|delivery| PipelineDelivery {
                enabled: true,
                ..delivery
            });
        let original = ReleasePipeline {
            id: TargetId::parse("server-mac").unwrap(),
            enabled: false,
            package: None,
            delivery: delivers,
            ..disabled_conn_server
        };
        let replacement = ReleasePipeline {
            id: TargetId::parse("server-next").unwrap(),
            enabled: true,
            package: Some("server-mac".into()),
            ..original.clone()
        };
        let pinned = tdb::ensure_orbit_app_enrolled("mac-dev", "server-mac", None, now)
            .await
            .unwrap();
        tdb::mark_orbit_app_installed(pinned.id, c2, None, false, now)
            .await
            .unwrap();
        tdb::set_pinned(pinned.id, true).await.unwrap();
        let renamed = [original, replacement];
        orbit_hub_core::testing::upgrade_mac_app_names(&renamed).await;
        orbit_hub_core::testing::import_managed_pipelines(&renamed).await;
        let (_, answer) = post(
            &state,
            "/api/v1/tools",
            json!({
                "node": "mac-dev",
                "manager": "orbit",
                "package": "conn_server",
            }),
        )
        .await;
        assert_eq!(answer["data"]["id"], pinned.id, "{answer}");
        assert_eq!(answer["data"]["package"], "server-mac");
        assert_eq!(answer["data"]["pinned"], true);
    })
    .await;
}

#[tokio::test]
async fn declarative_orbit_ios_and_ipados_app_enroll_pin_update_and_remove() {
    use orbit_hub_core::release_pipelines::{
        NodeSelector, PipelineIosDelivery, PipelineKind, PipelineSource, ReleasePipeline,
        upsert_release_pipeline,
    };
    use orbit_proto::macos_signing::TargetId;
    use std::sync::{Arc, Mutex};

    let ios_wake_calls: Arc<Mutex<Vec<Option<i64>>>> = Arc::new(Mutex::new(Vec::new()));
    let ios_wake_calls_c = Arc::clone(&ios_wake_calls);
    let macos_wake_calls: Arc<Mutex<Vec<bool>>> = Arc::new(Mutex::new(Vec::new()));
    let macos_wake_calls_c = Arc::clone(&macos_wake_calls);
    let app = crate::app::testing_builder(move |state| {
        let ios_inner = Arc::clone(&ios_wake_calls_c);
        state.orbit_ios_delivery_wake = Some(Arc::new(move |_state, force_tool_id| {
            ios_inner.lock().unwrap().push(force_tool_id);
        }));
        let macos_inner = Arc::clone(&macos_wake_calls_c);
        state.orbit_app_delivery_wake = Some(Arc::new(move |_state, force| {
            macos_inner.lock().unwrap().push(force);
        }));
    })
    .create();

    app.scope(async || {
        orbit_hub_core::app::migrate().await.unwrap();
        let state = state(&app).await;

        let now = Utc::now();
        // Agentless (`agent = 0`) operator devices on `ios` and `ipados`.
        db::access::insert_operator_node("phone-1", "10.44.0.41", "ios", now)
            .await
            .unwrap();
        db::access::insert_operator_node("tablet-1", "10.44.0.42", "ipados", now)
            .await
            .unwrap();
        assert!(!db::get_node("phone-1").await.unwrap().unwrap().agent);
        assert!(!db::get_node("tablet-1").await.unwrap().unwrap().agent);

        let ios_source = PipelineSource {
            repository: "acme/mobile-app".into(),
            branch: "main".into(),
            workflow_path: ".github/workflows/ios-release.yml".into(),
            gate_jobs: vec!["Checks verdict".into()],
            build_job: "Build acme-ios unsigned (ios-arm64)".into(),
            attest_job: "Attest acme-ios provenance".into(),
            verify_job: "Verify acme-ios provenance".into(),
            verify_steps: vec!["Verify build provenance attestation".into()],
            verified_artifact_prefix: "ios-verified-acme-".into(),
            stage_artifact_prefix: None,
            unpinned_bootstrap_step: None,
            build_job_implies_signing_intent: true,
            build_after_checks_verdict: true,
            allowed_build_runner_labels: vec![],
            max_inner_payload_bytes: None,
        };
        let enabled_pipeline = ReleasePipeline {
            id: TargetId::parse("acme-ios-pipe").unwrap(),
            kind: PipelineKind::IosDevice,
            enabled: true,
            package: Some("acme-ios".into()),
            display_name: Some("Acme Mobile".into()),
            source: ios_source.clone(),
            signing: None,
            storage: None,
            delivery: None,
            ios_delivery: Some(PipelineIosDelivery {
                target_id: TargetId::parse("acme-ios-target").unwrap(),
                device_alias: "legacy-phone".into(),
                node_selector: NodeSelector::default(),
                cooldown_secs: 900,
                debounce_secs: 120,
                debounce_max_wait_secs: 360,
            }),
        };
        let disabled_pipeline = ReleasePipeline {
            id: TargetId::parse("disabled-ios").unwrap(),
            kind: PipelineKind::IosDevice,
            enabled: false,
            package: Some("disabled-ios".into()),
            display_name: Some("Disabled Mobile".into()),
            source: ios_source,
            signing: None,
            storage: None,
            delivery: None,
            ios_delivery: Some(PipelineIosDelivery {
                target_id: TargetId::parse("disabled-ios").unwrap(),
                device_alias: "legacy-phone".into(),
                node_selector: NodeSelector::default(),
                cooldown_secs: 900,
                debounce_secs: 120,
                debounce_max_wait_secs: 360,
            }),
        };
        upsert_release_pipeline(&enabled_pipeline).await.unwrap();
        upsert_release_pipeline(&disabled_pipeline).await.unwrap();

        // Unknown and disabled iOS pipelines are rejected with 422 tool.package_invalid.
        for pkg in ["unknown-ios", "disabled-ios"] {
            let (status, answer) = post(
                &state,
                "/api/v1/tools",
                json!({
                    "node": "phone-1",
                    "manager": "orbit",
                    "package": pkg,
                }),
            )
            .await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{pkg}: {answer}");
            assert_eq!(answer["error"]["code"], "tool.package_invalid");
        }

        // Core `orbit-agent` and non-`orbit` managers stay rejected on `ios`/`ipados` nodes.
        for (mgr, pkg) in [
            ("orbit", "orbit-agent"),
            ("agent", "orbit-agent"),
            ("apt", "jq"),
            ("brew", "jq"),
        ] {
            let (status, answer) = post(
                &state,
                "/api/v1/tools",
                json!({
                    "node": "phone-1",
                    "manager": mgr,
                    "package": pkg,
                }),
            )
            .await;
            assert_eq!(status, StatusCode::CONFLICT, "{mgr}/{pkg}: {answer}");
            assert_eq!(answer["error"]["code"], "tool.node_unmanaged");
        }

        // `adopt` and `converge` stay strictly rejected on `ios` and `ipados` nodes.
        let (status, answer) = post(
            &state,
            "/api/v1/tools/adopt",
            json!({
                "node": "phone-1",
                "manager": "orbit",
                "package": "acme-ios",
            }),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{answer}");
        assert_eq!(answer["error"]["code"], "tool.adoption_unsupported");

        let (status, answer) = post(
            &state,
            "/api/v1/tools/adopt",
            json!({
                "node": "tablet-1",
                "manager": "brew",
                "package": "jq",
            }),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{answer}");
        assert_eq!(answer["error"]["code"], "tool.node_unmanaged");

        let (status, answer) =
            post(&state, "/api/v1/nodes/phone-1/tools/converge", json!({})).await;
        assert_eq!(status, StatusCode::CONFLICT, "{answer}");
        assert_eq!(answer["error"]["code"], "tool.node_unmanaged");

        // Extra fields (`desired_version`, `release`, `version_constraint`, `repository`) are rejected cleanly.
        for (extra, expected_code) in [
            (json!({"desired_version": "1.0.0"}), "tool.package_invalid"),
            (json!({"release": release()}), "tool.package_invalid"),
            (
                json!({"version_constraint": "^1.0"}),
                "tool.constraint_invalid",
            ),
            (json!({"repository": "custom"}), "tool.repository_invalid"),
        ] {
            let mut payload = json!({
                "node": "phone-1",
                "manager": "orbit",
                "package": "acme-ios",
            });
            payload
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            let (status, answer) = post(&state, "/api/v1/tools", payload).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{answer}");
            assert_eq!(answer["error"]["code"], expected_code);
        }

        // Enroll on `phone-1` (`ios`, `agent = 0`) using pipeline `id` -> canonicalizes to `effective_package()`.
        let (status, answer) = post(
            &state,
            "/api/v1/tools",
            json!({
                "node": "phone-1",
                "manager": "orbit",
                "package": "acme-ios-pipe",
            }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{answer}");
        let phone_tool_id = answer["data"]["id"].as_i64().unwrap();
        assert_eq!(answer["data"]["node"], "phone-1");
        assert_eq!(answer["data"]["manager"], "orbit");
        assert_eq!(answer["data"]["package"], "acme-ios");
        assert_eq!(answer["data"]["display_name"], "Acme Mobile");
        assert_eq!(answer["data"]["status"], "pending");
        assert_eq!(answer["data"]["owned"], true);
        assert_eq!(*ios_wake_calls.lock().unwrap(), vec![None]);
        assert!(macos_wake_calls.lock().unwrap().is_empty());

        // Re-enrolling same canonical package returns 200 OK and wakes without forcing.
        let (status, answer) = post(
            &state,
            "/api/v1/tools",
            json!({
                "node": "phone-1",
                "manager": "orbit",
                "package": "acme-ios",
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        assert_eq!(answer["data"]["id"], phone_tool_id);
        assert_eq!(*ios_wake_calls.lock().unwrap(), vec![None, None]);

        // Enroll on `tablet-1` (`ipados`, `agent = 0`) using `ios_delivery.target_id` alias -> canonicalizes too.
        let (status, answer) = post(
            &state,
            "/api/v1/tools",
            json!({
                "node": "tablet-1",
                "manager": "orbit",
                "package": "acme-ios-target",
                "pinned": true,
            }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{answer}");
        let tablet_tool_id = answer["data"]["id"].as_i64().unwrap();
        assert_eq!(answer["data"]["package"], "acme-ios");
        assert_eq!(answer["data"]["display_name"], "Acme Mobile");
        assert_eq!(answer["data"]["pinned"], true);
        assert_eq!(*ios_wake_calls.lock().unwrap(), vec![None, None, None]);

        // PATCH /tools/{id} pinning/unpinning works on agentless `ipados` nodes and wakes with `None` on unpin!
        let (status, answer) = call(
            &state,
            Method::PATCH,
            &format!("/api/v1/tools/{tablet_tool_id}"),
            Some(json!({"pinned": true})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        assert_eq!(answer["data"]["pinned"], true);
        assert_eq!(ios_wake_calls.lock().unwrap().len(), 3);

        let (status, answer) = call(
            &state,
            Method::PATCH,
            &format!("/api/v1/tools/{tablet_tool_id}"),
            Some(json!({"pinned": false})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        assert_eq!(answer["data"]["pinned"], false);
        assert_eq!(
            *ios_wake_calls.lock().unwrap(),
            vec![None, None, None, None]
        );

        // Re-enrolling a failed row resets it and wakes with `Some(tool_id)` scoped force!
        let c1 = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let c2 = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        tdb::mark_orbit_app_installed(phone_tool_id, c1, None, false, now)
            .await
            .unwrap();
        tdb::mark_orbit_app_failed(
            phone_tool_id,
            c2,
            "update",
            "ios_delivery.deliver_failed",
            now,
        )
        .await
        .unwrap();
        let (status, answer) = post(
            &state,
            "/api/v1/tools",
            json!({
                "node": "phone-1",
                "manager": "orbit",
                "package": "acme-ios",
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        assert_eq!(answer["data"]["status"], "installed");
        assert_eq!(
            *ios_wake_calls.lock().unwrap(),
            vec![None, None, None, None, Some(phone_tool_id)]
        );

        // POST /tools/{id}/update resets failed status/cooldown/attempts and wakes with `Some(tool_id)`.
        tdb::mark_orbit_app_failed(
            phone_tool_id,
            c2,
            "update",
            "ios_delivery.deliver_failed",
            now,
        )
        .await
        .unwrap();
        let (status, answer) = post(
            &state,
            &format!("/api/v1/tools/{phone_tool_id}/update"),
            json!({}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        assert_eq!(answer["data"]["status"], "installed");
        let refreshed = tdb::get(phone_tool_id).await.unwrap().unwrap();
        assert_eq!(refreshed.delivery_attempts, 0);
        assert!(refreshed.installed_at.is_none());
        assert_eq!(
            *ios_wake_calls.lock().unwrap(),
            vec![
                None,
                None,
                None,
                None,
                Some(phone_tool_id),
                Some(phone_tool_id)
            ]
        );

        // Both POST /update and DELETE refuse with 409 tool.state_invalid while delivery is in flight.
        assert!(
            tdb::claim_orbit_app_delivery(phone_tool_id, c2, false, now)
                .await
                .unwrap()
        );
        assert_eq!(
            tdb::get(phone_tool_id).await.unwrap().unwrap().status,
            "updating"
        );
        let (status, answer) = post(
            &state,
            &format!("/api/v1/tools/{phone_tool_id}/update"),
            json!({}),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{answer}");
        assert_eq!(answer["error"]["code"], "tool.state_invalid");

        let (status, answer) = call(
            &state,
            Method::DELETE,
            &format!("/api/v1/tools/{phone_tool_id}"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{answer}");
        assert_eq!(answer["error"]["code"], "tool.state_invalid");
        assert!(tdb::get(phone_tool_id).await.unwrap().is_some());

        // Once settled, DELETE declaratively un-enrolls without requiring an agent.
        tdb::mark_orbit_app_installed(phone_tool_id, c2, None, false, now)
            .await
            .unwrap();
        let (status, answer) = call(
            &state,
            Method::DELETE,
            &format!("/api/v1/tools/{phone_tool_id}"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        assert_eq!(answer["data"]["deleted"], true);
        assert!(tdb::get(phone_tool_id).await.unwrap().is_none());
    })
    .await;
}

#[laravel::test(app = crate::app::testing)]
async fn discovery_preferences_inherit_override_and_reset(app: Application) {
    let state = state(&app).await;
    node("n1").await;
    let fixture: Value =
        serde_json::from_str(include_str!("../../../../contracts/tool-discovery.json")).unwrap();
    let linux = "/api/v1/tool-preferences?platform=linux";
    let mac = "/api/v1/tool-preferences?platform=macos";
    let target = "/api/v1/tool-preferences?node=n1";
    assert_eq!(
        call(&state, Method::GET, mac, None).await.1,
        fixture["tool-preferences"]
    );
    let defaults = call(&state, Method::GET, linux, None).await.1;
    assert_eq!(
        defaults["data"]["priority"],
        json!(["orbit", "apt", "release"])
    );
    let fleet = json!({"priority":["apt","orbit"],"muted":["release"]});
    let custom = json!({"priority":["release","apt"],"muted":["apt"]});
    assert_eq!(
        call(&state, Method::PUT, linux, Some(fleet.clone()))
            .await
            .0,
        StatusCode::OK
    );
    let inherited = &fixture["tool-preferences-reset"];
    assert_eq!(&call(&state, Method::GET, target, None).await.1, inherited);
    assert_eq!(
        call(&state, Method::PUT, target, Some(custom)).await.1,
        fixture["tool-preferences-set"]
    );
    assert_eq!(call(&state, Method::DELETE, linux, None).await.1, defaults);
    assert_eq!(
        call(&state, Method::GET, target, None).await.1,
        fixture["tool-preferences-set"]
    );
    call(&state, Method::PUT, linux, Some(fleet)).await;
    assert_eq!(
        &call(&state, Method::DELETE, target, None).await.1,
        inherited
    );
    let (status, result) = call(
        &state,
        Method::GET,
        "/api/v1/tools/search?node=n1&q=rg",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(result, fixture["tool-search"]);
}

#[laravel::test(app = crate::app::testing)]
async fn discovery_node_errors_omit_the_selector(app: Application) {
    let state = state(&app).await;
    let preferences = "/api/v1/tool-preferences?node=token%3Dsynthetic-value";
    for (method, uri, input) in [
        (
            Method::GET,
            "/api/v1/tools/search?node=token%3Dsynthetic-value&q=rg",
            None,
        ),
        (Method::GET, preferences, None),
        (
            Method::PUT,
            preferences,
            Some(json!({"priority": [], "muted": []})),
        ),
        (Method::DELETE, preferences, None),
    ] {
        let (status, body) = call(&state, method, uri, input).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(!body.to_string().contains("synthetic-value"));
        assert_eq!(body["error"]["code"], "not_found");
        assert_eq!(body["error"]["message"], "node not found");
    }
}

#[laravel::test(app = crate::app::testing)]
async fn discovery_rejects_bad_managers_and_never_echoes_credentials(app: Application) {
    let state = state(&app).await;
    node("n1").await;
    for (selector, priority, muted) in [
        ("platform=macos", json!(["apt"]), json!([])),
        ("node=n1", json!([]), json!(["brew"])),
        ("platform=linux", json!(["apt", "apt"]), json!([])),
        (
            "platform=linux",
            json!(["token=synthetic-value"]),
            json!([]),
        ),
        ("platform=linux&node=n1", json!([]), json!([])),
    ] {
        let (status, body) = call(
            &state,
            Method::PUT,
            &format!("/api/v1/tool-preferences?{selector}"),
            Some(json!({"priority":priority,"muted":muted})),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(!body.to_string().contains("synthetic-value"));
    }
    for query in [
        "q=",
        "q=x&manager=brew",
        "q=x&limit=0",
        "q=x&limit=101",
        "q=token%3Dsynthetic-value",
    ] {
        let (status, body) = call(
            &state,
            Method::GET,
            &format!("/api/v1/tools/search?node=n1&{query}"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(!body.to_string().contains("synthetic-value"));
    }
}

#[laravel::test(app = testing_with_darwin_verifier_and_agent)]
async fn linux_agent_pins_enforce_node_architecture_at_admission_and_dispatch(app: Application) {
    use orbit_hub_core::release_assets::{AssetOrigin, Platform};
    use orbit_proto::role_settings::{LinuxArchitecture, RoleSettings};

    let state = state(&app).await;
    let now = Utc::now();
    db::insert_node_with_settings(
        "arm-web",
        "10.44.0.61",
        &[],
        &RoleSettings {
            linux_architecture: Some(LinuxArchitecture::Aarch64),
            ..RoleSettings::default()
        },
        Some("10.44.0.61"),
        now,
    )
    .await
    .unwrap();
    db::insert_node_with_settings(
        "x86-web",
        "10.44.0.62",
        &[],
        &RoleSettings::default(),
        Some("10.44.0.62"),
        now,
    )
    .await
    .unwrap();
    let agent = state.bus.agent().unwrap();
    for name in ["arm-web", "x86-web"] {
        let mut beat = crate::presence::test_beat(name);
        beat.seal_key = agent.seal_key(name);
        db::record_seal_key(name, &beat.seal_key).await.unwrap();
        state.presence.test_put(beat, now);
    }

    let origin = AssetOrigin::configured().unwrap();
    let x86_pin = origin.pin(DARWIN_COMMIT, Platform::LinuxX86_64, SHA.into());
    let arm_pin = origin.pin(DARWIN_COMMIT, Platform::LinuxAarch64, SHA.into());
    let darwin_pin = origin.pin(DARWIN_COMMIT, Platform::DarwinArm64, SHA.into());
    let arm_id = agent_tool("arm-web").await.id;
    let x86_id = agent_tool("x86-web").await.id;

    // Cross-architecture Hub pins and manifest platforms fail admission with 422 tool.release_invalid.
    let mut wrong_manifest_for_arm = arm_pin.clone();
    wrong_manifest_for_arm.manifest = Some(Box::new(tdb::ReleaseManifest {
        component: "agent".into(),
        platform: "linux-x86_64".into(),
        binary_sha256: None,
    }));
    for bad in [&x86_pin, &darwin_pin, &wrong_manifest_for_arm] {
        let (status, answer) = post(
            &state,
            &format!("/api/v1/tools/{arm_id}/update"),
            json!({"desired_version": DARWIN_COMMIT, "release": bad}),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{bad:?}: {answer}"
        );
        assert_eq!(answer["error"]["code"], "tool.release_invalid");
        let (status, answer) = post(
            &state,
            "/api/v1/tools",
            json!({
                "node": "arm-web",
                "manager": "agent",
                "package": "orbit-agent",
                "desired_version": DARWIN_COMMIT,
                "release": bad,
            }),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{bad:?}: {answer}"
        );
        assert_eq!(answer["error"]["code"], "tool.release_invalid");
    }
    for bad in [&arm_pin, &darwin_pin] {
        let (status, answer) = post(
            &state,
            &format!("/api/v1/tools/{x86_id}/update"),
            json!({"desired_version": DARWIN_COMMIT, "release": bad}),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{bad:?}: {answer}"
        );
        assert_eq!(answer["error"]["code"], "tool.release_invalid");
    }

    // Stored cross-architecture pins are also blocked at converge and direct dispatch.
    tdb::set_intent(
        arm_id,
        Some(DARWIN_COMMIT),
        None,
        Some(&x86_pin),
        "installed",
        Utc::now(),
    )
    .await
    .unwrap();
    let (status, answer) = post(
        &state,
        "/api/v1/nodes/arm-web/tools/converge",
        json!({"tool_ids": [arm_id]}),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{answer}");
    assert_eq!(answer["error"]["code"], "tool.release_invalid");
    let bad_tool = tdb::get(arm_id).await.unwrap().unwrap();
    let held = vec![orbit_hub_core::testing::node_lock("arm-web").await];
    let err = crate::operations::tools::write_held(&state, &bad_tool, "update", &held)
        .await
        .unwrap_err();
    assert_eq!(err.code(), "tool.release_invalid");
    let err = crate::operations::tools::converge_tools(
        &state,
        "arm-web",
        std::slice::from_ref(&bad_tool),
        "arm-wrong-pin".into(),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code(), "tool.release_invalid");
    assert!(agent.runs().is_empty());

    // Valid linux-aarch64 pin is admitted on ARM64 and dispatches a signed linux-aarch64 grant.
    let (status, answer) = post(
        &state,
        &format!("/api/v1/tools/{arm_id}/update"),
        json!({"desired_version": DARWIN_COMMIT, "release": arm_pin}),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{answer}");
    finished(&state, answer["data"]["id"].as_str().unwrap()).await;
    let runs = agent.runs();
    assert_eq!(runs.len(), 1);
    let url = runs[0].params["release"]["url"].as_str().unwrap();
    assert!(url.contains("platform=linux-aarch64&"), "{url}");
    assert!(url.contains("signature="), "{url}");
}
