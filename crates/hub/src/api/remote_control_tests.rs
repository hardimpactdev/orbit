//! `remote-control:token` through the Hub's real router: admission by a grant to the Instance's node or Hub
//! authority, the macOS `VMPal` and lifecycle checks, the typed refusals read with the shared decoder, and a token the
//! guest's offline verifier accepts. Every fixture is synthetic and in memory; no node answers.

use axum::http::{Method, StatusCode};
use chrono::Utc;
use laravel::Application;
use orbit_hub_operations::remote_control_token::{
    self as token_op, LIFECYCLE_CONFLICT, UNAVAILABLE, UNSUPPORTED_PLATFORM,
};
use orbit_hub_operations::{
    node_devices_token as devices_op, node_remote_control_token as node_op,
};
use orbit_hub_shared_operations::{
    ErrorCode, NODE_ACCESS_REQUIRED, NOT_FOUND, PEER_IDENTITY_UNKNOWN, Reply,
};
use orbit_proto::remote_control::{DeviceScope, Rejection, Scope, verify, verify_device};
use serde_json::{Value, json};

use super::tests::{HubRequests, SERVING_NODE, instance_on, operation_count, state};
use crate::db::{self, instances as idb};

const ADMIN: &str = "admin";
const ADMIN_IP: [u8; 4] = [10, 44, 0, 41];
const VIEWER: &str = "viewer";
const VIEWER_IP: [u8; 4] = [10, 44, 0, 42];
const OUTSIDER_IP: [u8; 4] = [10, 44, 0, 43];
const STRANGER_IP: [u8; 4] = [192, 0, 2, 51];

async fn peer(node: &str, ip: &str, grants: &[&str]) {
    let now = Utc::now();
    assert!(
        db::access::insert_operator_node(node, ip, "macos", now)
            .await
            .unwrap()
    );
    for grant in grants {
        assert!(db::access::add_grant(node, grant, now).await.unwrap());
    }
}

struct Fixture {
    vm: i64,
    linux: i64,
    failed_vm: i64,
    asleep_vm: i64,
    old_vm: i64,
}

/// The node ports the fixture's Instances reserve on `mac`.
const PORTS: (u16, u16) = (3800, 3899);

/// macOS `VMPal` Instances on node `mac` (active, failed and asleep), each with its Conn and Remote Control ports, an
/// active one created before Remote Control had its own port, a Linux Instance on the same node, and the peers:
/// `admin` with Hub authority, `viewer` with a grant to `mac`, `outsider` with a grant to another node only.
async fn fixture() -> Fixture {
    super::tests::record_serving().await;
    for (node, ip) in [("mac", "10.0.0.20"), ("other", "10.0.0.21")] {
        db::insert_node(node, ip, &["app-dev".into()], Utc::now())
            .await
            .unwrap();
    }
    peer(ADMIN, "10.44.0.41", &[SERVING_NODE]).await;
    peer(VIEWER, "10.44.0.42", &["mac"]).await;
    peer("outsider", "10.44.0.43", &["other"]).await;
    let old_vm_on = async |slug: &str| {
        let id = instance_on("mac", slug, "laravel-app", idb::status::ACTIVE).await;
        idb::set_vm_template(id, "nick-vm").await.unwrap();
        db::conn::reserve(id, "mac", "10.0.0.20", PORTS, Utc::now())
            .await
            .unwrap()
            .unwrap();
        id
    };
    let vm_on = async |slug: &str| {
        let id = old_vm_on(slug).await;
        db::conn::reserve_remote_control(id, PORTS, Utc::now())
            .await
            .unwrap()
            .unwrap();
        id
    };
    let vm = vm_on("conn").await;
    let old_vm = old_vm_on("old").await;
    let failed_vm = vm_on("failed").await;
    idb::set_status(failed_vm, idb::status::FAILED, Utc::now())
        .await
        .unwrap();
    let asleep_vm = vm_on("asleep").await;
    idb::set_power(asleep_vm, idb::power::ASLEEP, Utc::now())
        .await
        .unwrap();
    let linux = instance_on("mac", "shop", "laravel-app", idb::status::ACTIVE).await;
    Fixture {
        vm,
        linux,
        failed_vm,
        asleep_vm,
        old_vm,
    }
}

struct Http {
    status: StatusCode,
    json: Value,
    bytes: Vec<u8>,
    cache_control: Option<String>,
}

async fn issue(app: &Application, instance: impl std::fmt::Display, ip: [u8; 4]) -> Http {
    request_token(app, &format!("instances/{instance}"), ip).await
}

async fn request_token(app: &Application, target: &str, ip: [u8; 4]) -> Http {
    let response = app
        .request(
            Method::POST,
            format!("/api/v1/{target}/remote-control/token"),
        )
        .with_ip(ip)
        .await;
    let text = response.text();
    Http {
        status: response.status(),
        cache_control: response.header("cache-control").map(str::to_owned),
        json: serde_json::from_str(&text).unwrap_or(Value::Null),
        bytes: text.into_bytes(),
    }
}

/// The answer is the documented refusal `expected`, read with the shared decoder.
fn refused(answer: &Http, expected: &ErrorCode) {
    assert_eq!(answer.status.as_u16(), expected.status);
    match token_op::decode(answer.status.as_u16(), &answer.bytes) {
        Ok(Reply::Refusal(code, body)) => {
            assert_eq!(code, expected);
            assert_eq!(body.error.code, expected.code);
        }
        _ => panic!("expected {} {}", expected.status, expected.code),
    }
    assert!(answer.json["data"].is_null());
}

/// A `200` token, read with the shared decoder and verified offline as the guest would.
async fn granted(app: &Application, answer: &Http, instance: i64, node: &str, ip: &str) {
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(answer.cache_control.as_deref(), Some("no-store"));
    let Ok(Reply::Answer(token)) = token_op::decode(200, &answer.bytes) else {
        panic!("a 200 token decodes");
    };
    let public = state(app).await.nats_keys.remote_control_public_key();
    let now = Utc::now().timestamp();
    let claims = verify(&token.token, &public, instance, now).expect("the guest accepts it");
    assert_eq!(claims.v, 1);
    assert_eq!(claims.instance_id, instance);
    assert_eq!(claims.node, node);
    assert_eq!(claims.wireguard_ip, ip);
    assert_eq!(claims.scope, Scope::Control);
    assert_eq!(claims.exp - claims.iat, 60);
    assert_eq!(token.expires_at, claims.exp);
    // The viewer connects to the Instance's Remote Control private route: the node's address and its second port.
    let conn = db::conn::get(instance).await.unwrap().unwrap();
    let port = conn.remote_control_port.expect("a Remote Control port");
    assert_ne!(port, conn.port);
    assert_eq!(token.url, format!("http://10.0.0.20:{port}"));
    assert_eq!(answer.json["data"]["url"], token.url);
    assert!((claims.iat - now).abs() <= 5);
    assert_eq!(
        verify(&token.token, &public, instance + 1, now),
        Err(Rejection::WrongInstance)
    );
    assert_eq!(
        verify(&token.token, &public, instance, claims.exp + 6),
        Err(Rejection::Expired)
    );
}

/// The registered route is the definition's: HTTP-only (no MCP tool may carry a token), audited, admitted by the
/// Instance's node.
#[laravel::test(app = crate::app::testing_mcp)]
async fn remote_control_token_is_registered_as_defined_and_http_only(_app: Application) {
    let catalogue = crate::api::catalogue();
    let registered = catalogue
        .iter()
        .find(|op| op.name == token_op::OPERATION.name)
        .expect("remote-control:token is registered");
    assert_eq!(
        (registered.method.as_str(), registered.path.as_str()),
        ("POST", "/api/v1/instances/{instance}/remote-control/token")
    );
    assert!(!registered.tool, "a connect token never reaches MCP");
    const { assert!(token_op::OPERATION.auth.http_only) };
    assert!(registered.extension.is_none());
    assert_eq!(
        crate::access::scope(
            &Method::POST,
            "/api/v1/instances/{instance}/remote-control/token",
            &[("instance".into(), "7".into())]
        ),
        crate::access::Scope::Instance(7)
    );
}

/// A grant to the Instance's node, or Hub authority, gets a token the guest verifies offline. No Operation.
#[laravel::test(app = crate::app::testing_mcp)]
async fn remote_control_token_issued_for_a_grant_and_for_hub_authority(app: Application) {
    let f = fixture().await;
    let before = operation_count().await;
    let viewer = issue(&app, f.vm, VIEWER_IP).await;
    granted(&app, &viewer, f.vm, VIEWER, "10.44.0.42").await;
    let admin = issue(&app, f.vm, ADMIN_IP).await;
    granted(&app, &admin, f.vm, ADMIN, "10.44.0.41").await;
    assert!(viewer.json["data"]["token"] != admin.json["data"]["token"]);
    assert_eq!(operation_count().await, before, "no Operation is recorded");
}

/// Without a grant to the Instance's node the admission middleware refuses with `403 node_access.required`; an
/// unregistered address with `403 peer.identity_unknown`.
#[laravel::test(app = crate::app::testing_mcp)]
async fn remote_control_token_refused_without_a_grant(app: Application) {
    let f = fixture().await;
    refused(&issue(&app, f.vm, OUTSIDER_IP).await, &NODE_ACCESS_REQUIRED);
    refused(
        &issue(&app, f.vm, STRANGER_IP).await,
        &PEER_IDENTITY_UNKNOWN,
    );
}

/// A Linux Instance has no Remote Control: `409 node.unsupported_platform`, even with a grant and Hub authority.
#[laravel::test(app = crate::app::testing_mcp)]
async fn remote_control_token_refused_for_a_non_macos_instance(app: Application) {
    let f = fixture().await;
    for ip in [VIEWER_IP, ADMIN_IP] {
        refused(&issue(&app, f.linux, ip).await, &UNSUPPORTED_PLATFORM);
    }
}

/// A VM created before Remote Control had its own port has no route to connect to: `409 remote_control.unavailable`,
/// for a grant and for Hub authority alike. It stays as it is; nothing is reserved for it.
#[laravel::test(app = crate::app::testing_mcp)]
async fn remote_control_token_refused_for_a_clone_without_a_remote_control_port(app: Application) {
    let f = fixture().await;
    for ip in [VIEWER_IP, ADMIN_IP] {
        refused(&issue(&app, f.old_vm, ip).await, &UNAVAILABLE);
    }
    assert_eq!(
        db::conn::get(f.old_vm)
            .await
            .unwrap()
            .unwrap()
            .remote_control_port,
        None
    );
}

/// A VM that is not active, or not awake, takes no viewer: `409 instance.lifecycle_conflict`.
#[laravel::test(app = crate::app::testing_mcp)]
async fn remote_control_token_refused_for_a_stopped_instance(app: Application) {
    let f = fixture().await;
    for id in [f.failed_vm, f.asleep_vm] {
        refused(&issue(&app, id, VIEWER_IP).await, &LIFECYCLE_CONFLICT);
    }
}

/// An unknown Instance is `404 not_found` for Hub authority. Without it, admission finds no node to check a grant
/// against and refuses first, so the answer never shows whether the Instance exists.
#[laravel::test(app = crate::app::testing_mcp)]
async fn remote_control_token_refused_for_an_unknown_instance(app: Application) {
    let _ = fixture().await;
    refused(&issue(&app, 999_999, ADMIN_IP).await, &NOT_FOUND);
    refused(&issue(&app, "nope", ADMIN_IP).await, &NOT_FOUND);
    refused(
        &issue(&app, 999_999, VIEWER_IP).await,
        &NODE_ACCESS_REQUIRED,
    );
}

#[test]
fn node_remote_control_reserves_the_host_listener_even_in_custom_vm_ranges() {
    assert_eq!(
        db::conn::next_port((3779, 3781), &[3779], Some(3779)),
        Some(3781)
    );
    assert_eq!(db::conn::next_port((3780, 3780), &[], None), None);
}

#[laravel::test(app = crate::app::testing_mcp)]
async fn node_remote_control_waits_for_a_pre_upgrade_vm_to_release_3780(app: Application) {
    super::tests::record_serving().await;
    peer(ADMIN, "10.44.0.41", &[SERVING_NODE]).await;
    peer("mini", "10.44.0.9", &[]).await;
    peer("studio", "10.44.0.10", &[]).await;
    let vm = instance_on("mini", "guest", "laravel-app", idb::status::ACTIVE).await;
    idb::set_vm_template(vm, "mac-base").await.unwrap();
    let env = db::conn::reserve(vm, "mini", "10.44.0.9", (3779, 3781), Utc::now())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(env.port, 3779);
    // The old allocator persisted the very next port for the VM's Remote Control route.
    db::sql("UPDATE conn_environments SET remote_control_port = 3780 WHERE instance_id = ?1")
        .unwrap()
        .bind(vm)
        .update()
        .await
        .unwrap();

    let enable = async |node: &str| {
        app.request(Method::PATCH, format!("/api/v1/nodes/{node}/settings"))
            .with_ip(ADMIN_IP)
            .json(json!({"remote_control": true}))
            .await
    };
    assert_eq!(enable("studio").await.status(), StatusCode::OK);
    let denied = enable("mini").await;
    assert_eq!(denied.status(), StatusCode::CONFLICT);
    assert_eq!(denied.json()["error"]["code"], "remote_control.port_in_use");
    let nested = app
        .request(Method::PATCH, "/api/v1/nodes/mini")
        .with_ip(ADMIN_IP)
        .json(json!({"settings":{"remote_control":true,"max_concurrent_vms":1}}))
        .await;
    assert_eq!(nested.status(), StatusCode::CONFLICT);
    let settings = db::get_node("mini").await.unwrap().unwrap().settings;
    assert_eq!(settings.remote_control, None);
    assert_eq!(settings.max_concurrent_vms, None);
    node_refused(
        &request_token(&app, "nodes/mini", ADMIN_IP).await,
        &UNAVAILABLE,
    );
    let guest = issue(&app, vm, ADMIN_IP).await;
    assert_eq!(guest.status, StatusCode::OK);
    assert_eq!(guest.json["data"]["url"], "http://10.44.0.9:3780");

    idb::delete(vm).await.unwrap();
    assert_eq!(enable("mini").await.status(), StatusCode::OK);
    let host = request_token(&app, "nodes/mini", ADMIN_IP).await;
    assert_eq!(host.status, StatusCode::OK);
    assert_eq!(host.json["data"]["url"], "http://10.44.0.9:3780");
}

#[laravel::test(app = crate::app::testing_mcp)]
async fn node_remote_control_is_http_only_and_scoped_to_the_node(_app: Application) {
    let catalogue = crate::api::catalogue();
    let route = catalogue
        .iter()
        .find(|r| r.name == node_op::OPERATION.name)
        .unwrap();
    assert_eq!(
        (route.method.as_str(), route.path.as_str()),
        ("POST", "/api/v1/nodes/{node}/remote-control/token")
    );
    assert!(!route.tool);
    const { assert!(node_op::OPERATION.auth.http_only) };
    assert_eq!(
        crate::access::scope(
            &Method::POST,
            &route.path,
            &[("node".into(), "mini".into())]
        ),
        crate::access::Scope::Node("mini".into())
    );
}

fn node_refused(response: &Http, expected: &ErrorCode) {
    assert_eq!(response.status.as_u16(), expected.status);
    assert!(response.json.get("data").is_none());
    assert!(response.json.get("token").is_none());
    let Ok(Reply::Refusal(code, _)) = node_op::decode(expected.status, &response.bytes) else {
        panic!("expected documented node refusal");
    };
    assert_eq!(code, expected);
}

#[laravel::test(app = crate::app::testing_mcp)]
async fn node_remote_control_checks_access_platform_and_opt_in_before_minting(app: Application) {
    super::tests::record_serving().await;
    peer(ADMIN, "10.44.0.41", &[SERVING_NODE]).await;
    peer("mini", "10.44.0.9", &[]).await;
    peer(VIEWER, "10.44.0.42", &["mini"]).await;
    peer("outsider", "10.44.0.43", &[]).await;
    db::insert_node("linux", "host", &[], Utc::now())
        .await
        .unwrap();
    let issue = async |name: &str, ip| request_token(&app, &format!("nodes/{name}"), ip).await;
    node_refused(&issue("missing", ADMIN_IP).await, &NOT_FOUND);
    node_refused(&issue("missing", VIEWER_IP).await, &NODE_ACCESS_REQUIRED);
    node_refused(&issue("linux", ADMIN_IP).await, &UNSUPPORTED_PLATFORM);
    node_refused(&issue("mini", VIEWER_IP).await, &UNAVAILABLE);
    db::node_settings::set_settings(
        "mini",
        &orbit_proto::RoleSettings {
            remote_control: Some(true),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    node_refused(&issue("mini", OUTSIDER_IP).await, &NODE_ACCESS_REQUIRED);
    node_refused(&issue("mini", STRANGER_IP).await, &PEER_IDENTITY_UNKNOWN);
    let public = state(&app).await.nats_keys.remote_control_public_key();
    for (ip, name, address) in [
        (VIEWER_IP, VIEWER, "10.44.0.42"),
        (ADMIN_IP, ADMIN, "10.44.0.41"),
    ] {
        let reply = issue("mini", ip).await;
        assert_eq!(reply.status, StatusCode::OK);
        assert_eq!(reply.cache_control.as_deref(), Some("no-store"));
        let Ok(Reply::Answer(answer)) = node_op::decode(200, &reply.bytes) else {
            panic!("expected a host grant")
        };
        assert_eq!(answer.url, "http://10.44.0.9:3780");
        let claims = orbit_proto::remote_control::verify_node(
            &answer.token,
            &public,
            "mini",
            Utc::now().timestamp(),
        )
        .unwrap();
        assert_eq!(claims.v, 2);
        assert_eq!(claims.node, name);
        assert_eq!(claims.wireguard_ip, address);
        assert_eq!(claims.scope, Scope::Control);
        assert_eq!(claims.exp, answer.expires_at);
        assert_eq!(claims.exp - claims.iat, 60);
    }
    db::access::set_address(VIEWER, None).await.unwrap();
    node_refused(&issue("mini", VIEWER_IP).await, &PEER_IDENTITY_UNKNOWN);
    db::access::set_address("mini", None).await.unwrap();
    node_refused(&issue("mini", ADMIN_IP).await, &UNAVAILABLE);
}

async fn device_token(app: &Application, node: &str, query: &str, ip: [u8; 4]) -> Http {
    let response = app
        .request(
            Method::POST,
            format!("/api/v1/nodes/{node}/devices/token{query}"),
        )
        .with_ip(ip)
        .await;
    let text = response.text();
    Http {
        status: response.status(),
        cache_control: response.header("cache-control").map(str::to_owned),
        json: serde_json::from_str(&text).unwrap_or(Value::Null),
        bytes: text.into_bytes(),
    }
}

fn device_refused(response: &Http, expected: &ErrorCode) {
    assert_eq!(
        response.status.as_u16(),
        expected.status,
        "{}",
        response.json
    );
    assert!(response.json.get("data").is_none());
    let Ok(Reply::Refusal(code, _)) = devices_op::decode(expected.status, &response.bytes) else {
        panic!("expected documented device refusal");
    };
    assert_eq!(code, expected);
}

/// A managed Mac at `ip`, online, with `settings`. It holds the fake agent's seal key when the Hub has one: the first
/// heartbeat would otherwise record another, and no order could be opened.
async fn managed_mac(name: &str, ip: &str, settings: orbit_proto::RoleSettings) {
    db::insert_node(name, ip, &[], Utc::now()).await.unwrap();
    db::node_settings::set_platform(name, "macos")
        .await
        .unwrap();
    db::access::set_address(name, Some(ip)).await.unwrap();
    db::node_settings::set_settings(name, &settings)
        .await
        .unwrap();
    let app_state = laravel::container::resolve::<crate::AppState>()
        .await
        .unwrap();
    if let Some(agent) = app_state.bus.agent() {
        db::record_seal_key(name, &agent.seal_key(name))
            .await
            .unwrap();
    }
    crate::presence::test_heartbeat(name, Utc::now())
        .await
        .unwrap();
}

#[laravel::test(app = crate::app::testing_mcp)]
async fn devices_token_is_http_only_and_scoped_to_the_node(_app: Application) {
    let catalogue = crate::api::catalogue();
    let route = catalogue
        .iter()
        .find(|r| r.name == devices_op::OPERATION.name)
        .unwrap();
    assert_eq!(
        (route.method.as_str(), route.path.as_str()),
        ("POST", "/api/v1/nodes/{node}/devices/token")
    );
    assert!(!route.tool, "a device token never reaches MCP");
    const { assert!(devices_op::OPERATION.auth.http_only) };
    assert_eq!(
        crate::access::scope(
            &Method::POST,
            &route.path,
            &[("node".into(), "mini".into())]
        ),
        crate::access::Scope::Node("mini".into())
    );
}

#[laravel::test(app = crate::app::testing_mcp)]
async fn devices_token_needs_a_grant_the_switch_and_an_online_mac(app: Application) {
    use orbit_proto::{RoleSettings, remote_control::verify_node};
    super::tests::record_serving().await;
    peer(ADMIN, "10.44.0.41", &[SERVING_NODE]).await;
    // Screen on, Simulators off: one switch never opens the other.
    managed_mac(
        "mini",
        "10.44.0.9",
        RoleSettings {
            remote_control: Some(true),
            ..Default::default()
        },
    )
    .await;
    peer(VIEWER, "10.44.0.42", &["mini"]).await;
    peer("outsider", "10.44.0.43", &[]).await;
    db::insert_node("linux", "host", &[], Utc::now())
        .await
        .unwrap();
    let read = "?scope=read";
    device_refused(
        &device_token(&app, "missing", read, ADMIN_IP).await,
        &NOT_FOUND,
    );
    device_refused(
        &device_token(&app, "missing", read, VIEWER_IP).await,
        &NODE_ACCESS_REQUIRED,
    );
    device_refused(
        &device_token(&app, "linux", read, ADMIN_IP).await,
        &UNSUPPORTED_PLATFORM,
    );
    device_refused(
        &device_token(&app, "mini", read, VIEWER_IP).await,
        &devices_op::UNAVAILABLE,
    );
    db::node_settings::set_settings(
        "mini",
        &RoleSettings {
            devices: Some(true),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    device_refused(
        &device_token(&app, "mini", read, OUTSIDER_IP).await,
        &NODE_ACCESS_REQUIRED,
    );
    device_refused(
        &device_token(&app, "mini", read, STRANGER_IP).await,
        &PEER_IDENTITY_UNKNOWN,
    );
    // Simulators alone: devices open, the screen stays closed.
    node_refused(
        &request_token(&app, "nodes/mini", VIEWER_IP).await,
        &UNAVAILABLE,
    );
    let before = operation_count().await;
    let public = state(&app).await.nats_keys.remote_control_public_key();
    for (query, scope) in [
        (read, DeviceScope::Read),
        ("?scope=operate", DeviceScope::Operate),
    ] {
        let reply = device_token(&app, "mini", query, VIEWER_IP).await;
        assert_eq!(reply.status, StatusCode::OK, "{query}");
        assert_eq!(reply.cache_control.as_deref(), Some("no-store"));
        let Ok(Reply::Answer(answer)) = devices_op::decode(200, &reply.bytes) else {
            panic!("expected a device grant")
        };
        assert_eq!(answer.url, "http://10.44.0.9:3790");
        let now = Utc::now().timestamp();
        let claims = verify_device(&answer.token, &public, "mini", now).unwrap();
        assert_eq!((claims.v, claims.scope), (2, scope));
        assert_eq!(claims.node, VIEWER);
        assert_eq!(claims.wireguard_ip, "10.44.0.42");
        assert_eq!(claims.exp, answer.expires_at);
        assert_eq!(claims.exp - claims.iat, 60);
        assert_eq!(
            verify_node(&answer.token, &public, "mini", now),
            Err(Rejection::UnknownScope)
        );
    }
    assert_eq!(operation_count().await, before, "no Operation is recorded");
    let app_state = state(&app).await;
    crate::presence::test_go_offline(&app_state, "mini", Utc::now()).await;
    device_refused(
        &device_token(&app, "mini", read, VIEWER_IP).await,
        &devices_op::OFFLINE,
    );
}

#[laravel::test(app = crate::app::testing_mcp)]
async fn devices_token_refuses_agents_and_unknown_scopes(app: Application) {
    super::tests::record_serving().await;
    peer(ADMIN, "10.44.0.41", &[SERVING_NODE]).await;
    for (name, ip, allow) in [
        ("closed", "10.44.0.10", Some(false)),
        ("open", "10.44.0.9", Some(true)),
    ] {
        managed_mac(
            name,
            ip,
            orbit_proto::RoleSettings {
                devices: Some(true),
                devices_allow_agents: allow,
                ..Default::default()
            },
        )
        .await;
        // No caller is an authenticated Instance here, so the setting alone admits nobody. A viewer keeps its access.
        device_refused(
            &device_token(&app, name, "?scope=agent", ADMIN_IP).await,
            &devices_op::AGENT_REFUSED,
        );
        let viewer = device_token(&app, name, "?scope=operate", ADMIN_IP).await;
        assert_eq!(viewer.status, StatusCode::OK, "agents {allow:?}");
        for query in ["", "?scope=", "?scope=control", "?scope=read&node=other"] {
            device_refused(
                &device_token(&app, name, query, ADMIN_IP).await,
                &orbit_hub_shared_operations::VALIDATION_FAILED,
            );
        }
    }
}

#[laravel::test(app = crate::app::testing_mcp)]
async fn devices_switch_waits_for_a_reserved_relay_port(app: Application) {
    super::tests::record_serving().await;
    peer(ADMIN, "10.44.0.41", &[SERVING_NODE]).await;
    peer("mini", "10.44.0.9", &[]).await;
    assert_eq!(db::conn::next_port((3790, 3790), &[], None), None);
    let vm = instance_on("mini", "guest", "laravel-app", idb::status::ACTIVE).await;
    db::conn::reserve(vm, "mini", "10.44.0.9", (3789, 3792), Utc::now())
        .await
        .unwrap()
        .unwrap();
    db::sql("UPDATE conn_environments SET port = 3790 WHERE instance_id = ?1")
        .unwrap()
        .bind(vm)
        .update()
        .await
        .unwrap();
    let enable = async || {
        app.request(Method::PATCH, "/api/v1/nodes/mini/settings")
            .with_ip(ADMIN_IP)
            .json(json!({"devices": true}))
            .await
    };
    let denied = enable().await;
    assert_eq!(denied.status(), StatusCode::CONFLICT);
    assert_eq!(denied.json()["error"]["code"], "devices.port_in_use");
    idb::delete(vm).await.unwrap();
    assert_eq!(enable().await.status(), StatusCode::OK);
}

/// An enrolled Linux node at `ip` with Terminal stored as `terminal`, the way a release that has the switch stores it.
/// It has the fake agent's seal key, and has not connected yet.
pub(super) async fn linux_node(name: &str, ip: &str, terminal: bool) {
    db::insert_node(name, ip, &[], Utc::now()).await.unwrap();
    db::access::set_address(name, Some(ip)).await.unwrap();
    store_terminal(name, terminal).await;
    let app_state = laravel::container::resolve::<crate::AppState>()
        .await
        .unwrap();
    let agent = app_state.bus.agent().unwrap();
    db::record_seal_key(name, &agent.seal_key(name))
        .await
        .unwrap();
}

async fn store_terminal(name: &str, on: bool) {
    db::sql(
        "UPDATE nodes SET agent = 1,
            settings = json_set(settings, '$.remote_control_terminal', json(?2)) WHERE name = ?1",
    )
    .unwrap()
    .bind(name)
    .bind(if on { "true" } else { "false" })
    .update()
    .await
    .unwrap();
}

/// `name` is online, and its agent reported that it can run Terminal.
pub(super) async fn terminal_agent_online(name: &str) {
    let app_state = laravel::container::resolve::<crate::AppState>()
        .await
        .unwrap();
    app_state
        .presence
        .test_put(crate::presence::test_beat(name), Utc::now());
    app_state.node_states.record_known_roles(
        name,
        orbit_proto::state::KnownRoles {
            capabilities: vec![orbit_proto::REMOTE_CONTROL_TERMINAL_CONVERGE_CAPABILITY.into()],
            ..Default::default()
        },
    );
}

/// The drops `agent` was ordered to carry out after its first `before` orders, by host.
pub(super) fn drops_since(agent: &crate::bus::fake::Agent, before: usize) -> Vec<(String, Value)> {
    let mut drops: Vec<_> = agent
        .runs()
        .into_iter()
        .skip(before)
        .filter(|run| run.kind == orbit_proto::action::REMOTE_CONTROL_DROP_PEER)
        .map(|run| (run.node, run.params))
        .collect();
    drops.sort_by(|a, b| a.0.cmp(&b.0));
    drops
}

/// A Hub whose Macs answer every order.
fn with_mac_agent() -> Application {
    crate::app::testing_mcp_with(|state| {
        let agent = crate::bus::fake::Agent::new(|_, _| Ok(json!({"dropped": 0})));
        state.bus = std::sync::Arc::new(
            crate::bus::Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent),
        );
    })
}

/// Removing the viewer's grant orders the Mac to drop it, with Screen off, through the real route and hooks.
#[laravel::test(app = with_mac_agent)]
async fn devices_grant_loss_notifies_the_mac_with_screen_off(app: Application) {
    super::tests::record_serving().await;
    peer(ADMIN, "10.44.0.41", &[SERVING_NODE]).await;
    managed_mac(
        "mini",
        "10.44.0.9",
        orbit_proto::RoleSettings {
            remote_control: Some(false),
            devices: Some(true),
            ..Default::default()
        },
    )
    .await;
    peer(VIEWER, "10.44.0.42", &["mini"]).await;
    let app_state = state(&app).await;
    let agent = app_state.bus.agent().unwrap();
    let removed = app
        .request(
            Method::DELETE,
            format!("/api/v1/nodes/mini/access/{VIEWER}"),
        )
        .with_ip(ADMIN_IP)
        .await;
    assert_eq!(removed.status(), StatusCode::OK, "{}", removed.text());
    let drops: Vec<_> = agent
        .runs()
        .into_iter()
        .filter(|run| run.kind == orbit_proto::action::REMOTE_CONTROL_DROP_PEER)
        .map(|run| (run.node, run.params))
        .collect();
    assert_eq!(
        drops,
        [("mini".to_owned(), json!({"peer_ip": "10.44.0.42"}))]
    );
    device_refused(
        &device_token(&app, "mini", "?scope=read", VIEWER_IP).await,
        &NODE_ACCESS_REQUIRED,
    );
}

/// A Mac may view its own devices through a grant to itself. Losing that grant ends its viewer like any other's.
#[laravel::test(app = with_mac_agent)]
async fn devices_self_grant_loss_drops_the_macs_own_viewer(app: Application) {
    const MINI_IP: [u8; 4] = [10, 44, 0, 9];
    super::tests::record_serving().await;
    peer(ADMIN, "10.44.0.41", &[SERVING_NODE]).await;
    managed_mac(
        "mini",
        "10.44.0.9",
        orbit_proto::RoleSettings {
            remote_control: Some(false),
            devices: Some(true),
            ..Default::default()
        },
    )
    .await;
    let operate = "?scope=operate";
    device_refused(
        &device_token(&app, "mini", operate, MINI_IP).await,
        &NODE_ACCESS_REQUIRED,
    );
    let access = async |method: Method| {
        let reply = app
            .request(method, "/api/v1/nodes/mini/access/mini")
            .with_ip(ADMIN_IP)
            .await;
        assert_eq!(reply.status(), StatusCode::OK, "{}", reply.text());
    };
    access(Method::PUT).await;
    let issued = device_token(&app, "mini", operate, MINI_IP).await;
    assert_eq!(issued.status, StatusCode::OK, "{}", issued.json);

    access(Method::DELETE).await;
    let app_state = state(&app).await;
    let drops: Vec<_> = app_state
        .bus
        .agent()
        .unwrap()
        .runs()
        .into_iter()
        .filter(|run| run.kind == orbit_proto::action::REMOTE_CONTROL_DROP_PEER)
        .map(|run| (run.node, run.params))
        .collect();
    assert_eq!(
        drops,
        [("mini".to_owned(), json!({"peer_ip": "10.44.0.9"}))]
    );
    device_refused(
        &device_token(&app, "mini", operate, MINI_IP).await,
        &NODE_ACCESS_REQUIRED,
    );
}

/// An operator Mac without an agent can have Simulators on. Nothing can be sent to it, so it never holds up another
/// peer's identity change, removal or Hub grant, through the real sender. An enrolled Mac still hears of each, with
/// Screen off and while it is offline.
#[laravel::test(app = with_mac_agent)]
async fn devices_on_an_agentless_mac_never_block_unrelated_revocations(app: Application) {
    super::tests::record_serving().await;
    peer(ADMIN, "10.44.0.41", &[SERVING_NODE]).await;
    peer("agentless", "10.44.0.8", &[]).await;
    peer(VIEWER, "10.44.0.42", &[SERVING_NODE]).await;
    let devices = orbit_proto::RoleSettings {
        devices: Some(true),
        ..Default::default()
    };
    db::node_settings::set_settings("agentless", &devices)
        .await
        .unwrap();
    managed_mac("mini", "10.44.0.9", devices).await;
    let app_state = state(&app).await;
    crate::presence::test_go_offline(&app_state, "mini", Utc::now()).await;
    let agent = app_state.bus.agent().unwrap();

    for (method, path, body, params) in [
        (
            Method::DELETE,
            format!("/api/v1/nodes/{SERVING_NODE}/access/{VIEWER}"),
            None,
            json!({"peer_ip": "10.44.0.42", "scope": "host"}),
        ),
        (
            Method::PATCH,
            format!("/api/v1/nodes/{VIEWER}"),
            Some(json!({"wireguard_ip": "10.44.0.52"})),
            json!({"peer_ip": "10.44.0.42"}),
        ),
        (
            Method::DELETE,
            format!("/api/v1/nodes/{VIEWER}"),
            Some(json!({"offline": true, "force": true})),
            json!({"peer_ip": "10.44.0.52"}),
        ),
    ] {
        let before = agent.runs().len();
        let mut request = app.request(method.clone(), &path).with_ip(ADMIN_IP);
        if let Some(body) = body {
            request = request.json(body);
        }
        let reply = request.await;
        assert!(
            reply.status().is_success(),
            "{method} {path}: {} {}",
            reply.status(),
            reply.text()
        );
        let told: Vec<_> = agent
            .runs()
            .into_iter()
            .skip(before)
            .filter(|run| run.kind == orbit_proto::action::REMOTE_CONTROL_DROP_PEER)
            .map(|run| (run.node, run.params))
            .collect();
        assert_eq!(told, [("mini".to_owned(), params)], "{method} {path}");
    }
}

/// The settings route is Hub-only whatever its body holds, through the real admission. A grant to the node still
/// reaches the general update.
#[laravel::test(app = crate::app::testing_mcp)]
async fn devices_settings_route_refuses_a_node_only_grant_for_any_setting(app: Application) {
    super::tests::record_serving().await;
    peer("mini", "10.44.0.9", &[]).await;
    peer(VIEWER, "10.44.0.42", &["mini"]).await;
    let send = async |path: &str, body: Value| {
        app.request(Method::PATCH, path)
            .with_ip(VIEWER_IP)
            .json(body)
            .await
    };
    for body in [
        json!({"task_instances": false}),
        json!({"devices": true}),
        json!({}),
    ] {
        let reply = send("/api/v1/nodes/mini/settings", body.clone()).await;
        assert_eq!(reply.status(), StatusCode::FORBIDDEN, "{body}");
        assert_eq!(reply.json()["error"]["code"], NODE_ACCESS_REQUIRED.code);
    }
    let settings = async || db::get_node("mini").await.unwrap().unwrap().settings;
    assert_eq!(settings().await, orbit_proto::RoleSettings::default());
    let general = |settings: Value| send("/api/v1/nodes/mini", json!({"settings": settings}));
    let reply = general(json!({"devices": true})).await;
    assert_eq!(reply.status(), StatusCode::FORBIDDEN);
    let reply = general(json!({"task_instances": false})).await;
    assert_eq!(reply.status(), StatusCode::OK, "{}", reply.text());
    assert_eq!(settings().await.task_instances, Some(false));
    assert_eq!(settings().await.devices, None);
}

/// Each change reaches exactly the hosts that may hold the peer's connections, with the scope that ends no other, through
/// the real routes, hooks and sender.
#[laravel::test(app = with_mac_agent)]
async fn terminal_revocations_reach_the_right_hosts_with_the_right_scope(app: Application) {
    super::tests::record_serving().await;
    peer(ADMIN, "10.44.0.41", &[SERVING_NODE]).await;
    managed_mac("mini", "10.44.0.9", orbit_proto::RoleSettings::default()).await;
    for (name, ip, terminal) in [
        ("beast", "10.44.0.2", true),
        ("quiet", "10.44.0.3", false),
        ("shark", "10.44.0.4", true),
    ] {
        linux_node(name, ip, terminal).await;
        terminal_agent_online(name).await;
    }
    peer(
        VIEWER,
        "10.44.0.42",
        &["mini", "beast", "quiet", SERVING_NODE],
    )
    .await;
    let app_state = state(&app).await;
    let agent = app_state.bus.agent().unwrap();
    let send = async |method: Method, path: String, body: Option<Value>| {
        let before = agent.runs().len();
        let mut request = app.request(method.clone(), &path).with_ip(ADMIN_IP);
        if let Some(body) = body {
            request = request.json(body);
        }
        let reply = request.await;
        assert!(
            reply.status().is_success(),
            "{method} {path}: {} {}",
            reply.status(),
            reply.text()
        );
        drops_since(agent, before)
    };
    let revoke = |serving: &str| {
        send(
            Method::DELETE,
            format!("/api/v1/nodes/{serving}/access/{VIEWER}"),
            None,
        )
    };
    let all = |host: &str, ip: &str| (host.to_owned(), json!({"peer_ip": ip}));
    let scoped = |host: &str, scope: &str| {
        (
            host.to_owned(),
            json!({"peer_ip": "10.44.0.42", "scope": scope}),
        )
    };

    // The viewer keeps its own grant to beast, so its Terminal session there stays.
    assert_eq!(revoke(SERVING_NODE).await, [scoped("mini", "host")]);
    assert!(db::access::has_grant(VIEWER, "beast").await.unwrap());

    store_terminal(SERVING_NODE, true).await;
    db::record_seal_key(SERVING_NODE, &agent.seal_key(SERVING_NODE))
        .await
        .unwrap();
    terminal_agent_online(SERVING_NODE).await;
    assert_eq!(
        revoke(SERVING_NODE).await,
        [scoped(SERVING_NODE, "terminal"), scoped("mini", "host")]
    );

    assert_eq!(revoke("beast").await, [scoped("beast", "terminal")]);
    assert_eq!(revoke("quiet").await, []);
    assert_eq!(revoke("mini").await, [all("mini", "10.44.0.42")]);

    let readdress = |node: &str, ip: &str| {
        send(
            Method::PATCH,
            format!("/api/v1/nodes/{node}"),
            Some(json!({"wireguard_ip": ip})),
        )
    };
    let remove = |node: &str| {
        send(
            Method::DELETE,
            format!("/api/v1/nodes/{node}"),
            Some(json!({"offline": true, "force": true})),
        )
    };
    assert_eq!(
        readdress(VIEWER, "10.44.0.52").await,
        ["beast", SERVING_NODE, "mini", "shark"].map(|host| all(host, "10.44.0.42"))
    );
    assert_eq!(
        remove(VIEWER).await,
        ["beast", SERVING_NODE, "mini", "shark"].map(|host| all(host, "10.44.0.52"))
    );
    // A host is not told about itself.
    assert_eq!(
        readdress("mini", "10.44.0.19").await,
        ["beast", SERVING_NODE, "shark"].map(|host| all(host, "10.44.0.9"))
    );
    assert_eq!(
        remove("shark").await,
        ["beast", SERVING_NODE, "mini"].map(|host| all(host, "10.44.0.4"))
    );
}
