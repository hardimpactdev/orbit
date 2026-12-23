//! `remote-control:token` through the Gateway's real router: admission by a grant to the Instance's node or Gateway
//! authority, the macOS `VMPal` and lifecycle checks, the typed refusals read with the shared decoder, and a token the
//! guest's offline verifier accepts. Every fixture is synthetic and in memory; no node answers.

use axum::http::{Method, StatusCode};
use chrono::Utc;
use laravel::Application;
use orbit_gateway_operations::{
    ErrorCode, NODE_ACCESS_REQUIRED, NOT_FOUND, PEER_IDENTITY_UNKNOWN, Reply,
};
use orbit_hub_operations::node_remote_control_token as node_op;
use orbit_hub_operations::remote_control_token::{
    self as token_op, LIFECYCLE_CONFLICT, UNAVAILABLE, UNSUPPORTED_PLATFORM,
};
use orbit_proto::remote_control::{Rejection, Scope, verify};
use serde_json::{Value, json};

use super::tests::{GatewayRequests, SERVING_NODE, instance_on, operation_count, state};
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
/// `admin` with Gateway authority, `viewer` with a grant to `mac`, `outsider` with a grant to another node only.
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

/// A grant to the Instance's node, or Gateway authority, gets a token the guest verifies offline. No Operation.
#[laravel::test(app = crate::app::testing_mcp)]
async fn remote_control_token_issued_for_a_grant_and_for_gateway_authority(app: Application) {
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

/// A Linux Instance has no Remote Control: `409 node.unsupported_platform`, even with a grant and Gateway authority.
#[laravel::test(app = crate::app::testing_mcp)]
async fn remote_control_token_refused_for_a_non_macos_instance(app: Application) {
    let f = fixture().await;
    for ip in [VIEWER_IP, ADMIN_IP] {
        refused(&issue(&app, f.linux, ip).await, &UNSUPPORTED_PLATFORM);
    }
}

/// A VM created before Remote Control had its own port has no route to connect to: `409 remote_control.unavailable`,
/// for a grant and for Gateway authority alike. It stays as it is; nothing is reserved for it.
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

/// An unknown Instance is `404 not_found` for Gateway authority. Without it, admission finds no node to check a grant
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

fn device_revoke_app() -> Application {
    crate::app::testing_with(|state| {
        let agent = crate::bus::fake::Agent::new(|_, _| Ok(json!({})));
        state.bus = std::sync::Arc::new(
            crate::bus::Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent),
        );
    })
}

/// Pause the body at its first poll, after the router has admitted the viewer.
async fn pending_device_request(
    app: &Application,
    change: impl AsyncFnOnce(),
    expected: &ErrorCode,
) {
    use axum::{body::Body, extract::ConnectInfo, http::Request};
    use tokio::sync::oneshot;
    use tower::ServiceExt as _;

    let (reading, admitted) = oneshot::channel();
    let (resume, changed) = oneshot::channel();
    let body = Body::from_stream(futures::stream::once(async move {
        reading.send(()).unwrap();
        changed.await.unwrap();
        Ok::<_, std::convert::Infallible>(r#"{"scope":"devices_read"}"#)
    }));
    let request = Request::post("/api/v1/nodes/mini/devices/token")
        .extension(ConnectInfo(std::net::SocketAddr::from((VIEWER_IP, 40000))))
        .body(body)
        .unwrap();
    let (response, ()) = tokio::join!(app.clone().into_router().oneshot(request), async {
        admitted.await.unwrap();
        change().await;
        resume.send(()).unwrap();
    });
    let response = response.unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let bytes = axum::body::to_bytes(response.into_body(), 8192)
        .await
        .unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["error"]["code"], expected.code);
    assert!(body.get("data").is_none());
    assert!(body.get("token").is_none());
}

#[laravel::test(app = device_revoke_app)]
async fn devices_pending_token_rechecks_grant_and_original_viewer(app: Application) {
    let state = state(&app).await;
    let agent = state.bus.agent().unwrap();
    let now = Utc::now();
    db::insert_node("mini", "host", &[], now).await.unwrap();
    db::node_settings::set_platform("mini", "macos")
        .await
        .unwrap();
    db::access::set_address("mini", Some("10.44.0.9"))
        .await
        .unwrap();
    db::record_seal_key("mini", &agent.seal_key("mini"))
        .await
        .unwrap();
    db::node_settings::set_settings(
        "mini",
        &orbit_proto::RoleSettings {
            devices: Some(true),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    state.presence.test_heartbeat("mini", now).await.unwrap();
    peer(VIEWER, "10.44.0.42", &["mini"]).await;

    pending_device_request(
        &app,
        async || {
            let removed = app
                .request(Method::DELETE, "/api/v1/nodes/mini/access/viewer")
                .await;
            assert_eq!(removed.status(), StatusCode::OK);
            assert!(!db::access::has_grant(VIEWER, "mini").await.unwrap());
            assert!(agent.runs().iter().any(|run| run.kind
                == orbit_proto::action::REMOTE_CONTROL_DROP_PEER
                && run.params["peer_ip"] == "10.44.0.42"));
        },
        &NODE_ACCESS_REQUIRED,
    )
    .await;

    // The viewer still has a grant, but no longer owns the admitted address.
    assert!(db::access::add_grant(VIEWER, "mini", now).await.unwrap());
    pending_device_request(
        &app,
        async || {
            let _claim = state.locks.claim_node_access([VIEWER]).await;
            db::access::set_address(VIEWER, Some("10.44.0.44"))
                .await
                .unwrap();
        },
        &PEER_IDENTITY_UNKNOWN,
    )
    .await;
}

#[laravel::test(app = crate::app::testing_mcp)]
async fn devices_token_is_http_only_scoped_and_single_use(app: Application) {
    use orbit_hub_operations::devices::{self, DeviceScope};
    let route = crate::api::catalogue()
        .iter()
        .find(|r| r.name == devices::OPERATION.name)
        .unwrap();
    assert!(!route.tool);
    assert_eq!(route.path, devices::OPERATION.path);
    assert_eq!(
        crate::access::scope(
            &Method::POST,
            &route.path,
            &[("node".into(), "mini".into())]
        ),
        crate::access::Scope::Node("mini".into())
    );
    super::tests::record_serving().await;
    let state = state(&app).await;
    let now = Utc::now();
    db::insert_node("mini", "host", &[], now).await.unwrap();
    db::node_settings::set_platform("mini", "macos")
        .await
        .unwrap();
    db::access::set_address("mini", Some("10.44.0.9"))
        .await
        .unwrap();
    peer(VIEWER, "10.44.0.42", &["mini"]).await;
    peer("outsider", "10.44.0.43", &[]).await;
    let post = async |ip: [u8; 4], scope: &str| {
        app.request(Method::POST, "/api/v1/nodes/mini/devices/token")
            .with_ip(ip)
            .json(json!({"scope":scope}))
            .await
    };
    let settings = async |enabled: bool| {
        db::node_settings::set_settings(
            "mini",
            &orbit_proto::RoleSettings {
                remote_control: Some(!enabled),
                devices: Some(enabled),
                devices_allow_agents: Some(true),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    };
    settings(true).await;
    assert_eq!(
        post(VIEWER_IP, "devices_read").await.status(),
        StatusCode::CONFLICT
    );
    state.presence.test_heartbeat("mini", now).await.unwrap();
    settings(false).await;
    assert_eq!(
        post(VIEWER_IP, "devices_read").await.status(),
        StatusCode::CONFLICT
    );
    settings(true).await;
    for (ip, scope, code) in [
        (OUTSIDER_IP, "devices_read", "node_access.required"),
        (STRANGER_IP, "devices_operate", "peer.identity_unknown"),
        (VIEWER_IP, "devices_agent", "node_access.required"),
        (VIEWER_IP, "control", "validation.failed"),
        (VIEWER_IP, "synthetic-private-input", "validation.failed"),
    ] {
        let reply = post(ip, scope).await;
        assert_eq!(
            reply.status(),
            if code == "validation.failed" {
                StatusCode::UNPROCESSABLE_ENTITY
            } else {
                StatusCode::FORBIDDEN
            }
        );
        assert!(!reply.text().contains("synthetic-private-input"));
        let Ok(Reply::Refusal(error, _)) =
            devices::decode(reply.status().as_u16(), reply.text().as_bytes())
        else {
            panic!("expected documented device refusal")
        };
        assert_eq!(error.code, code);
    }
    let public = state.nats_keys.remote_control_public_key();
    let mut nonces = std::collections::HashSet::new();
    for (scope, expected) in [
        ("devices_read", DeviceScope::DevicesRead),
        ("devices_operate", DeviceScope::DevicesOperate),
    ] {
        let reply = post(VIEWER_IP, scope).await;
        assert_eq!(reply.status(), StatusCode::OK);
        assert_eq!(reply.header("cache-control"), Some("no-store"));
        let Ok(Reply::Answer(answer)) = devices::decode(200, reply.text().as_bytes()) else {
            panic!("expected device grant")
        };
        assert!(!format!("{answer:?}").contains(&answer.token));
        assert_eq!(
            answer.url,
            format!("http://10.44.0.9:{}", orbit_proto::devices::RELAY_PORT)
        );
        let claims = orbit_proto::remote_control::verify_device(
            &answer.token,
            &public,
            "mini",
            VIEWER_IP.into(),
            Utc::now().timestamp(),
        )
        .unwrap();
        assert_eq!(claims.node, VIEWER);
        assert_eq!(claims.scope, expected);
        assert_eq!(claims.exp, answer.expires_at);
        assert_eq!(claims.exp - claims.iat, 60);
        assert_eq!(claims.jti.len(), 22);
        assert!(nonces.insert(claims.jti));
        assert!(
            orbit_proto::remote_control::verify_node(&answer.token, &public, "mini", claims.iat)
                .is_err()
        );
    }
}
