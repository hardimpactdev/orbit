//! `node:update` and `node:role:relocate` handler tests. NATS is not running, so a relocate's role actions fail as for
//! an offline node; the agent paths are proven end to end.

use axum::http::{Method, StatusCode};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use chrono::Utc;
use laravel::Application;
use serde_json::{Value, json};

use crate::api::tests::{HubRequests, TestState, call, state};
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

/// `gone` was removed and `moved` got another address. The strict node may still admit both former ones.
#[laravel::test(app = crate::app::testing)]
async fn a_held_address_is_refused_with_the_nodes_still_waiting(app: Application) {
    let state = state(&app).await;
    let add = async |name: &str, address: &str| {
        let body =
            json!({"name": name, "wireguard_ip": address, "agent": false, "platform": "macos"});
        call(&state, Method::POST, "/api/v1/nodes", Some(body)).await
    };
    for (name, last) in [("strict", 10), ("gone", 11), ("moved", 12), ("laptop", 13)] {
        let (status, body) = add(name, &format!("10.44.0.{last}")).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }
    let strict = orbit_proto::firewall::exposure::Access::Strict;
    fdb::set_access("strict", strict).await.unwrap();
    assert!(db::node_removal::delete("gone", false).await.unwrap());
    let readdress = async |name: &str, address: &str| {
        patch(&state, name, json!({"wireguard_ip": address})).await
    };
    let (status, body) = readdress("moved", "10.44.0.22").await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let managed = json!({
        "name": "next", "host": "10.0.0.7", "wireguard_ip": "10.44.0.11",
        "ssh_host_fingerprint": crate::api::tests::FP,
    });
    let managed = call(&state, Method::POST, "/api/v1/nodes", Some(managed)).await;
    for (address, (status, body)) in [
        ("10.44.0.11", add("next", "10.44.0.11").await),
        ("10.44.0.11", managed),
        ("10.44.0.11", readdress("laptop", "10.44.0.11").await),
        ("10.44.0.12", add("next", "10.44.0.12").await),
        ("10.44.0.12", readdress("laptop", "10.44.0.12").await),
    ] {
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["error"]["code"], "node.wireguard_ip_held");
        let details = json!({"address": address, "waiting_nodes": ["strict"]});
        assert_eq!(body["error"]["details"], details);
    }
    // Nothing changed.
    assert!(db::get_node("next").await.unwrap().is_none());
    let laptop = db::get_node("laptop").await.unwrap().unwrap();
    assert_eq!(laptop.wireguard_ip.as_deref(), Some("10.44.0.13"));
    let (_, operations) = call(&state, Method::GET, "/api/v1/operations", None).await;
    assert_eq!(operations["data"], json!([]));

    // An address in use is another matter.
    for (status, body) in [
        add("next", "10.44.0.10").await,
        readdress("laptop", "10.44.0.22").await,
    ] {
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["error"]["code"], "node.wireguard_ip_taken");
    }
    // Another free address is available meanwhile, and a node takes back its own.
    let (status, body) = add("next", "10.44.0.30").await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    for (name, address) in [("laptop", "10.44.0.31"), ("moved", "10.44.0.12")] {
        let (status, body) = readdress(name, address).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["data"]["wireguard_ip"], address);
    }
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
    let (status, res) = patch(&state, "nicks-ipad", json!({"platform": "ios"})).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["data"]["platform"], "ios");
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
        json!({"dns_server_override": 5}),
        json!({"dns_server_override": "not-an-ip"}),
        json!({"dns_server_override": "8.8.8.8"}),
        json!({"nested_fleet": true}),
        json!({"settings": {"nested_memory_cap_gib": 1025}}),
        json!({"settings": {"task_slots": 0}}),
        json!({"settings": {"task_slots": 65}}),
        json!({"login_user": "root"}),
        json!({"login_user": ""}),
        json!({"login_user": "orbit; id"}),
        json!({"login_user": "$(id)"}),
        json!({"login_user": 5}),
        json!({"settings": {"login_user": "orbit"}}),
        // Terminal has no switch yet.
        json!({"remote_control_terminal": true}),
        json!({"settings": {"remote_control_terminal": true}}),
    ] {
        let (status, res) = patch(&state, "n1", body.clone()).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}: {res}");
        assert_eq!(res["error"]["code"], "validation.failed", "{body}");
    }
    let (status, res) = call(
        &state,
        Method::PATCH,
        "/api/v1/nodes/n1/settings",
        Some(json!({"remote_control_terminal": true})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{res}");
    assert_eq!(db::get_node("n1").await.unwrap().unwrap().login_user, None);
    let (status, res) = patch(&state, "zz", json!({"platform": "linux"})).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(res["error"]["code"], "not_found");
    assert_eq!(crate::api::tests::operation_count().await, 0);
}

#[laravel::test(app = crate::app::testing)]
async fn a_wireguard_key_change_needs_hub_authority(app: Application) {
    let state = state(&app).await;
    node("mac", &[]).await;
    db::access::insert_operator_node("phone", "10.44.0.40", "ios", Utc::now())
        .await
        .unwrap();
    db::access::add_grant("phone", "mac", Utc::now())
        .await
        .unwrap();
    let before = db::get_node("mac").await.unwrap().unwrap();
    let refused = state
        .app
        .request(Method::PATCH, "/api/v1/nodes/mac")
        .with_ip([10, 44, 0, 40])
        .json(json!({"wireguard_public_key": key(7)}))
        .await;
    refused.assert_status(StatusCode::FORBIDDEN);
    let refused: Value = serde_json::from_str(&refused.text()).unwrap();
    assert_eq!(refused["error"]["code"], "node_access.required");
    let after = db::get_node("mac").await.unwrap().unwrap();
    assert_eq!(after.wireguard_public_key, before.wireguard_public_key);
    assert_eq!(crate::api::tests::operation_count().await, 0);
}

/// Every column of the node `name`, `login_user` apart, and that one.
async fn columns(name: &str) -> (String, Option<String>) {
    let names: Vec<String> = db::sql("SELECT name FROM pragma_table_info('nodes') ORDER BY cid")
        .unwrap()
        .select()
        .await
        .unwrap()
        .iter()
        .map(|row| row.try_get(0).unwrap())
        .collect();
    let read = async |value: String| {
        db::sql(format!("SELECT {value} FROM nodes WHERE name = ?1").leak())
            .unwrap()
            .bind(name)
            .scalar::<Option<String>>()
            .await
            .unwrap()
            .flatten()
    };
    let others: Vec<String> = names
        .iter()
        .filter(|column| *column != "login_user")
        .map(|column| format!("'{column}', {column}"))
        .collect();
    let others = read(format!("json_object({})", others.join(", "))).await;
    let login_user = if names.iter().any(|column| column == "login_user") {
        read("login_user".into()).await
    } else {
        None
    };
    (others.unwrap(), login_user)
}

/// The upgrade changes nothing else of a node, and neither does a refused update after it.
#[laravel::test(app = crate::app::testing)]
async fn the_login_user_migration_keeps_every_node_row(app: Application) {
    let state = state(&app).await;
    for undo in [
        "ALTER TABLE nodes DROP COLUMN login_user",
        "DELETE FROM migrations WHERE migration = '2026_12_30_110000_node_login_user'",
    ] {
        assert!(db::sql(undo).unwrap().statement().await.is_ok(), "{undo}");
    }
    let id = orbit_hub_core::node_id::NodeId::new().to_string();
    db::sql(
        "INSERT INTO nodes (id, name, host, wireguard_ip, lan_ip, tags, created_at)
         VALUES (?1, 'kept', '10.0.0.5', '10.44.0.5', '192.168.6.5', '[\"canary\"]', '2026-12-18 00:00:00+00:00')",
    )
    .unwrap()
    .bind(&id)
    .statement()
    .await
    .unwrap();
    let before = columns("kept").await;
    laravel::db::migrate().await.unwrap();
    let migrated = columns("kept").await;
    assert_eq!(migrated, (before.0, None));
    let kept = db::get_node("kept").await.unwrap().unwrap();
    assert_eq!((kept.id.to_string(), kept.login_user), (id, None));

    let (status, res) = patch(
        &state,
        "kept",
        json!({"login_user": "root", "lan_ip": null}),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{res}");
    assert_eq!(columns("kept").await, migrated);
}

#[laravel::test(app = crate::app::testing)]
async fn the_login_user_is_shown_and_changed_with_hub_authority_only(app: Application) {
    let state = state(&app).await;
    let now = Utc::now();
    node("n1", &[]).await;
    db::access::insert_operator_node("phone", "10.44.0.40", "ios", now)
        .await
        .unwrap();
    db::access::add_grant("phone", "n1", now).await.unwrap();
    let shown = async |expected: Value| {
        let (_, one) = call(&state, Method::GET, "/api/v1/nodes/n1", None).await;
        assert_eq!(one["data"].get("login_user"), Some(&expected));
        let (_, list) = call(&state, Method::GET, "/api/v1/nodes", None).await;
        let rows = list["data"].as_array().unwrap();
        let listed = rows.iter().find(|row| row["name"] == "n1").unwrap();
        assert_eq!(listed.get("login_user"), Some(&expected));
    };
    shown(json!(null)).await;
    let (status, res) = patch(&state, "n1", json!({"login_user": "nick"})).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["data"]["login_user"], "nick");
    assert!(res.get("meta").is_none(), "{res}");
    let (_, res) = patch(&state, "n1", json!({"login_user": "nick"})).await;
    assert_eq!(res["meta"]["skipped"], "node.unchanged");

    // A grant to the node changes other things of it, and never this one, not even to the same value.
    for body in [
        json!({"login_user": "phone"}),
        json!({"login_user": "nick"}),
        json!({"login_user": null}),
        json!({"login_user": "phone", "tags": ["canary"]}),
    ] {
        let refused = state
            .app
            .request(Method::PATCH, "/api/v1/nodes/n1")
            .with_ip([10, 44, 0, 40])
            .json(body.clone())
            .await;
        assert_eq!(refused.status(), StatusCode::FORBIDDEN, "{body}");
        let refused: Value = serde_json::from_str(&refused.text()).unwrap();
        assert_eq!(refused["error"]["code"], "node_access.required", "{body}");
    }
    let stored = db::get_node("n1").await.unwrap().unwrap();
    assert_eq!(stored.login_user.as_deref(), Some("nick"));
    assert!(stored.tags.is_empty());

    // Omitted it stays, and null clears it.
    let (status, res) = patch(&state, "n1", json!({"tags": ["canary"]})).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    shown(json!("nick")).await;
    let (status, res) = patch(&state, "n1", json!({"login_user": null})).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert!(res.get("meta").is_none(), "{res}");
    shown(json!(null)).await;
}

/// A node whose agent has connected, at the WireGuard address `address`.
async fn managed(state: &TestState, name: &str, address: &str) -> db::Node {
    node(name, &[]).await;
    db::access::set_address(name, Some(address)).await.unwrap();
    let (nats_key, _) = crate::nats_auth::issue_node_key();
    db::set_nats_key(name, &nats_key).await.unwrap();
    state
        .presence
        .test_heartbeat(name, Utc::now())
        .await
        .unwrap();
    db::get_node(name).await.unwrap().unwrap()
}

/// Refuses the name `new` for `node` with `status` and `code`, and changes nothing.
async fn keeps_its_name(state: &TestState, node: &str, new: &str, status: StatusCode, code: &str) {
    let before = db::get_node(node).await.unwrap().unwrap();
    let (answered, res) = patch(state, node, json!({"name": new})).await;
    assert_eq!(answered, status, "{node} -> {new}: {res}");
    assert_eq!(res["error"]["code"], code, "{node} -> {new}: {res}");
    let after = db::get_node(node).await.unwrap().unwrap();
    assert_eq!(after.id, before.id);
    assert_eq!(after.nats_key, before.nats_key);
}

#[laravel::test(app = crate::app::testing)]
async fn a_managed_node_takes_a_new_name_and_stays_who_it_is(app: Application) {
    let state = state(&app).await;
    let before = managed(&state, "n1", "10.44.0.5").await;
    assert!(
        state
            .node_states
            .accept_order("n1", Some(uuid::Uuid::nil()), 7)
    );
    let connection = state.presence.connection("n1");
    assert!(connection.is_some());

    let (status, res) = patch(&state, "n1", json!({"name": "n9"})).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["data"]["id"], before.id.to_string());
    assert_eq!(res["data"]["name"], "n9");
    assert_eq!(res["data"]["online"], true);
    let after = db::get_node("n9").await.unwrap().unwrap();
    assert_eq!(after.id, before.id);
    assert_eq!(after.nats_key, before.nats_key);
    assert_eq!(after.seal_key, before.seal_key);
    assert_eq!(after.wireguard_ip, before.wireguard_ip);

    // Everything in memory is the node's under its new name, and nothing is left for whoever gets the former one.
    assert_eq!(state.presence.connection("n9"), connection);
    assert!(state.presence.last_agent("n1").is_none());
    assert!(
        !state
            .node_states
            .accept_order("n9", Some(uuid::Uuid::nil()), 7)
    );
    assert!(
        state
            .node_states
            .accept_order("n1", Some(uuid::Uuid::nil()), 1)
    );
    let (status, _) = call(&state, Method::GET, "/api/v1/nodes/n1", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, res) = patch(&state, "n9", json!({"wireguard_public_key": key(2)})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{res}");
    assert_eq!(res["error"]["code"], "node.wireguard_key_managed");
}

/// Another spelling of its own name is a new name too, and nobody else's.
#[laravel::test(app = crate::app::testing)]
async fn a_node_can_change_the_spelling_of_its_name(app: Application) {
    let state = state(&app).await;
    let before = managed(&state, "n1", "10.44.0.5").await;
    let (status, res) = patch(&state, "n1", json!({"name": "N1"})).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(db::node_ids::require("N1").await.unwrap(), before.id);
    assert!(state.presence.is_online("N1"));
}

/// The Hub's environment names its serving node, with and without an agent.
#[laravel::test(app = crate::app::testing)]
async fn the_serving_node_keeps_its_name(app: Application) {
    use crate::api::tests::SERVING_NODE;
    let state = state(&app).await;
    let refused = (StatusCode::CONFLICT, "node.serving_host");
    keeps_its_name(&state, SERVING_NODE, "hub", refused.0, refused.1).await;
    crate::presence::test_heartbeat(SERVING_NODE, Utc::now())
        .await
        .unwrap();
    keeps_its_name(&state, SERVING_NODE, "hub", refused.0, refused.1).await;
}

#[laravel::test(app = crate::app::testing)]
async fn a_node_whose_agent_still_has_a_name_keeps_it(app: Application) {
    use crate::db::node_wire::{Phase, test_legacy};
    let state = state(&app).await;
    let node = managed(&state, "n1", "10.44.0.5").await;
    let conflict = StatusCode::CONFLICT;
    for phase in [None, Some(Phase::Migrating), Some(Phase::CuttingOver)] {
        test_legacy("n1", phase).await;
        keeps_its_name(&state, "n1", "n9", conflict, "node.identity_not_migrated").await;
        assert!(state.presence.is_online("n1"));
    }
    assert!(
        db::node_wire::finish_cutover(node.id, "n1").await.unwrap(),
        "the agent came as its identity"
    );
    let (status, res) = patch(&state, "n1", json!({"name": "n9"})).await;
    assert_eq!(status, StatusCode::OK, "{res}");
}

#[laravel::test(app = crate::app::testing)]
async fn the_wireguard_hub_and_a_node_that_goes_keep_their_names(app: Application) {
    let state = state(&app).await;
    managed(&state, "n1", "10.44.0.5").await;
    let conflict = StatusCode::CONFLICT;
    for status in ["active", "pending", "failed"] {
        db::set_role("n1", "vpn", status, Utc::now()).await.unwrap();
        keeps_its_name(&state, "n1", "n9", conflict, "node.vpn_hub").await;
    }
    db::sql("DELETE FROM node_roles")
        .unwrap()
        .statement()
        .await
        .unwrap();
    vpn_domain().await;
    db::sql("UPDATE vpn SET hub_node = (SELECT id FROM nodes WHERE name = 'n1')")
        .unwrap()
        .statement()
        .await
        .unwrap();
    keeps_its_name(&state, "n1", "n9", conflict, "node.vpn_hub").await;
    db::sql("UPDATE vpn SET hub_node = NULL")
        .unwrap()
        .statement()
        .await
        .unwrap();
    let refused = db::node_removal::claim("n1", false, Utc::now())
        .await
        .unwrap();
    assert!(refused.is_none());
    keeps_its_name(&state, "n1", "n9", conflict, "node.removing").await;
}

/// Ends `op` as its job would.
async fn ends(mut op: db::Operation) {
    crate::operations::conclude(&mut op, Ok(json!({})));
    db::finish_operation(&op).await.unwrap();
}

/// The VPN settings with the domain `mesh`.
async fn vpn_domain() {
    db::sql(
        "INSERT INTO vpn (id, address, listen_port, domain, imported_domains, updated_at)
         VALUES (1, '10.44.0.1/24', 51820, 'mesh', '[]', '2026-01-01T00:00:00Z')",
    )
    .unwrap()
    .statement()
    .await
    .unwrap();
}

#[laravel::test(app = crate::app::testing)]
async fn a_name_that_something_else_has_is_refused(app: Application) {
    let state = state(&app).await;
    managed(&state, "n1", "10.44.0.5").await;
    node("web", &[]).await;
    vpn_domain().await;
    let taken = StatusCode::UNPROCESSABLE_ENTITY;
    for name in ["web", "WEB"] {
        keeps_its_name(&state, "n1", name, taken, "validation.failed").await;
    }
    let conflict = StatusCode::CONFLICT;
    for name in ["Hub", orbit_proto::LEGACY_HUB_ROLE] {
        keeps_its_name(&state, "n1", name, conflict, "node.name_reserved").await;
    }
    db::vpn::insert_peer(
        &db::vpn::Peer {
            name: "Phone".into(),
            address: "10.44.0.90".parse().unwrap(),
            public_key: key(5),
        },
        Utc::now(),
    )
    .await
    .unwrap();
    for (n, domain) in ["plain", "under.mesh", "*.below", "*.deep.mesh"]
        .iter()
        .enumerate()
    {
        db::sql(
            "INSERT INTO routes (node, domain, publication, status, created_at, updated_at)
             VALUES ((SELECT id FROM nodes WHERE name = 'web'), ?1, 'private', 'active', ?2, ?2)",
        )
        .unwrap()
        .bind(*domain)
        .bind(format!("2026-01-01 00:00:0{n}+00:00"))
        .statement()
        .await
        .unwrap();
    }
    for (kind, name, address) in [
        ("record", "nas.mesh", "10.44.0.91"),
        ("suffix", "lab", "10.44.0.91"),
        // It already answers with the node itself.
        ("record", "free.mesh", "10.44.0.5"),
    ] {
        db::sql("INSERT INTO private_dns_records (kind, name, address, requester) VALUES (?1, ?2, ?3, '')")
            .unwrap()
            .bind(kind)
            .bind(name)
            .bind(address)
            .statement()
            .await
            .unwrap();
    }
    for name in ["phone", "plain", "Under", "below", "deep", "nas", "lab"] {
        keeps_its_name(&state, "n1", name, conflict, "node.name_conflict").await;
    }
    let (status, res) = patch(&state, "n1", json!({"name": "free"})).await;
    assert_eq!(status, StatusCode::OK, "{res}");
}

/// A name that the publisher would leave out of the private DNS is none for a node, with and without a VPN.
#[laravel::test(app = crate::app::testing)]
async fn a_name_that_the_private_dns_cannot_have_is_refused(app: Application) {
    let state = state(&app).await;
    managed(&state, "n1", "10.44.0.5").await;
    let refused = (StatusCode::UNPROCESSABLE_ENTITY, "validation.failed");
    for vpn in [false, true] {
        if vpn {
            vpn_domain().await;
        }
        for name in ["worker_2", "-edge", "edge-", "_", &"a".repeat(64)] {
            keeps_its_name(&state, "n1", name, refused.0, refused.1).await;
        }
    }
    // A label alone can be long enough for the whole name to be too long.
    let domain = [63, 63, 62].map(|length| "d".repeat(length)).join(".");
    db::sql("UPDATE vpn SET domain = ?1")
        .unwrap()
        .bind(domain)
        .statement()
        .await
        .unwrap();
    keeps_its_name(&state, "n1", &"a".repeat(63), refused.0, refused.1).await;
    db::sql("UPDATE vpn SET domain = 'mesh'")
        .unwrap()
        .statement()
        .await
        .unwrap();
    let (status, res) = patch(&state, "n1", json!({"name": "Worker-2"})).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let settings = db::vpn::settings().await.unwrap().unwrap();
    let zone = crate::vpn::canonical_zone(&settings, None).await.unwrap();
    for name in ["worker-2.mesh", "site.Worker-2.mesh"] {
        let answer = zone.answer(name, true, [10, 44, 0, 9].into());
        let own = crate::vpn::zone::Answer::Address([10, 44, 0, 5].into());
        assert_eq!(answer, own, "{name}");
    }
}

/// With a new address the sessions end before the change is saved, so a name that is another's in the zone is refused before that.
#[laravel::test(app = crate::app::testing)]
async fn a_name_of_another_owner_is_refused_before_the_sessions_end(app: Application) {
    let state = state(&app).await;
    let before = managed(&state, "n1", "10.44.0.5").await;
    db::node_settings::set_platform("n1", "macos")
        .await
        .unwrap();
    node("services", &["websocket"]).await;
    db::access::set_address("services", Some("10.44.0.6"))
        .await
        .unwrap();
    vpn_domain().await;
    db::sql("UPDATE vpn SET domain = 'orbit'")
        .unwrap()
        .statement()
        .await
        .unwrap();
    for (name, address, code) in [
        ("reverb", "10.44.0.8", "node.name_conflict"),
        ("free", "10.44.0.6", "node.wireguard_ip_taken"),
    ] {
        let body = json!({"name": name, "wireguard_ip": address});
        let (status, res) = patch(&state, "n1", body).await;
        assert_eq!(status, StatusCode::CONFLICT, "{res}");
        assert_eq!(res["error"]["code"], code, "{res}");
    }
    assert!(!state.bus_access.barred().contains_key(&before.id));
    let kept = db::get_node("n1").await.unwrap().unwrap();
    assert_eq!(kept.wireguard_ip, before.wireguard_ip);
    // The holder of the role may have the name of its role.
    let (status, res) = patch(&state, "services", json!({"name": "reverb"})).await;
    assert_eq!(status, StatusCode::OK, "{res}");
}

#[laravel::test(app = crate::app::testing)]
async fn open_work_keeps_the_name_it_was_given(app: Application) {
    let state = state(&app).await;
    managed(&state, "n1", "10.44.0.5").await;
    node("n2", &[]).await;
    let busy = (StatusCode::CONFLICT, "operation.target_busy");
    // On the node or with it in its input, waiting or running.
    for (on, input) in [
        ("n1", json!({})),
        ("n2", json!({"worker_node": "n1"})),
        ("n2", json!({"nodes": ["n2", "n1"]})),
        ("n2", json!({"plan": {"left": ["n1"]}})),
    ] {
        for waiting in [true, false] {
            let op = if waiting {
                crate::operations::record_waiting(on, "node.action", input.clone()).await
            } else {
                crate::operations::record(on, "node.action", input.clone()).await
            };
            let op = op.unwrap();
            keeps_its_name(&state, "n1", "n9", busy.0, busy.1).await;
            ends(op).await;
        }
    }
    crate::operations::record("n2", "node.action", json!({"worker_node": "n2"}))
        .await
        .unwrap();
    let (status, res) = patch(&state, "n1", json!({"name": "n9"})).await;
    assert_eq!(status, StatusCode::OK, "work on another node: {res}");
}

/// An Operation that is admitted beside a rename comes before it, and refuses it, or after it, and does not find the node under
/// its former name. It never runs on a node that has the name by then.
#[laravel::test(app = crate::app::testing)]
async fn an_operation_and_a_rename_never_pass_each_other(app: Application) {
    let state = state(&app).await;
    let node = managed(&state, "n1", "10.44.0.5").await;
    // The rename passed its first checks, and waits for an event that is being taken in.
    let event = state.presence.names().await;
    let rename = patch(&state, "n1", json!({"name": "n9", "tags": ["late"]}));
    let admission = async {
        while !state.locks.has_node_claim(node.id) {
            tokio::task::yield_now().await;
        }
        // Whoever asks next waits behind the rename once that waits.
        let short = std::time::Duration::from_millis(20);
        while let Ok(names) = tokio::time::timeout(short, state.presence.names()).await {
            drop(names);
        }
        let input = json!({"worker_node": "n1"});
        let op = crate::operations::record("n1", "node.action", input).await;
        drop(event);
        op.unwrap()
    };
    let ((status, res), op) = tokio::join!(rename, admission);
    assert_eq!(status, StatusCode::CONFLICT, "{res}");
    assert_eq!(res["error"]["code"], "operation.target_busy");
    let kept = db::get_node("n1").await.unwrap().unwrap();
    assert!(kept.tags.is_empty(), "a refused rename saves nothing else");
    assert!(state.presence.is_online("n1"));
    assert!(state.presence.last_agent("n9").is_none());

    ends(op).await;
    let (status, res) = patch(&state, "n1", json!({"name": "n9"})).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    for (on, input) in [("n1", json!({})), ("n9", json!({"worker_node": "n1"}))] {
        let late = crate::operations::record(on, "node.action", input).await;
        let late = crate::api::ApiError::from(late.unwrap_err());
        assert_eq!(
            (late.status(), late.code),
            (StatusCode::NOT_FOUND, "not_found")
        );
    }
}

/// While `orbit-hub hub-rename` holds a name, no enrollment and no rename gives it to another node.
#[laravel::test(app = crate::app::testing)]
async fn a_name_the_hubs_node_may_need_back_is_refused(app: Application) {
    use crate::api::tests::SERVING_NODE;
    let state = state(&app).await;
    node("ipad", &[]).await;
    db::hub_rename::begin(SERVING_NODE, "hub").await.unwrap();
    let device =
        json!({"name": "hub", "agent": false, "platform": "ipados", "wireguard_ip": "10.44.0.77"});
    let managed = json!({"name": "hub", "host": "10.0.0.7", "wireguard_ip": "10.44.0.78",
        "ssh_host_fingerprint": "SHA256:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"});
    for (method, path, body) in [
        (Method::POST, "/api/v1/nodes", device.clone()),
        (Method::POST, "/api/v1/nodes", managed),
        (Method::PATCH, "/api/v1/nodes/ipad", json!({"name": "Hub"})),
    ] {
        let (status, res) = call(&state, method, path, Some(body)).await;
        assert_eq!(status, StatusCode::CONFLICT, "{res}");
        assert_eq!(res["error"]["code"], "node.name_reserved", "{res}");
    }
    let refused = crate::operations::record(SERVING_NODE, "tool.install", json!({}))
        .await
        .unwrap_err();
    let refused = crate::api::ApiError::from(refused);
    assert!(format!("{refused:?}").contains("hub_rename.in_progress"));
    db::hub_rename::finish().await.unwrap();
    let (status, res) = call(&state, Method::POST, "/api/v1/nodes", Some(device)).await;
    assert_eq!(status, StatusCode::CREATED, "{res}");
}

#[laravel::test(app = crate::app::testing)]
async fn a_managed_node_after_credential_rotation_keeps_its_platform_and_can_be_renamed(
    app: Application,
) {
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

    let (status, res) = patch(&state, "n1", json!({"platform": "macos"})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{res}");
    assert_eq!(res["error"]["code"], "node.platform_managed");
    let (status, res) = patch(&state, "n1", json!({"name": "n9"})).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let current = db::get_node("n9").await.unwrap().unwrap();
    assert_eq!(current.nats_key, rotated.nats_key);
    assert_eq!(current.platform, "linux");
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

/// The ports of a node's own Mailpit, stored before the fleet one: never shown, and kept for the node until it switches.
#[laravel::test(app = crate::app::testing)]
async fn node_settings_hide_the_retired_mailpit_ports_and_keep_them_for_the_node(app: Application) {
    let state = state(&app).await;
    node("beast", &["app-dev"]).await;
    let stored = |http| orbit_proto::RoleSettings {
        caddy_http_port: Some(http),
        mailpit_smtp_port: Some(1125),
        mailpit_ui_port: Some(8125),
        ..Default::default()
    };
    db::node_settings::set_settings("beast", &stored(8480))
        .await
        .unwrap();
    let (status, res) = patch(
        &state,
        "beast",
        json!({"settings": {"caddy_http_port": 8481}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(
        res["data"]["settings"],
        json!({"caddy_http_port": 8481, "remote_control_terminal": false})
    );
    let beast = db::get_node("beast").await.unwrap().unwrap();
    assert_eq!(beast.settings, stored(8481));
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
                "instance_project": "alt-instances",
                "instance_pool": "alt-instances",
                "zfs_parent_dataset": "fast",
                "zfs_arc_max": 16_466_888_192_u64,
                "release_pool_size": 5_368_709_120_u64
            }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["data"]["settings"]["caddy_http_port"], 8480);
    assert_eq!(res["data"]["settings"]["caddy_https_port"], 8444);
    assert_eq!(res["data"]["settings"]["instance_project"], "alt-instances");
    assert_eq!(res["data"]["settings"]["zfs_parent_dataset"], "fast");
    assert_eq!(res["data"]["settings"]["zfs_arc_max"], 16_466_888_192_u64);
    assert_eq!(
        res["data"]["settings"]["release_pool_size"],
        5_368_709_120_u64
    );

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
        json!({"settings": {"linux_architecture": "aarch64"}}),
        json!({"settings": {"mailpit_smtp_port": 1125}}),
        json!({"settings": {"mailpit_ui_port": null}}),
        json!({"settings": {"caddy_http_port": 8444}}),
        json!({"settings": {"instance_project": "default"}}),
        json!({"settings": {"zfs_parent_dataset": "/fast"}}),
        json!({"settings": {"zfs_arc_max": 100}}),
        json!({"settings": {"release_pool_size": 512 * 1024 * 1024_u64}}),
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

    // Live-tunable settings (Caddy ports, ZFS ARC cap, release_pool_size, null to clear) still update while app-dev is active.
    let (status, res) = patch(
        &state,
        "beast",
        json!({"settings": {"caddy_http_port": 8481, "zfs_arc_max": null, "release_pool_size": 1_073_741_824_u64}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["data"]["settings"]["caddy_http_port"], 8481);
    assert!(res["data"]["settings"].get("zfs_arc_max").is_none());
    assert_eq!(
        res["data"]["settings"]["release_pool_size"],
        1_073_741_824_u64
    );
}

/// `nested_fleet` turns on while app-dev is active, and is refused off until app-dev goes.
#[laravel::test(app = crate::app::testing)]
async fn max_concurrent_vms_is_one_or_two_on_a_macos_node_and_defaults_to_two(app: Application) {
    let state = state(&app).await;
    node("nick", &[]).await;
    node("beast", &["app-dev"]).await;
    db::node_settings::set_platform("nick", "macos")
        .await
        .unwrap();
    let cap = |node: &'static str, value: Value| {
        let state = &state;
        async move {
            call(
                state,
                Method::PATCH,
                &format!("/api/v1/nodes/{node}/settings"),
                Some(json!({"max_concurrent_vms": value})),
            )
            .await
        }
    };

    // Unset, a macOS node uses two; one and two are stored, and the setting needs no converge to take effect.
    let (_, shown) = call(&state, Method::GET, "/api/v1/nodes/nick", None).await;
    assert_eq!(shown["data"]["settings"].get("max_concurrent_vms"), None);
    for value in [1, 2] {
        let (status, res) = cap("nick", json!(value)).await;
        assert_eq!(status, StatusCode::OK, "{res}");
        assert_eq!(res["data"]["settings"]["max_concurrent_vms"], value);
    }
    let (status, res) = cap("nick", json!(2)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["meta"]["skipped"], "node.unchanged");
    let (status, res) = cap("nick", Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["data"]["settings"].get("max_concurrent_vms"), None);

    // Anything else, and any value on a node that is not macOS, is a validation failure that changes nothing.
    for bad in [
        json!(0),
        json!(3),
        json!(-1),
        json!(1.5),
        json!("2"),
        json!(true),
    ] {
        let (status, res) = cap("nick", bad.clone()).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{bad}: {res}");
        assert_eq!(res["error"]["code"], "validation.failed", "{bad}");
    }
    let (status, res) = cap("beast", json!(1)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{res}");
    assert_eq!(res["error"]["code"], "validation.failed");
    let (_, shown) = call(&state, Method::GET, "/api/v1/nodes/nick", None).await;
    assert_eq!(shown["data"]["settings"].get("max_concurrent_vms"), None);
}

#[laravel::test(app = crate::app::testing)]
async fn nested_fleet_turns_on_with_app_dev_and_stays_on_while_it_is_active(app: Application) {
    let state = state(&app).await;
    node("beast", &["app-dev"]).await;
    let (status, res) = patch(
        &state,
        "beast",
        json!({"settings": {"nested_fleet": "yes"}}),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{res}");
    let (status, res) = patch(
        &state,
        "beast",
        json!({"settings": {"nested_fleet_source": "default/orbit-base"}}),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{res}");
    let (status, res) = patch(&state, "beast", json!({"settings": {"nested_fleet": true, "nested_fleet_source": "orbit-instances-nested/orbit-base"}})).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["data"]["settings"]["nested_fleet"], true);
    assert_eq!(
        res["data"]["settings"]["nested_fleet_source"],
        "orbit-instances-nested/orbit-base"
    );
    for off in [json!(false), Value::Null] {
        let (status, res) =
            patch(&state, "beast", json!({"settings": {"nested_fleet": off}})).await;
        assert_eq!(status, StatusCode::CONFLICT, "{res}");
        assert_eq!(res["error"]["code"], "node.role_active");
    }
}

#[laravel::test(app = crate::app::testing)]
async fn nested_memory_cap_is_a_nullable_node_setting(app: Application) {
    let state = state(&app).await;
    node("sabre", &["app-dev"]).await;
    let cap = async |value: Value| {
        call(
            &state,
            Method::PATCH,
            "/api/v1/nodes/sabre/settings",
            Some(json!({"nested_memory_cap_gib":value})),
        )
        .await
    };
    let (status, body) = cap(json!(10)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["settings"]["nested_memory_cap_gib"], 10);
    for value in [
        json!(0),
        json!(-1),
        json!(10.5),
        json!(1025),
        json!("10GiB"),
        json!(true),
    ] {
        let (status, body) = cap(value).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(body["error"]["code"], "validation.failed");
    }
    let (_, body) = patch(&state, "sabre", json!({"settings":{"nested_fleet":true}})).await;
    assert_eq!(body["data"]["settings"]["nested_memory_cap_gib"], 10);
    let (status, body) = cap(Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        body["data"]["settings"]
            .get("nested_memory_cap_gib")
            .is_none()
    );
    assert_eq!(body["data"]["settings"]["nested_fleet"], true);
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
        runtimes: None,
        mail: None,
        conn_server: None,
        host_conn_server: None,
        provider_clis: None,
        fleet_root_ca: None,
        hub_key: None,
        hub_url: None,
        transport_ports: None,
        firewall: None,
        firewall_stale: false,
        firewall_conflict: false,
        agent_roles: Default::default(),
    };
    let mut observed = orbit_proto::state::NodeState {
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
        node: "beast".into(),
        observed_at: Utc::now(),
        tool_names: Default::default(),
        tool_updates: Default::default(),
        tool_updates_checked_at: None,
        packages: Default::default(),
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
        runtimes: None,
        development_mail: None,
        conn_server: None,
        conn_server_observation: None,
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

#[laravel::test(app = crate::app::testing)]
async fn doctor_and_node_status_report_the_latest_reboot_flag(app: Application) {
    let test = state(&app).await;
    node("beast", &[]).await;
    let observed = orbit_proto::state::NodeState {
        provider_clis: None,
        apt_auto_upgrades_disabled: None,
        fleet_root_ca_sha256: None,
        reboot_required: true,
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
        node: "beast".into(),
        observed_at: Utc::now(),
        tool_names: Default::default(),
        tool_updates: Default::default(),
        tool_updates_checked_at: None,
        packages: Default::default(),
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
        runtimes: None,
        development_mail: None,
        conn_server: None,
        conn_server_observation: None,
        bridge_address: None,
        apt_repositories: Default::default(),
        firewall: None,
    };

    let app_state = app.resolve::<crate::AppState>().await;
    for flag in [true, false] {
        let mut report = observed.clone();
        report.reboot_required = flag;
        report.conn_server_observation = flag.then(|| {
            serde_json::from_value(json!({
                "install": "unknown", "problem": "permission_denied"
            }))
            .unwrap()
        });
        app_state.node_states.record(report, Utc::now());
        for path in ["/api/v1/nodes/beast", "/api/v1/nodes/beast/doctor"] {
            let (status, reply) = call(&test, Method::GET, path, None).await;
            assert_eq!(status, StatusCode::OK, "{reply}");
            assert_eq!(reply["data"]["reboot_required"], flag);
            assert_eq!(
                reply["data"]
                    .get("conn_server_problem")
                    .and_then(Value::as_str),
                flag.then_some("permission_denied")
            );
            assert_eq!(reply["data"].get("kernel"), Some(&Value::Null));
            // No live presence heartbeat: the fresh report's network health is unknown, not failing.
            for signal in ["wireguard", "broker"] {
                assert_eq!(reply["data"][signal]["status"], "unknown", "{reply}");
                assert_eq!(reply["data"][signal]["reason"], "offline", "{reply}");
            }
            assert_eq!(
                reply["data"]["broker"]["configured_target"],
                crate::converge::broker_target(app_state.broker.agent_url()).unwrap()
            );
        }
    }

    // A cached Linux report cannot describe an operator or a Mac using the same node name.
    let mut report = observed;
    report.kernel = Some(orbit_proto::state::KernelObservation {
        running_release: Some("6.8.0-85-generic".into()),
        ..Default::default()
    });
    app_state.node_states.record(report, Utc::now());
    for (platform, agent) in [("macos", 1), ("linux", 0)] {
        db::sql("UPDATE nodes SET platform = ?1, agent = ?2 WHERE name = 'beast'")
            .unwrap()
            .bind(platform)
            .bind(agent)
            .statement()
            .await
            .unwrap();
        let (status, reply) = call(&test, Method::GET, "/api/v1/nodes/beast", None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(reply["data"].get("kernel"), Some(&Value::Null));
        if agent == 0 {
            assert_eq!(reply["data"]["broker"]["reason"], "agentless", "{reply}");
            assert_eq!(reply["data"]["wireguard"]["reason"], "agentless", "{reply}");
        }
    }
}

#[laravel::test(app = crate::app::testing)]
async fn node_show_reports_each_machines_active_provider_clis_and_marks_old_reports(
    app: Application,
) {
    use orbit_proto::provider_cli::{INSTALL_FAILED, Report};
    let test = state(&app).await;
    node("beast", &["app-dev"]).await;
    let observed = orbit_proto::state::NodeState {
        development_mail: None,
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
        node: "beast".into(),
        observed_at: Utc::now(),
        tool_names: Default::default(),
        tool_updates: Default::default(),
        tool_updates_checked_at: None,
        packages: Default::default(),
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
        runtimes: None,
        conn_server: None,
        conn_server_observation: None,
        bridge_address: None,
        apt_repositories: Default::default(),
        firewall: None,
    };
    let approved = orbit_proto::provider_cli::ApprovedSet::core().without_linux_arm64();
    let app_state = app.resolve::<crate::AppState>().await;
    let mut report = observed;
    let mut active = approved.versions();
    active.insert("claude".into(), "0.0.1".into());
    report.provider_clis = Some(Report {
        approved: Some(approved.digest()),
        held: None,
        active: active.clone(),
        failed: Some(INSTALL_FAILED.into()),
        host: Some(orbit_proto::provider_cli::HostUse::Managed),
    });
    app_state.node_states.record(report, Utc::now());
    let show = async || {
        let (status, reply) = call(&test, Method::GET, "/api/v1/nodes/beast", None).await;
        assert_eq!(status, StatusCode::OK, "{reply}");
        reply["data"]["provider_clis"].clone()
    };
    let clis = show().await;
    assert_eq!(clis["state"], "failed");
    assert_eq!(clis["active"], json!(active));
    assert_eq!(clis["approved"], json!(approved.versions()));
    assert_eq!(clis["error_code"], INSTALL_FAILED);
    assert_eq!(clis["host"], "managed");
    assert_eq!(clis["possibly_outdated"], false);
    // An offline machine keeps showing its last report, marked as possibly old.
    crate::presence::test_seen("beast", "0.1.0", Utc::now() - chrono::TimeDelta::minutes(5))
        .await
        .unwrap();
    let clis = show().await;
    assert_eq!(clis["state"], "failed");
    assert_eq!(clis["possibly_outdated"], true);
}

#[laravel::test(app = crate::app::testing)]
async fn varnish_role_settings_validate_update_and_clear(app: Application) {
    let s = state(&app).await;
    node("edge", &["ingress"]).await;

    let (st, reply) = call(
        &s,
        Method::PATCH,
        "/api/v1/nodes/edge/settings",
        Some(json!({
            "varnish_port": 16181,
            "varnish_admin_port": 16182,
            "varnish_origin_port": 16183,
            "varnish_memory_mb": 256,
            "varnish_ignore_cookies": ["_ga", "_ga_*", "cookie.consent"],
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{reply}");
    assert_eq!(reply["data"]["settings"]["varnish_port"], 16181);
    assert_eq!(reply["data"]["settings"]["varnish_admin_port"], 16182);
    assert_eq!(reply["data"]["settings"]["varnish_origin_port"], 16183);
    assert_eq!(reply["data"]["settings"]["varnish_memory_mb"], 256);
    assert_eq!(
        reply["data"]["settings"]["varnish_ignore_cookies"],
        json!(["_ga", "_ga_*", "cookie.consent"])
    );

    // Explicit empty array is allowed (strictly pass on any Cookie header).
    let (st, reply) = call(
        &s,
        Method::PATCH,
        "/api/v1/nodes/edge/settings",
        Some(json!({"varnish_ignore_cookies": []})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{reply}");
    assert_eq!(
        reply["data"]["settings"]["varnish_ignore_cookies"],
        json!([])
    );

    // Colliding Varnish ports, out-of-range memory, and invalid cookie patterns are rejected with 422.
    for bad in [
        json!({"varnish_port": 16182}),
        json!({"varnish_origin_port": 16181}),
        json!({"varnish_memory_mb": 8}),
        json!({"varnish_memory_mb": 8192}),
        json!({"varnish_ignore_cookies": ["*"]}),
        json!({"varnish_ignore_cookies": ["bad;cookie"]}),
        json!({"varnish_ignore_cookies": [123]}),
        json!({"varnish_ignore_cookies": "not-an-array"}),
    ] {
        let (st, reply) = call(
            &s,
            Method::PATCH,
            "/api/v1/nodes/edge/settings",
            Some(bad.clone()),
        )
        .await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{bad}: {reply}");
    }

    // Passing null clears the overrides back to defaults.
    let (st, reply) = call(
        &s,
        Method::PATCH,
        "/api/v1/nodes/edge/settings",
        Some(json!({
            "varnish_port": null,
            "varnish_admin_port": null,
            "varnish_origin_port": null,
            "varnish_memory_mb": null,
            "varnish_ignore_cookies": null,
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{reply}");
    assert_eq!(
        reply["data"]["settings"],
        json!({"remote_control_terminal": false})
    );
}

#[laravel::test(app = crate::app::testing)]
async fn linux_task_node_settings_validate_persist_clear_and_keep_zero_drift(app: Application) {
    let s = state(&app).await;
    node("dev-linux", &["app-dev"]).await;
    node("nick-mac", &[]).await;
    node("nick-ipad", &[]).await;
    db::node_settings::set_platform("nick-mac", "macos")
        .await
        .unwrap();
    db::node_settings::set_platform("nick-ipad", "ipados")
        .await
        .unwrap();

    let patch_settings = |name: &'static str, body: Value| {
        let s = &s;
        async move {
            call(
                s,
                Method::PATCH,
                &format!("/api/v1/nodes/{name}/settings"),
                Some(body),
            )
            .await
        }
    };

    // Initial readback has neither field set.
    let (st, shown) = call(&s, Method::GET, "/api/v1/nodes/dev-linux", None).await;
    assert_eq!(st, StatusCode::OK, "{shown}");
    assert_eq!(shown["data"]["settings"].get("task_instances"), None);
    assert_eq!(shown["data"]["settings"].get("task_slots"), None);

    // Partial updates set task_instances and task_slots independently on Linux via both endpoints.
    let (st, reply) = patch_settings("dev-linux", json!({"task_instances": true})).await;
    assert_eq!(st, StatusCode::OK, "{reply}");
    assert_eq!(reply["data"]["settings"]["task_instances"], true);
    assert_eq!(reply["data"]["settings"].get("task_slots"), None);

    let (st, reply) = patch(&s, "dev-linux", json!({"settings": {"task_slots": 6}})).await;
    assert_eq!(st, StatusCode::OK, "{reply}");
    assert_eq!(reply["data"]["settings"]["task_instances"], true);
    assert_eq!(reply["data"]["settings"]["task_slots"], 6);

    // Boundary values 1 and 64 are valid, and repeating the same value reports node.unchanged.
    for slots in [1, 64] {
        let (st, reply) = patch_settings("dev-linux", json!({"task_slots": slots})).await;
        assert_eq!(st, StatusCode::OK, "{reply}");
        assert_eq!(reply["data"]["settings"]["task_slots"], slots);
    }
    let (st, reply) = patch_settings("dev-linux", json!({"task_slots": 64})).await;
    assert_eq!(st, StatusCode::OK, "{reply}");
    assert_eq!(reply["meta"]["skipped"], "node.unchanged");

    // Invalid bounds and wrong JSON types are refused with 422 without mutating stored settings.
    for bad in [
        json!({"task_slots": 0}),
        json!({"task_slots": 65}),
        json!({"task_slots": 70000}),
        json!({"task_slots": -1}),
        json!({"task_slots": 2.5}),
        json!({"task_slots": "4"}),
        json!({"task_slots": true}),
        json!({"task_slots": []}),
        json!({"task_instances": "true"}),
        json!({"task_instances": 1}),
        json!({"task_instances": {}}),
    ] {
        let (st, reply) = patch_settings("dev-linux", bad.clone()).await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{bad}: {reply}");
        assert_eq!(reply["error"]["code"], "validation.failed", "{bad}");
    }
    let stored = db::get_node("dev-linux").await.unwrap().unwrap();
    assert_eq!(stored.settings.task_instances, Some(true));
    assert_eq!(stored.settings.task_slots, Some(64));

    // RoleSettings::digest() and converge::plan show zero drift when task_instances/task_slots are set.
    assert_eq!(
        stored.settings.digest(),
        orbit_proto::RoleSettings::default().digest()
    );
    let desired = crate::converge::Desired {
        roles: vec!["app-dev".into()],
        tools: vec![],
        role_settings: stored.settings.digest(),
        pki: None,
        runtimes: None,
        mail: None,
        conn_server: None,
        host_conn_server: None,
        provider_clis: None,
        fleet_root_ca: None,
        hub_key: None,
        hub_url: None,
        transport_ports: None,
        firewall: None,
        firewall_stale: false,
        firewall_conflict: false,
        agent_roles: Default::default(),
    };
    let observed = orbit_proto::state::NodeState {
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
        node: "dev-linux".into(),
        observed_at: Utc::now(),
        tool_names: Default::default(),
        tool_updates: Default::default(),
        tool_updates_checked_at: None,
        packages: Default::default(),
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
        role_settings: Some(orbit_proto::RoleSettings::default().digest()),
        pki: None,
        runtimes: None,
        development_mail: None,
        conn_server: None,
        conn_server_observation: None,
        bridge_address: None,
        apt_repositories: Default::default(),
        firewall: None,
    };
    let plan = crate::converge::plan(&desired, Some(&observed), None, false);
    assert!(
        plan.roles.is_empty(),
        "expected no converge drift: {plan:?}"
    );

    // Clearing one field with null leaves the other intact.
    let (st, reply) = patch_settings("dev-linux", json!({"task_slots": null})).await;
    assert_eq!(st, StatusCode::OK, "{reply}");
    assert_eq!(reply["data"]["settings"]["task_instances"], true);
    assert_eq!(reply["data"]["settings"].get("task_slots"), None);

    for value in [json!(-1001), json!(1001), json!(0.5), json!("1")] {
        assert_eq!(
            patch_settings("nick-mac", json!({"task_priority":value}))
                .await
                .0,
            StatusCode::UNPROCESSABLE_ENTITY
        );
    }
    for value in [json!(true), json!(false), Value::Null] {
        let (st, reply) = patch_settings(
            "nick-mac",
            json!({"task_instances":value,"task_priority":-1000}),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{reply}");
        assert_eq!(reply["data"]["settings"]["task_instances"], value);
        assert_eq!(reply["data"]["settings"]["task_priority"], -1000);
    }
    for platform_node in ["nick-mac", "nick-ipad"] {
        for body in [
            json!({"task_instances": true}),
            json!({"task_instances": false}),
            json!({"task_slots": 4}),
        ] {
            if platform_node == "nick-mac" && body.get("task_instances").is_some() {
                continue;
            }
            let (st, reply) = patch_settings(platform_node, body.clone()).await;
            assert_eq!(
                st,
                StatusCode::UNPROCESSABLE_ENTITY,
                "{platform_node} settings {body}: {reply}"
            );
            assert_eq!(reply["error"]["code"], "validation.failed");

            let (st, reply) = patch(&s, platform_node, json!({"settings": body})).await;
            assert_eq!(
                st,
                StatusCode::UNPROCESSABLE_ENTITY,
                "{platform_node} update {body}: {reply}"
            );
            assert_eq!(reply["error"]["code"], "validation.failed");

            let (st, reply) = call(
                &s,
                Method::POST,
                &format!("/api/v1/nodes/{platform_node}/roles"),
                Some(json!({"role": "app-dev", "settings": body})),
            )
            .await;
            assert_eq!(
                st,
                StatusCode::UNPROCESSABLE_ENTITY,
                "{platform_node} role:add {body}: {reply}"
            );
        }
        let unchanged = db::get_node(platform_node).await.unwrap().unwrap();
        assert_eq!(unchanged.settings.task_instances, None);
        assert_eq!(unchanged.settings.task_slots, None);
    }

    // Switching an unmanaged Linux node to macOS in the same PATCH refuses non-null Linux task settings.
    node("unmanaged", &[]).await;
    let (st, reply) = patch(
        &s,
        "unmanaged",
        json!({"platform": "macos", "settings": {"task_slots": 2}}),
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{reply}");
    assert_eq!(reply["error"]["code"], "validation.failed");
    assert_eq!(
        db::get_node("unmanaged").await.unwrap().unwrap().platform,
        "linux"
    );

    // Null clears are ALWAYS allowed on non-Linux nodes (even clearing pre-existing stored values).
    for platform_node in ["nick-mac", "nick-ipad"] {
        let seeded = orbit_proto::RoleSettings {
            task_instances: Some(true),
            task_slots: Some(4),
            ..Default::default()
        };
        db::node_settings::set_settings(platform_node, &seeded)
            .await
            .unwrap();
        let (st, reply) = patch_settings(
            platform_node,
            json!({"task_instances": null, "task_slots": null}),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{platform_node}: {reply}");
        assert_eq!(reply["data"]["settings"].get("task_instances"), None);
        assert_eq!(reply["data"]["settings"].get("task_slots"), None);
    }

    // Role patches follow the same platform rules as settings updates.
    let mac = db::get_node("nick-mac").await.unwrap().unwrap();
    let err =
        super::apply_settings_patch(&mac, &mac.platform, &json!({"task_slots":2})).unwrap_err();
    assert_eq!(err.status(), StatusCode::UNPROCESSABLE_ENTITY);
    for enabled in [true, false] {
        let next =
            super::apply_settings_patch(&mac, &mac.platform, &json!({"task_instances":enabled}))
                .unwrap();
        assert_eq!(next.task_instances, Some(enabled));
    }
    let cleared = super::apply_settings_patch(
        &mac,
        &mac.platform,
        &json!({"task_instances": null, "task_slots": null}),
    )
    .unwrap();
    assert_eq!(cleared.task_instances, None);
    assert_eq!(cleared.task_slots, None);

    // node:role:add on Linux validates task_slots and max_concurrent_vms without mutating settings on failure.
    node("fresh-linux", &[]).await;
    for bad in [json!({"task_slots": 0}), json!({"max_concurrent_vms": 1})] {
        let (st, reply) = call(
            &s,
            Method::POST,
            "/api/v1/nodes/fresh-linux/roles",
            Some(json!({"role": "app-dev", "settings": bad})),
        )
        .await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{bad}: {reply}");
        assert_eq!(reply["error"]["code"], "validation.failed");
    }
    let untouched = db::get_node("fresh-linux").await.unwrap().unwrap();
    assert_eq!(untouched.settings, orbit_proto::RoleSettings::default());
}

#[laravel::test(app = crate::app::testing)]
async fn lowering_task_slots_or_disabling_task_instances_preserves_existing_instances(
    app: Application,
) {
    let s = state(&app).await;
    node("dev-linux", &["app-dev"]).await;
    let now = Utc::now();
    let project = db::projects::insert_project(
        &db::projects::ProjectFields {
            name: "Demo".into(),
            slug: "demo".into(),
            code: "DEMO".into(),
            kind: "laravel".into(),
            repository_url: None,
            repository_identity: None,
            source_access: "none".into(),
            default_branch: Some("main".into()),
            root: None,
            node: None,
            instructions: None,
            mail: orbit_proto::DevelopmentMail::Mailpit,
            php_version: None,
            bun_version: None,
        },
        now,
    )
    .await
    .unwrap();
    let instance = db::instances::insert(
        &db::instances::NewInstance {
            project_id: project.id,
            node: "dev-linux".into(),
            worker_node: None,
            name: "feat-keep".into(),
            branch: Some("feat-keep".into()),
            root: None,
            domain: None,
            source_instance_id: None,
            environment: Default::default(),
        },
        now,
    )
    .await
    .unwrap();
    db::instances::set_status(instance.id, db::instances::status::ACTIVE, now)
        .await
        .unwrap();
    db::instances::set_power(instance.id, db::instances::power::AWAKE, now)
        .await
        .unwrap();

    let (st, reply) = call(
        &s,
        Method::PATCH,
        "/api/v1/nodes/dev-linux/settings",
        Some(json!({"task_instances": true, "task_slots": 4})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{reply}");

    // Lowering task_slots below the running count and disabling task_instances leaves existing instances untouched.
    let (st, reply) = call(
        &s,
        Method::PATCH,
        "/api/v1/nodes/dev-linux/settings",
        Some(json!({"task_instances": false, "task_slots": 1})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{reply}");
    assert_eq!(reply["data"]["settings"]["task_instances"], false);
    assert_eq!(reply["data"]["settings"]["task_slots"], 1);

    let kept = db::instances::get(instance.id).await.unwrap().unwrap();
    assert_eq!(kept.status, db::instances::status::ACTIVE);
    assert_eq!(kept.power, db::instances::power::AWAKE);
    assert!(
        db::list_operations(
            &db::OperationFilter {
                node: Some("dev-linux"),
                ..Default::default()
            },
            20,
        )
        .await
        .unwrap()
        .is_empty(),
        "changing task_instances/task_slots must not start any Operation"
    );
}

#[laravel::test(app = crate::app::testing)]
async fn node_list_and_show_expose_live_task_slots_used(app: Application) {
    let s = state(&app).await;
    let now = Utc::now();
    for (name, ip, slots) in [
        ("beast", "10.44.0.5", 3_u16),
        ("sabre", "10.44.0.6", 2),
        ("quad", "10.44.0.7", 4),
    ] {
        db::insert_node(name, ip, &["app-dev".into()], now)
            .await
            .unwrap();
        db::set_role(name, "app-dev", "active", now).await.unwrap();
        let settings = orbit_proto::RoleSettings {
            task_instances: Some(true),
            task_slots: Some(slots),
            ..orbit_proto::RoleSettings::default()
        };
        db::node_settings::set_settings(name, &settings)
            .await
            .unwrap();
    }
    let add_project = async |slug: &str| {
        let fields = db::projects::ProjectFields {
            name: slug.into(),
            slug: slug.into(),
            code: slug[..3].to_uppercase(),
            kind: "laravel-app".into(),
            repository_url: Some(format!("https://github.com/a/{slug}")),
            repository_identity: Some(format!("github.com/a/{slug}")),
            source_access: "github_app".into(),
            default_branch: Some("main".into()),
            root: Some("public".into()),
            node: None,
            instructions: None,
            mail: orbit_proto::DevelopmentMail::Mailpit,
            php_version: None,
            bun_version: None,
        };
        db::projects::insert_project(&fields, now).await.unwrap().id
    };
    let project = add_project("shop").await;
    let orbit = add_project("orbit").await;
    let fleet =
        serde_json::from_value(json!({"api": "http://10.0.0.1:8080", "nodes": ["n"]})).unwrap();
    db::nested_fleets::set(orbit, Some(&fleet)).await.unwrap();

    let add = |project_id: i64, node: &str, name: &str, source: Option<i64>, restricted: bool| {
        let node = node.to_owned();
        let name = name.to_owned();
        async move {
            let i = db::instances::insert(
                &db::instances::NewInstance {
                    project_id,
                    node,
                    worker_node: None,
                    name: name.clone(),
                    branch: Some(name),
                    root: None,
                    domain: None,
                    source_instance_id: source,
                    environment: Default::default(),
                },
                now,
            )
            .await
            .unwrap();
            if restricted {
                db::instances::restrict_guest(i.id, db::instances::RestrictedGuestOwner::Task)
                    .await
                    .unwrap();
            }
            db::instances::set_status(i.id, db::instances::status::ACTIVE, now)
                .await
                .unwrap();
            i.id
        }
    };
    let add_instance = |node: &str, name: &str, source: Option<i64>, restricted: bool| {
        add(project, node, name, source, restricted)
    };

    let def = add_instance("beast", "default", None, false).await;
    // Feature Instance on beast must never count.
    let _feat = add_instance("beast", "feat-1", Some(def), false).await;
    // 2 awake task copies + 1 asleep task copy on beast -> task_slots_used == 2.
    let t1 = add_instance("beast", "task-1", Some(def), true).await;
    let _t2 = add_instance("beast", "task-2", Some(def), true).await;
    let t_asleep = add_instance("beast", "task-3", Some(def), true).await;
    db::instances::set_power(t_asleep, db::instances::power::ASLEEP, now)
        .await
        .unwrap();
    // 1 awake task copy on sabre -> task_slots_used == 1.
    let _s1 = add_instance("sabre", "task-4", Some(def), true).await;

    let (st, show_beast) = call(&s, Method::GET, "/api/v1/nodes/beast", None).await;
    assert_eq!(st, StatusCode::OK, "{show_beast}");
    assert_eq!(show_beast["data"]["settings"]["task_slots"], 3);
    assert_eq!(show_beast["data"]["task_slots_used"], 2);

    let (st, list_body) = call(&s, Method::GET, "/api/v1/nodes", None).await;
    assert_eq!(st, StatusCode::OK, "{list_body}");
    let nodes = list_body["data"].as_array().unwrap();
    let beast = nodes.iter().find(|n| n["name"] == "beast").unwrap();
    let sabre = nodes.iter().find(|n| n["name"] == "sabre").unwrap();
    assert_eq!(beast["task_slots_used"], 2);
    assert_eq!(sabre["task_slots_used"], 1);

    // Sleeping a task copy on beast decrements task_slots_used immediately.
    db::instances::set_power(t1, db::instances::power::ASLEEP, now)
        .await
        .unwrap();
    let (st, show_beast) = call(&s, Method::GET, "/api/v1/nodes/beast", None).await;
    assert_eq!(st, StatusCode::OK, "{show_beast}");
    assert_eq!(show_beast["data"]["task_slots_used"], 1);

    // A nested-fleet Project's task Instance takes two slots, a feature Instance of it none.
    let used = async |node: &str, wanted: usize| {
        let (st, shown) = call(&s, Method::GET, &format!("/api/v1/nodes/{node}"), None).await;
        assert_eq!(st, StatusCode::OK, "{shown}");
        assert_eq!(shown["data"]["task_slots_used"], wanted, "{shown}");
        let (st, listed) = call(&s, Method::GET, "/api/v1/nodes", None).await;
        assert_eq!(st, StatusCode::OK, "{listed}");
        let nodes = listed["data"].as_array().unwrap();
        let listed = nodes.iter().find(|n| n["name"] == node).unwrap();
        assert_eq!(listed["task_slots_used"], wanted, "{listed}");
    };
    let power = async |id: i64, power: &str| {
        db::instances::set_power(id, power, now).await.unwrap();
    };
    let (asleep, awake) = (db::instances::power::ASLEEP, db::instances::power::AWAKE);
    used("quad", 0).await;
    add(orbit, "quad", "default", None, false).await;
    let first = add(orbit, "quad", "task-5", None, true).await;
    used("quad", 2).await;
    let second = add(orbit, "quad", "task-6", None, true).await;
    used("quad", 4).await;
    power(second, asleep).await;
    let plain = [
        add_instance("quad", "task-7", Some(def), true).await,
        add_instance("quad", "task-8", Some(def), true).await,
    ];
    used("quad", 4).await;
    for id in [first, plain[0], plain[1]] {
        power(id, asleep).await;
    }
    used("quad", 0).await;
    // A pending wake holds slots for admission only. Usage follows once the Instance is awake.
    let wake = crate::operations::record(
        "quad",
        crate::operations::kinds::INSTANCE_WAKE,
        json!({"instance_id": first}),
    )
    .await
    .unwrap();
    used("quad", 0).await;
    assert_eq!(
        crate::extensions::taken_linux_task_slots("quad", None)
            .await
            .unwrap(),
        2,
        "{wake:?}"
    );
    power(first, awake).await;
    used("quad", 2).await;

    // The same Project uses one slot per awake macOS task VM.
    db::access::insert_operator_node("mac", "10.44.0.8", "macos", now)
        .await
        .unwrap();
    let vm = async |name: &str, task: bool| {
        let id = add(orbit, "mac", name, None, task).await;
        db::instances::set_vm_template(id, "template")
            .await
            .unwrap();
        id
    };
    vm("feature", false).await;
    let caller = vm("restricted-feature", false).await;
    db::instances::restrict_guest(caller, db::instances::RestrictedGuestOwner::Caller)
        .await
        .unwrap();
    used("mac", 0).await;
    let first_vm = vm("first-vm", true).await;
    for status in [
        db::instances::status::CREATING,
        db::instances::status::ACTIVE,
        db::instances::status::DESTROYING,
    ] {
        db::instances::set_status(first_vm, status, now)
            .await
            .unwrap();
        used("mac", 1).await;
    }
    let second_vm = vm("second-vm", true).await;
    used("mac", 2).await;
    power(second_vm, asleep).await;
    used("mac", 1).await;
    db::instances::set_status(first_vm, db::instances::status::FAILED, now)
        .await
        .unwrap();
    used("mac", 0).await;
    used("quad", 2).await;
}

#[laravel::test(app = crate::app::testing)]
async fn remote_control_is_mac_only_and_requires_hub_authority(app: Application) {
    use orbit_hub_test_support::HubRequests;
    let state = state(&app).await;
    node("linux", &[]).await;
    let now = Utc::now();
    for (name, ip) in [("mini", "10.44.0.9"), ("viewer", "10.44.0.10")] {
        db::access::insert_operator_node(name, ip, "macos", now)
            .await
            .unwrap();
    }
    db::access::add_grant("viewer", "mini", now).await.unwrap();
    let setting = json!({"remote_control":true});
    for (path, body) in [
        ("/api/v1/nodes/mini/settings", setting.clone()),
        ("/api/v1/nodes/mini", json!({"settings":setting})),
    ] {
        let reply = app
            .request(Method::PATCH, path)
            .with_ip([10, 44, 0, 10])
            .json(body)
            .await;
        assert_eq!(reply.status(), StatusCode::FORBIDDEN);
    }
    let (status, _) = patch(&state, "linux", json!({"settings":setting})).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let initial = db::get_node("mini").await.unwrap().unwrap().settings;
    assert_eq!(initial.remote_control, None);
    for enabled in [true, false] {
        let (status, reply) = call(
            &state,
            Method::PATCH,
            "/api/v1/nodes/mini/settings",
            Some(json!({"remote_control":enabled})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(reply["data"]["settings"]["remote_control"], enabled);
        let saved = db::get_node("mini").await.unwrap().unwrap().settings;
        assert_eq!(saved.remote_control, Some(enabled));
        let mut toggled = saved.clone();
        toggled.remote_control = Some(!enabled);
        assert_ne!(saved.digest(), toggled.digest());
    }
    for (value, enabled) in [
        (json!(true), true),
        (json!(null), false),
        (json!(true), true),
    ] {
        let (status, reply) =
            patch(&state, "mini", json!({"settings":{"remote_control":value}})).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(reply["data"]["settings"]["remote_control"], enabled);
    }
    let (status, reply) = patch(&state, "mini", json!({"platform":"ipados"})).await;
    assert_eq!(status, StatusCode::OK);
    assert!(reply["data"]["settings"].get("remote_control").is_none());
}

#[laravel::test(app = crate::app::testing)]
async fn remote_control_node_list_shows_the_last_host_report(app: Application) {
    let state = state(&app).await;
    let now = Utc::now();
    db::access::insert_operator_node("mini", "10.44.0.9", "macos", now)
        .await
        .unwrap();
    for status in [
        None,
        Some("ready"),
        Some("needs_permissions"),
        Some("not_running"),
    ] {
        if let Some(value) = status {
            let report = serde_json::from_value(json!({
                "node":"mini", "observed_at":now, "roles":{}, "tools":{}, "settings":"",
                "reboot_required":false, "remote_control":value
            }))
            .unwrap();
            assert!(state.node_states.record(report, now));
        }
        let (code, reply) = call(&state, Method::GET, "/api/v1/nodes", None).await;
        assert_eq!(code, StatusCode::OK);
        let mac = reply["data"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["name"] == "mini")
            .unwrap();
        assert_eq!(mac["settings"]["remote_control"], false);
        assert_eq!(mac.get("remote_control"), status.map(|v| json!(v)).as_ref());
    }
}

/// The Macs the settings route asked the Hub to apply settings on, by the test's own node name.
static RECONCILED: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

fn reconciled(node: &str) -> usize {
    let nodes = RECONCILED.lock().unwrap();
    nodes.iter().filter(|name| *name == node).count()
}

fn recording_reconciles() -> Application {
    crate::app::testing_with(|state| {
        state.hooks.reconcile_mac = Some(|_, node| RECONCILED.lock().unwrap().push(node));
    })
}

#[laravel::test(app = recording_reconciles)]
async fn devices_switches_are_independent_and_need_hub_authority(app: Application) {
    use orbit_hub_test_support::HubRequests;
    let state = state(&app).await;
    node("linux", &[]).await;
    let now = Utc::now();
    for (name, ip) in [("devices-mini", "10.44.0.9"), ("viewer", "10.44.0.10")] {
        db::access::insert_operator_node(name, ip, "macos", now)
            .await
            .unwrap();
    }
    db::access::add_grant("viewer", "devices-mini", now)
        .await
        .unwrap();
    for switch in ["devices", "devices_allow_agents"] {
        let setting = json!({switch: true});
        for (path, body) in [
            ("/api/v1/nodes/devices-mini/settings", setting.clone()),
            (
                "/api/v1/nodes/devices-mini",
                json!({"settings": setting.clone()}),
            ),
        ] {
            let reply = app
                .request(Method::PATCH, path)
                .with_ip([10, 44, 0, 10])
                .json(body)
                .await;
            assert_eq!(reply.status(), StatusCode::FORBIDDEN, "{path} {switch}");
        }
        for (name, value) in [("linux", json!(true)), ("devices-mini", json!("yes"))] {
            let (status, reply) = patch(&state, name, json!({"settings": {switch: value}})).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{reply}");
        }
    }
    let (_, shown) = call(&state, Method::GET, "/api/v1/nodes/devices-mini", None).await;
    for switch in ["remote_control", "devices", "devices_allow_agents"] {
        assert_eq!(shown["data"]["settings"][switch], false, "{switch} is off");
    }

    assert_eq!(reconciled("devices-mini"), 0, "a refusal applies nothing");
    for (count, (body, expected)) in [
        (json!({"devices": true}), (false, true, false)),
        (json!({"devices_allow_agents": true}), (false, true, true)),
        (json!({"remote_control": true}), (true, true, true)),
        (json!({"devices_allow_agents": false}), (true, true, false)),
        (json!({"devices": null}), (true, false, false)),
    ]
    .into_iter()
    .enumerate()
    {
        let (status, reply) = call(
            &state,
            Method::PATCH,
            "/api/v1/nodes/devices-mini/settings",
            Some(body.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{reply}");
        let shown = &reply["data"]["settings"];
        assert_eq!(
            (
                &shown["remote_control"],
                &shown["devices"],
                &shown["devices_allow_agents"]
            ),
            (&json!(expected.0), &json!(expected.1), &json!(expected.2)),
            "{body}"
        );
        assert_eq!(reconciled("devices-mini"), count + 1, "{body} applies");
    }
    // The same value again changes nothing and asks for nothing.
    let (_, reply) = patch(
        &state,
        "devices-mini",
        json!({"settings": {"devices": false}}),
    )
    .await;
    assert_eq!(reply["meta"]["skipped"], "node.unchanged");
    assert_eq!(reconciled("devices-mini"), 5);
    let (status, reply) = patch(&state, "devices-mini", json!({"platform": "ipados"})).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(
        db::get_node("devices-mini")
            .await
            .unwrap()
            .unwrap()
            .settings,
        orbit_proto::RoleSettings::default()
    );
}

#[laravel::test(app = crate::app::testing)]
async fn devices_switches_are_saved_while_the_mac_converges(app: Application) {
    let state = state(&app).await;
    db::access::insert_operator_node("mini", "10.44.0.9", "macos", Utc::now())
        .await
        .unwrap();
    let running = crate::operations::record(
        "mini",
        orbit_hub_core::operations::kind::NODE_CONVERGE,
        json!({"roles": null, "full": false}),
    )
    .await
    .unwrap();
    assert_eq!(running.status, db::Status::Running);
    let (status, reply) = patch(&state, "mini", json!({"settings": {"devices": true}})).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    // Any other setting still waits, also beside a switch.
    for settings in [
        json!({"max_concurrent_vms": 1}),
        json!({"devices": false, "max_concurrent_vms": 1}),
    ] {
        let (status, reply) = patch(&state, "mini", json!({"settings": settings})).await;
        assert_eq!(status, StatusCode::CONFLICT, "{reply}");
        assert_eq!(reply["error"]["code"], "operation.target_busy");
    }
    let saved = db::get_node("mini").await.unwrap().unwrap().settings;
    assert_eq!(saved.devices, Some(true));
}

#[laravel::test(app = crate::app::testing)]
async fn devices_node_list_shows_effective_platforms(app: Application) {
    let state = state(&app).await;
    let now = Utc::now();
    db::insert_node("mini", "10.44.0.9", &[], now)
        .await
        .unwrap();
    db::node_settings::set_platform("mini", "macos")
        .await
        .unwrap();
    crate::presence::test_heartbeat("mini", now).await.unwrap();
    let report = serde_json::from_value(json!({
        "node": "mini", "observed_at": now, "roles": {}, "tools": {}, "settings": "",
        "reboot_required": false,
        "devices": {"ios": "ready", "android": "android_sdk_missing"}
    }))
    .unwrap();
    assert!(state.node_states.record(report, now));
    let devices = async || {
        let (code, reply) = call(&state, Method::GET, "/api/v1/nodes", None).await;
        assert_eq!(code, StatusCode::OK);
        let rows = reply["data"].as_array().unwrap().clone();
        let mac = rows.into_iter().find(|row| row["name"] == "mini").unwrap();
        mac.get("devices").cloned()
    };
    assert_eq!(devices().await, None, "Simulators are off");
    db::node_settings::set_settings(
        "mini",
        &orbit_proto::RoleSettings {
            devices: Some(true),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(
        devices().await,
        Some(json!({"ios": "ready", "android": "android_sdk_missing"}))
    );
    crate::presence::test_go_offline(&state, "mini", Utc::now()).await;
    assert_eq!(
        devices().await,
        Some(json!({"ios": "offline", "android": "offline"}))
    );
}

/// The nodes whose Terminal order was asked to be checked, `*` for every node, by the test's own node names.
static TERMINALS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

fn recording_terminals() -> Application {
    crate::app::testing_with(|state| {
        state.hooks.reconcile_terminals = Some(|_, node| {
            TERMINALS.lock().unwrap().push(node.unwrap_or("*".into()));
        });
    })
}

fn terminal_checks(node: &str) -> usize {
    let nodes = TERMINALS.lock().unwrap();
    nodes.iter().filter(|name| *name == node).count()
}

/// A node of `platform` with an enrolled agent, `nick` as its login user, and Terminal never set.
async fn terminal_node(name: &str, ip: &str, platform: &str) {
    db::insert_node(name, ip, &[], Utc::now()).await.unwrap();
    db::node_settings::set_platform(name, platform)
        .await
        .unwrap();
    db::access::set_address(name, Some(ip)).await.unwrap();
    db::node_settings::set_login_user(name, Some("nick"))
        .await
        .unwrap();
    db::set_nats_key(name, &format!("U{}", name.to_uppercase()))
        .await
        .unwrap();
}

fn terminal(on: impl Into<Value>) -> Value {
    json!({"settings": {"remote_control_terminal": on.into()}})
}

async fn stored_terminal(name: &str) -> Option<bool> {
    let node = db::get_node(name).await.unwrap().unwrap();
    node.settings.remote_control_terminal
}

/// Asserts a `422` that names `field` and changed nothing.
async fn terminal_refused(state: &TestState, node: &str, body: Value, field: &str) {
    let before = db::get_node(node).await.unwrap().unwrap();
    let (status, reply) = patch(state, node, body.clone()).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}: {reply}");
    assert_eq!(reply["error"]["code"], "validation.failed", "{reply}");
    assert!(reply["error"].to_string().contains(field), "{reply}");
    let after = db::get_node(node).await.unwrap().unwrap();
    assert_eq!(after.settings, before.settings, "{body}");
    assert_eq!(after.login_user, before.login_user, "{body}");
    assert_eq!(after.platform, before.platform, "{body}");
}

#[laravel::test(app = recording_terminals)]
async fn terminal_switch_is_for_linux_and_macos_and_needs_hub_authority(app: Application) {
    use orbit_hub_test_support::HubRequests;
    let state = state(&app).await;
    terminal_node("term-linux", "10.44.0.20", "linux").await;
    terminal_node("term-mac", "10.44.0.21", "macos").await;
    let now = Utc::now();
    db::access::insert_operator_node("term-viewer", "10.44.0.10", "ios", now)
        .await
        .unwrap();
    for name in ["term-linux", "term-mac"] {
        db::access::add_grant("term-viewer", name, now)
            .await
            .unwrap();
        let (_, shown) = call(&state, Method::GET, &format!("/api/v1/nodes/{name}"), None).await;
        let settings = &shown["data"]["settings"];
        assert_eq!(settings["remote_control_terminal"], false, "off by default");
        for (path, body) in [
            (format!("/api/v1/nodes/{name}"), terminal(true)),
            (
                format!("/api/v1/nodes/{name}/settings"),
                json!({"remote_control_terminal": true}),
            ),
        ] {
            let request = app.request(Method::PATCH, &path).with_ip([10, 44, 0, 10]);
            let reply = request.json(body).await;
            assert_eq!(reply.status(), StatusCode::FORBIDDEN, "{path}");
        }
        terminal_refused(&state, name, terminal("yes"), "remote_control_terminal").await;
        assert_eq!(stored_terminal(name).await, None);
        assert_eq!(terminal_checks(name), 0, "a refusal applies nothing");

        for (count, on) in [json!(true), json!(false), json!(true), json!(null)]
            .into_iter()
            .enumerate()
        {
            let (status, reply) = patch(&state, name, terminal(on.clone())).await;
            assert_eq!(status, StatusCode::OK, "{reply}");
            let shown = &reply["data"]["settings"]["remote_control_terminal"];
            assert_eq!(*shown, json!(on == true));
            assert_eq!(terminal_checks(name), count + 1);
        }
    }
    // iPhones and iPads take no value at all, also not with the platform change itself.
    for on in [true, false] {
        let body = terminal(on);
        terminal_refused(&state, "term-viewer", body, "remote_control_terminal").await;
    }
    for platform in ["ios", "ipados"] {
        let mut body = terminal(true);
        body["platform"] = json!(platform);
        terminal_refused(&state, "term-mac", body, "remote_control_terminal").await;
    }
}

#[laravel::test(app = crate::app::testing)]
async fn terminal_needs_an_agent_a_login_user_and_an_ipv4_address(app: Application) {
    let state = state(&app).await;
    terminal_node("beast", "10.44.0.20", "linux").await;
    for (without, field) in [
        (
            "UPDATE nodes SET nats_key = NULL WHERE name = 'beast'",
            "Orbit Agent",
        ),
        (
            "UPDATE nodes SET agent = 0 WHERE name = 'beast'",
            "Orbit Agent",
        ),
        (
            "UPDATE nodes SET login_user = NULL WHERE name = 'beast'",
            "login_user",
        ),
        (
            "UPDATE nodes SET wireguard_ip = NULL WHERE name = 'beast'",
            "wireguard_ip",
        ),
        (
            "UPDATE nodes SET wireguard_ip = 'fd00::20' WHERE name = 'beast'",
            "wireguard_ip",
        ),
    ] {
        db::sql(without).unwrap().statement().await.unwrap();
        terminal_refused(&state, "beast", terminal(true), field).await;
        // Off is always possible.
        let (status, reply) = patch(&state, "beast", terminal(false)).await;
        assert_eq!(status, StatusCode::OK, "{without}: {reply}");
        db::sql(
            "UPDATE nodes SET nats_key = 'UBEAST', agent = 1, login_user = 'nick',
                wireguard_ip = '10.44.0.20' WHERE name = 'beast'",
        )
        .unwrap()
        .statement()
        .await
        .unwrap();
    }

    // Both may come with the switch, and stay needed while it is on.
    db::node_settings::set_login_user("beast", None)
        .await
        .unwrap();
    let mut both = terminal(true);
    both["login_user"] = json!("nick");
    let (status, reply) = patch(&state, "beast", both).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    terminal_refused(&state, "beast", json!({"login_user": null}), "login_user").await;
    let mut off = terminal(false);
    off["login_user"] = json!(null);
    let (status, reply) = patch(&state, "beast", off).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(reply["data"]["login_user"], json!(null));
}

/// The fleet's network can hold IPv6. A node that serves a Terminal keeps its IPv4 address there, and its sessions are
/// not revoked for a change that is refused.
#[test]
fn terminal_keeps_its_ipv4_address() {
    let settings = orbit_proto::RoleSettings {
        remote_control_terminal: Some(true),
        ..Default::default()
    };
    let node = |settings: &orbit_proto::RoleSettings| db::Node {
        id: orbit_hub_core::node_id::NodeId::new(),
        name: "mini".into(),
        host: "mini".into(),
        version: None,
        created_at: Utc::now(),
        roles: vec![],
        nats_key: Some("UMINI".into()),
        seal_key: None,
        platform: "macos".into(),
        wireguard_public_key: None,
        wireguard_ip: Some("10.44.0.9".into()),
        lan_ip: None,
        dns_server_override: None,
        login_user: Some("nick".into()),
        agent: true,
        settings: settings.clone(),
        offline_since: None,
        tags: Vec::new(),
        firewall: Default::default(),
    };
    let check = |settings, address| {
        let change = super::TerminalChange {
            settings: None,
            platform: "macos",
            login_user: None,
            address,
        };
        super::check_terminal(&node(settings), &change)
    };
    assert!(check(&settings, None).is_ok());
    assert!(check(&settings, Some("10.44.0.10")).is_ok());
    let error = check(&settings, Some("fd00::9")).unwrap_err();
    assert_eq!(error.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert!(error.body().to_string().contains("wireguard_ip"));
    assert!(check(&Default::default(), Some("fd00::9")).is_ok());
}

#[laravel::test(app = crate::app::testing)]
async fn terminal_goes_with_a_change_to_a_platform_without_one(app: Application) {
    let state = state(&app).await;
    for (index, (platform, left)) in [("ios", None), ("ipados", None), ("linux", Some(true))]
        .into_iter()
        .enumerate()
    {
        let name = format!("mac-{index}");
        terminal_node(&name, &format!("10.44.0.{}", 20 + index), "macos").await;
        let (status, reply) = patch(&state, &name, terminal(true)).await;
        assert_eq!(status, StatusCode::OK, "{reply}");
        // The account may go with it.
        let body = if left.is_none() {
            json!({"platform": platform, "login_user": null})
        } else {
            json!({"platform": platform})
        };
        let (status, reply) = patch(&state, &name, body).await;
        assert_eq!(status, StatusCode::OK, "{reply}");
        assert_eq!(stored_terminal(&name).await, left, "{platform}");
        let shown = reply["data"]["settings"].get("remote_control_terminal");
        assert_eq!(shown.cloned(), left.map(Value::from), "{platform}");
    }
}

/// Port 7297 has one owner: an Instance's server that holds it keeps it, and later ones never get it.
#[laravel::test(app = crate::app::testing)]
async fn terminal_switch_waits_for_a_reserved_port(app: Application) {
    use orbit_proto::remote_control::REMOTE_CONTROL_TERMINAL_PORT as PORT;
    let state = state(&app).await;
    terminal_node("beast", "10.44.0.20", "linux").await;
    let instance = crate::api::tests::instance_on("beast", "shop", "laravel-app", "active").await;
    let reserve = async |ports| {
        db::conn::reserve(instance, "beast", "10.44.0.20", ports, Utc::now())
            .await
            .unwrap()
    };
    assert!(reserve((PORT, PORT)).await.is_none());
    assert!(reserve((PORT - 1, PORT)).await.is_some());
    // As one reserved before the port was the Terminal's.
    db::sql("UPDATE conn_environments SET port = 7297 WHERE instance_id = ?1")
        .unwrap()
        .bind(instance)
        .update()
        .await
        .unwrap();
    let (status, reply) = patch(&state, "beast", terminal(true)).await;
    assert_eq!(status, StatusCode::CONFLICT, "{reply}");
    assert_eq!(
        reply["error"]["code"],
        "remote_control_terminal.port_in_use"
    );
    assert_eq!(stored_terminal("beast").await, None);
    let held = db::conn::get(instance).await.unwrap().unwrap();
    assert_eq!(held.port, PORT, "the server keeps its port");

    db::sql("DELETE FROM conn_environments WHERE instance_id = ?1")
        .unwrap()
        .bind(instance)
        .delete()
        .await
        .unwrap();
    let (status, reply) = patch(&state, "beast", terminal(true)).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert!(reserve((PORT, PORT)).await.is_none());
}

/// Enrollment and role requests take settings too, but not this one.
#[laravel::test(app = crate::app::testing)]
async fn terminal_switch_is_refused_by_node_add_and_role_add(app: Application) {
    let state = state(&app).await;
    terminal_node("beast", "10.44.0.20", "linux").await;
    for on in [json!(true), json!(false), json!(null)] {
        for body in [
            json!({
                "name": "new", "host": "10.0.0.7", "wireguard_ip": "10.44.0.11",
                "ssh_host_fingerprint": crate::api::tests::FP,
                "settings": {"remote_control_terminal": on},
            }),
            json!({
                "name": "new", "wireguard_ip": "10.44.0.11", "agent": false, "platform": "macos",
                "settings": {"remote_control_terminal": on},
            }),
        ] {
            let (status, reply) = call(&state, Method::POST, "/api/v1/nodes", Some(body)).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{reply}");
            assert!(reply.to_string().contains("remote_control_terminal"));
        }
        assert!(db::get_node("new").await.unwrap().is_none());
        let role = json!({"role": "app-dev", "settings": {"remote_control_terminal": on}});
        let uri = "/api/v1/nodes/beast/roles";
        let (status, reply) = call(&state, Method::POST, uri, Some(role)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{reply}");
        assert!(reply.to_string().contains("remote_control_terminal"));
        let node = db::get_node("beast").await.unwrap().unwrap();
        assert_eq!((node.roles.len(), node.settings.is_empty()), (0, true));
    }
}

#[laravel::test(app = crate::app::testing)]
async fn terminal_keeps_the_agent_on_the_serving_host_until_it_is_off(app: Application) {
    use crate::api::tests::SERVING_NODE;
    let state = state(&app).await;
    crate::api::tests::record_serving().await;
    db::sql(
        "UPDATE nodes SET agent = 1, nats_key = 'USERVING', login_user = 'nick' WHERE name = ?1",
    )
    .unwrap()
    .bind(SERVING_NODE)
    .update()
    .await
    .unwrap();
    crate::presence::test_heartbeat(SERVING_NODE, Utc::now())
        .await
        .unwrap();
    let uri = format!("/api/v1/nodes/{SERVING_NODE}/agent");
    let (status, reply) = patch(&state, SERVING_NODE, terminal(true)).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    let (status, reply) = call(&state, Method::DELETE, &uri, None).await;
    assert_eq!(status, StatusCode::CONFLICT, "{reply}");
    assert_eq!(reply["error"]["code"], "node.terminal_enabled");
    assert!(db::get_node(SERVING_NODE).await.unwrap().unwrap().agent);
    let (status, reply) = patch(&state, SERVING_NODE, terminal(false)).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    let (status, reply) = call(&state, Method::DELETE, &uri, None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
}

/// The same ready node seen by a caller with a grant to it, by one with Hub authority alone, and by itself.
#[laravel::test(app = crate::app::testing)]
async fn terminal_url_is_only_for_a_direct_grant_to_a_node_that_serves_it(app: Application) {
    use orbit_hub_test_support::{HubRequests, SERVING_NODE};
    let state = state(&app).await;
    crate::api::tests::record_serving().await;
    let now = Utc::now();
    terminal_node("beast", "10.44.0.20", "linux").await;
    const PHONE: [u8; 4] = [10, 44, 0, 30];
    const ADMIN: [u8; 4] = [10, 44, 0, 41];
    const BEAST: [u8; 4] = [10, 44, 0, 20];
    for (name, ip) in [("phone", "10.44.0.30"), ("admin", "10.44.0.41")] {
        db::access::insert_operator_node(name, ip, "ios", now)
            .await
            .unwrap();
    }
    for (consumer, serving) in [
        ("phone", "beast"),
        ("admin", SERVING_NODE),
        ("beast", "phone"),
    ] {
        db::access::add_grant(consumer, serving, now).await.unwrap();
    }
    crate::presence::test_heartbeat("beast", now).await.unwrap();
    let wanted = async || {
        let node = db::get_node("beast").await.unwrap().unwrap();
        orbit_hub_core::converge::terminal_order(&node)
            .await
            .unwrap()
    };
    let report = |status: &str, digest: Option<String>| {
        let report = serde_json::from_value(json!({
            "node": "beast", "observed_at": Utc::now(), "roles": {}, "tools": {}, "settings": "",
            "reboot_required": false, "remote_control_terminal": status,
            "remote_control_terminal_digest": digest,
        }))
        .unwrap();
        state.node_states.record(report, Utc::now());
    };
    // The URL and status in the list, which the node itself shows alike to who may read it.
    let seen = async |ip: [u8; 4], shows: bool| {
        let get = async |path: &str| {
            let reply = app.request(Method::GET, path).with_ip(ip).await;
            assert_eq!(reply.status(), StatusCode::OK, "{path}: {}", reply.text());
            reply.json()["data"].clone()
        };
        let listed = get("/api/v1/nodes").await;
        let mut rows = listed.as_array().unwrap().iter();
        let row = rows.find(|row| row["name"] == "beast").unwrap().clone();
        if shows {
            let node = get("/api/v1/nodes/beast").await;
            for key in ["rex_url", "remote_control_terminal"] {
                assert_eq!(node.get(key), row.get(key), "{key}");
            }
        }
        assert_eq!(row["settings"]["remote_control_terminal"], {
            db::get_node("beast")
                .await
                .unwrap()
                .unwrap()
                .settings
                .serves_terminal()
        });
        (
            row.get("rex_url").cloned(),
            row["remote_control_terminal"].clone(),
        )
    };
    let url = Some(json!("http://10.44.0.20:7297"));

    report("ready", Some(wanted().await.digest()));
    assert_eq!(seen(PHONE, true).await.0, None, "off");
    let (status, reply) = patch(&state, "beast", terminal(true)).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(
        seen(PHONE, true).await.0,
        None,
        "the digest is of another order"
    );

    let digest = wanted().await.digest();
    report("ready", Some(digest.clone()));
    assert_eq!(seen(PHONE, true).await, (url.clone(), json!("ready")));
    assert_eq!(seen(ADMIN, true).await, (None, json!("ready")));
    assert_eq!(seen(BEAST, false).await, (None, json!("ready")));
    let peers = wanted().await.allowed_peers;
    assert_eq!(peers, [std::net::Ipv4Addr::from(PHONE)]);

    for status in ["off", "starting", "not_installed", "failed"] {
        report(status, Some(digest.clone()));
        assert_eq!(seen(PHONE, true).await, (None, json!(status)));
    }
    for stale in [None, Some("0".repeat(64))] {
        report("ready", stale);
        assert_eq!(seen(PHONE, true).await.0, None);
    }

    // A grant to itself shows it to the node too, once the node holds the order with it.
    report("ready", Some(digest));
    db::access::add_grant("beast", "beast", now).await.unwrap();
    assert_eq!(seen(PHONE, true).await.0, None);
    report("ready", Some(wanted().await.digest()));
    for (ip, expected) in [(PHONE, &url), (BEAST, &url), (ADMIN, &None)] {
        assert_eq!(seen(ip, true).await.0, *expected);
    }
    crate::presence::test_go_offline(&state, "beast", Utc::now()).await;
    assert_eq!(seen(PHONE, true).await.0, None, "offline");
}
