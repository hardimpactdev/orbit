//! `node:update` and `node:role:relocate` handler tests. NATS is not running, so a relocate's role actions fail as for
//! an offline node; the agent paths are proven end to end.

use axum::http::{Method, StatusCode};
use chrono::Utc;
use laravel::Application;
use serde_json::{Value, json};

use crate::api::tests::{TestState, call, finished, state};
use crate::db;

async fn node(name: &str, roles: &[&str]) {
    let roles: Vec<String> = roles.iter().map(|r| (*r).to_owned()).collect();
    db::insert_node(name, "10.0.0.5", &roles, Utc::now())
        .await
        .unwrap();
    for r in &roles {
        db::set_role(name, r, "active", Utc::now()).await.unwrap();
    }
}

async fn patch(state: &TestState, node: &str, body: Value) -> (StatusCode, Value) {
    call(
        state,
        Method::PATCH,
        &format!("/api/v1/nodes/{node}"),
        Some(body),
    )
    .await
}

#[laravel::test(app = crate::app::testing_mcp)]
async fn both_settings_entry_points_share_patches_and_the_node_operation_lock(app: Application) {
    let state = state(&app).await;
    node("web", &["app-dev"]).await;
    let update = "/api/v1/nodes/web";
    let settings = "/api/v1/nodes/web/settings";
    let request = |path, value| call(&state, Method::PATCH, path, Some(value));
    let (status, reply) = request(settings, json!({"caddy_http_port": 8480})).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(reply["data"]["settings"]["caddy_http_port"], 8480);
    let (status, reply) = request(update, json!({"settings": {"caddy_http_port": 8480}})).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(reply["meta"]["skipped"], "node.unchanged");
    let (status, reply) = request(settings, json!({"instance_pool": "different"})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{reply}");
    assert_eq!(reply["error"]["code"], "node.role_active");

    let claim = crate::api::nodes::claim_node_operation(&state, &["web".into()])
        .await
        .unwrap();
    let (status, reply) = request(update, json!({"settings": {"caddy_http_port": null}})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{reply}");
    assert_eq!(reply["error"]["code"], "operation.target_busy");
    drop(claim);

    let mut op = crate::operations::record(
        "*",
        crate::operations::kind::NODE_CONVERGE,
        json!({"nodes": ["web"], "full": false}),
    )
    .await
    .unwrap();
    let (status, reply) = request(settings, json!({"caddy_http_port": null})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{reply}");
    assert_eq!(reply["error"]["code"], "operation.target_busy");
    let current = db::get_node("web").await.unwrap().unwrap();
    assert_eq!(current.settings.caddy_http_port, Some(8480));

    op.status = db::Status::Succeeded;
    op.finished_at = Some(Utc::now());
    db::finish_operation(&op).await.unwrap();
    let (status, reply) = call(
        &state,
        Method::POST,
        "/mcp",
        Some(json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": "node-settings", "arguments": {"node": "web", "caddy_http_port": null}},
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    let updated: Value =
        serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(
        updated["data"]["settings"],
        json!({"remote_control_terminal": false}),
        "{updated}"
    );
}

async fn relocate(state: &TestState, node: &str, role: &str, body: Value) -> (StatusCode, Value) {
    call(
        state,
        Method::POST,
        &format!("/api/v1/nodes/{node}/roles/{role}/relocate"),
        Some(body),
    )
    .await
}

#[laravel::test(app = crate::app::testing)]
async fn relocate_follows_orbits_rules(app: Application) {
    let state = state(&app).await;
    node("a", &["websocket", "database"]).await;
    node("b", &[]).await;
    node("c", &["websocket"]).await;
    for (node, role, body, code) in [
        ("b", "websocket", json!({}), "validation.failed"),
        (
            "b",
            "websocket",
            json!({"force": "yes"}),
            "validation.failed",
        ),
        (
            "b",
            "websocket",
            json!({"force": true, "extra": 1}),
            "validation.failed",
        ),
        ("b", "app-prod", json!({"force": true}), "validation.failed"),
        ("b", "metrics", json!({"force": true}), "validation.failed"),
        ("b", "hub", json!({"force": true}), "validation.failed"),
        // Two nodes hold websocket: name the source.
        (
            "b",
            "websocket",
            json!({"force": true}),
            "validation.failed",
        ),
        (
            "b",
            "websocket",
            json!({"force": true, "from": "b"}),
            "validation.failed",
        ),
        (
            "a",
            "websocket",
            json!({"force": true, "from": "a"}),
            "validation.failed",
        ),
        (
            "c",
            "websocket",
            json!({"force": true, "from": "a"}),
            "role.exists",
        ),
    ] {
        let (status, res) = relocate(&state, node, role, body.clone()).await;
        assert_eq!(res["error"]["code"], code, "{node} {role} {body}: {res}");
        assert_ne!(status, StatusCode::ACCEPTED);
    }
}

#[laravel::test(app = crate::app::testing)]
async fn relocate_keeps_the_role_on_the_source_until_the_target_has_it(app: Application) {
    let state = state(&app).await;
    node("a", &["websocket"]).await;
    node("b", &[]).await;
    let (status, res) = relocate(&state, "b", "websocket", json!({"force": true})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    assert_eq!(res["data"]["kind"], "node.role_relocate");
    assert_eq!(
        res["data"]["input"],
        json!({"role": "websocket", "from": "a"})
    );
    let op = finished(&state, res["data"]["id"].as_str().unwrap()).await;
    // b is offline, so it never took the role: a still holds it, active, and b keeps no row that would block a retry.
    assert_eq!(op["status"], "failed");
    assert_eq!(
        db::get_role("a", "websocket")
            .await
            .unwrap()
            .unwrap()
            .status,
        "active"
    );
    assert!(db::get_role("b", "websocket").await.unwrap().is_none());

    // The clean rollback leaves the target free: a retry is admitted, not refused as `role.exists`.
    let (status, res) = relocate(&state, "b", "websocket", json!({"force": true})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    finished(&state, res["data"]["id"].as_str().unwrap()).await;
}

/// A relocation whose target listener fails and whose rollback cannot remove the role from the target.
fn relocation_app_with_failed_cleanup() -> Application {
    crate::app::testing_with(|state| {
        let agent = crate::bus::fake::Agent::new(|kind, _| match kind {
            orbit_proto::action::WEBSOCKET_LISTENER => {
                Err("the registry did not reach Reverb".into())
            }
            orbit_proto::action::ROLE_REMOVE => Err("the target refused the removal".into()),
            _ => Ok(json!({})),
        });
        state.bus = std::sync::Arc::new(
            crate::bus::Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent),
        );
    })
}

#[laravel::test(app = relocation_app_with_failed_cleanup)]
async fn relocate_marks_the_target_role_failed_only_when_its_rollback_fails(app: Application) {
    let state = state(&app).await;
    let agent = state.bus.agent().unwrap();
    relocation_node(agent, "source", "10.0.0.10", "websocket").await;
    relocation_node(agent, "target", "10.0.0.11", "").await;
    let (status, res) = relocate(&state, "target", "websocket", json!({"force": true})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    let op = finished(&state, res["data"]["id"].as_str().unwrap()).await;
    // The role may still be on the target's host: it stays, `failed`, for an operator to remove.
    assert_eq!(op["status"], "failed");
    assert!(
        op["error"]
            .as_str()
            .is_some_and(|error| error.contains("Target cleanup failed")),
        "{op}"
    );
    assert_eq!(
        db::get_role("source", "websocket")
            .await
            .unwrap()
            .unwrap()
            .status,
        "active"
    );
    assert_eq!(
        db::get_role("target", "websocket")
            .await
            .unwrap()
            .unwrap()
            .status,
        "failed"
    );
}

#[laravel::test(app = crate::app::testing)]
async fn relocate_refuses_conflicting_target_roles_with_node_role_conflict(app: Application) {
    let state = state(&app).await;
    node("in-src", &["ingress"]).await;
    for (idx, (role, from, held, held_status)) in [
        ("ingress", "in-src", "app-dev", "active"),
        ("ingress", "in-src", "database", "active"),
        ("ingress", "in-src", "hub", "pending"),
    ]
    .into_iter()
    .enumerate()
    {
        let target = format!("relocate-target-{idx}");
        db::insert_node(&target, "10.0.0.30", &[], Utc::now())
            .await
            .unwrap();
        db::set_role(&target, held, held_status, Utc::now())
            .await
            .unwrap();

        let (status, res) =
            relocate(&state, &target, role, json!({"force": true, "from": from})).await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{role} onto {held} ({held_status}): {res}"
        );
        assert_eq!(
            res["error"]["code"], "node.role_conflict",
            "{role} onto {held}: {res}"
        );
        assert_eq!(
            res["error"]["message"],
            format!(
                "Role [{role}] conflicts with assigned role [{}].",
                orbit_proto::ownership_name(held)
            ),
            "{role} onto {held}: {res}"
        );
        let ops = db::list_operations(
            &db::OperationFilter {
                node: Some(&target),
                kind: None,
                status: None,
                before: None,
            },
            10,
        )
        .await
        .unwrap();
        assert!(ops.is_empty(), "{role} onto {held}: unexpected Operation");
        let roles = db::list_roles(&target).await.unwrap();
        assert_eq!(roles.len(), 1);
        assert_eq!(roles[0].role, held);
        assert_eq!(roles[0].status, held_status);
    }
}

/// `vpn` and `dns` move only through their own playbooks, which refuse a fleet with no converged VPN before anything
/// is recorded; `nats` moves through its own playbook (`relocate::nats`).
#[laravel::test(app = crate::app::testing)]
async fn relocate_admits_vpn_and_dns_only_through_their_playbooks(app: Application) {
    let state = state(&app).await;
    node("vpn-src", &["vpn", "dns", "nats"]).await;
    node("vpn-dst", &[]).await;

    for role in ["vpn", "dns"] {
        let (status, res) = relocate(&state, "vpn-dst", role, json!({"force": true})).await;
        assert_ne!(status, StatusCode::ACCEPTED, "{role}: {res}");
        assert_ne!(
            res["error"]["details"]["role"],
            json!([format!("Role [{role}] is protected from generic mutation.")]),
            "{role}: {res}"
        );
    }
    let (status, res) = relocate(&state, "vpn-dst", "dns", json!({"force": true})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{res}");
    assert_eq!(res["error"]["code"], "vpn.hub_missing", "{res}");
    assert!(
        db::list_operations(&db::OperationFilter::default(), 10)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(db::list_roles("vpn-dst").await.unwrap().is_empty());
    assert_eq!(
        db::get_role("vpn-src", "vpn")
            .await
            .unwrap()
            .unwrap()
            .status,
        "active"
    );
}

#[laravel::test(app = crate::app::testing)]
async fn relocate_enforces_convergence_claim_and_source_active_status(app: Application) {
    let state = state(&app).await;
    node("src", &["websocket"]).await;
    node("dst", &[]).await;

    // Non-active source role refuses with Orbit's 422 validation.failed.
    for bad_status in ["pending", "removing", "failed"] {
        db::set_role("src", "websocket", bad_status, Utc::now())
            .await
            .unwrap();
        let (status, res) = relocate(&state, "dst", "websocket", json!({"force": true})).await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{bad_status}: {res}"
        );
        assert_eq!(res["error"]["code"], "validation.failed");
        assert_eq!(
            res["error"]["details"]["role"],
            json!([format!(
                "Role [websocket] cannot relocate from status [{bad_status}]."
            )])
        );
    }
    db::set_role("src", "websocket", "active", Utc::now())
        .await
        .unwrap();

    // In-memory node lock on either source or target refuses with 409 operation.target_busy.
    for held_node in ["src", "dst"] {
        let claim = state
            .locks
            .try_claim([orbit_hub_core::testing::node_lock(held_node).await])
            .unwrap();
        let (status, res) = relocate(&state, "dst", "websocket", json!({"force": true})).await;
        assert_eq!(status, StatusCode::CONFLICT, "{held_node}: {res}");
        assert_eq!(res["error"]["code"], "operation.target_busy");
        assert_eq!(
            res["error"]["message"],
            "Another Operation owns this target."
        );
        drop(claim);
        assert!(db::list_roles("dst").await.unwrap().is_empty());
    }

    // Durable running role Operation in SQLite on either source or target refuses with 409
    // operation.target_busy even when in-memory node_locks is empty.
    for busy_node in ["src", "dst"] {
        let running = crate::operations::record(
            busy_node,
            crate::operations::kind::ROLE_ADD,
            json!({"role": "websocket"}),
        )
        .await
        .unwrap();
        let (status, res) = relocate(&state, "dst", "websocket", json!({"force": true})).await;
        assert_eq!(status, StatusCode::CONFLICT, "db {busy_node}: {res}");
        assert_eq!(res["error"]["code"], "operation.target_busy");
        assert!(db::list_roles("dst").await.unwrap().is_empty());
        let mut ended = running;
        ended.status = db::Status::Succeeded;
        ended.finished_at = Some(Utc::now());
        db::finish_operation(&ended).await.unwrap();
    }

    // Once clear, relocation is admitted.
    let (status, res) = relocate(&state, "dst", "websocket", json!({"force": true})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    finished(&state, res["data"]["id"].as_str().unwrap()).await;
}

#[laravel::test(app = crate::app::testing)]
async fn relocate_refuses_non_linux_source_or_target_with_kind_unavailable(app: Application) {
    let state = state(&app).await;
    node("linux-src", &["websocket"]).await;
    node("linux-dst", &[]).await;

    for platform in ["macos", "ipados"] {
        let target = format!("target-{platform}");
        node(&target, &[]).await;
        db::node_settings::set_platform(&target, platform)
            .await
            .unwrap();

        let (status, res) = relocate(&state, &target, "websocket", json!({"force": true})).await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "target {platform}: {res}"
        );
        assert_eq!(res["error"]["code"], "operation.kind_unavailable");
        assert!(db::list_roles(&target).await.unwrap().is_empty());
    }

    for platform in ["macos", "ipados"] {
        db::node_settings::set_platform("linux-src", platform)
            .await
            .unwrap();
        let (status, res) =
            relocate(&state, "linux-dst", "websocket", json!({"force": true})).await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "source {platform}: {res}"
        );
        assert_eq!(res["error"]["code"], "operation.kind_unavailable");
        assert!(db::list_roles("linux-dst").await.unwrap().is_empty());
    }
    assert!(
        db::list_operations(&db::OperationFilter::default(), 10)
            .await
            .unwrap()
            .is_empty()
    );
}

#[test]
fn clearing_only_override_marks_drifted_and_sends_empty_settings_on_converge_and_role_add() {
    use crate::api::tests::{call, finished, state};
    use laravel::crypt::{Cipher, Encrypter};
    use orbit_proto::action;
    use std::sync::Arc;

    let dir = std::env::temp_dir().join(format!("orbit-settings-clear-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("hub.db");
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = crate::bus::fake::Agent::new(|kind, params| {
        Ok(match kind {
            action::ROLE_ADD => json!({"role": params["role"], "installed": true}),
            action::NODE_CONVERGE => {
                let mut roles = serde_json::Map::new();
                for role in params["roles"].as_array().into_iter().flatten() {
                    if let Some(name) = role.as_str() {
                        roles.insert(name.into(), json!({"status": "converged"}));
                    }
                }
                let reported_digest =
                    serde_json::from_value::<orbit_proto::RoleSettings>(params["settings"].clone())
                        .map(|rs| rs.digest())
                        .unwrap_or_else(|_| orbit_proto::RoleSettings::default().digest());
                json!({
                    "roles": roles,
                    "state": {
                        "node": "beast-clear",
                        "observed_at": Utc::now(),
                        "roles": {
                            "app-dev": {"planned": "p2", "applied": "p2", "drift": []}
                        },
                        "tools": {},
                        "settings": "s2",
                        "reserved": {},
                        "role_settings": reported_digest,
                        "firewall": {
                            "mode": "enforce", "detected_mode": "enforce", "in_sync": true,
                            "transport_ports": params["transport_ports"],
                        },
                        "pki": serde_json::from_value::<orbit_proto::pki::NodePki>(params["pki"].clone())
                            .ok()
                            .map(|p| p.digest()),
                    }
                })
            }
            _ => json!({}),
        })
    });
    let app = crate::app::testing_on(&path, &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let state = state(&app).await;
        let initial = orbit_proto::RoleSettings {
            caddy_http_port: Some(8480),
            ..Default::default()
        };
        let now = Utc::now();
        db::insert_node_with_settings(
            "beast-clear",
            "10.0.0.10",
            &["app-dev".into()],
            &initial,
            None,
            now,
        )
        .await
        .unwrap();
        db::set_role("beast-clear", "app-dev", "active", now)
            .await
            .unwrap();
        db::record_seal_key("beast-clear", &agent.seal_key("beast-clear"))
            .await
            .unwrap();
        crate::presence::test_seen("beast-clear", "0.1.0", now)
            .await
            .unwrap();

        // Clear the only override with null.
        let (status, res) = patch(
            &state,
            "beast-clear",
            json!({"settings": {"caddy_http_port": null}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{res}");
        assert_eq!(
            res["data"]["settings"],
            json!({"remote_control_terminal": false})
        );

        // Even if the node's last state report still claims the old 8480 digest and in-sync role,
        // drift detection and converge planning must see a mismatch against the empty digest.
        let old_state = orbit_proto::state::NodeState {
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
            node: "beast-clear".into(),
            observed_at: Utc::now(),
            tool_names: Default::default(),
            tool_updates: Default::default(),
            tool_updates_checked_at: None,
            packages: Default::default(),
            roles: std::collections::BTreeMap::from([(
                "app-dev".into(),
                orbit_proto::state::RoleState {
                    planned: "p1".into(),
                    applied: Some("p1".into()),
                    drift: vec![],
                },
            )]),
            tools: std::collections::BTreeMap::new(),
            settings: "s1".into(),
            reserved: std::collections::BTreeMap::new(),
            role_settings: Some(initial.digest()),
            pki: None,
            runtimes: None,
            development_mail: None,
            conn_server: None,
            conn_server_observation: None,
            bridge_address: None,
            apt_repositories: Default::default(),
            firewall: None,
        };
        state.node_states.record(old_state.clone(), Utc::now());

        let loaded = db::get_node("beast-clear").await.unwrap().unwrap();
        let desired = crate::converge::desired(
            &loaded,
            &[],
            None,
            Some(&orbit_proto::provider_cli::ApprovedSet::core()),
        );
        let observed = state.node_states.newest(&loaded.name).unwrap().0;
        let items = crate::converge::items(&desired, Some(&observed), None);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].observed.as_deref(), Some("changed"));
        assert!(!items[0].matches);
        let plan = crate::converge::plan(&desired, Some(&old_state), None, false);
        assert_eq!(plan.roles, vec!["app-dev"]);

        // Running node:converge must send `"settings": {}` explicitly to the agent.
        let (status, body) = call(
            &state,
            axum::http::Method::POST,
            "/api/v1/nodes/beast-clear/converge",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let done = finished(&state, body["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        let converge_run = agent
            .runs()
            .into_iter()
            .find(|r| r.kind == action::NODE_CONVERGE)
            .expect("node.converge order must be sent");
        assert_eq!(converge_run.params["settings"], json!({}));

        // After the agent reports the empty digest, a second converge sees the node unchanged.
        let (status, body) = call(
            &state,
            axum::http::Method::POST,
            "/api/v1/nodes/beast-clear/converge",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let done = finished(&state, body["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert_eq!(
            done["result"]["nodes"]["beast-clear"]["status"],
            "unchanged"
        );

        // Adding another role on a node with empty settings also sends `"settings": {}`.
        let (status, body) = call(
            &state,
            axum::http::Method::POST,
            "/api/v1/nodes/beast-clear/roles",
            Some(json!({"role": "database"})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let done = finished(&state, body["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        let role_add_run = agent
            .runs()
            .into_iter()
            .find(|r| r.kind == action::ROLE_ADD)
            .expect("role.add order must be sent");
        assert_eq!(role_add_run.params["settings"], json!({}));

        // Scenario (b): clearing one of several overrides detects drift and sends only the
        // remaining overrides.
        let (status, _) = patch(
            &state,
            "beast-clear",
            json!({"settings": {"caddy_http_port": 8480, "zfs_arc_max": 1_073_741_824_u64}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let both = orbit_proto::RoleSettings {
            caddy_http_port: Some(8480),
            zfs_arc_max: Some(1_073_741_824),
            ..Default::default()
        };
        let (status, res) = patch(
            &state,
            "beast-clear",
            json!({"settings": {"zfs_arc_max": null}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{res}");
        assert_eq!(
            res["data"]["settings"],
            json!({"caddy_http_port": 8480, "remote_control_terminal": false})
        );

        let prev_both_state = orbit_proto::state::NodeState {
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
            node: "beast-clear".into(),
            observed_at: Utc::now(),
            tool_names: Default::default(),
            tool_updates: Default::default(),
            tool_updates_checked_at: None,
            packages: Default::default(),
            roles: std::collections::BTreeMap::from([
                (
                    "app-dev".into(),
                    orbit_proto::state::RoleState {
                        planned: "p2".into(),
                        applied: Some("p2".into()),
                        drift: vec![],
                    },
                ),
                (
                    "database".into(),
                    orbit_proto::state::RoleState {
                        planned: "p2".into(),
                        applied: Some("p2".into()),
                        drift: vec![],
                    },
                ),
            ]),
            tools: std::collections::BTreeMap::new(),
            settings: "s2".into(),
            reserved: std::collections::BTreeMap::new(),
            role_settings: Some(both.digest()),
            pki: None,
            runtimes: None,
            development_mail: None,
            conn_server: None,
            conn_server_observation: None,
            bridge_address: None,
            apt_repositories: Default::default(),
            firewall: None,
        };
        state
            .node_states
            .record(prev_both_state.clone(), Utc::now());

        let (status, body) = call(
            &state,
            axum::http::Method::POST,
            "/api/v1/nodes/beast-clear/converge",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let done = finished(&state, body["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        let last_converge = agent
            .runs()
            .into_iter()
            .rfind(|r| r.kind == action::NODE_CONVERGE)
            .expect("second node.converge order must be sent");
        assert_eq!(
            last_converge.params["settings"],
            json!({"caddy_http_port": 8480})
        );
    }));
    let _ = std::fs::remove_dir_all(&dir);
}

fn relocation_app<const FAIL_LISTENER: bool, const FAIL_WITHDRAWAL: bool>() -> Application {
    crate::app::testing_with(|state| {
        let agent = crate::bus::fake::Agent::new(|kind, params| match kind {
            orbit_proto::action::WEBSOCKET_LISTENER if FAIL_LISTENER => {
                Err("the registry did not reach Reverb".into())
            }
            orbit_proto::action::ROUTE_CADDY_CHANGE
                if FAIL_WITHDRAWAL && params["sites"] == json!([]) =>
            {
                Err("Caddy refused the withdrawal".into())
            }
            orbit_proto::action::ROUTE_INGRESS_WATCH
                if params["names"] == json!(["unmoved.example.test"]) =>
            {
                Err(orbit_proto::ActionError::coded(
                    "ingress.dns_unchanged",
                    "DNS still names the source",
                ))
            }
            orbit_proto::action::ROUTE_INGRESS_WATCH
                if params["names"] == json!(["cancelled.example.test"]) =>
            {
                Err(orbit_proto::rpc::cancelled())
            }
            <orbit_proto::rpc::CancelOrder as orbit_proto::rpc::Call>::KIND => {
                Ok(json!(orbit_proto::rpc::CancelOrderReply::Signaled))
            }
            _ => Ok(json!({})),
        });
        state.bus = std::sync::Arc::new(
            crate::bus::Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent),
        );
    })
}

async fn relocation_node(agent: &crate::bus::fake::Agent, name: &str, host: &str, role: &str) {
    let now = Utc::now();
    db::insert_node(name, host, &[], now).await.unwrap();
    db::record_seal_key(name, &agent.seal_key(name))
        .await
        .unwrap();
    crate::presence::test_heartbeat(name, now).await.unwrap();
    if !role.is_empty() {
        db::set_role(name, role, "active", now).await.unwrap();
    }
}

#[laravel::test(app = relocation_app::<false, false>)]
async fn websocket_relocate_waits_for_registry_and_rebinds_before_source_removal(app: Application) {
    use orbit_proto::action;

    let state = state(&app).await;
    let agent = state.bus.agent().unwrap();
    relocation_node(agent, "source", "10.0.0.10", "websocket").await;
    relocation_node(agent, "target", "10.0.0.11", "").await;
    relocation_node(agent, "apps", "10.0.0.12", "app-dev").await;
    let instance = crate::api::tests::instance_on(
        "apps",
        "shop",
        "laravel-app",
        db::instances::status::ACTIVE,
    )
    .await;
    let wdb = db::websockets::version().await.unwrap();
    db::websockets::record_node(&db::websockets::NodeRecord {
        node: "source".into(),
        epoch: wdb.epoch,
        revision: wdb.revision,
        address: "10.0.0.10".into(),
        bridge_address: None,
        applied_at: Utc::now(),
    })
    .await
    .unwrap();
    db::websockets::create("chat", "chat", "key", "secret", Utc::now())
        .await
        .unwrap()
        .unwrap();
    let chat = db::websockets::get("chat").await.unwrap().unwrap();
    db::websockets::set_target(instance, chat.id, Utc::now())
        .await
        .unwrap();

    agent.hold_kind(action::WEBSOCKET_LISTENER);
    let (status, reply) = relocate(&state, "target", "websocket", json!({"force": true})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    agent.wait_for_held_receipt().await;
    assert_eq!(
        db::get_role("source", "websocket")
            .await
            .unwrap()
            .unwrap()
            .status,
        "active"
    );
    assert_eq!(
        db::get_role("target", "websocket")
            .await
            .unwrap()
            .unwrap()
            .status,
        "pending"
    );
    let runs = agent.runs();
    assert_eq!(runs.len(), 2);
    assert_eq!(runs[1].params["wait_for_registry"], true);
    assert_eq!(runs[1].params["listener"]["address"], "10.0.0.11");

    state.bus.release_held();
    let done = finished(&state, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    let runs = agent.runs();
    assert_eq!(runs[2].kind, action::INSTANCE_CONNECTION_ENVIRONMENT);
    assert_eq!(runs[2].params["access"]["hosts"][0]["address"], "10.0.0.11");
    assert_eq!(runs[3].kind, action::ROLE_REMOVE);
    assert_eq!(runs[3].node, "source");
    assert!(
        db::websockets::node_record("source")
            .await
            .unwrap()
            .is_none()
    );
    assert!(db::get_role("source", "websocket").await.unwrap().is_none());
}

/// The listeners that the attached Instances have on record, the web side first.
async fn bound() -> String {
    let bound = "SELECT group_concat(name, ' ') FROM (
                     SELECT n.name FROM websocket_app_targets t JOIN nodes n ON n.id = t.listener_node
                     UNION ALL SELECT n.name FROM websocket_app_targets t JOIN nodes n ON n.id = t.worker_listener_node)";
    let bound = db::sql(bound).unwrap().scalar::<Option<String>>().await;
    bound.unwrap().flatten().unwrap_or_default()
}

/// The only Reverb moves. Its new listener is not active yet when the Instances rebind to it. Both sides of a split Instance take
/// it, and the Hub records that.
#[laravel::test(app = relocation_app::<false, false>)]
async fn websocket_relocate_moves_both_sides_and_records_it(app: Application) {
    use orbit_proto::action;

    let state = state(&app).await;
    let agent = state.bus.agent().unwrap();
    for (name, address, role) in [
        ("source", "10.44.0.10", "websocket"),
        ("target", "10.44.0.11", ""),
        ("apps", "10.44.0.12", "app-prod"),
        ("worker", "10.44.0.13", "app-prod"),
    ] {
        relocation_node(agent, name, address, role).await;
        db::access::set_address(name, Some(address)).await.unwrap();
    }
    let active = db::instances::status::ACTIVE;
    let instance = crate::api::tests::instance_on("apps", "shop", "laravel-app", active).await;
    let now = Utc::now();
    db::instances::set_worker_node(instance, Some("worker"), now)
        .await
        .unwrap();
    let registry = db::websockets::version().await.unwrap();
    db::websockets::record_node(&db::websockets::NodeRecord {
        node: "source".into(),
        epoch: registry.epoch,
        revision: registry.revision,
        address: "10.44.0.10".into(),
        bridge_address: None,
        applied_at: now,
    })
    .await
    .unwrap();
    db::websockets::create("chat", "chat", "key", "secret", now)
        .await
        .unwrap()
        .unwrap();
    let chat = db::websockets::get("chat").await.unwrap().unwrap();
    db::websockets::set_target(instance, chat.id, now)
        .await
        .unwrap();
    let body = json!({"force": true});
    let (status, reply) = relocate(&state, "target", "websocket", body).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    let done = finished(&state, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    let mut rebound = agent.runs();
    rebound.retain(|run| run.kind == action::INSTANCE_CONNECTION_ENVIRONMENT);
    let given = |run: &crate::bus::fake::Run| {
        let address = run.params["access"]["hosts"][0]["address"].as_str();
        (run.node.clone(), address.unwrap_or_default().to_owned())
    };
    let expected = ["apps", "worker"].map(|node| (node.to_owned(), "10.44.0.11".to_owned()));
    assert_eq!(rebound.iter().map(given).collect::<Vec<_>>(), expected);
    assert_eq!(bound().await, "target target");
}

/// `name` at `address` on WireGuard, which is its host too, with strict access.
async fn strict_node(state: &TestState, name: &str, address: &str) {
    use orbit_hub_core::firewall::fake;

    db::access::set_address(name, Some(address)).await.unwrap();
    let agent = state.bus.agent().unwrap();
    agent.keep_firewall(name, fake::Node::default());
    fake::announce_strict(state, name).await;
}

/// What the node of a side answers when Instance `.0` gets the listener at the address `.2` there. None carries it out.
type Answers = fn(i64, &str, &str) -> Option<Result<Value, orbit_proto::ActionError>>;

/// The answers in the test `N`.
static ANSWERS: [std::sync::Mutex<Answers>; 6] =
    [const { std::sync::Mutex::new(|_, _, _| None) }; 6];

fn answers<const N: usize>(answers: Answers) {
    *ANSWERS[N].lock().unwrap() = answers;
}

fn no_answer() -> Option<Result<Value, orbit_proto::ActionError>> {
    Some(Err("no answer in time".to_owned().into()))
}

fn moving_app<const N: usize>() -> Application {
    crate::app::testing_with(|state| {
        let agent = crate::bus::fake::Agent::new(|kind, params| {
            let rebinds = kind == orbit_proto::action::INSTANCE_CONNECTION_ENVIRONMENT;
            let answers = *ANSWERS[N].lock().unwrap();
            let instance = params["instance_id"].as_i64().unwrap_or_default();
            let side = params["role"].as_str().unwrap_or("web");
            let address = params["access"]["hosts"][0]["address"].as_str();
            if kind == orbit_proto::action::INSTANCE_DEPLOY {
                return Ok(json!({
                    "deployed": true, "commit": params["commit"], "seed": {"snapshot": "seed-1"},
                    "steps": [], "units": [], "started": [],
                }));
            }
            rebinds
                .then(|| answers(instance, side, address.unwrap_or_default()))
                .flatten()
                .unwrap_or_else(|| Ok(json!({})))
        });
        state.bus = std::sync::Arc::new(
            crate::bus::Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent),
        );
    })
}

const SOURCE: &str = "10.44.0.10";
const TARGET: &str = "10.44.0.11";
const APPS: &str = "10.44.0.12";
const WORKER: &str = "10.44.0.13";

/// Reverb on the strict `source`, a strict `target`, and three Instances that have it: `blog` on `apps`, and `shop` and `news`,
/// each with its web side there and its workers on `worker`. Nothing on `other` uses it.
async fn reverb_fleet(state: &TestState) -> [i64; 3] {
    use db::websockets::{Binding, NodeRecord, Side};

    let agent = state.bus.agent().unwrap();
    for (name, address, role) in [
        ("source", SOURCE, "websocket"),
        ("target", TARGET, ""),
        ("apps", APPS, "app-prod"),
        ("worker", WORKER, "app-prod"),
        ("other", "10.44.0.14", "app-prod"),
    ] {
        relocation_node(agent, name, address, role).await;
        db::access::set_address(name, Some(address)).await.unwrap();
    }
    for (name, address) in [("source", SOURCE), ("target", TARGET)] {
        strict_node(state, name, address).await;
    }
    let now = Utc::now();
    let registry = db::websockets::version().await.unwrap();
    let listener = NodeRecord {
        node: "source".into(),
        epoch: registry.epoch,
        revision: registry.revision,
        address: SOURCE.into(),
        bridge_address: None,
        applied_at: now,
    };
    db::websockets::record_node(&listener).await.unwrap();
    db::websockets::create("chat", "chat", "key", "synthetic", now)
        .await
        .unwrap()
        .unwrap();
    let chat = db::websockets::get("chat").await.unwrap().unwrap();
    let mut ids = [0; 3];
    for (id, name) in ids.iter_mut().zip(["blog", "shop", "news"]) {
        let active = db::instances::status::ACTIVE;
        *id = crate::api::tests::instance_on("apps", name, "laravel-app", active).await;
        db::websockets::set_target(*id, chat.id, now).await.unwrap();
        let to_source = Binding::To("source".into());
        db::websockets::bind(*id, Side::Web, &to_source)
            .await
            .unwrap();
        if name != "blog" {
            db::instances::set_worker_node(*id, Some("worker"), now)
                .await
                .unwrap();
            db::websockets::bind(*id, Side::Worker, &to_source)
                .await
                .unwrap();
        }
    }
    orbit_hub_core::firewall::exposures::refresh(state).await;
    assert_eq!(listeners(state), sides(&[APPS, WORKER], &[]));
    ids
}

/// Who gets in to Reverb by `snapshot`.
fn let_in(snapshot: &orbit_proto::firewall::Snapshot) -> Vec<String> {
    let mut exposures = snapshot.exposures.iter();
    let Some(reverb) = exposures.find(|e| e.name == "reverb-8443-tcp-wireguard") else {
        return Vec::new();
    };
    assert_eq!(reverb.path, orbit_proto::firewall::exposure::Path::Host);
    let orbit_proto::firewall::exposure::Source::Set(set) = &reverb.source else {
        panic!("Reverb is open to everyone: {reverb:?}");
    };
    let set = snapshot.source_sets[set].iter();
    set.map(ToString::to_string).collect()
}

/// Who gets in to Reverb on `source` and on `target`, by the snapshots that they hold.
fn listeners(state: &TestState) -> [Vec<String>; 2] {
    let agent = state.bus.agent().unwrap();
    ["source", "target"].map(|node| {
        let held = agent.firewall(node, |f| f.held.clone());
        held.as_ref().map(let_in).unwrap_or_default()
    })
}

fn sides(source: &[&str], target: &[&str]) -> [Vec<String>; 2] {
    [source, target].map(|list| list.iter().map(ToString::to_string).collect())
}

/// Who gets in to Reverb on `node` by the last snapshot that it got among `runs`.
fn sent_last(runs: &[crate::bus::fake::Run], node: &str) -> Vec<String> {
    use serde::Deserialize as _;

    let is_ours = |run: &&crate::bus::fake::Run| {
        run.node == node && run.kind == orbit_proto::action::FIREWALL_APPLY
    };
    let last = runs.iter().rfind(is_ours).unwrap();
    let_in(&orbit_proto::firewall::Snapshot::deserialize(&last.params["snapshot"]).unwrap())
}

/// The index of each rebind among all orders, with its Instance, its node and the listener it leads to.
fn rebinds(state: &TestState) -> Vec<(usize, i64, String, String)> {
    let runs = state.bus.agent().unwrap().runs().into_iter().enumerate();
    let ours = runs.filter(|(_, r)| r.kind == orbit_proto::action::INSTANCE_CONNECTION_ENVIRONMENT);
    ours.map(|(at, run)| {
        let to = run.params["access"]["hosts"][0]["address"].as_str();
        let instance = run.params["instance_id"].as_i64().unwrap();
        (at, instance, run.node, to.unwrap_or_default().to_owned())
    })
    .collect()
}

/// Moves Reverb from `source` to `target`, and brings every node to what the Hub knows then.
async fn move_reverb(state: &TestState) -> Value {
    let body = json!({"force": true});
    let (status, reply) = relocate(state, "target", "websocket", body).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    let done = finished(state, reply["data"]["id"].as_str().unwrap()).await;
    orbit_hub_core::firewall::exposures::refresh(state).await;
    done
}

/// The sides that are named as unresolved on each node that names any. `node:firewall-access:show` says the same of every node,
/// though nobody can read the flows there.
async fn named(state: &TestState) -> Vec<(String, Vec<(i64, String)>)> {
    let records = orbit_hub_core::firewall::exposures::Records::load(state, None).await;
    let records = records.unwrap();
    let mut named = Vec::new();
    for name in ["apps", "other", "source", "target", "worker"] {
        let unresolved = records.derive(records.node(name).unwrap()).unresolved;
        let uri = format!("/api/v1/nodes/{name}/firewall-access");
        let (status, shown) = call(state, Method::GET, &uri, None).await;
        assert_eq!(status, StatusCode::OK, "{shown}");
        assert_eq!(shown["data"]["closed_flows"]["status"], "unknown");
        let sides = unresolved.iter().map(|u| {
            json!({"instance_id": u.instance_id, "side": u.side, "node": u.consumer, "running": u.running})
        });
        let sides: Value = sides.collect();
        assert_eq!(shown["data"]["unresolved_listeners"], sides, "{name}");
        let sides = unresolved.into_iter().map(|u| (u.instance_id, u.side));
        let sides: Vec<_> = sides.collect();
        if !sides.is_empty() {
            named.push((name.to_owned(), sides));
        }
    }
    named
}

/// A deny in front of Reverb's port on `node`: that takes the revision, and the workers could not connect.
async fn deny_workers(node: &str) -> i64 {
    let rule = db::firewall::NewRule {
        node,
        action: "deny",
        port: "8443",
        protocol: "tcp",
        source: WORKER,
        label: None,
    };
    let deny = db::firewall::insert(&rule, Utc::now()).await.unwrap();
    db::sql("UPDATE firewall_rules SET status = 'active', held = 1 WHERE id = ?1")
        .unwrap()
        .bind(deny)
        .statement()
        .await
        .unwrap();
    deny
}

/// The new listener is not active yet when the Instances rebind to it. It lets both sides of every Instance in before the first of
/// them moves. A deny for one side stops all of them.
#[laravel::test(app = moving_app::<0>)]
async fn websocket_relocate_opens_the_listener_of_a_strict_target_for_both_sides(app: Application) {
    use orbit_proto::action;

    let state = state(&app).await;
    let [blog, shop, news] = reverb_fleet(&state).await;
    let agent = state.bus.agent().unwrap();
    let deny = deny_workers("target").await;
    let done = move_reverb(&state).await;
    assert_eq!(done["error_code"], "firewall.path_not_open", "{done}");
    assert_eq!(rebinds(&state), []);
    assert_eq!(bound().await, ["source"; 5].join(" "));
    assert_eq!(db::held_paths::list().await.unwrap(), []);
    assert_eq!(named(&state).await, []);
    assert_eq!(listeners(&state), sides(&[APPS, WORKER], &[]));
    db::firewall::delete(deny).await.unwrap();

    let before = agent.runs().len();
    let done = move_reverb(&state).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    let rebound = rebinds(&state);
    let went = rebound
        .iter()
        .map(|(_, id, node, to)| (*id, node.as_str(), to.as_str()));
    let expected = [
        (blog, "apps", TARGET),
        (shop, "apps", TARGET),
        (shop, "worker", TARGET),
        (news, "apps", TARGET),
        (news, "worker", TARGET),
    ];
    assert_eq!(went.collect::<Vec<_>>(), expected);
    let runs = agent.runs();
    // Both listeners as they were when the first rebind went out.
    assert_eq!(sent_last(&runs[..rebound[0].0], "target"), [APPS, WORKER]);
    assert_eq!(sent_last(&runs[..rebound[0].0], "source"), [APPS, WORKER]);
    // The former one stays open until its role goes.
    let is_source = |run: &&crate::bus::fake::Run| run.node == "source";
    let removed = runs
        .iter()
        .rposition(|run| is_source(&run) && run.kind == action::ROLE_REMOVE);
    let removed = removed.unwrap();
    let mut meanwhile = runs[before..removed].iter().filter(is_source);
    assert!(removed > rebound[4].0);
    assert!(meanwhile.all(|run| {
        run.kind != action::FIREWALL_APPLY
            || sent_last(std::slice::from_ref(run), "source") == [APPS, WORKER]
    }));
    assert_eq!(bound().await, ["target"; 5].join(" "));
    assert_eq!(db::held_paths::list().await.unwrap(), []);
    assert_eq!(listeners(&state), sides(&[], &[APPS, WORKER]));
}

/// The last worker does not confirm the new listener, so every Instance goes back. Both sides still find the former one open then.
#[laravel::test(app = moving_app::<1>)]
async fn a_rollback_returns_each_side_to_its_former_listener(app: Application) {
    let state = state(&app).await;
    let [blog, shop, news] = reverb_fleet(&state).await;
    answers::<1>(|id, side, to| (id == 3 && (side, to) == ("worker", TARGET)).then(no_answer)?);
    assert_eq!(news, 3);
    let done = move_reverb(&state).await;
    assert_eq!(done["status"], "failed", "{done}");
    let rebound = rebinds(&state);
    let back = rebound.iter().filter(|(.., to)| to == SOURCE);
    let back: Vec<_> = back
        .map(|(at, id, node, _)| (*at, *id, node.as_str()))
        .collect();
    let went = back.iter().map(|(_, id, node)| (*id, *node));
    let expected = [
        (blog, "apps"),
        (shop, "apps"),
        (shop, "worker"),
        (news, "apps"),
        (news, "worker"),
    ];
    assert_eq!(went.collect::<Vec<_>>(), expected);
    let runs = state.bus.agent().unwrap().runs();
    for (at, ..) in back {
        assert_eq!(sent_last(&runs[..at], "source"), [APPS, WORKER]);
        assert_eq!(sent_last(&runs[..at], "target"), [APPS, WORKER]);
    }
    // The way back is certain, so nothing is left of the move.
    assert_eq!(bound().await, ["source"; 5].join(" "));
    assert_eq!(db::held_paths::list().await.unwrap(), []);
    assert_eq!(named(&state).await, []);
    assert_eq!(listeners(&state), sides(&[APPS, WORKER], &[]));
    let role = db::get_role("target", "websocket").await.unwrap();
    assert!(role.is_none());
}

/// The former listener refuses the workers by the time the move fails. An Instance with one gets no order back, so it stays on the
/// target for certain, which goes on letting it in with a role that never was active. The others go back.
#[laravel::test(app = moving_app::<3>)]
async fn an_instance_that_cannot_go_back_keeps_the_new_listener(app: Application) {
    let state = state(&app).await;
    let [blog, _, news] = reverb_fleet(&state).await;
    let agent = state.bus.agent().unwrap();
    answers::<3>(|id, side, to| (id == 3 && (side, to) == ("worker", TARGET)).then(no_answer)?);
    assert_eq!(news, 3);
    agent.hold_nth_kind(orbit_proto::action::INSTANCE_CONNECTION_ENVIRONMENT, 5);
    let body = json!({"force": true});
    let (status, reply) = relocate(&state, "target", "websocket", body).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    agent.wait_for_held_receipt().await;
    deny_workers("source").await;
    state.bus.release_held();
    let done = finished(&state, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "failed", "{done}");
    orbit_hub_core::firewall::exposures::refresh(&state).await;
    let rebound = rebinds(&state).into_iter();
    let back = rebound.filter(|(.., to)| to == SOURCE);
    let back: Vec<_> = back.map(|(_, id, node, _)| (id, node)).collect();
    assert_eq!(back, [(blog, "apps".to_owned())]);
    assert_eq!(bound().await, "source target target target source");
    // `blog`, and the workers of `news` that may still be there.
    let expected = sides(&[APPS, WORKER], &[APPS, WORKER]);
    assert_eq!(listeners(&state), expected);
    let news = vec![(news, "worker".to_owned())];
    let expected = ["source", "target"].map(|node| (node.to_owned(), news.clone()));
    assert_eq!(named(&state).await, expected);
}

/// Neither the move nor the way back of the workers gets an answer. They keep their paths to both listeners, on the target too, whose
/// role never was active, until a change of the attachment settles each of them. The web sides went back for certain.
#[laravel::test(app = moving_app::<2>)]
async fn an_unanswered_worker_keeps_both_listeners_until_it_is_settled(app: Application) {
    use orbit_hub_core::firewall::exposures::refresh;

    let state = state(&app).await;
    let [blog, shop, news] = reverb_fleet(&state).await;
    // The workers of `shop` took the new listener for certain, and those of `news` maybe. Neither confirms the way back.
    answers::<2>(|id, side, to| (side == "worker" && (id == 3 || to == SOURCE)).then(no_answer)?);
    assert_eq!(news, 3);
    let done = move_reverb(&state).await;
    assert_eq!(done["status"], "failed", "{done}");
    let role = async |node: &str| {
        let role = db::get_role(node, "websocket").await.unwrap();
        role.unwrap().status
    };
    assert_eq!(
        (role("source").await, role("target").await),
        ("active".to_owned(), "failed".to_owned())
    );
    assert_eq!(bound().await, "source source source target source");
    let both = sides(&[APPS, WORKER], &[WORKER]);
    let doubts = |ids: &[i64]| {
        let sides: Vec<_> = ids.iter().map(|id| (*id, "worker".to_owned())).collect();
        ["source", "target"].map(|node| (node.to_owned(), sides.clone()))
    };
    let kept = db::held_paths::list().await.unwrap();
    let owners: Vec<_> = kept.iter().map(|held| held.unfinished).collect();
    assert_eq!(owners.iter().filter(|o| **o == Some(shop)).count(), 2);
    assert_eq!(owners.iter().filter(|o| **o == Some(news)).count(), 2);
    assert_eq!(owners.len(), 4);
    for _start in 0..2 {
        assert_eq!(listeners(&state), both);
        assert_eq!(named(&state).await, doubts(&[shop, news]));
        orbit_hub_core::operations::resume(&state, |_, _| None)
            .await
            .unwrap();
        refresh(&state).await;
        assert_eq!(db::held_paths::list().await.unwrap(), kept);
    }

    let change = async |method: Method, id: i64| {
        let uri = format!("/api/v1/instances/{id}/websocket-apps/chat");
        let (status, reply) = call(&state, method, &uri, None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
        let done = finished(&state, reply["data"]["id"].as_str().unwrap()).await;
        refresh(&state).await;
        done["status"].as_str().unwrap().to_owned()
    };
    // Another Instance changes, and no container of `shop` takes its change.
    answers::<2>(|id, _, _| {
        let deferred = json!({"environment": {"status": "deferred"}});
        (id == 2).then_some(Ok(deferred))
    });
    assert_eq!(shop, 2);
    assert_eq!(change(Method::PUT, blog).await, "succeeded");
    assert_eq!(change(Method::PUT, shop).await, "succeeded");
    assert_eq!(db::held_paths::list().await.unwrap(), kept);
    assert_eq!(listeners(&state), both);
    assert_eq!(named(&state).await, doubts(&[shop, news]));

    // One is settled. The other one on that node may still use both.
    assert_eq!(change(Method::PUT, news).await, "succeeded");
    assert_eq!(listeners(&state), both);
    assert_eq!(named(&state).await, doubts(&[shop]));
    // A detach settles it too, and with it goes the path that nobody uses.
    answers::<2>(|_, _, _| None);
    assert_eq!(change(Method::DELETE, shop).await, "succeeded");
    assert_eq!(db::held_paths::list().await.unwrap(), []);
    assert_eq!(named(&state).await, []);
    assert_eq!(listeners(&state), sides(&[APPS, WORKER], &[]));
    assert_eq!(change(Method::DELETE, news).await, "succeeded");
    assert_eq!(listeners(&state), sides(&[APPS], &[]));
}

/// After an upgrade no record tells the listener of `blog`. Each node that may have it says so until a deploy gives it one for sure.
#[laravel::test(app = moving_app::<5>)]
async fn a_deploy_settles_the_side_that_the_preview_names(app: Application) {
    use db::websockets::{Binding, Side, bind};

    let state = state(&app).await;
    let [blog, ..] = reverb_fleet(&state).await;
    bind(blog, Side::Web, &Binding::Unresolved).await.unwrap();
    let blog_on = |node: &str| (node.to_owned(), vec![(blog, "web".to_owned())]);
    assert_eq!(named(&state).await, [blog_on("source")]);
    let uri = format!("/api/v1/instances/{blog}/deploy");
    let body = json!({"commit": "a".repeat(40)});
    let (status, reply) = call(&state, Method::POST, &uri, Some(body)).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    let done = finished(&state, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(named(&state).await, []);
}

/// Before the first release of a production Instance its worker can go to another node. The former one lost the answer about its
/// listener. That doubt and its paths are its own, so they go with it, and the next worker takes over none of them.
#[laravel::test(app = moving_app::<4>)]
async fn a_worker_that_is_taken_off_leaves_no_listener_in_doubt(app: Application) {
    use orbit_hub_core::firewall::exposures::refresh;

    let state = state(&app).await;
    let [_, shop, news] = Box::pin(reverb_fleet(&state)).await;
    let now = Utc::now();
    db::instances::set_production(shop, shop, "main", &"a".repeat(40), now)
        .await
        .unwrap();
    // Nobody answers for the workers of `shop`. Those of `news` keep the source for certain.
    answers::<4>(|id, side, _| (id == 2 && side == "worker").then(no_answer)?);
    assert_eq!((shop, news), (2, 3));
    let request = async |method: Method, uri: String, body: Option<Value>| {
        let (status, reply) = Box::pin(call(&state, method, &uri, body)).await;
        Box::pin(refresh(&state)).await;
        (status, reply)
    };
    let place = async |worker: Value| {
        let body = json!({"worker_node": worker});
        let uri = format!("/api/v1/instances/{shop}");
        let (status, reply) = request(Method::PATCH, uri, Some(body)).await;
        assert_eq!(status, StatusCode::OK, "{reply}");
    };
    let mine = vec![(shop, "worker".to_owned())];
    let doubt = ["source", "target"].map(|node| (node.to_owned(), mine.clone()));
    let both = sides(&[APPS, WORKER], &[WORKER]);
    let settled = sides(&[APPS, WORKER], &[]);
    for next in [json!("other"), Value::Null] {
        // The answer that the first move waits for is about the worker that got the order, so no other one takes its place then.
        let agent = state.bus.agent().unwrap();
        if next != Value::Null {
            agent.hold_nth_kind(orbit_proto::action::INSTANCE_CONNECTION_ENVIRONMENT, 3);
        }
        let moves = Box::pin(move_reverb(&state));
        let meanwhile = async {
            if next != Value::Null {
                agent.wait_for_held_receipt().await;
                let uri = format!("/api/v1/instances/{shop}");
                let body = json!({"worker_node": next});
                let (status, reply) = Box::pin(call(&state, Method::PATCH, &uri, Some(body))).await;
                assert_eq!(status, StatusCode::CONFLICT, "{reply}");
                assert_eq!(reply["error"]["code"], "operation.target_busy", "{reply}");
                state.bus.release_held();
            }
        };
        let (done, ()) = futures::join!(moves, Box::pin(meanwhile));
        assert_eq!(done["status"], "failed", "{done}");
        assert_eq!(listeners(&state), both);
        assert_eq!(named(&state).await, doubt);
        // The same one again changes nothing about it.
        place(json!("worker")).await;
        assert_eq!(listeners(&state), both);
        assert_eq!(named(&state).await, doubt);

        // `news` still has its workers there, and both keep their web sides.
        place(next.clone()).await;
        assert_eq!(listeners(&state), settled, "{next}");
        assert_eq!(named(&state).await, [], "{next}");
        assert_eq!(db::held_paths::list().await.unwrap(), []);
        assert_eq!(bound().await, "source source source source", "{next}");
        if next != Value::Null {
            // Back to where another move can fail.
            db::delete_role("target", "websocket").await.unwrap();
            place(json!("worker")).await;
            db::websockets::bind(
                shop,
                db::websockets::Side::Worker,
                &db::websockets::Binding::To("source".into()),
            )
            .await
            .unwrap();
        }
    }
    let detach = async |id: i64| {
        let uri = format!("/api/v1/instances/{id}/websocket-apps/chat");
        let (status, reply) = request(Method::DELETE, uri, None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
        let done = finished(&state, reply["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
    };
    detach(shop).await;
    for _start in 0..2 {
        orbit_hub_core::operations::resume(&state, |_, _| None)
            .await
            .unwrap();
        refresh(&state).await;
        assert_eq!(listeners(&state), settled);
        assert_eq!(named(&state).await, []);
    }
    // The last one with workers there. Nobody else kept a path for that node.
    detach(news).await;
    refresh(&state).await;
    assert_eq!(listeners(&state), sides(&[APPS], &[]));
}

/// A relocation whose source does not answer the removal of its role.
fn relocation_app_with_failed_retirement() -> Application {
    crate::app::testing_with(|state| {
        let agent = crate::bus::fake::Agent::new(|kind, _| match kind {
            orbit_proto::action::ROLE_REMOVE => Err("no answer in time".into()),
            _ => Ok(json!({})),
        });
        state.bus = std::sync::Arc::new(
            crate::bus::Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent),
        );
    })
}

/// The source, first by name, keeps the role `failed`, and nobody used it. An Instance that attaches later is let in on the
/// new listener alone, also after a restart.
#[laravel::test(app = relocation_app_with_failed_retirement)]
async fn a_listener_that_failed_to_retire_admits_nobody_new(app: Application) {
    use orbit_hub_core::firewall::exposures::refresh;

    let state = state(&app).await;
    let agent = state.bus.agent().unwrap();
    for (name, address, role) in [
        ("a-old", "10.44.0.10", "websocket"),
        ("z-new", "10.44.0.11", ""),
        ("apps", "10.44.0.12", "app-prod"),
    ] {
        relocation_node(agent, name, address, role).await;
        db::access::set_address(name, Some(address)).await.unwrap();
    }
    for (name, address) in [("a-old", "10.44.0.10"), ("z-new", "10.44.0.11")] {
        strict_node(&state, name, address).await;
    }
    let now = Utc::now();
    let registry = db::websockets::version().await.unwrap();
    db::websockets::record_node(&db::websockets::NodeRecord {
        node: "a-old".into(),
        epoch: registry.epoch,
        revision: registry.revision,
        address: "10.44.0.10".into(),
        bridge_address: None,
        applied_at: now,
    })
    .await
    .unwrap();
    db::websockets::create("chat", "chat", "key", "secret", now)
        .await
        .unwrap()
        .unwrap();
    let body = json!({"force": true});
    let (status, reply) = relocate(&state, "z-new", "websocket", body).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    let done = finished(&state, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "failed", "{done}");
    let role = async |node: &str| {
        let role = db::get_role(node, "websocket").await.unwrap();
        role.unwrap().status
    };
    assert_eq!(
        (role("a-old").await, role("z-new").await),
        ("failed".to_owned(), "active".to_owned())
    );

    let active = db::instances::status::ACTIVE;
    let id = crate::api::tests::instance_on("apps", "shop", "laravel-app", active).await;
    let uri = format!("/api/v1/instances/{id}/websocket-apps/chat");
    let (status, reply) = call(&state, Method::PUT, &uri, None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    let done = finished(&state, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(bound().await, "z-new");
    let admits = |node: &str| {
        let held = agent.firewall(node, |f| f.held.clone()).unwrap();
        let set = held.source_sets.get("reverb-8443-tcp-wireguard");
        let set = set.into_iter().flatten();
        set.map(ToString::to_string).collect::<Vec<_>>()
    };
    for restarted in [false, true] {
        if restarted {
            orbit_hub_core::operations::resume(&state, |_, _| None)
                .await
                .unwrap();
        }
        refresh(&state).await;
        assert_eq!(admits("a-old"), Vec::<String>::new());
        assert_eq!(admits("z-new"), ["10.44.0.12"]);
    }
}

/// An operator's rule that its node takes with the next snapshot.
async fn held_rule(node: &str, action: &str, (port, protocol): (&str, &str), source: &str) -> i64 {
    let rule = db::firewall::NewRule {
        node,
        action,
        port,
        protocol,
        source,
        label: None,
    };
    let id = db::firewall::insert(&rule, Utc::now()).await.unwrap();
    db::sql("UPDATE firewall_rules SET status = 'active', held = 1 WHERE id = ?1")
        .unwrap()
        .bind(id)
        .statement()
        .await
        .unwrap();
    id
}

async fn move_ingress(state: &TestState) -> Value {
    let (status, reply) = relocate(state, "target", "ingress", json!({"force": true})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    finished(state, reply["data"]["id"].as_str().unwrap()).await
}

const SHOP: &str = "process-8080-tcp-wireguard-docker";

/// `source` with the role `ingress` and one public Route to a Process on the strict node `services`, and `target`.
async fn ingress_fleet(state: &TestState, domain: &str) -> i64 {
    let agent = state.bus.agent().unwrap();
    for (name, address, role) in [
        ("source", "10.44.0.10", "ingress"),
        ("target", "10.44.0.11", ""),
        ("services", "10.44.0.20", ""),
    ] {
        relocation_node(agent, name, address, role).await;
        db::access::set_address(name, Some(address)).await.unwrap();
    }
    strict_node(state, "services", "10.44.0.20").await;
    let spec = json!({"image": "example.test/a:1", "ports": ["10.44.0.20:8080:80"]});
    let process = db::processes::NewProcess {
        node: "services".into(),
        instance_id: None,
        project_process_id: None,
        name: "shop".into(),
        runtime: "docker".into(),
        spec: spec.as_object().unwrap().clone(),
        desired_state: "running".into(),
    };
    db::processes::insert_process(&process, Utc::now())
        .await
        .unwrap();
    let route = proxied_site("source", domain, "public", "http://10.44.0.20:8080").await;
    orbit_hub_core::firewall::exposures::refresh(state).await;
    assert_eq!(shop_admits(state), ["10.44.0.10"]);
    route
}

/// The addresses that `services` lets in to its Process.
fn shop_admits(state: &TestState) -> Vec<String> {
    let agent = state.bus.agent().unwrap();
    let held = agent.firewall("services", |f| f.held.clone()).unwrap();
    let shop = held.exposures.iter().find(|e| e.name == SHOP);
    let Some(orbit_proto::firewall::exposure::Source::Set(set)) = shop.map(|e| &e.source) else {
        return Vec::new();
    };
    held.source_sets[set]
        .iter()
        .map(ToString::to_string)
        .collect()
}

/// The new ingress node proxies to a Process on a strict node, which admitted only the former one. Both have their way until
/// the relocation ended.
#[laravel::test(app = relocation_app::<false, false>)]
async fn ingress_relocate_opens_strict_backends_for_the_new_proxy(app: Application) {
    use orbit_hub_core::firewall::exposures::refresh;
    use orbit_proto::action;

    let state = state(&app).await;
    let agent = state.bus.agent().unwrap();
    ingress_fleet(&state, "shop.example.test").await;
    let caddy = || {
        let runs = agent.runs().into_iter();
        runs.filter(|run| run.kind == action::ROUTE_CADDY_CHANGE)
            .count()
    };
    agent.firewall("services", |f| f.fails = Some("firewall.apply_failed"));
    let done = move_ingress(&state).await;
    assert_eq!(done["error_code"], "firewall.path_not_open", "{done}");
    assert_eq!(caddy(), 0);
    agent.firewall("services", |f| f.fails = None);
    refresh(&state).await;
    assert_eq!(shop_admits(&state), ["10.44.0.10"]);
    let target = db::get_role("target", "ingress").await.unwrap();
    assert!(target.is_none());

    // The first publication on the target, and the source at the end.
    let both = ["10.44.0.10", "10.44.0.11"];
    agent.hold_kind(action::ROUTE_CADDY_CHANGE);
    agent.hold_kind(action::ROLE_REMOVE);
    let (status, reply) = relocate(&state, "target", "ingress", json!({"force": true})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    for (kind, node, count) in [
        (action::ROUTE_CADDY_CHANGE, "target", 1),
        (action::ROUTE_CADDY_CHANGE, "target", 2),
        (action::ROUTE_CADDY_CHANGE, "source", 3),
        (action::ROLE_REMOVE, "source", 3),
    ] {
        agent.wait_for_held_receipt().await;
        let run = agent.runs().pop().unwrap();
        assert_eq!((&*run.kind, &*run.node, caddy()), (kind, node, count));
        assert_eq!(shop_admits(&state), both, "{kind} {node}");
        refresh(&state).await;
        assert_eq!(shop_admits(&state), both, "{kind} {node}");
        for (node, receipt) in agent.drain_pending() {
            assert!(state.bus.deliver_receipt(&node, receipt));
        }
    }
    let done = finished(&state, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    refresh(&state).await;
    assert_eq!(shop_admits(&state), ["10.44.0.11"]);
}

/// The target of an ingress relocation can be switched to strict access. A switch that was first is over before the target gets the role.
/// One that somebody asks for while the visitors come over waits until the relocation ended.
#[laravel::test(app = relocation_app::<false, false>)]
async fn ingress_relocate_and_the_switch_of_its_target_come_one_after_the_other(app: Application) {
    use orbit_hub_core::firewall::fake::{
        self, ask_for_strict, make_switchable, queue_strict, until_waiting,
    };
    use orbit_proto::{action, firewall::exposure::Access};

    let state = state(&app).await;
    let agent = state.bus.agent().unwrap();
    ingress_fleet(&state, "shop.example.test").await;
    strict_node(&state, "target", "10.44.0.11").await;
    db::set_nats_key("target", "synthetic-target")
        .await
        .unwrap();
    db::record_seal_key("target", &agent.seal_key("target"))
        .await
        .unwrap();
    make_switchable(&state, "target").await;
    let back = async || {
        let back = fake::switch(&state, "target", Access::Legacy).await;
        let back = back.unwrap().unwrap().id;
        let done = finished(&state, &back.to_string()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
    };
    back().await;
    let request = async || {
        let body = json!({"force": true});
        let (status, reply) = relocate(&state, "target", "ingress", body).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
        reply["data"]["id"].as_str().unwrap().to_owned()
    };
    let installed = || {
        let runs = agent.runs();
        runs.iter().any(|run| run.kind == action::ROLE_ADD)
    };

    let deny = held_rule("target", "deny", ("443", "tcp"), "any").await;
    let first = queue_strict(&state, "target").await;
    let refused = request().await;
    until_waiting(1).await;
    assert!(!installed(), "{:?}", agent.runs());
    assert_eq!(first.ends(&state).await.status, db::Status::Succeeded);
    let done = finished(&state, &refused).await;
    assert_eq!(done["error_code"], "firewall.path_not_open", "{done}");
    let source = db::get_role("source", "ingress").await.unwrap().unwrap();
    assert_eq!(source.status, "active");
    db::firewall::delete(deny).await.unwrap();
    back().await;

    agent.hold_kind(action::ROUTE_INGRESS_WATCH);
    let moves = request().await;
    agent.wait_for_held_receipt().await;
    let later = ask_for_strict(&state, "target").await;
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert!(!later.began(), "the visitors are on their way");
    state.bus.release_held();
    let done = finished(&state, &moves).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(later.ends(&state).await.status, db::Status::Succeeded);
}

/// The target serves the public Routes itself, so its web ports have to be open to everyone before it gets one.
#[laravel::test(app = relocation_app::<false, false>)]
async fn ingress_relocate_opens_the_web_ports_of_a_strict_target_first(app: Application) {
    use orbit_proto::action;

    let state = state(&app).await;
    let agent = state.bus.agent().unwrap();
    ingress_fleet(&state, "shop.example.test").await;
    strict_node(&state, "target", "10.44.0.11").await;
    orbit_hub_core::firewall::exposures::refresh(&state).await;
    let deny = held_rule("target", "deny", ("443", "udp"), "any").await;
    let done = move_ingress(&state).await;
    assert_eq!(done["error_code"], "firewall.path_not_open", "{done}");
    let error = done["error"].as_str().unwrap();
    assert!(error.contains("denies 443/udp"), "{error}");
    let runs = agent.runs();
    assert!(runs.iter().all(|r| r.kind != action::ROUTE_CADDY_CHANGE));
    db::firewall::delete(deny).await.unwrap();

    let done = move_ingress(&state).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    let runs = agent.runs();
    let published = runs
        .iter()
        .position(|r| r.kind == action::ROUTE_CADDY_CHANGE);
    // The order that installs the role can carry the snapshot too. Then the node holds it, and gets it no second time.
    let before = runs[..published.unwrap()].iter().rev();
    let mut carried = before.filter(|r| r.node == "target").filter_map(|r| {
        let mut members = ["snapshot", "firewall_snapshot"].into_iter();
        members.find_map(|member| r.params.get(member))
    });
    let exposures = &carried.next().unwrap()["exposures"];
    let exposures = exposures.as_array().unwrap().iter();
    let names: Vec<_> = exposures.filter_map(|e| e["name"].as_str()).collect();
    for name in ["web-80-tcp-wan", "web-443-tcp-wan", "web-443-udp-wan"] {
        assert!(names.contains(&name), "{names:?}");
    }
}

/// A role that moves before it has a Route still makes the target the way in, so its web ports have to be open.
#[laravel::test(app = relocation_app::<false, false>)]
async fn ingress_relocate_without_a_route_still_waits_for_the_web_ports(app: Application) {
    use orbit_hub_core::firewall::exposures::refresh;
    use orbit_proto::action;

    let state = state(&app).await;
    let agent = state.bus.agent().unwrap();
    for (name, address, role) in [
        ("source", "10.44.0.10", "ingress"),
        ("target", "10.44.0.11", ""),
    ] {
        relocation_node(agent, name, address, role).await;
        db::access::set_address(name, Some(address)).await.unwrap();
    }
    strict_node(&state, "target", "10.44.0.11").await;
    refresh(&state).await;
    let holds = async |node: &str| {
        let role = db::get_role(node, "ingress").await.unwrap();
        role.map(|role| role.status)
    };
    // The target refuses the firewall that `role.add` brings, before anything asks for its web ports.
    agent.firewall("target", |f| f.fails = Some("firewall.unconfirmed"));
    let done = move_ingress(&state).await;
    assert_eq!(done["error_code"], "firewall.path_not_open", "{done}");
    let error = done["error"].as_str().unwrap();
    assert!(
        error.contains("target") && error.contains("firewall.unconfirmed"),
        "{error}"
    );
    assert_eq!(holds("source").await.as_deref(), Some("active"));
    let runs = agent.runs();
    let sent = |kind| runs.iter().any(|r| r.kind == kind);
    assert!(sent(action::ROLE_ADD) && !sent(action::ROUTE_CADDY_CHANGE));
    // Its rollback was refused too, so an operator removes the role before the next try.
    assert_eq!(holds("target").await.as_deref(), Some("failed"));
    agent.firewall("target", |f| f.fails = None);
    db::delete_role("target", "ingress").await.unwrap();
    refresh(&state).await;

    for protocol in ["tcp", "udp"] {
        let deny = held_rule("target", "deny", ("443", protocol), "any").await;
        let done = move_ingress(&state).await;
        assert_eq!(done["error_code"], "firewall.path_not_open", "{done}");
        let error = done["error"].as_str().unwrap();
        assert!(error.contains(&format!("denies 443/{protocol}")), "{error}");
        assert_eq!(holds("source").await.as_deref(), Some("active"));
        assert_eq!(holds("target").await, None);
        db::firewall::delete(deny).await.unwrap();
    }
    let done = move_ingress(&state).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(holds("source").await, None);
    assert_eq!(holds("target").await.as_deref(), Some("active"));
    let mut runs = agent.runs().into_iter();
    assert!(runs.all(|r| r.kind != action::ROUTE_CADDY_CHANGE));
}

/// A target with legacy access keeps the code of its own failure: nobody waits for it to open anything.
#[laravel::test(app = relocation_app::<false, false>)]
async fn a_legacy_ingress_target_keeps_the_code_of_a_failed_installation(app: Application) {
    let state = state(&app).await;
    let agent = state.bus.agent().unwrap();
    relocation_node(agent, "source", "10.44.0.10", "ingress").await;
    relocation_node(agent, "target", "10.44.0.11", "").await;
    strict_node(&state, "target", "10.44.0.11").await;
    let legacy = orbit_proto::firewall::exposure::Access::Legacy;
    db::firewall::set_access("target", legacy).await.unwrap();
    agent.firewall("target", |f| f.fails = Some("firewall.unconfirmed"));
    let done = move_ingress(&state).await;
    assert_eq!(done["error_code"], "firewall.unconfirmed", "{done}");
}

/// A relocation whose target takes its firewall and fails at something else.
fn relocation_app_with_failed_installation() -> Application {
    crate::app::testing_with(|state| {
        let agent = crate::bus::fake::Agent::new(|kind, _| match kind {
            orbit_proto::action::ROLE_ADD => Err(orbit_proto::ActionError::coded(
                "caddy.config_invalid",
                "synthetic installation failure",
            )),
            _ => Ok(json!({})),
        });
        state.bus = std::sync::Arc::new(
            crate::bus::Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent),
        );
    })
}

/// Only its firewall makes a failed installation on a strict target a path that is not open.
#[laravel::test(app = relocation_app_with_failed_installation)]
async fn a_strict_ingress_target_keeps_the_code_of_another_failed_installation(app: Application) {
    use orbit_proto::action;

    let state = state(&app).await;
    let agent = state.bus.agent().unwrap();
    ingress_fleet(&state, "shop.example.test").await;
    strict_node(&state, "target", "10.44.0.11").await;
    let done = move_ingress(&state).await;
    assert_eq!(done["error_code"], "caddy.config_invalid", "{done}");
    let runs = agent.runs();
    assert!(runs.iter().all(|r| r.kind != action::ROUTE_CADDY_CHANGE));
    let source = db::get_role("source", "ingress").await.unwrap().unwrap();
    assert_eq!(source.status, "active");
    assert_eq!(shop_admits(&state), ["10.44.0.10"]);
}

/// The target already published the Routes when the relocation fails, in the same Hub or in the one that goes on with it. The
/// source has its way to the upstream throughout, the target until it withdrew them.
#[laravel::test(app = relocation_app::<false, false>)]
async fn a_failed_ingress_relocation_never_closes_the_way_of_the_former_proxy(app: Application) {
    use orbit_hub_core::firewall::exposures::refresh;
    use orbit_proto::action;

    let state = state(&app).await;
    let agent = state.bus.agent().unwrap();
    let route = ingress_fleet(&state, "unmoved.example.test").await;
    let both = ["10.44.0.10", "10.44.0.11"];
    for restarts in [false, true] {
        let before = agent.runs().len();
        let id = if restarts {
            // What the Hub that stopped after the publication left.
            let op = crate::operations::record(
                "target",
                crate::operations::relocate::KIND,
                json!({"role": "ingress", "from": "source", "route_ids": [route]}),
            );
            let op = op.await.unwrap();
            let now = Utc::now();
            db::set_role("target", "ingress", "pending", now)
                .await
                .unwrap();
            for step in ["target.preparing", "target.publishing"] {
                db::put_operation_step(op.id, step, &json!({}), now)
                    .await
                    .unwrap();
            }
            let records = orbit_hub_core::firewall::exposures::Records::load(&state, None);
            let access = json!({"endpoints": [{"address": "10.44.0.20", "port": 8080}]});
            let records = records.await.unwrap();
            for proxy in ["source", "target"] {
                let ways = records.endpoints(proxy, &access, &[]);
                db::held_paths::hold(op.id, &ways).await.unwrap();
            }
            refresh(&state).await;
            assert_eq!(shop_admits(&state), both);
            agent.hold_nth_kind(action::ROUTE_CADDY_CHANGE, 4);
            crate::operations::resume(&state).await.unwrap();
            op.id.to_string()
        } else {
            agent.hold_nth_kind(action::ROUTE_CADDY_CHANGE, 2);
            let body = json!({"force": true});
            let (status, reply) = relocate(&state, "target", "ingress", body).await;
            assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
            reply["data"]["id"].as_str().unwrap().to_owned()
        };
        agent.wait_for_held_receipt().await;
        let withdrawal = agent.runs().pop().unwrap();
        assert_eq!(withdrawal.node, "target");
        assert_eq!(withdrawal.params["remove"], json!([route]));
        refresh(&state).await;
        assert_eq!(shop_admits(&state), both, "{restarts}");
        state.bus.release_held();
        let done = finished(&state, &id).await;
        assert_eq!(done["error_code"], "ingress.dns_unchanged", "{done}");
        let runs = agent.runs();
        assert!(runs[before..].iter().all(|run| run.node != "source"));
        refresh(&state).await;
        assert_eq!(shop_admits(&state), ["10.44.0.10"], "{restarts}");
        assert_eq!(db::held_paths::list().await.unwrap(), []);
    }
}

/// Somebody cancels the relocation while the target waits for the DNS of the Routes it published. The source keeps its way until
/// the target withdrew them, and afterwards.
#[laravel::test(app = relocation_app::<false, false>)]
async fn a_cancelled_ingress_relocation_keeps_the_way_of_the_former_proxy(app: Application) {
    use orbit_hub_core::firewall::exposures::refresh;
    use orbit_proto::action;

    let state = state(&app).await;
    let agent = state.bus.agent().unwrap();
    let route = ingress_fleet(&state, "cancelled.example.test").await;
    let both = ["10.44.0.10", "10.44.0.11"];
    agent.hold_kind(action::ROUTE_INGRESS_WATCH);
    agent.hold_nth_kind(action::ROUTE_CADDY_CHANGE, 2);
    let (status, reply) = relocate(&state, "target", "ingress", json!({"force": true})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    let id = reply["data"]["id"].as_str().unwrap();
    agent.wait_for_held_receipt().await;
    assert_eq!(
        agent.runs().pop().unwrap().kind,
        action::ROUTE_INGRESS_WATCH
    );
    assert_eq!(shop_admits(&state), both);
    let cancel = format!("/api/v1/operations/{id}/cancel");
    let (status, reply) = call(&state, Method::POST, &cancel, None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    for (node, receipt) in agent.drain_pending() {
        assert!(state.bus.deliver_receipt(&node, receipt));
    }

    agent.wait_for_held_receipt().await;
    let runs = agent.runs();
    let withdrawal = runs.last().unwrap();
    assert_eq!(withdrawal.kind, action::ROUTE_CADDY_CHANGE);
    assert_eq!(withdrawal.node, "target");
    assert_eq!(withdrawal.params["remove"], json!([route]));
    refresh(&state).await;
    assert_eq!(shop_admits(&state), both);
    state.bus.release_held();
    let done = finished(&state, id).await;
    assert_eq!(done["status"], "cancelled", "{done}");
    refresh(&state).await;
    assert_eq!(shop_admits(&state), ["10.44.0.10"]);
    assert_eq!(db::held_paths::list().await.unwrap(), []);
    assert!(agent.runs().iter().all(|run| run.node != "source"));
    let source = db::get_role("source", "ingress").await.unwrap().unwrap();
    assert_eq!(source.status, "active");
    assert!(db::get_role("target", "ingress").await.unwrap().is_none());
    let kept = db::routes::get(route).await.unwrap().unwrap();
    assert_eq!((&*kept.node, &*kept.status), ("source", "active"));
}

/// The backend of a moving Route is the one in the new ingress node's Cluster. Another Cluster has a strict node with the same
/// LAN address, first by name, that admits nobody.
#[laravel::test(app = relocation_app::<false, false>)]
async fn ingress_relocate_asks_the_backend_of_its_own_cluster(app: Application) {
    use orbit_hub_core::firewall::exposures::refresh;

    let state = state(&app).await;
    let agent = state.bus.agent().unwrap();
    let now = Utc::now();
    let mut clusters = Vec::new();
    for name in ["home", "away"] {
        let fields = db::clusters::Fields {
            name: name.into(),
            tld: Some(name.into()),
        };
        clusters.push(db::clusters::insert(&fields, now).await.unwrap());
    }
    for (name, last, lan, cluster, role) in [
        ("source", 10, 10, 0, "ingress"),
        ("target", 11, 11, 0, ""),
        ("z-backend", 20, 40, 0, ""),
        ("a-backend", 21, 40, 1, ""),
    ] {
        let address = format!("10.44.0.{last}");
        relocation_node(agent, name, &address, role).await;
        db::access::set_address(name, Some(&address)).await.unwrap();
        db::node_settings::set_lan_ip(name, Some([192, 168, 6, lan].into()))
            .await
            .unwrap();
        db::clusters::add_member(clusters[cluster], name, now)
            .await
            .unwrap();
        if name.ends_with("backend") {
            strict_node(&state, name, &address).await;
        }
    }
    let upstream = "http://192.168.6.40:9000";
    proxied_site("source", "shop.example.test", "public", upstream).await;
    refresh(&state).await;
    let done = move_ingress(&state).await;
    assert_eq!(done["error_code"], "firewall.path_not_open", "{done}");
    let error = done["error"].as_str().unwrap();
    assert!(
        error.contains("z-backend") && error.contains("nothing opens 9000/tcp"),
        "{error}"
    );
    held_rule("z-backend", "allow", ("9000", "tcp"), "192.168.6.11").await;
    let done = move_ingress(&state).await;
    assert_eq!(done["status"], "succeeded", "{done}");
}

async fn ingress_site(node: &str, domain: &str, publication: &str) -> i64 {
    proxied_site(node, domain, publication, "http://10.0.0.20:8080").await
}

/// An active Route of `node` to `upstream`.
async fn proxied_site(node: &str, domain: &str, publication: &str, upstream: &str) -> i64 {
    let now = Utc::now();
    let id = db::routes::insert(
        &db::routes::NewRoute {
            domain: domain.into(),
            node: node.into(),
            publication: publication.into(),
            upstream: Some(upstream.into()),
            instance_id: None,
            web_root: None,
        },
        now,
    )
    .await
    .unwrap()
    .unwrap();
    db::routes::set_status(id, "active", now).await.unwrap();
    id
}

#[laravel::test(app = relocation_app::<false, false>)]
async fn public_route_upstream_updates_only_its_caddy_object(app: Application) {
    use orbit_proto::action;

    let state = state(&app).await;
    let agent = state.bus.agent().unwrap();
    relocation_node(agent, "edge", "10.0.0.10", "ingress").await;
    let create = |domain| {
        Some(json!({
            "node": "edge", "domain": domain, "publication": "public", "upstream": "http://10.0.0.20:8080"
        }))
    };
    let (status, reply) = call(
        &state,
        Method::POST,
        "/api/v1/routes",
        create("shop.example.test"),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    let done = finished(&state, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    let id = done["result"]["route"]["id"].as_i64().unwrap();
    let other = ingress_site("edge", "other.example.test", "public").await;
    agent.hold_kind(action::ROUTE_CADDY_SWITCH);
    let (status, reply) = call(
        &state,
        Method::PATCH,
        &format!("/api/v1/routes/{id}"),
        Some(json!({"upstream": "https://shop.prod/"})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    agent.wait_for_held_receipt().await;
    assert_eq!(
        db::routes::get(id)
            .await
            .unwrap()
            .unwrap()
            .upstream
            .as_deref(),
        Some("http://10.0.0.20:8080")
    );
    let runs = agent.runs();
    assert_eq!(runs[0].kind, action::ROUTE_CADDY_CONVERGE);
    assert_eq!(runs[0].params["sites"][0]["publication"], "public");
    assert_eq!(runs[1].kind, action::ROUTE_CADDY_SWITCH);
    assert_eq!(
        runs[1].params,
        json!({"id": id, "upstream": "https://shop.prod"})
    );
    state.bus.release_held();
    let done = finished(&state, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(done["result"]["route"]["upstream"], "https://shop.prod");
    assert_eq!(
        db::routes::get(other)
            .await
            .unwrap()
            .unwrap()
            .upstream
            .as_deref(),
        Some("http://10.0.0.20:8080")
    );
}

#[laravel::test(app = relocation_app::<false, true>)]
async fn ingress_withdrawal_failure_leaves_source_active_and_public_route_on_target(
    app: Application,
) {
    use orbit_proto::action;

    let state = state(&app).await;
    let agent = state.bus.agent().unwrap();
    relocation_node(agent, "source", "10.0.0.10", "ingress").await;
    relocation_node(agent, "target", "10.0.0.11", "websocket").await;
    let moving = ingress_site("source", "shop.example.test", "public").await;
    let staying = ingress_site("target", "local.orbit", "private").await;
    let (status, reply) = relocate(&state, "target", "ingress", json!({"force": true})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    let done = finished(&state, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "failed", "{done}");
    assert_eq!(
        db::get_role("source", "ingress")
            .await
            .unwrap()
            .unwrap()
            .status,
        "active"
    );
    assert_eq!(
        db::get_role("target", "ingress")
            .await
            .unwrap()
            .unwrap()
            .status,
        "active"
    );
    for id in [moving, staying] {
        assert_eq!(db::routes::get(id).await.unwrap().unwrap().node, "target");
    }
    let runs = agent.runs();
    assert_eq!(runs[1].kind, action::ROUTE_CADDY_CHANGE);
    assert_eq!(runs[1].node, "target");
    assert_eq!(
        runs[1].params["sites"],
        json!([{
            "id": moving, "domain": "shop.example.test", "publication": "public",
            "upstream": "http://10.0.0.20:8080",
        }])
    );
    assert_eq!(runs[2].kind, action::ROUTE_INGRESS_WATCH);
    assert_eq!(runs[2].params["names"], json!(["shop.example.test"]));
    assert_eq!(runs[2].params["check"], runs[1].params["check"]);
    assert_eq!(runs[3].node, "target");
    assert!(runs[3].params.get("check").is_none());
    assert_eq!(runs[4].node, "source");
    assert_eq!(runs[4].params["remove"], json!([moving]));
    assert_eq!(runs.len(), 5);
}

#[laravel::test(app = relocation_app::<false, false>)]
async fn ingress_watch_holds_the_moving_routes_while_unrelated_routes_converge(app: Application) {
    use orbit_proto::action;

    let state = state(&app).await;
    let agent = state.bus.agent().unwrap();
    relocation_node(agent, "source", "10.0.0.10", "ingress").await;
    relocation_node(agent, "target", "10.0.0.11", "websocket").await;
    db::set_role("source", "app-prod", "active", Utc::now())
        .await
        .unwrap();
    let moving = ingress_site("source", "shop.example.test", "public").await;
    let source_private = ingress_site("source", "source.orbit", "private").await;
    let target_private = ingress_site("target", "target.orbit", "private").await;
    agent.hold_kind(action::ROUTE_INGRESS_WATCH);
    let (status, reply) = relocate(&state, "target", "ingress", json!({"force": true})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    agent.wait_for_held_receipt().await;
    assert_eq!(
        db::routes::get(moving).await.unwrap().unwrap().node,
        "source"
    );
    assert_eq!(
        db::get_role("source", "ingress")
            .await
            .unwrap()
            .unwrap()
            .status,
        "active"
    );
    assert!(agent.runs().iter().all(|run| run.node == "target"));

    let (status, failure) = call(
        &state,
        Method::PATCH,
        &format!("/api/v1/routes/{moving}"),
        Some(json!({"upstream": "http://10.0.0.30:8080"})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{failure}");
    assert_eq!(failure["error"]["code"], "operation.target_busy");

    for (node, private) in [("source", source_private), ("target", target_private)] {
        let (status, converge) = call(
            &state,
            Method::POST,
            "/api/v1/routes/converge",
            Some(json!({"node": node})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{converge}");
        let done = finished(&state, converge["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        let run = agent
            .runs()
            .into_iter()
            .find(|r| r.node == node && r.kind == action::ROUTE_CADDY_CONVERGE)
            .unwrap();
        assert_eq!(run.params["keep"], json!([moving]));
        assert_eq!(run.params["sites"][0]["id"], private);
    }

    state.bus.release_held();
    let done = finished(&state, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(
        db::routes::get(moving).await.unwrap().unwrap().node,
        "target"
    );
    assert!(db::get_role("source", "ingress").await.unwrap().is_none());
}

#[laravel::test(app = relocation_app::<false, false>)]
async fn ingress_dns_failure_keeps_the_source_and_its_routes_active(app: Application) {
    use orbit_proto::action;

    let state = state(&app).await;
    let agent = state.bus.agent().unwrap();
    relocation_node(agent, "source", "10.0.0.10", "ingress").await;
    relocation_node(agent, "target", "10.0.0.11", "").await;
    let moving = ingress_site("source", "unmoved.example.test", "public").await;
    let (status, reply) = relocate(&state, "target", "ingress", json!({"force": true})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    let done = finished(&state, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["error_code"], "ingress.dns_unchanged", "{done}");
    assert_eq!(
        db::routes::get(moving).await.unwrap().unwrap().node,
        "source"
    );
    assert_eq!(
        db::get_role("source", "ingress")
            .await
            .unwrap()
            .unwrap()
            .status,
        "active"
    );
    let runs = agent.runs();
    assert!(runs.iter().all(|run| run.node == "target"), "{runs:?}");
    assert_eq!(runs[3].kind, action::ROUTE_CADDY_CHANGE);
    assert_eq!(runs[3].params["remove"], json!([moving]));
}

#[laravel::test(app = relocation_app::<false, false>)]
async fn ingress_resume_retakes_both_nodes_and_withdraws_only_the_cutover_routes(app: Application) {
    use orbit_proto::action;

    let state = state(&app).await;
    let agent = state.bus.agent().unwrap();
    relocation_node(agent, "source", "10.0.0.10", "ingress").await;
    relocation_node(agent, "target", "10.0.0.11", "ingress").await;
    db::set_role("source", "websocket", "active", Utc::now())
        .await
        .unwrap();
    let moving = ingress_site("target", "shop.example.test", "public").await;
    let staying = ingress_site("source", "local.orbit", "private").await;
    let op = crate::operations::record(
        "target",
        crate::operations::relocate::KIND,
        json!({"role": "ingress", "from": "source", "route_ids": [moving]}),
    )
    .await
    .unwrap();
    db::put_operation_step(
        op.id,
        "cutover",
        &json!({"role": "ingress", "from": "source", "to": "target"}),
        Utc::now(),
    )
    .await
    .unwrap();

    agent.hold_kind(action::ROUTE_CADDY_CHANGE);
    crate::operations::resume(&state).await.unwrap();
    agent.wait_for_held_receipt().await;
    for node in ["source", "target"] {
        assert!(
            state
                .locks
                .held(&orbit_hub_core::testing::node_lock(node).await)
        );
    }
    let runs = agent.runs();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].node, "target");
    assert_eq!(runs[0].params["sites"][0]["id"], moving);
    state.bus.release_held();
    let done = finished(&state, &op.id.to_string()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    let runs = agent.runs();
    assert_eq!(runs[1].node, "source");
    assert_eq!(runs[1].params["remove"], json!([moving]));
    assert_eq!(
        db::routes::get(staying).await.unwrap().unwrap().node,
        "source"
    );
    assert!(db::get_role("source", "ingress").await.unwrap().is_none());
}

#[laravel::test(app = crate::app::testing)]
async fn ingress_relocate_refuses_a_destination_serving_a_public_route(app: Application) {
    let state = state(&app).await;
    node("source", &["ingress"]).await;
    node("target", &["app-prod"]).await;
    ingress_site("target", "shop.example.test", "public").await;
    let (status, reply) = relocate(&state, "target", "ingress", json!({"force": true})).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{reply}");
    assert_eq!(reply["error"]["code"], "validation.failed");
    assert!(db::get_role("target", "ingress").await.unwrap().is_none());
}

async fn operation_count() -> usize {
    db::list_operations(&db::OperationFilter::default(), 100)
        .await
        .unwrap()
        .len()
}

#[laravel::test(app = relocation_app::<false, false>)]
async fn hub_relocate_is_refused_with_or_without_force_before_any_operation(app: Application) {
    let state = state(&app).await;
    let agent = state.bus.agent().unwrap();
    relocation_node(agent, "source", "10.0.0.10", "hub").await;
    relocation_node(agent, "target", "10.0.0.11", "").await;
    for body in [
        json!({"force": false}),
        json!({"force": true}),
        json!({"force": true, "from": "source"}),
    ] {
        let operations = operation_count().await;
        let runs = agent.runs().len();
        let (status, reply) = relocate(&state, "target", "hub", body.clone()).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}: {reply}");
        assert_eq!(reply["error"]["code"], "validation.failed", "{body}");
        assert_eq!(
            reply["error"]["details"]["role"],
            json!([
                "Role [hub] cannot be relocated; relocatable roles are websocket, ingress, app-dev, app-prod, database, nats, bus, vpn, dns."
            ]),
            "{body}"
        );
        assert_eq!(operation_count().await, operations, "{body}");
        assert_eq!(agent.runs().len(), runs, "{body}");
    }
    assert_eq!(
        db::get_role("source", "hub").await.unwrap().unwrap().status,
        "active"
    );
    assert!(db::list_roles("target").await.unwrap().is_empty());
}

#[laravel::test(app = relocation_app::<false, false>)]
async fn an_admitted_hub_relocate_resumes_after_restart(app: Application) {
    use orbit_proto::{LEGACY_HUB_ROLE, action};

    let state = state(&app).await;
    let agent = state.bus.agent().unwrap();
    relocation_node(agent, "source", "10.0.0.10", LEGACY_HUB_ROLE).await;
    relocation_node(agent, "target", "10.0.0.11", "").await;
    // Admitted before Hub moves were refused, and left running by the Hub that stopped.
    let op = crate::operations::record(
        "target",
        crate::operations::relocate::KIND,
        json!({"role": LEGACY_HUB_ROLE, "from": "source"}),
    )
    .await
    .unwrap();

    agent.hold_kind(action::ROLE_REMOVE);
    crate::operations::resume(&state).await.unwrap();
    tokio::time::timeout(
        std::time::Duration::from_secs(30),
        agent.wait_for_held_receipt(),
    )
    .await
    .expect("the restarted Hub resumes the admitted Hub relocation");
    for node in ["source", "target"] {
        assert!(
            state
                .locks
                .held(&orbit_hub_core::testing::node_lock(node).await)
        );
    }
    assert_eq!(
        db::get_role("target", LEGACY_HUB_ROLE)
            .await
            .unwrap()
            .unwrap()
            .status,
        "active",
    );
    let runs = agent.runs();
    assert_eq!(runs[0].node, "target");
    assert_eq!(runs[0].kind, action::ROLE_ADD);
    assert_eq!(runs[1].node, "source");
    assert_eq!(runs[1].params["purge"], false);
    state.bus.release_held();
    let done = finished(&state, &op.id.to_string()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert!(
        db::get_role("source", LEGACY_HUB_ROLE)
            .await
            .unwrap()
            .is_none()
    );
}

#[laravel::test(app = relocation_app::<true, false>)]
async fn failed_target_listener_keeps_source_active_and_rolls_back_target(app: Application) {
    use orbit_proto::action;

    let state = state(&app).await;
    let agent = state.bus.agent().unwrap();
    relocation_node(agent, "source", "10.0.0.10", "websocket").await;
    relocation_node(agent, "target", "10.0.0.11", "").await;
    let (status, reply) = relocate(&state, "target", "websocket", json!({"force": true})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    let done = finished(&state, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "failed", "{done}");
    assert_eq!(
        db::get_role("source", "websocket")
            .await
            .unwrap()
            .unwrap()
            .status,
        "active"
    );
    // The rollback removed the role from the target cleanly: no `failed` row is left to block a converge or a retry.
    assert!(db::get_role("target", "websocket").await.unwrap().is_none());
    assert!(
        db::websockets::node_record("target")
            .await
            .unwrap()
            .is_none()
    );
    let runs = agent.runs();
    assert_eq!(
        runs.iter().map(|r| r.kind.as_str()).collect::<Vec<_>>(),
        [
            action::ROLE_ADD,
            action::WEBSOCKET_LISTENER,
            action::ROLE_REMOVE
        ]
    );
    assert!(runs.iter().all(|r| r.node == "target"), "{runs:?}");
}
