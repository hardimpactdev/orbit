//! `node:update` and `node:role:relocate` handler tests. NATS is not running, so a relocate's role actions fail as for
//! an offline node; the agent paths are proven end to end.

use axum::http::{Method, StatusCode};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use chrono::Utc;
use laravel::Application;
use serde_json::{Value, json};

use crate::api::tests::{TestState, call, finished, state};
use crate::db::{self, firewall as fdb};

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

#[laravel::test(app = crate::app::testing)]
async fn managed_linux_address_cannot_be_changed_with_node_update(app: Application) {
    let state = state(&app).await;
    node("managed", &[]).await;
    db::access::set_address("managed", Some("10.44.0.5"))
        .await
        .unwrap();
    let (status, reply) = patch(&state, "managed", json!({"wireguard_ip": "10.44.0.6"})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{reply}");
    assert_eq!(reply["error"]["code"], "node.wireguard_ip_managed");
    let (status, reply) = patch(&state, "managed", json!({"wireguard_ip": "10.44.0.5"})).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(reply["meta"]["skipped"], "node.unchanged");
    assert_eq!(reply["data"]["wireguard_ip"], "10.44.0.5");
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

    let claim = crate::api::nodes::claim_node_operation(&state, &["web".into()]).unwrap();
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
    assert_eq!(updated["data"]["settings"], json!({}), "{updated}");
}

fn key(byte: u8) -> String {
    STANDARD.encode([byte; 32])
}

#[laravel::test(app = crate::app::testing)]
async fn an_operator_device_takes_a_platform_a_key_and_a_new_name(app: Application) {
    let state = state(&app).await;
    node("ipad", &[]).await;
    fdb::insert(
        &fdb::NewRule {
            node: "ipad",
            action: "allow",
            port: "8443",
            protocol: "tcp",
            source: "any",
            label: None,
        },
        Utc::now(),
    )
    .await
    .unwrap();
    let (status, res) = patch(
        &state,
        "ipad",
        json!({"platform": "ipados", "wireguard_public_key": key(1), "name": "nicks-ipad"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["data"]["name"], "nicks-ipad");
    assert_eq!(res["data"]["platform"], "ipados");
    assert_eq!(res["data"]["wireguard_public_key"], key(1));
    // Every record keyed by the name follows it.
    assert!(db::get_node("ipad").await.unwrap().is_none());
    assert_eq!(fdb::list(Some("nicks-ipad")).await.unwrap().len(), 1);
    assert_eq!(db::tools::list("nicks-ipad").await.unwrap().len(), 1);
    let (status, _) = call(&state, Method::GET, "/api/v1/nodes/ipad", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // A repeat of the same values writes nothing and says so.
    let (status, res) = patch(
        &state,
        "nicks-ipad",
        json!({"name": "nicks-ipad", "platform": "ipados", "wireguard_public_key": key(1)}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["meta"]["skipped"], "node.unchanged");
    let (_, res) = patch(&state, "nicks-ipad", json!({"platform": "macos"})).await;
    assert!(res.get("meta").is_none(), "{res}");
}

#[laravel::test(app = crate::app::testing)]
async fn only_an_unmanaged_node_takes_a_platform(app: Application) {
    let state = state(&app).await;
    node("web", &["app-dev"]).await;
    node("n1", &[]).await;
    crate::presence::test_heartbeat("n1", Utc::now())
        .await
        .unwrap();
    for name in ["web", "n1"] {
        let (status, res) = patch(&state, name, json!({"platform": "macos"})).await;
        assert_eq!(status, StatusCode::CONFLICT, "{name}: {res}");
        assert_eq!(res["error"]["code"], "node.platform_managed");
    }
    // Its own platform again is no change, so it is not refused.
    let (status, res) = patch(&state, "web", json!({"platform": "linux"})).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["meta"]["skipped"], "node.unchanged");
}

#[laravel::test(app = crate::app::testing)]
async fn update_validates_its_fields(app: Application) {
    let state = state(&app).await;
    node("n1", &[]).await;
    node("n2", &[]).await;
    for body in [
        json!({}),
        json!({"lan_ip": "::1"}),
        json!({"lan_ip": "203.0.113.1"}),
        json!({"name": "bad name"}),
        json!({"name": 5}),
        json!({"name": "n2"}),
        json!({"platform": "windows"}),
        json!({"platform": "macos", "wireguard_public_key": "abc"}),
        json!({"platform": "macos", "wireguard_public_key": STANDARD.encode([1u8; 31])}),
    ] {
        let (status, res) = patch(&state, "n1", body.clone()).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}: {res}");
    }
    let (status, _) = patch(&state, "zz", json!({"platform": "linux"})).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[laravel::test(app = crate::app::testing)]
async fn a_managed_node_keeps_its_name_and_its_own_key(app: Application) {
    let state = state(&app).await;
    node("n1", &[]).await;
    crate::presence::test_heartbeat("n1", Utc::now())
        .await
        .unwrap();
    let (status, res) = patch(&state, "n1", json!({"name": "n9"})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{res}");
    assert_eq!(res["error"]["code"], "node.rename_managed");
    let (status, res) = patch(&state, "n1", json!({"wireguard_public_key": key(2)})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{res}");
    assert_eq!(res["error"]["code"], "node.wireguard_key_managed");
    assert!(db::get_node("n1").await.unwrap().is_some());
}

#[laravel::test(app = crate::app::testing)]
async fn a_managed_node_after_credential_rotation_keeps_its_name_and_platform(app: Application) {
    let state = state(&app).await;
    node("n1", &[]).await;
    let (nats_key, _) = crate::nats_auth::issue_node_key();
    db::set_nats_key("n1", &nats_key).await.unwrap();
    crate::presence::test_heartbeat("n1", Utc::now())
        .await
        .unwrap();
    let (status, _) = call(&state, Method::POST, "/api/v1/nodes/n1/credentials", None).await;
    assert_eq!(status, StatusCode::OK);
    let rotated = db::get_node("n1").await.unwrap().unwrap();
    assert!(rotated.seal_key.is_none());
    assert_eq!(rotated.version.as_deref(), Some("0.1.0"));

    for (body, code) in [
        (json!({"platform": "macos"}), "node.platform_managed"),
        (json!({"name": "n9"}), "node.rename_managed"),
    ] {
        let (status, res) = patch(&state, "n1", body).await;
        assert_eq!(status, StatusCode::CONFLICT, "{res}");
        assert_eq!(res["error"]["code"], code);
    }
    let current = db::get_node("n1").await.unwrap().unwrap();
    assert_eq!(current.nats_key, rotated.nats_key);
    assert_eq!(current.platform, "linux");
    assert!(db::get_node("n9").await.unwrap().is_none());
}

#[laravel::test(app = crate::app::testing)]
async fn a_wireguard_key_is_unique_and_never_the_hubs(app: Application) {
    let state = state(&app).await;
    node("hub", &["vpn"]).await;
    node("mac", &[]).await;
    node("ipad", &[]).await;
    db::node_settings::set_wireguard_key("hub", &key(9))
        .await
        .unwrap();
    let (status, res) = patch(
        &state,
        "mac",
        json!({"platform": "macos", "wireguard_public_key": key(9)}),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{res}");
    assert_eq!(res["error"]["code"], "node.wireguard_key_hub");
    let (status, res) = patch(
        &state,
        "mac",
        json!({"platform": "macos", "wireguard_public_key": key(3)}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let (status, res) = patch(
        &state,
        "ipad",
        json!({"platform": "ipados", "wireguard_public_key": key(3)}),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{res}");
    assert_eq!(res["error"]["code"], "node.wireguard_key_taken");
    // Nothing of a refused request is written.
    assert_eq!(
        db::get_node("ipad").await.unwrap().unwrap().platform,
        "linux"
    );
    db::node_settings::set_platform("hub", "macos")
        .await
        .unwrap();
    let (status, res) = patch(&state, "hub", json!({"wireguard_public_key": key(4)})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{res}");
    assert_eq!(res["error"]["code"], "node.wireguard_key_hub");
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
        ("b", "database", json!({"force": true}), "validation.failed"),
        ("b", "metrics", json!({"force": true}), "validation.failed"),
        ("b", "gateway", json!({"force": true}), "validation.failed"),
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
    node("a", &["gateway"]).await;
    node("b", &[]).await;
    let (status, res) = relocate(&state, "b", "gateway", json!({"force": true})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    assert_eq!(res["data"]["kind"], "node.role_relocate");
    assert_eq!(
        res["data"]["input"],
        json!({"role": "gateway", "from": "a"})
    );
    let op = finished(&state, res["data"]["id"].as_str().unwrap()).await;
    // b is offline, so it never took the role: a still holds it, active.
    assert_eq!(op["status"], "failed");
    assert_eq!(
        db::get_role("a", "gateway").await.unwrap().unwrap().status,
        "active"
    );
    assert_eq!(
        db::get_role("b", "gateway").await.unwrap().unwrap().status,
        "failed"
    );
}

#[laravel::test(app = crate::app::testing)]
async fn relocate_refuses_conflicting_target_roles_with_node_role_conflict(app: Application) {
    let state = state(&app).await;
    node("gw-src", &["gateway"]).await;
    for (idx, (role, from, held, held_status)) in [
        ("gateway", "gw-src", "app-dev", "active"),
        ("gateway", "gw-src", "app-prod", "active"),
        ("gateway", "gw-src", "database", "active"),
        ("gateway", "gw-src", "ingress", "pending"),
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
            format!("Role [{role}] conflicts with assigned role [{held}]."),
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

#[laravel::test(app = crate::app::testing)]
async fn relocate_refuses_immutable_vpn_role(app: Application) {
    let state = state(&app).await;
    node("vpn-src", &["vpn"]).await;
    node("vpn-dst", &[]).await;

    let (status, res) = relocate(&state, "vpn-dst", "vpn", json!({"force": true})).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{res}");
    assert_eq!(res["error"]["code"], "validation.failed");
    assert!(
        db::list_operations(&db::OperationFilter::default(), 10)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(db::list_roles("vpn-dst").await.unwrap().is_empty());
}

#[laravel::test(app = crate::app::testing)]
async fn relocate_enforces_convergence_claim_and_source_active_status(app: Application) {
    let state = state(&app).await;
    node("src", &["gateway"]).await;
    node("dst", &[]).await;

    // Non-active source role refuses with Orbit's 422 validation.failed.
    for bad_status in ["pending", "removing", "failed"] {
        db::set_role("src", "gateway", bad_status, Utc::now())
            .await
            .unwrap();
        let (status, res) = relocate(&state, "dst", "gateway", json!({"force": true})).await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{bad_status}: {res}"
        );
        assert_eq!(res["error"]["code"], "validation.failed");
        assert_eq!(
            res["error"]["details"]["role"],
            json!([format!(
                "Role [gateway] cannot relocate from status [{bad_status}]."
            )])
        );
    }
    db::set_role("src", "gateway", "active", Utc::now())
        .await
        .unwrap();

    // In-memory node lock on either source or target refuses with 409 operation.target_busy.
    for held_node in ["src", "dst"] {
        let claim = state
            .locks
            .try_claim_all(crate::locks::ResourceKind::Node, &[held_node.to_owned()])
            .unwrap();
        let (status, res) = relocate(&state, "dst", "gateway", json!({"force": true})).await;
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
        let (status, res) = relocate(&state, "dst", "gateway", json!({"force": true})).await;
        assert_eq!(status, StatusCode::CONFLICT, "db {busy_node}: {res}");
        assert_eq!(res["error"]["code"], "operation.target_busy");
        assert!(db::list_roles("dst").await.unwrap().is_empty());
        let mut ended = running;
        ended.status = db::Status::Succeeded;
        ended.finished_at = Some(Utc::now());
        db::finish_operation(&ended).await.unwrap();
    }

    // Once clear, relocation is admitted.
    let (status, res) = relocate(&state, "dst", "gateway", json!({"force": true})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    finished(&state, res["data"]["id"].as_str().unwrap()).await;
}

#[laravel::test(app = crate::app::testing)]
async fn relocate_refuses_non_linux_source_or_target_with_kind_unavailable(app: Application) {
    let state = state(&app).await;
    node("linux-src", &["gateway"]).await;
    node("linux-dst", &[]).await;

    for platform in ["macos", "ipados"] {
        let target = format!("target-{platform}");
        node(&target, &[]).await;
        db::node_settings::set_platform(&target, platform)
            .await
            .unwrap();

        let (status, res) = relocate(&state, &target, "gateway", json!({"force": true})).await;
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
        let (status, res) = relocate(&state, "linux-dst", "gateway", json!({"force": true})).await;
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

#[laravel::test(app = crate::app::testing)]
async fn node_settings_patch_persists_validates_and_guards_active_app_dev(app: Application) {
    let state = state(&app).await;
    node("beast", &[]).await;

    // Setting Beast's role settings succeeds before app-dev is added.
    let (status, res) = patch(
        &state,
        "beast",
        json!({
            "settings": {
                "caddy_http_port": 8480,
                "caddy_https_port": 8444,
                "instance_project": "omega-instances",
                "instance_pool": "omega-instances",
                "zfs_parent_dataset": "fast",
                "zfs_arc_max": 16_466_888_192_u64,
                "mailpit_smtp_port": 1125,
                "mailpit_ui_port": 8125
            }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["data"]["settings"]["caddy_http_port"], 8480);
    assert_eq!(res["data"]["settings"]["caddy_https_port"], 8444);
    assert_eq!(
        res["data"]["settings"]["instance_project"],
        "omega-instances"
    );
    assert_eq!(res["data"]["settings"]["zfs_parent_dataset"], "fast");
    assert_eq!(res["data"]["settings"]["zfs_arc_max"], 16_466_888_192_u64);

    // Repeating the same values reports unchanged.
    let (status, res) = patch(
        &state,
        "beast",
        json!({"settings": {"caddy_http_port": 8480}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["meta"]["skipped"], "node.unchanged");

    // Invalid fields are refused with 422.
    for bad in [
        json!({"settings": {"unknown_key": 1}}),
        json!({"settings": {"caddy_http_port": 8444}}),
        json!({"settings": {"instance_project": "default"}}),
        json!({"settings": {"zfs_parent_dataset": "/fast"}}),
        json!({"settings": {"zfs_arc_max": 100}}),
    ] {
        let (status, res) = patch(&state, "beast", bad.clone()).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{bad}: {res}");
    }

    // Once app-dev is active, changing project/pool/zfs_parent_dataset refuses with 409 node.role_active.
    db::set_role("beast", "app-dev", "active", Utc::now())
        .await
        .unwrap();
    for locked in [
        json!({"settings": {"instance_project": "other-instances"}}),
        json!({"settings": {"instance_pool": "other-pool"}}),
        json!({"settings": {"zfs_parent_dataset": "tank"}}),
    ] {
        let (status, res) = patch(&state, "beast", locked.clone()).await;
        assert_eq!(status, StatusCode::CONFLICT, "{locked}: {res}");
        assert_eq!(res["error"]["code"], "node.role_active");
    }

    // Live-tunable settings (Caddy ports, ZFS ARC cap, null to clear) still update while app-dev is active.
    let (status, res) = patch(
        &state,
        "beast",
        json!({"settings": {"caddy_http_port": 8481, "zfs_arc_max": null}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["data"]["settings"]["caddy_http_port"], 8481);
    assert!(res["data"]["settings"].get("zfs_arc_max").is_none());
}

#[laravel::test(app = crate::app::testing)]
async fn converge_plan_detects_changed_role_settings(app: Application) {
    let _ = app;
    let rs = orbit_proto::RoleSettings {
        caddy_http_port: Some(8480),
        ..Default::default()
    };
    let desired = crate::converge::Desired {
        roles: vec!["app-dev".into()],
        tools: vec![],
        role_settings: rs.digest(),
        pki: None,
        transport_ports: None,
    };
    let mut observed = orbit_proto::state::NodeState {
        wireguard_peer: None,
        instance_power: Default::default(),
        metrics: None,
        node: "beast".into(),
        observed_at: Utc::now(),
        roles: std::collections::BTreeMap::from([(
            "app-dev".into(),
            orbit_proto::state::RoleState {
                planned: "a".into(),
                applied: Some("a".into()),
                drift: vec![],
            },
        )]),
        tools: std::collections::BTreeMap::new(),
        settings: "s".into(),
        reserved: std::collections::BTreeMap::new(),
        role_settings: None,
        pki: None,
        bridge_address: None,
        apt_repositories: Default::default(),
        firewall: None,
    };
    // Observed node has not yet applied the new role settings -> converge plans app-dev.
    let p = crate::converge::plan(&desired, Some(&observed), None, false);
    assert_eq!(p.roles, vec!["app-dev"]);
    // Once observed reports the matching digest -> unchanged.
    observed.role_settings = Some(rs.digest());
    let p = crate::converge::plan(&desired, Some(&observed), None, false);
    assert!(p.roles.is_empty());
    assert_eq!(p.unchanged, vec!["role:app-dev"]);
}

#[test]
fn clearing_only_override_marks_drifted_and_sends_empty_settings_on_converge_and_role_add() {
    use crate::api::tests::{call, finished, state};
    use laravel::crypt::{Cipher, Encrypter};
    use orbit_proto::action;
    use std::sync::Arc;

    let dir = std::env::temp_dir().join(format!("orbit-settings-clear-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("gateway.db");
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
        assert_eq!(res["data"]["settings"], json!({}));

        // Even if the node's last state report still claims the old 8480 digest and in-sync role,
        // drift detection and converge planning must see a mismatch against the empty digest.
        let old_state = orbit_proto::state::NodeState {
            wireguard_peer: None,
            instance_power: Default::default(),
            metrics: None,
            node: "beast-clear".into(),
            observed_at: Utc::now(),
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
            bridge_address: None,
            apt_repositories: Default::default(),
            firewall: None,
        };
        state.node_states.record(old_state.clone(), Utc::now());

        let loaded = db::get_node("beast-clear").await.unwrap().unwrap();
        let desired = crate::converge::desired(&loaded, &[]);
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
            json!({"settings": {"caddy_http_port": 8480, "mailpit_smtp_port": 1125}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let both = orbit_proto::RoleSettings {
            caddy_http_port: Some(8480),
            mailpit_smtp_port: Some(1125),
            ..Default::default()
        };
        let (status, res) = patch(
            &state,
            "beast-clear",
            json!({"settings": {"mailpit_smtp_port": null}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{res}");
        assert_eq!(res["data"]["settings"], json!({"caddy_http_port": 8480}));

        let prev_both_state = orbit_proto::state::NodeState {
            wireguard_peer: None,
            instance_power: Default::default(),
            metrics: None,
            node: "beast-clear".into(),
            observed_at: Utc::now(),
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
    let instance = crate::api::instances::tests::instance_on(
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
    assert_eq!(
        db::get_role("target", "websocket")
            .await
            .unwrap()
            .unwrap()
            .status,
        "failed"
    );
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

async fn ingress_site(node: &str, domain: &str, publication: &str) -> i64 {
    let now = Utc::now();
    let id = db::routes::insert(
        &db::routes::NewRoute {
            domain: domain.into(),
            node: node.into(),
            publication: publication.into(),
            upstream: Some("http://10.0.0.20:8080".into()),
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
    use crate::locks::{Key, ResourceKind};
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
        assert!(state.locks.held(&Key::new(ResourceKind::Node, node)));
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

#[laravel::test(app = relocation_app::<false, false>)]
async fn gateway_role_relocate_activates_destination_before_retiring_source(app: Application) {
    use orbit_proto::action;

    let state = state(&app).await;
    let agent = state.bus.agent().unwrap();
    relocation_node(agent, "source", "10.0.0.10", "gateway").await;
    relocation_node(agent, "target", "10.0.0.11", "").await;
    agent.hold_kind(action::ROLE_REMOVE);
    let (status, reply) = relocate(&state, "target", "gateway", json!({"force": true})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    agent.wait_for_held_receipt().await;
    assert_eq!(
        db::get_role("target", "gateway")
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
    let done = finished(&state, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert!(db::get_role("source", "gateway").await.unwrap().is_none());
}

#[laravel::test(app = crate::app::testing)]
async fn lan_address_can_be_set_read_and_cleared(app: Application) {
    let state = state(&app).await;
    node("local", &[]).await;
    let (status, res) = patch(&state, "local", json!({"lan_ip": "192.168.6.10"})).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["data"]["lan_ip"], "192.168.6.10");
    assert_eq!(
        db::get_node("local")
            .await
            .unwrap()
            .unwrap()
            .lan_ip
            .as_deref(),
        Some("192.168.6.10")
    );
    let (status, res) = patch(&state, "local", json!({"lan_ip": null})).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert!(res["data"]["lan_ip"].is_null());
}

#[laravel::test(app = crate::app::testing)]
async fn node_add_and_show_round_trip_an_explicit_lan_ip(app: Application) {
    let state = state(&app).await;
    let (status, added) = call(
        &state,
        Method::POST,
        "/api/v1/nodes",
        Some(json!({
            "name": "local-lan-operator", "wireguard_ip": "10.44.0.200", "agent": false,
            "lan_ip": "192.168.6.10"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{added}");
    let (status, shown) = call(
        &state,
        Method::GET,
        "/api/v1/nodes/local-lan-operator",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{shown}");
    assert_eq!(shown["data"]["lan_ip"], "192.168.6.10");
}
