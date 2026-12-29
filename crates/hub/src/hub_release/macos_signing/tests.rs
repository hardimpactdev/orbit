use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Method, Request as HttpRequest, StatusCode, header};
use chrono::Utc;
use data_encoding::HEXLOWER;
use ed25519_dalek::{Signer as _, SigningKey};
use laravel::Application;
use orbit_hub_core::access::TrustedProxies;
use orbit_hub_core::macos_signing::{APPROVED_REPOSITORY, ReleaseTarget, error_code};
use orbit_proto::macos_signing::{
    AppSignOrder, AppSignReceipt, MACOS_APP_SIGN_CAPABILITY, OutputObjectRef, Sha256Hex,
};
use orbit_proto::state::KnownRoles;
use orbit_proto::{ActionError, action, object};

const SIGNING_HOST: &str = "signer-mac";
const TRUSTED_TEAM_ID: &str = "TEAMID1234";
const OPERATOR_NODE: &str = "workstation-mac";
use serde_json::{Value, json};
use sha2::Sha256;
use tower::ServiceExt as _;

use super::*;
use crate::api::tests::{HubRequests, SERVING_IP, SERVING_NODE, state};
use crate::bus::{Bus, fake::Agent};
use crate::db::{self, Status, idempotency as idb};

const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";
const UNSIGNED_ZIP: &[u8] = b"PK\x03\x04hub-release-unsigned-conn-server";
const SIGNED_ZIP: &[u8] = b"PK\x03\x04hub-release-signed-conn-server-ok";
const NICK_IP: Ipv4Addr = Ipv4Addr::new(10, 44, 0, 6);
const NICK_WG_KEY: &str = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";
const TEST_NOW: i64 = 1_797_353_200;

/// Deterministic test-only Ed25519 signing seed, strictly distinct from the pinned production
/// public verification key (whose private key never enters the repository).
const TEST_SIGNING_SEED: [u8; 32] = [0x5a; 32];
const OTHER_TEST_SIGNING_SEED: [u8; 32] = [0xa5; 32];

fn sha256_hex(bytes: &[u8]) -> Sha256Hex {
    Sha256Hex::parse(&HEXLOWER.encode(&Sha256::digest(bytes))).expect("valid sha256")
}

fn test_signing_key() -> SigningKey {
    SigningKey::from_bytes(&TEST_SIGNING_SEED)
}

fn test_public_key_hex() -> &'static str {
    Box::leak(
        HEXLOWER
            .encode(test_signing_key().verifying_key().as_bytes())
            .into_boxed_str(),
    )
}

fn sign_approval(key: &SigningKey, spec: &ConnServerProofSpec, timestamp_unix: i64) -> String {
    let operator = spec.operator_node.unwrap_or(OPERATOR_NODE);
    let payload = canonical_approval_bytes(spec, operator, TRUSTED_TEAM_ID, timestamp_unix);
    let sig = key.sign(payload.as_bytes());
    base64::engine::general_purpose::STANDARD.encode(sig.to_bytes())
}

fn fixture_proof_spec(unsigned_bytes: &'static [u8]) -> ConnServerProofSpec {
    let digest = Box::leak(
        sha256_hex(unsigned_bytes)
            .as_str()
            .to_owned()
            .into_boxed_str(),
    );
    let key = Box::leak(
        format!(
            "proof:station:0.7.7:{}:{digest}",
            APPROVED_CONN_SERVER_PROOF.source_commit
        )
        .into_boxed_str(),
    );
    ConnServerProofSpec {
        operator_node: Some(OPERATOR_NODE),
        unsigned_bytes: unsigned_bytes.len() as u64,
        unsigned_sha256: digest,
        idempotency_key: key,
        public_key_hex: test_public_key_hex(),
        // Relative to controlled TEST_NOW so CI remains green after the production proof expires.
        expires_at_unix: TEST_NOW + 3_600,
        ..APPROVED_CONN_SERVER_PROOF
    }
}

fn approved_conn_server(bytes: &[u8]) -> ApprovedRelease {
    ApprovedRelease::new(
        ReleaseTarget::ConnServer,
        APPROVED_REPOSITORY,
        "0.7.8",
        COMMIT,
        sha256_hex(bytes),
    )
    .expect("valid approved Conn Server release")
}

fn signing_app_with_version(
    expected_version: &'static str,
    expected_commit: &'static str,
    trusted_proxies: Option<&'static str>,
) -> Application {
    let builder = crate::app::testing_builder(move |s| {
        let slot: Arc<Mutex<Option<Arc<Agent>>>> = Arc::new(Mutex::new(None));
        let slot_cb = Arc::clone(&slot);
        let agent = Agent::new_with_node(move |node, kind, params| {
            assert_eq!(node, SIGNING_HOST);
            assert_eq!(kind, action::MACOS_APP_SIGN);
            let order: AppSignOrder =
                serde_json::from_value(params.clone()).expect("valid AppSignOrder");
            order.validate().expect("order validates");
            assert_eq!(order.release_version, expected_version);
            assert_eq!(order.source_commit, expected_commit);
            let agent = slot_cb
                .lock()
                .expect("slot")
                .clone()
                .expect("agent installed");
            let out_bucket = object::out_bucket("orbit", node);
            agent.put_object(
                &out_bucket,
                order.output_object.as_str(),
                SIGNED_ZIP.to_vec(),
            );
            let receipt = AppSignReceipt {
                bundle: order.bundle,
                bundle_id: order.expected_bundle_id,
                team_id: TRUSTED_TEAM_ID.into(),
                signed_helpers: order.helpers,
                signed_cef_runtime: order.signed_cef_runtime,
                sha256: sha256_hex(SIGNED_ZIP),
                bytes: SIGNED_ZIP.len() as u64,
                output: OutputObjectRef {
                    bucket: out_bucket,
                    object: order.output_object,
                },
            };
            Ok(serde_json::to_value(receipt).expect("receipt json"))
        });
        *slot.lock().expect("slot") = Some(Arc::clone(&agent));
        s.bus = Arc::new(Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(agent));
    });
    if let Some(proxies) = trusted_proxies {
        let parsed = TrustedProxies::parse(proxies).expect("valid trusted proxies");
        builder
            .with_config(move |config, _| {
                config.set(parsed);
            })
            .create()
    } else {
        builder.create()
    }
}

fn signing_app() -> Application {
    signing_app_with_version("0.7.8", COMMIT, None)
}

fn proof_signing_app() -> Application {
    signing_app_with_version(
        APPROVED_CONN_SERVER_PROOF.version,
        APPROVED_CONN_SERVER_PROOF.source_commit,
        Some("127.0.0.1"),
    )
}

async fn seed_mini(app_state: &AppState, agent: &Agent) {
    let seal = agent.seal_key(SIGNING_HOST);
    db::sql(
        "INSERT INTO nodes (id, name, host, wireguard_ip, platform, agent, seal_key, created_at)
         VALUES (?5, ?1, ?2, ?2, 'macos', 1, ?3, ?4)",
    )
    .expect("insert mini")
    .bind(SIGNING_HOST)
    .bind("10.44.0.20")
    .bind(seal)
    .bind(db::ts(Utc::now()))
    .bind(orbit_hub_core::node_id::NodeId::new().to_string())
    .statement()
    .await
    .expect("insert mini");
    // The fake agent names its buckets by the node's name, as an agent from before the identities does.
    db::node_wire::test_legacy(SIGNING_HOST, None).await;
    crate::presence::test_heartbeat(SIGNING_HOST, Utc::now())
        .await
        .expect("heartbeat mini");
    app_state.node_states.record_known_roles(
        SIGNING_HOST,
        KnownRoles {
            known_roles: None,
            capabilities: vec![MACOS_APP_SIGN_CAPABILITY.into()],
            apple_signing_team_id: Some(TRUSTED_TEAM_ID.into()),
            apple_signing_targets: Vec::new(),
            app_install_targets: Vec::new(),
            ios_delivery_targets: Default::default(),
        },
    );
}

async fn seed_nick(grant_hub: bool, grant_mini: bool) {
    let now = Utc::now();
    db::sql(
        "INSERT INTO nodes (id, name, host, wireguard_ip, platform, agent, wireguard_public_key, created_at)
         VALUES (?5, ?1, ?2, ?2, 'macos', 1, ?3, ?4)",
    )
    .expect("insert operator")
    .bind(OPERATOR_NODE)
    .bind(NICK_IP.to_string())
    .bind(NICK_WG_KEY)
    .bind(db::ts(now))
    .bind(orbit_hub_core::node_id::NodeId::new().to_string())
    .statement()
    .await
    .expect("insert operator");
    crate::presence::test_heartbeat(OPERATOR_NODE, now)
        .await
        .expect("heartbeat operator");
    if grant_hub {
        db::access::add_grant(OPERATOR_NODE, SERVING_NODE, now)
            .await
            .expect("grant operator -> Hub");
    }
    if grant_mini {
        db::access::add_grant(OPERATOR_NODE, SIGNING_HOST, now)
            .await
            .expect("grant operator -> signer");
    }
}

async fn decode_http_error(response: Response) -> (StatusCode, Value) {
    let status = response.status();
    assert!(
        !status.is_success(),
        "repeated or failed signing response must never be 2xx, got {status}"
    );
    let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .expect("read error body");
    let body: Value = serde_json::from_slice(&bytes).expect("error JSON");
    (status, body)
}

async fn send_router_request(
    app: &Application,
    peer_ip: IpAddr,
    request: HttpRequest<Body>,
) -> Response {
    let mut request = request;
    request
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::new(peer_ip, 40000)));
    app.clone()
        .into_router()
        .oneshot(request)
        .await
        .expect("router call")
}

fn proof_request_builder(
    spec: &ConnServerProofSpec,
    timestamp_unix: i64,
    signing_key: &SigningKey,
) -> axum::http::request::Builder {
    let sig = sign_approval(signing_key, spec, timestamp_unix);
    HttpRequest::builder()
        .method(Method::POST)
        .uri(CONN_SERVER_PROOF_ROUTE)
        .header(header::HOST, "hub.orbit")
        .header(header::CONTENT_TYPE, "application/zip")
        .header(PROOF_TIMESTAMP_HEADER, timestamp_unix.to_string())
        .header(PROOF_SIGNATURE_HEADER, sig)
}

#[test]
fn production_proof_pins_and_timeouts_are_exact_and_distinct_from_test_key() {
    let spec = APPROVED_CONN_SERVER_PROOF;
    assert_eq!(
        spec.route,
        "/api/v1/internal/macos-signing/proof/conn-server-0.7.7"
    );
    assert_eq!(spec.operator_node, None);
    assert_eq!(spec.target, ReleaseTarget::ConnServer);
    assert_eq!(spec.target.policy().bundle_name(), "Conn Server.app");
    assert_eq!(spec.bundle_id, "dev.hardimpact.conn.server");
    assert_eq!(spec.target.policy().helper_layouts, &[&[][..]]);
    assert_eq!(spec.repository, "hardimpactdev/orbit");
    assert_eq!(spec.version, "0.7.7");
    assert_eq!(
        spec.source_commit,
        "a45eea0f8018a427559b236e70d9c4165bebef39"
    );
    assert_eq!(spec.unsigned_bytes, 19_667_715);
    assert_eq!(
        spec.unsigned_sha256,
        "01a695e37d75c955e0958eace38d6e7bab9b45126098020428e47c694b05135a"
    );
    assert_eq!(
        spec.public_key_hex,
        "73eccd782df56d84d13eb1fe113af862b0a8436394a9766725b5e75595649baa"
    );
    assert_eq!(spec.expires_at_unix, 1_797_613_200);
    assert!(spec.idempotency_key.len() <= 128);
    assert!(idb::is_valid_key(spec.idempotency_key));

    // Production public verification key parses strictly and is non-weak.
    let prod_key = parse_verifying_key(spec.public_key_hex).expect("valid production Ed25519 key");
    assert!(!prod_key.is_weak());

    // Production and test keys are completely separate.
    let test_key = test_signing_key();
    assert_ne!(
        test_key.verifying_key().as_bytes(),
        prod_key.as_bytes(),
        "test signing key must never match the pinned production public key"
    );

    // Canonical approval payload binds the exact production route and immutable artifact pins.
    let msg = canonical_approval_bytes(&spec, OPERATOR_NODE, TRUSTED_TEAM_ID, 1_797_353_200);
    assert_eq!(
        msg,
        concat!(
            "orbit-macos-signing-proof-v1\n",
            "POST /api/v1/internal/macos-signing/proof/conn-server-0.7.7\n",
            "caller=workstation-mac\n",
            "repository=hardimpactdev/orbit\n",
            "target=agent-station\n",
            "bundle=Conn Server.app\n",
            "bundle_id=dev.hardimpact.conn.server\n",
            "team_id=TEAMID1234\n",
            "version=0.7.7\n",
            "commit=a45eea0f8018a427559b236e70d9c4165bebef39\n",
            "unsigned_bytes=19667715\n",
            "unsigned_sha256=01a695e37d75c955e0958eace38d6e7bab9b45126098020428e47c694b05135a\n",
            "timestamp=1797353200\n",
        )
    );
    assert_eq!(msg.lines().count(), 13);

    // A signature created with the test key fails verification against the production key.
    let sig = test_key.sign(msg.as_bytes());
    assert!(prod_key.verify_strict(msg.as_bytes(), &sig).is_err());

    // Route timeout strictly exceeds the sum of all inner transfer, signing, and cleanup budgets.
    let defaults = SigningTimeouts::default();
    let min_required = defaults.transfer * 3 + defaults.operation + defaults.cleanup * 2;
    assert!(proof_route_timeout() > min_required);
    assert_eq!(proof_route_timeout(), Duration::from_secs(1_770));
}

#[laravel::test(app = crate::app::testing_mcp)]
async fn no_public_http_mcp_or_node_action_signing_endpoint_is_exposed(app: Application) {
    let ci_ip = Ipv4Addr::new(10, 44, 0, 55);
    db::access::insert_operator_node("ci-peer", &ci_ip.to_string(), "linux", Utc::now())
        .await
        .expect("insert ci-peer");
    db::access::add_grant("ci-peer", SERVING_NODE, Utc::now())
        .await
        .expect("grant ci-peer");

    // General parameterized signing endpoint and retired old proof path remain 404.
    let url = format!(
        "/internal/releases/macos/sign?target=agent-station&repository={APPROVED_REPOSITORY}&version=0.7.8&commit={COMMIT}&expected_input_sha256={}",
        sha256_hex(UNSIGNED_ZIP)
    );
    let old_proof_path = "/internal/macos-signing/proof/conn-server-0.7.7";
    for path in [url.as_str(), old_proof_path] {
        for ip in [SERVING_IP, ci_ip, Ipv4Addr::new(10, 44, 0, 250)] {
            app.request(Method::POST, path)
                .with_ip(ip)
                .header("Idempotency-Key", "unexposed-route-check")
                .body(UNSIGNED_ZIP.to_vec())
                .await
                .assert_status(StatusCode::NOT_FOUND);
        }
    }

    // Catalogue, OpenAPI, and MCP tools expose neither general signing nor the private proof route.
    assert!(
        !crate::api::catalogue().iter().any(|op| {
            op.name.contains("macos_sign")
                || op.name.contains("macos-sign")
                || op.name.contains("app_sign")
                || op.name.contains("app-sign")
                || op.path.contains("macos-sign")
                || op.path.contains("/macos/sign")
                || op.path.contains("/api/v1/internal/")
                || op.path.contains("conn-server-0.7.7")
        }),
        "macOS signing must not appear in the public API catalogue"
    );

    let openapi = app
        .get("/api/v1/openapi.json")
        .with_ip(SERVING_IP)
        .await
        .text();
    assert!(!openapi.contains("macos-signing"));
    assert!(!openapi.contains("macos.app_sign"));
    assert!(!openapi.contains("/api/v1/internal/"));
    assert!(!openapi.contains("conn-server-0.7.7"));

    let mcp_resp = app
        .post("/mcp")
        .with_ip(SERVING_IP)
        .json(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}}))
        .await;
    mcp_resp.assert_ok();
    let mcp_text = mcp_resp.text();
    let mcp_json: Value = serde_json::from_str(&mcp_text).expect("mcp tools/list JSON");
    let tools = mcp_json["result"]["tools"]
        .as_array()
        .expect("mcp tools array");
    assert!(
        !tools.iter().any(|tool| {
            let name = tool["name"].as_str().unwrap_or_default();
            name.contains("macos-sign")
                || name.contains("macos_sign")
                || name.contains("app-sign")
                || name.contains("app_sign")
        }),
        "macOS signing must not appear in MCP tools"
    );
    assert!(!mcp_text.contains("macos-signing"));
    assert!(!mcp_text.contains("macos.app_sign"));
    assert!(!mcp_text.contains("conn-server-0.7.7"));

    // Generic `node:action` cannot dispatch `macos.app_sign`.
    let action_resp = app
        .post(format!("/api/v1/nodes/{SIGNING_HOST}/actions"))
        .with_ip(SERVING_IP)
        .json(json!({"kind": action::MACOS_APP_SIGN, "params": {}}))
        .await;
    assert_ne!(action_resp.status(), StatusCode::ACCEPTED);
    assert_eq!(crate::api::tests::operation_count().await, 0);
}

#[laravel::test(app = proof_signing_app)]
async fn proof_route_https_ingress_path_binding_old_path_404_and_no_api_middleware(
    app: Application,
) {
    const EXACT_PROD_PATH: &str = "/api/v1/internal/macos-signing/proof/conn-server-0.7.7";
    const OLD_RETIRED_PATH: &str = "/internal/macos-signing/proof/conn-server-0.7.7";
    const MISSING_PROOF_MSG: &str =
        "Valid detached Ed25519 operator proof approval and fresh timestamp are required.";

    let s = state(&app).await;
    let agent = Arc::clone(s.bus.agent().expect("fake agent"));
    seed_mini(&s, &agent).await;
    seed_nick(true, true).await;

    let spec = fixture_proof_spec(UNSIGNED_ZIP);
    let now = TEST_NOW;
    app.resolve::<TestProofOverride>()
        .await
        .set(TestProofConfig {
            spec,
            timeouts: SigningTimeouts::default(),
            now_unix: Some(now),
            after_body_now_unix: None,
        });

    // 1. Unapproved empty POST over simulated trusted HTTPS proxy (with and without Content-Type)
    //    reaches the Hub proof handler and fails with 403 macos_signing.caller_forbidden + exact
    //    missing proof message.
    for ct in [None, Some("application/zip")] {
        let mut builder = HttpRequest::builder()
            .method(Method::POST)
            .uri(EXACT_PROD_PATH)
            .header(header::HOST, "hub.orbit")
            .header("x-forwarded-for", NICK_IP.to_string())
            .header("x-forwarded-proto", "https");
        if let Some(ct) = ct {
            builder = builder.header(header::CONTENT_TYPE, ct);
        }
        let resp = send_router_request(
            &app,
            Ipv4Addr::LOCALHOST.into(),
            builder.body(Body::empty()).expect("empty probe"),
        )
        .await;
        assert_eq!(
            resp.headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("private, no-store")
        );
        let (status, body) = decode_http_error(resp).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "ct={ct:?}: {body}");
        assert_eq!(body["error"]["code"], error_code::CALLER_FORBIDDEN);
        assert_eq!(body["error"]["message"], MISSING_PROOF_MSG);
    }

    // 2. Browser Origin header over simulated trusted HTTPS proxy is refused with 403 peer.origin_forbidden.
    let origin_req = HttpRequest::builder()
        .method(Method::POST)
        .uri(EXACT_PROD_PATH)
        .header(header::HOST, "hub.orbit")
        .header("x-forwarded-for", NICK_IP.to_string())
        .header("x-forwarded-proto", "https")
        .header(header::ORIGIN, "https://hub.orbit")
        .body(Body::empty())
        .expect("origin probe");
    let (status, body) =
        decode_http_error(send_router_request(&app, Ipv4Addr::LOCALHOST.into(), origin_req).await)
            .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"]["code"], "peer.origin_forbidden");

    // 3. Retired old path `/internal/macos-signing/proof/conn-server-0.7.7` returns 404 (no alias).
    let old_spec = ConnServerProofSpec {
        route: OLD_RETIRED_PATH,
        ..spec
    };
    let old_path_sig = sign_approval(&test_signing_key(), &old_spec, now);
    let old_path_req = HttpRequest::builder()
        .method(Method::POST)
        .uri(OLD_RETIRED_PATH)
        .header(header::HOST, "hub.orbit")
        .header("x-forwarded-for", NICK_IP.to_string())
        .header("x-forwarded-proto", "https")
        .header(header::CONTENT_TYPE, "application/zip")
        .header(PROOF_TIMESTAMP_HEADER, now.to_string())
        .header(PROOF_SIGNATURE_HEADER, &old_path_sig)
        .body(Body::from(UNSIGNED_ZIP.to_vec()))
        .expect("old path req");
    let (status, body) = decode_http_error(
        send_router_request(&app, Ipv4Addr::LOCALHOST.into(), old_path_req).await,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"]["code"], "not_found");

    // 4. Payload signed over the OLD path is refused when sent to the NEW path.
    let stale_route_sig_req = HttpRequest::builder()
        .method(Method::POST)
        .uri(EXACT_PROD_PATH)
        .header(header::HOST, "hub.orbit")
        .header("x-forwarded-for", NICK_IP.to_string())
        .header("x-forwarded-proto", "https")
        .header(header::CONTENT_TYPE, "application/zip")
        .header(PROOF_TIMESTAMP_HEADER, now.to_string())
        .header(PROOF_SIGNATURE_HEADER, &old_path_sig)
        .body(Body::from(UNSIGNED_ZIP.to_vec()))
        .expect("old signed payload");
    let (status, body) = decode_http_error(
        send_router_request(&app, Ipv4Addr::LOCALHOST.into(), stale_route_sig_req).await,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"]["code"], error_code::CALLER_FORBIDDEN);
    assert_eq!(body["error"]["message"], MISSING_PROOF_MSG);
    assert!(agent.runs().is_empty());

    // 5. Approved fixture signed over the NEW route succeeds via simulated trusted HTTPS proxy.
    let good_sig = sign_approval(&test_signing_key(), &spec, now);
    let ok_req = HttpRequest::builder()
        .method(Method::POST)
        .uri(EXACT_PROD_PATH)
        .header(header::HOST, "hub.orbit")
        .header("x-forwarded-for", NICK_IP.to_string())
        .header("x-forwarded-proto", "https")
        .header(header::CONTENT_TYPE, "application/zip")
        .header(header::CONTENT_LENGTH, UNSIGNED_ZIP.len().to_string())
        .header(PROOF_TIMESTAMP_HEADER, now.to_string())
        .header(PROOF_SIGNATURE_HEADER, good_sig)
        .body(Body::from(UNSIGNED_ZIP.to_vec()))
        .expect("approved req");
    let resp = send_router_request(&app, Ipv4Addr::LOCALHOST.into(), ok_req).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let signed_bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
        .await
        .expect("signed zip");
    assert_eq!(signed_bytes.as_ref(), SIGNED_ZIP);
    assert_eq!(agent.runs().len(), 1);
    assert_eq!(agent.stored_object_count(), 0);

    // 6. Proof route stays outside `/api/v1` `Api` middleware (no activity audit rows recorded).
    let activity_count: i64 = db::sql("SELECT COUNT(*) FROM activities")
        .expect("count activities")
        .scalar()
        .await
        .expect("query activities")
        .unwrap_or(0);
    assert_eq!(
        activity_count, 0,
        "proof route must remain outside /api/v1 Api audit middleware"
    );
}

#[laravel::test(app = proof_signing_app)]
async fn proof_route_signs_over_https_trusted_proxy_and_enforces_durable_one_shot(
    app: Application,
) {
    let s = state(&app).await;
    let agent = Arc::clone(s.bus.agent().expect("fake agent"));
    seed_mini(&s, &agent).await;
    seed_nick(true, true).await;

    let spec = fixture_proof_spec(UNSIGNED_ZIP);
    let now = TEST_NOW;
    let override_svc = app.resolve::<TestProofOverride>().await;
    override_svc.set(TestProofConfig {
        spec,
        timeouts: SigningTimeouts::default(),
        now_unix: Some(now),
        after_body_now_unix: None,
    });

    // 1. Happy path via trusted local HTTPS proxy (`https://hub.orbit`).
    let req = proof_request_builder(&spec, now, &test_signing_key())
        .header("x-forwarded-for", NICK_IP.to_string())
        .header("x-forwarded-proto", "https")
        .header(header::CONTENT_LENGTH, UNSIGNED_ZIP.len().to_string())
        .body(Body::from(UNSIGNED_ZIP.to_vec()))
        .expect("request");
    let resp = send_router_request(&app, Ipv4Addr::LOCALHOST.into(), req).await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("application/zip")
    );
    assert_eq!(
        resp.headers()
            .get(header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("private, no-store")
    );
    assert_eq!(
        resp.headers()
            .get("x-content-type-options")
            .and_then(|v| v.to_str().ok()),
        Some("nosniff")
    );
    assert_eq!(
        resp.headers()
            .get(header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok()),
        Some(SIGNED_ZIP.len().to_string().as_str())
    );
    assert_eq!(
        resp.headers()
            .get("x-orbit-repository")
            .and_then(|v| v.to_str().ok()),
        Some(APPROVED_REPOSITORY)
    );
    assert_eq!(
        resp.headers()
            .get("x-orbit-release-version")
            .and_then(|v| v.to_str().ok()),
        Some("0.7.7")
    );
    assert_eq!(
        resp.headers()
            .get("x-orbit-source-commit")
            .and_then(|v| v.to_str().ok()),
        Some(APPROVED_CONN_SERVER_PROOF.source_commit)
    );
    assert_eq!(
        resp.headers()
            .get("x-orbit-input-sha256")
            .and_then(|v| v.to_str().ok()),
        Some(spec.unsigned_sha256)
    );
    assert_eq!(
        resp.headers()
            .get("x-orbit-input-bytes")
            .and_then(|v| v.to_str().ok()),
        Some(spec.unsigned_bytes.to_string().as_str())
    );
    assert_eq!(
        resp.headers()
            .get("x-orbit-signed-sha256")
            .and_then(|v| v.to_str().ok()),
        Some(sha256_hex(SIGNED_ZIP).as_str())
    );
    assert_eq!(
        resp.headers()
            .get("x-orbit-signed-bytes")
            .and_then(|v| v.to_str().ok()),
        Some(SIGNED_ZIP.len().to_string().as_str())
    );
    assert_eq!(
        resp.headers()
            .get("x-orbit-bundle-id")
            .and_then(|v| v.to_str().ok()),
        Some("dev.hardimpact.conn.server")
    );
    assert_eq!(
        resp.headers()
            .get("x-orbit-team-id")
            .and_then(|v| v.to_str().ok()),
        Some(TRUSTED_TEAM_ID)
    );
    let op_id = resp
        .headers()
        .get("x-orbit-operation-id")
        .and_then(|v| v.to_str().ok())
        .expect("operation id header")
        .to_owned();
    let body_bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
        .await
        .expect("signed zip body");
    assert_eq!(body_bytes.as_ref(), SIGNED_ZIP);
    assert_eq!(agent.runs().len(), 1);
    assert_eq!(agent.stored_object_count(), 0);

    // 2. Replay with a fresh valid signature returns 410 artifact_not_retained (never re-runs).
    let replay_req = proof_request_builder(&spec, now + 5, &test_signing_key())
        .body(Body::from(UNSIGNED_ZIP.to_vec()))
        .expect("replay request");
    let replay_resp = send_router_request(&app, NICK_IP.into(), replay_req).await;
    assert_eq!(
        replay_resp
            .headers()
            .get(header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("private, no-store")
    );
    let (status, body) = decode_http_error(replay_resp).await;
    assert_eq!(status, StatusCode::GONE);
    assert_eq!(body["error"]["code"], error_code::ARTIFACT_NOT_RETAINED);
    assert_eq!(body["error"]["details"]["operation_id"], op_id);
    assert_eq!(
        body["error"]["details"]["receipt"]["sha256"],
        sha256_hex(SIGNED_ZIP).as_str()
    );
    assert_eq!(agent.runs().len(), 1);

    // 3. Even if the idempotency row is removed, the durable Operation guard keeps it one-shot.
    db::sql("DELETE FROM operation_idempotency_keys")
        .expect("delete idempotency keys")
        .statement()
        .await
        .expect("clear idempotency keys");
    let post_expiry_req = proof_request_builder(&spec, now + 10, &test_signing_key())
        .body(Body::from(UNSIGNED_ZIP.to_vec()))
        .expect("post expiry replay");
    let (status, body) =
        decode_http_error(send_router_request(&app, NICK_IP.into(), post_expiry_req).await).await;
    assert_eq!(status, StatusCode::GONE);
    assert_eq!(body["error"]["code"], error_code::ARTIFACT_NOT_RETAINED);
    assert_eq!(body["error"]["details"]["operation_id"], op_id);
    assert_eq!(
        body["error"]["details"]["receipt"]["sha256"],
        sha256_hex(SIGNED_ZIP).as_str()
    );
    assert_eq!(agent.runs().len(), 1);
}

#[laravel::test(app = proof_signing_app)]
async fn proof_route_enforces_exact_nick_identity_grants_wg_key_and_no_control_plane_fallback(
    app: Application,
) {
    let s = state(&app).await;
    let agent = Arc::clone(s.bus.agent().expect("fake agent"));
    seed_mini(&s, &agent).await;

    let spec = fixture_proof_spec(UNSIGNED_ZIP);
    let now = TEST_NOW;
    app.resolve::<TestProofOverride>()
        .await
        .set(TestProofConfig {
            spec,
            timeouts: SigningTimeouts::default(),
            now_unix: Some(now),
            after_body_now_unix: None,
        });

    // Unauthenticated / unknown IP and trusted proxy without X-Forwarded-For fail closed.
    let unknown_req = proof_request_builder(&spec, now, &test_signing_key())
        .body(Body::from(UNSIGNED_ZIP.to_vec()))
        .expect("req");
    let (status, body) = decode_http_error(
        send_router_request(&app, Ipv4Addr::new(10, 44, 0, 250).into(), unknown_req).await,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"]["code"], "peer.identity_unknown");

    let missing_xff = proof_request_builder(&spec, now, &test_signing_key())
        .body(Body::from(UNSIGNED_ZIP.to_vec()))
        .expect("req");
    let (status, body) =
        decode_http_error(send_router_request(&app, Ipv4Addr::LOCALHOST.into(), missing_xff).await)
            .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"]["code"], "peer.identity_unknown");

    // Control-plane Hub (`SERVING_IP`) is refused (no fallback even for control-plane callers).
    let hub_req = proof_request_builder(&spec, now, &test_signing_key())
        .body(Body::from(UNSIGNED_ZIP.to_vec()))
        .expect("req");
    let (status, body) =
        decode_http_error(send_router_request(&app, SERVING_IP.into(), hub_req).await).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"]["code"], error_code::CALLER_FORBIDDEN);

    // Another active `hub` role node is refused.
    let gw2_ip = Ipv4Addr::new(10, 44, 0, 8);
    db::insert_node("hub-2", &gw2_ip.to_string(), &["hub".into()], Utc::now())
        .await
        .expect("insert hub-2");
    db::access::set_address("hub-2", Some(&gw2_ip.to_string()))
        .await
        .expect("set gw2 ip");
    db::set_role("hub-2", "hub", "active", Utc::now())
        .await
        .expect("activate gw2");
    let gw2_req = proof_request_builder(&spec, now, &test_signing_key())
        .body(Body::from(UNSIGNED_ZIP.to_vec()))
        .expect("req");
    let (status, body) =
        decode_http_error(send_router_request(&app, gw2_ip.into(), gw2_req).await).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"]["code"], error_code::CALLER_FORBIDDEN);

    // Ordinary macOS peer with WG key and grants to BOTH Hub and mini is refused.
    let other_mac_ip = Ipv4Addr::new(10, 44, 0, 55);
    db::sql(
        "INSERT INTO nodes (id, name, host, wireguard_ip, platform, agent, wireguard_public_key, created_at)
         VALUES (?4, 'other-mac', ?1, ?1, 'macos', 1, ?2, ?3)",
    )
    .expect("insert other-mac")
    .bind(other_mac_ip.to_string())
    .bind("BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB=")
    .bind(db::ts(Utc::now()))
    .bind(orbit_hub_core::node_id::NodeId::new().to_string())
    .statement()
    .await
    .expect("insert other-mac");
    db::access::add_grant("other-mac", "hub-2", Utc::now())
        .await
        .expect("grant gw");
    db::access::add_grant("other-mac", SIGNING_HOST, Utc::now())
        .await
        .expect("grant mini");
    let other_req = proof_request_builder(&spec, now, &test_signing_key())
        .body(Body::from(UNSIGNED_ZIP.to_vec()))
        .expect("req");
    let (status, body) =
        decode_http_error(send_router_request(&app, other_mac_ip.into(), other_req).await).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"]["code"], error_code::CALLER_FORBIDDEN);

    // `mini` itself is refused.
    let mini_req = proof_request_builder(&spec, now, &test_signing_key())
        .body(Body::from(UNSIGNED_ZIP.to_vec()))
        .expect("req");
    let (status, body) = decode_http_error(
        send_router_request(&app, Ipv4Addr::new(10, 44, 0, 20).into(), mini_req).await,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"]["code"], error_code::CALLER_FORBIDDEN);

    // Seed `nick` WITHOUT grants -> refused.
    seed_nick(false, false).await;
    let no_grants = proof_request_builder(&spec, now, &test_signing_key())
        .body(Body::from(UNSIGNED_ZIP.to_vec()))
        .expect("req");
    let (status, body) =
        decode_http_error(send_router_request(&app, NICK_IP.into(), no_grants).await).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"]["code"], error_code::CALLER_FORBIDDEN);

    // Grant only to active Hub (`hub-2`), missing `mini` grant -> refused.
    db::access::add_grant(OPERATOR_NODE, "hub-2", Utc::now())
        .await
        .expect("grant nick -> hub-2");
    let only_gw = proof_request_builder(&spec, now, &test_signing_key())
        .body(Body::from(UNSIGNED_ZIP.to_vec()))
        .expect("req");
    let (status, body) =
        decode_http_error(send_router_request(&app, NICK_IP.into(), only_gw).await).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"]["code"], error_code::CALLER_FORBIDDEN);

    // Grant `mini` as well, then remove `wireguard_public_key` -> refused.
    db::access::add_grant(OPERATOR_NODE, SIGNING_HOST, Utc::now())
        .await
        .expect("grant nick -> mini");
    db::sql("UPDATE nodes SET wireguard_public_key = NULL WHERE name = ?1")
        .expect("clear wg key")
        .bind(OPERATOR_NODE)
        .update()
        .await
        .expect("clear wg key");
    let no_wg_key = proof_request_builder(&spec, now, &test_signing_key())
        .body(Body::from(UNSIGNED_ZIP.to_vec()))
        .expect("req");
    let (status, body) =
        decode_http_error(send_router_request(&app, NICK_IP.into(), no_wg_key).await).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"]["code"], error_code::CALLER_FORBIDDEN);

    // Restore WG key, set platform to `linux` -> refused.
    db::sql("UPDATE nodes SET wireguard_public_key = ?1, platform = 'linux' WHERE name = ?2")
        .expect("set linux")
        .bind(NICK_WG_KEY)
        .bind(OPERATOR_NODE)
        .update()
        .await
        .expect("set linux");
    let linux_nick = proof_request_builder(&spec, now, &test_signing_key())
        .body(Body::from(UNSIGNED_ZIP.to_vec()))
        .expect("req");
    let (status, body) =
        decode_http_error(send_router_request(&app, NICK_IP.into(), linux_nick).await).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"]["code"], error_code::CALLER_FORBIDDEN);

    assert!(agent.runs().is_empty());
    assert_eq!(crate::api::tests::operation_count().await, 0);
}

#[laravel::test(app = proof_signing_app)]
async fn proof_route_denies_all_browsers_and_untrusted_hosts(app: Application) {
    let s = state(&app).await;
    let agent = Arc::clone(s.bus.agent().expect("fake agent"));
    seed_mini(&s, &agent).await;
    seed_nick(true, true).await;

    let spec = fixture_proof_spec(UNSIGNED_ZIP);
    let now = TEST_NOW;
    app.resolve::<TestProofOverride>()
        .await
        .set(TestProofConfig {
            spec,
            timeouts: SigningTimeouts::default(),
            now_unix: Some(now),
            after_body_now_unix: None,
        });

    let cases: &[(&str, &str)] = &[
        ("origin", "https://hub.orbit"),
        ("origin", "https://attacker.example"),
        ("sec-fetch-site", "same-origin"),
        ("sec-fetch-site", "none"),
        ("sec-fetch-site", "cross-site"),
        ("sec-fetch-mode", "cors"),
        ("sec-fetch-dest", "empty"),
    ];
    for (hdr, val) in cases {
        let req = proof_request_builder(&spec, now, &test_signing_key())
            .header(*hdr, *val)
            .body(Body::from(UNSIGNED_ZIP.to_vec()))
            .expect("req");
        let (status, body) =
            decode_http_error(send_router_request(&app, NICK_IP.into(), req).await).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{hdr}: {val}");
        assert_eq!(body["error"]["code"], "peer.origin_forbidden");
    }

    // Rebound Host is refused.
    let sig = sign_approval(&test_signing_key(), &spec, now);
    let rebound = HttpRequest::builder()
        .method(Method::POST)
        .uri(CONN_SERVER_PROOF_ROUTE)
        .header(header::HOST, "attacker.example")
        .header(header::CONTENT_TYPE, "application/zip")
        .header(PROOF_TIMESTAMP_HEADER, now.to_string())
        .header(PROOF_SIGNATURE_HEADER, sig)
        .body(Body::from(UNSIGNED_ZIP.to_vec()))
        .expect("rebound");
    let (status, body) =
        decode_http_error(send_router_request(&app, NICK_IP.into(), rebound).await).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"]["code"], "peer.origin_forbidden");

    // Direct loopback without trusted proxy is refused (tested on app with empty TrustedProxies).
    let no_proxy_app = signing_app_with_version(
        APPROVED_CONN_SERVER_PROOF.version,
        APPROVED_CONN_SERVER_PROOF.source_commit,
        None,
    );
    let loopback_req = proof_request_builder(&spec, now, &test_signing_key())
        .header("x-forwarded-for", NICK_IP.to_string())
        .body(Body::from(UNSIGNED_ZIP.to_vec()))
        .expect("loopback");
    let (status, body) = decode_http_error(
        send_router_request(&no_proxy_app, Ipv4Addr::LOCALHOST.into(), loopback_req).await,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"]["code"], "peer.identity_unknown");

    assert!(agent.runs().is_empty());
}

#[laravel::test(app = proof_signing_app)]
async fn proof_route_enforces_ed25519_approval_freshness_expiry_and_rejects_unpinned_key(
    app: Application,
) {
    let s = state(&app).await;
    let agent = Arc::clone(s.bus.agent().expect("fake agent"));
    seed_mini(&s, &agent).await;
    seed_nick(true, true).await;

    let override_svc = app.resolve::<TestProofOverride>().await;

    // 1. Pinned production public key rejects a signature from the test key (controlled clock so
    //    this check still runs cleanly after the production proof window expires).
    let prod_now = APPROVED_CONN_SERVER_PROOF.expires_at_unix - 60;
    override_svc.set(TestProofConfig {
        spec: APPROVED_CONN_SERVER_PROOF,
        timeouts: SigningTimeouts::default(),
        now_unix: Some(prod_now),
        after_body_now_unix: None,
    });
    let wrong_key_prod =
        proof_request_builder(&APPROVED_CONN_SERVER_PROOF, prod_now, &test_signing_key())
            .body(Body::from(UNSIGNED_ZIP.to_vec()))
            .expect("prod wrong key");
    let (status, body) =
        decode_http_error(send_router_request(&app, NICK_IP.into(), wrong_key_prod).await).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"]["code"], error_code::CALLER_FORBIDDEN);

    let spec = fixture_proof_spec(UNSIGNED_ZIP);
    let now = TEST_NOW;
    override_svc.set(TestProofConfig {
        spec,
        timeouts: SigningTimeouts::default(),
        now_unix: Some(now),
        after_body_now_unix: None,
    });

    // 2. Missing signature or timestamp, duplicate headers, bad timestamp, expired (>300s),
    //    future (>30s), wrong signing key, corrupted base64, signed wrong timestamp.
    let valid_sig = sign_approval(&test_signing_key(), &spec, now);
    let other_key = SigningKey::from_bytes(&OTHER_TEST_SIGNING_SEED);
    let bad_requests: Vec<HttpRequest<Body>> = vec![
        // Missing signature.
        HttpRequest::builder()
            .method(Method::POST)
            .uri(CONN_SERVER_PROOF_ROUTE)
            .header(header::HOST, "hub.orbit")
            .header(header::CONTENT_TYPE, "application/zip")
            .header(PROOF_TIMESTAMP_HEADER, now.to_string())
            .body(Body::from(UNSIGNED_ZIP.to_vec()))
            .unwrap(),
        // Missing timestamp.
        HttpRequest::builder()
            .method(Method::POST)
            .uri(CONN_SERVER_PROOF_ROUTE)
            .header(header::HOST, "hub.orbit")
            .header(header::CONTENT_TYPE, "application/zip")
            .header(PROOF_SIGNATURE_HEADER, &valid_sig)
            .body(Body::from(UNSIGNED_ZIP.to_vec()))
            .unwrap(),
        // Duplicate timestamp.
        HttpRequest::builder()
            .method(Method::POST)
            .uri(CONN_SERVER_PROOF_ROUTE)
            .header(header::HOST, "hub.orbit")
            .header(header::CONTENT_TYPE, "application/zip")
            .header(PROOF_TIMESTAMP_HEADER, now.to_string())
            .header(PROOF_TIMESTAMP_HEADER, now.to_string())
            .header(PROOF_SIGNATURE_HEADER, &valid_sig)
            .body(Body::from(UNSIGNED_ZIP.to_vec()))
            .unwrap(),
        // Duplicate signature.
        HttpRequest::builder()
            .method(Method::POST)
            .uri(CONN_SERVER_PROOF_ROUTE)
            .header(header::HOST, "hub.orbit")
            .header(header::CONTENT_TYPE, "application/zip")
            .header(PROOF_TIMESTAMP_HEADER, now.to_string())
            .header(PROOF_SIGNATURE_HEADER, &valid_sig)
            .header(PROOF_SIGNATURE_HEADER, &valid_sig)
            .body(Body::from(UNSIGNED_ZIP.to_vec()))
            .unwrap(),
        // Stale timestamp (301s old).
        proof_request_builder(&spec, now - 301, &test_signing_key())
            .body(Body::from(UNSIGNED_ZIP.to_vec()))
            .unwrap(),
        // Future timestamp beyond skew (31s ahead).
        proof_request_builder(&spec, now + 31, &test_signing_key())
            .body(Body::from(UNSIGNED_ZIP.to_vec()))
            .unwrap(),
        // Leading zero in timestamp.
        HttpRequest::builder()
            .method(Method::POST)
            .uri(CONN_SERVER_PROOF_ROUTE)
            .header(header::HOST, "hub.orbit")
            .header(header::CONTENT_TYPE, "application/zip")
            .header(PROOF_TIMESTAMP_HEADER, format!("0{now}"))
            .header(PROOF_SIGNATURE_HEADER, &valid_sig)
            .body(Body::from(UNSIGNED_ZIP.to_vec()))
            .unwrap(),
        // Wrong Ed25519 key.
        proof_request_builder(&spec, now, &other_key)
            .body(Body::from(UNSIGNED_ZIP.to_vec()))
            .unwrap(),
        // Signature over different timestamp than header.
        HttpRequest::builder()
            .method(Method::POST)
            .uri(CONN_SERVER_PROOF_ROUTE)
            .header(header::HOST, "hub.orbit")
            .header(header::CONTENT_TYPE, "application/zip")
            .header(PROOF_TIMESTAMP_HEADER, now.to_string())
            .header(
                PROOF_SIGNATURE_HEADER,
                sign_approval(&test_signing_key(), &spec, now - 1),
            )
            .body(Body::from(UNSIGNED_ZIP.to_vec()))
            .unwrap(),
        // Truncated/invalid base64 signature.
        HttpRequest::builder()
            .method(Method::POST)
            .uri(CONN_SERVER_PROOF_ROUTE)
            .header(header::HOST, "hub.orbit")
            .header(header::CONTENT_TYPE, "application/zip")
            .header(PROOF_TIMESTAMP_HEADER, now.to_string())
            .header(PROOF_SIGNATURE_HEADER, "not-a-valid-signature")
            .body(Body::from(UNSIGNED_ZIP.to_vec()))
            .unwrap(),
    ];

    for (idx, req) in bad_requests.into_iter().enumerate() {
        let (status, body) =
            decode_http_error(send_router_request(&app, NICK_IP.into(), req).await).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "case {idx}: {body}");
        assert_eq!(
            body["error"]["code"],
            error_code::CALLER_FORBIDDEN,
            "case {idx}: {body}"
        );
        // Never echo signature or key material in error messages.
        let serialized = body.to_string();
        assert!(!serialized.contains(&valid_sig));
        assert!(!serialized.contains(spec.public_key_hex));
    }

    // 3. Hard proof expiry refuses with 410 macos_signing.proof_expired.
    let expired_now = spec.expires_at_unix + 1;
    override_svc.set(TestProofConfig {
        spec,
        timeouts: SigningTimeouts::default(),
        now_unix: Some(expired_now),
        after_body_now_unix: None,
    });
    let expired_req = proof_request_builder(&spec, expired_now, &test_signing_key())
        .body(Body::from(UNSIGNED_ZIP.to_vec()))
        .expect("expired req");
    let (status, body) =
        decode_http_error(send_router_request(&app, NICK_IP.into(), expired_req).await).await;
    assert_eq!(status, StatusCode::GONE);
    assert_eq!(body["error"]["code"], PROOF_EXPIRED_CODE);

    // 3b. Post-body-read recheck: a slow upload that starts valid but crosses the 5-min approval
    //     freshness window or hard proof expiry before body read completes is refused before dispatch.
    override_svc.set(TestProofConfig {
        spec,
        timeouts: SigningTimeouts::default(),
        now_unix: Some(now),
        after_body_now_unix: Some(now + PROOF_APPROVAL_MAX_AGE_SECS + 1),
    });
    let stale_after_body = proof_request_builder(&spec, now, &test_signing_key())
        .body(Body::from(UNSIGNED_ZIP.to_vec()))
        .expect("stale after body");
    let (status, body) =
        decode_http_error(send_router_request(&app, NICK_IP.into(), stale_after_body).await).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"]["code"], error_code::CALLER_FORBIDDEN);

    override_svc.set(TestProofConfig {
        spec,
        timeouts: SigningTimeouts::default(),
        now_unix: Some(spec.expires_at_unix - 1),
        after_body_now_unix: Some(spec.expires_at_unix + 1),
    });
    let expired_after_body =
        proof_request_builder(&spec, spec.expires_at_unix - 1, &test_signing_key())
            .body(Body::from(UNSIGNED_ZIP.to_vec()))
            .expect("expired after body");
    let (status, body) =
        decode_http_error(send_router_request(&app, NICK_IP.into(), expired_after_body).await)
            .await;
    assert_eq!(status, StatusCode::GONE);
    assert_eq!(body["error"]["code"], PROOF_EXPIRED_CODE);

    // 4. Boundary timestamps (300s old and 30s ahead) are accepted by verification.
    override_svc.set(TestProofConfig {
        spec,
        timeouts: SigningTimeouts::default(),
        now_unix: Some(now),
        after_body_now_unix: None,
    });
    for boundary_ts in [now - 300, now + 30] {
        let mut hdrs = HeaderMap::new();
        hdrs.insert(
            HeaderName::from_static(PROOF_TIMESTAMP_HEADER),
            HeaderValue::from_str(&boundary_ts.to_string()).unwrap(),
        );
        hdrs.insert(
            HeaderName::from_static(PROOF_SIGNATURE_HEADER),
            HeaderValue::from_str(&sign_approval(&test_signing_key(), &spec, boundary_ts)).unwrap(),
        );
        verify_operator_approval(&hdrs, &spec, OPERATOR_NODE, TRUSTED_TEAM_ID, now)
            .expect("boundary timestamp within window must validate");
    }

    // 5. Neither signature, public key, nor proof timestamp header is ever logged on failure or success.
    let captured = Arc::new(Mutex::new(Vec::<u8>::new()));
    #[derive(Clone)]
    struct LogSink(Arc<Mutex<Vec<u8>>>);
    impl std::io::Write for LogSink {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().expect("log sink").extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_writer({
            let sink = LogSink(Arc::clone(&captured));
            move || sink.clone()
        })
        .finish();
    let bad_sig_val = sign_approval(&other_key, &spec, now);
    let good_sig_val = sign_approval(&test_signing_key(), &spec, now);
    let ts_str = now.to_string();
    {
        use tracing::instrument::WithSubscriber as _;
        let fail_req = proof_request_builder(&spec, now, &other_key)
            .body(Body::from(UNSIGNED_ZIP.to_vec()))
            .unwrap();
        let _ = send_router_request(&app, NICK_IP.into(), fail_req)
            .with_subscriber(subscriber)
            .await;
    }
    let logs = String::from_utf8_lossy(&captured.lock().expect("logs")).into_owned();
    assert!(!logs.contains(&bad_sig_val), "bad signature leaked in logs");
    assert!(!logs.contains(&good_sig_val), "signature leaked in logs");
    assert!(
        !logs.contains(spec.public_key_hex),
        "public key leaked in logs"
    );
    assert!(!logs.contains(&ts_str), "proof timestamp leaked in logs");
    assert!(
        !logs.to_ascii_lowercase().contains(PROOF_SIGNATURE_HEADER),
        "proof signature header name leaked in logs"
    );
    assert!(
        !logs.to_ascii_lowercase().contains(PROOF_TIMESTAMP_HEADER),
        "proof timestamp header name leaked in logs"
    );

    assert!(agent.runs().is_empty());
    assert_eq!(crate::api::tests::operation_count().await, 0);
}

#[laravel::test(app = proof_signing_app)]
async fn proof_route_rejects_malformed_requests_wrong_length_and_wrong_digest_before_dispatch(
    app: Application,
) {
    let s = state(&app).await;
    let agent = Arc::clone(s.bus.agent().expect("fake agent"));
    seed_mini(&s, &agent).await;
    seed_nick(true, true).await;

    let spec = fixture_proof_spec(UNSIGNED_ZIP);
    let now = TEST_NOW;
    let override_svc = app.resolve::<TestProofOverride>().await;
    override_svc.set(TestProofConfig {
        spec,
        timeouts: SigningTimeouts::default(),
        now_unix: Some(now),
        after_body_now_unix: None,
    });

    // Wrong HTTP methods -> 405 method_not_allowed.
    for method in [Method::GET, Method::PUT, Method::DELETE] {
        let req = HttpRequest::builder()
            .method(method)
            .uri(CONN_SERVER_PROOF_ROUTE)
            .header(header::HOST, "hub.orbit")
            .body(Body::empty())
            .unwrap();
        let (status, body) =
            decode_http_error(send_router_request(&app, NICK_IP.into(), req).await).await;
        assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(body["error"]["code"], "method_not_allowed");
    }

    // Query parameters -> 422 validation.failed.
    for uri in [
        format!("{CONN_SERVER_PROOF_ROUTE}?version=0.7.8"),
        format!("{CONN_SERVER_PROOF_ROUTE}?"),
    ] {
        let req = HttpRequest::builder()
            .method(Method::POST)
            .uri(uri)
            .header(header::HOST, "hub.orbit")
            .header(header::CONTENT_TYPE, "application/zip")
            .header(PROOF_TIMESTAMP_HEADER, now.to_string())
            .header(
                PROOF_SIGNATURE_HEADER,
                sign_approval(&test_signing_key(), &spec, now),
            )
            .body(Body::from(UNSIGNED_ZIP.to_vec()))
            .unwrap();
        let (status, body) =
            decode_http_error(send_router_request(&app, NICK_IP.into(), req).await).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body["error"]["code"], error_code::VALIDATION_FAILED);
    }

    // Caller-supplied Idempotency-Key -> 422 validation.failed.
    let keyed = proof_request_builder(&spec, now, &test_signing_key())
        .header("idempotency-key", "caller-retry-key")
        .body(Body::from(UNSIGNED_ZIP.to_vec()))
        .unwrap();
    let (status, body) =
        decode_http_error(send_router_request(&app, NICK_IP.into(), keyed).await).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"]["code"], error_code::VALIDATION_FAILED);

    // Missing or wrong Content-Type (including raw non-JSON under application/json and multipart)
    // must be rejected BEFORE any body bytes are read by the framework or handler.
    for ct in [
        None,
        Some("application/json"),
        Some("application/octet-stream"),
        Some("multipart/form-data"),
        Some("text/plain"),
        Some("application/zip; charset=utf-8"),
    ] {
        let read_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = Arc::clone(&read_count);
        let stream = futures::stream::poll_fn(move |_cx| {
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            std::task::Poll::Ready(Some(Ok::<axum::body::Bytes, std::io::Error>(
                axum::body::Bytes::from_static(UNSIGNED_ZIP),
            )))
        });
        let mut builder = HttpRequest::builder()
            .method(Method::POST)
            .uri(CONN_SERVER_PROOF_ROUTE)
            .header(header::HOST, "hub.orbit")
            .header(PROOF_TIMESTAMP_HEADER, now.to_string())
            .header(
                PROOF_SIGNATURE_HEADER,
                sign_approval(&test_signing_key(), &spec, now),
            );
        if let Some(ct) = ct {
            builder = builder.header(header::CONTENT_TYPE, ct);
        }
        let req = builder.body(Body::from_stream(stream)).unwrap();
        let (status, body) =
            decode_http_error(send_router_request(&app, NICK_IP.into(), req).await).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "ct={ct:?}");
        assert_eq!(body["error"]["code"], error_code::VALIDATION_FAILED);
        assert_eq!(
            read_count.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "ct={ct:?} must not read any body bytes before rejecting"
        );
    }

    // Unauthenticated or unauthorized oversized streamed requests (JSON, multipart, or ZIP) must
    // NEVER cause the framework or handler to read a single body byte, and Content-Length above
    // the exact pinned 19,667,715-byte bound is rejected by LimitBody::bytes with 413.
    for (peer, ct) in [
        (Ipv4Addr::new(10, 44, 0, 250), "application/json"),
        (Ipv4Addr::new(10, 44, 0, 250), "multipart/form-data"),
        (Ipv4Addr::new(10, 44, 0, 250), "application/zip"),
        (SERVING_IP, "application/json"),
        (SERVING_IP, "application/zip"),
    ] {
        let read_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = Arc::clone(&read_count);
        let huge_stream = futures::stream::poll_fn(move |_cx| {
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            std::task::Poll::Ready(Some(Ok::<axum::body::Bytes, std::io::Error>(
                axum::body::Bytes::from(vec![b'A'; 1024 * 1024]),
            )))
        });
        let req = HttpRequest::builder()
            .method(Method::POST)
            .uri(CONN_SERVER_PROOF_ROUTE)
            .header(header::HOST, "hub.orbit")
            .header(header::CONTENT_TYPE, ct)
            .body(Body::from_stream(huge_stream))
            .unwrap();
        let (status, _body) =
            decode_http_error(send_router_request(&app, peer.into(), req).await).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "peer={peer} ct={ct}");
        assert_eq!(
            read_count.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "unauthorized peer={peer} ct={ct} must read zero body bytes"
        );
    }

    // Declared Content-Length above the exact pinned 19,667,715-byte bound is refused before
    // reading any body bytes (413 Payload Too Large from LimitBody::bytes).
    let over_pinned = APPROVED_CONN_SERVER_PROOF.unsigned_bytes + 1;
    let over_read_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let over_counter = Arc::clone(&over_read_count);
    let over_stream = futures::stream::poll_fn(move |_cx| {
        over_counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        std::task::Poll::Ready(Some(Ok::<axum::body::Bytes, std::io::Error>(
            axum::body::Bytes::from_static(b"PK\x03\x04"),
        )))
    });
    let over_req = HttpRequest::builder()
        .method(Method::POST)
        .uri(CONN_SERVER_PROOF_ROUTE)
        .header(header::HOST, "hub.orbit")
        .header(header::CONTENT_TYPE, "application/zip")
        .header(header::CONTENT_LENGTH, over_pinned.to_string())
        .body(Body::from_stream(over_stream))
        .unwrap();
    let (status, _body) = decode_http_error(
        send_router_request(&app, Ipv4Addr::new(10, 44, 0, 250).into(), over_req).await,
    )
    .await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(over_read_count.load(std::sync::atomic::Ordering::SeqCst), 0);

    // Malformed / duplicate Content-Length -> 422 validation.failed.
    let bad_cl = proof_request_builder(&spec, now, &test_signing_key())
        .header(header::CONTENT_LENGTH, "not-a-number")
        .body(Body::from(UNSIGNED_ZIP.to_vec()))
        .unwrap();
    let (status, body) =
        decode_http_error(send_router_request(&app, NICK_IP.into(), bad_cl).await).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"]["code"], error_code::VALIDATION_FAILED);

    // Empty body -> 422 macos_signing.archive_invalid.
    let empty_req = proof_request_builder(&spec, now, &test_signing_key())
        .body(Body::empty())
        .unwrap();
    let (status, body) =
        decode_http_error(send_router_request(&app, NICK_IP.into(), empty_req).await).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"]["code"], error_code::ARCHIVE_INVALID);

    // Exact length but not a ZIP (`PK\x03\x04` missing) -> 422 macos_signing.archive_invalid.
    let non_zip = vec![b'X'; UNSIGNED_ZIP.len()];
    let non_zip_req = proof_request_builder(&spec, now, &test_signing_key())
        .body(Body::from(non_zip))
        .unwrap();
    let (status, body) =
        decode_http_error(send_router_request(&app, NICK_IP.into(), non_zip_req).await).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"]["code"], error_code::ARCHIVE_INVALID);

    // Wrong length (short by 1 byte, long by 1 byte, and streamed without Content-Length) -> 422 input_mismatch.
    let short_zip = UNSIGNED_ZIP[..UNSIGNED_ZIP.len() - 1].to_vec();
    let mut long_zip = UNSIGNED_ZIP.to_vec();
    long_zip.push(0x00);
    for wrong_len in [short_zip, long_zip] {
        let req = proof_request_builder(&spec, now, &test_signing_key())
            .body(Body::from(wrong_len))
            .unwrap();
        let (status, body) =
            decode_http_error(send_router_request(&app, NICK_IP.into(), req).await).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body["error"]["code"], error_code::INPUT_MISMATCH);
    }

    // Wrong digest (exact length, valid PK\x03\x04, 1 bit flipped) -> 422 input_mismatch.
    let mut flipped = UNSIGNED_ZIP.to_vec();
    *flipped.last_mut().expect("non-empty") ^= 0x01;
    let wrong_digest = proof_request_builder(&spec, now, &test_signing_key())
        .header(header::CONTENT_LENGTH, flipped.len().to_string())
        .body(Body::from(flipped))
        .unwrap();
    let (status, body) =
        decode_http_error(send_router_request(&app, NICK_IP.into(), wrong_digest).await).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"]["code"], error_code::INPUT_MISMATCH);

    // Stream error / mid-upload client disconnect -> 422 archive_invalid with zero side effects.
    let failing_stream = futures::stream::iter(vec![
        Ok::<axum::body::Bytes, std::io::Error>(axum::body::Bytes::from_static(b"PK\x03\x04part")),
        Err(std::io::Error::new(
            std::io::ErrorKind::ConnectionReset,
            "simulated disconnect",
        )),
    ]);
    let broken_upload = proof_request_builder(&spec, now, &test_signing_key())
        .body(Body::from_stream(failing_stream))
        .unwrap();
    let (status, body) =
        decode_http_error(send_router_request(&app, NICK_IP.into(), broken_upload).await).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"]["code"], error_code::ARCHIVE_INVALID);

    // Body > 2 MiB reaches handler (LimitBody::none() is active) and fails exact digest check cleanly.
    let large_len = 2 * 1024 * 1024 + 1024;
    let mut large_wrong = vec![0u8; large_len];
    large_wrong[..4].copy_from_slice(b"PK\x03\x04");
    let mut large_spec = spec;
    large_spec.unsigned_bytes = large_len as u64;
    override_svc.set(TestProofConfig {
        spec: large_spec,
        timeouts: SigningTimeouts::default(),
        now_unix: Some(now),
        after_body_now_unix: None,
    });
    let large_req = proof_request_builder(&large_spec, now, &test_signing_key())
        .header(header::CONTENT_LENGTH, large_len.to_string())
        .body(Body::from(large_wrong))
        .unwrap();
    let (status, body) =
        decode_http_error(send_router_request(&app, NICK_IP.into(), large_req).await).await;
    assert_eq!(
        status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "2+ MiB upload must bypass framework 2 MiB limit and hit digest check: {body}"
    );
    assert_eq!(body["error"]["code"], error_code::INPUT_MISMATCH);

    assert!(agent.runs().is_empty());
    assert_eq!(agent.stored_object_count(), 0);
    assert_eq!(crate::api::tests::operation_count().await, 0);
}

#[laravel::test(app = proof_signing_app)]
async fn proof_route_handles_concurrent_in_flight_and_caller_disconnect_cleanly(app: Application) {
    let s = state(&app).await;
    let agent = Arc::clone(s.bus.agent().expect("fake agent"));
    seed_mini(&s, &agent).await;
    seed_nick(true, true).await;

    let spec = fixture_proof_spec(UNSIGNED_ZIP);
    let now = TEST_NOW;
    app.resolve::<TestProofOverride>()
        .await
        .set(TestProofConfig {
            spec,
            timeouts: SigningTimeouts::default(),
            now_unix: Some(now),
            after_body_now_unix: None,
        });

    // Hold `mini` so we can exercise both concurrent in-flight refusal and caller disconnect.
    agent.hold_kind(action::MACOS_APP_SIGN);
    let app_bg = app.clone();
    let first_task = laravel::task::spawn(async move {
        let req = proof_request_builder(&spec, now, &test_signing_key())
            .body(Body::from(UNSIGNED_ZIP.to_vec()))
            .expect("first req");
        send_router_request(&app_bg, NICK_IP.into(), req).await
    });
    agent.wait_for_held_receipt().await;

    // Concurrent request must reject immediately with 409 operation.in_progress.
    let second_req = proof_request_builder(&spec, now + 1, &test_signing_key())
        .body(Body::from(UNSIGNED_ZIP.to_vec()))
        .expect("second req");
    let second_resp = tokio::time::timeout(
        Duration::from_secs(2),
        send_router_request(&app, NICK_IP.into(), second_req),
    )
    .await
    .expect("concurrent proof request must not block");
    let (status, body) = decode_http_error(second_resp).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"]["code"], "operation.in_progress");
    assert!(body["error"]["details"]["operation_id"].is_string());

    // Simulate caller disconnect by aborting the first HTTP request future while `mini` is still running.
    first_task.abort();
    let _ = first_task.await;

    // While `mini` is still held, claims stay held and a follow-up still gets 409 operation.in_progress.
    let while_detached = proof_request_builder(&spec, now + 2, &test_signing_key())
        .body(Body::from(UNSIGNED_ZIP.to_vec()))
        .expect("detached check");
    let (status, body) =
        decode_http_error(send_router_request(&app, NICK_IP.into(), while_detached).await).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"]["code"], "operation.in_progress");

    // Release `mini`: background job finishes, cleans up objects, settles Operation, and drops ZIP.
    s.bus.release_held();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(op) = find_durable_proof_operation(&spec).await.expect("query")
            && op.status == Status::Succeeded
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "detached signing operation did not settle"
        );
        tokio::task::yield_now().await;
    }
    assert_eq!(agent.stored_object_count(), 0);
    assert_eq!(agent.runs().len(), 1);

    // Subsequent call after detached settlement returns 410 artifact_not_retained with receipt.
    let after_req = proof_request_builder(&spec, now + 3, &test_signing_key())
        .body(Body::from(UNSIGNED_ZIP.to_vec()))
        .expect("after req");
    let (status, body) =
        decode_http_error(send_router_request(&app, NICK_IP.into(), after_req).await).await;
    assert_eq!(status, StatusCode::GONE);
    assert_eq!(body["error"]["code"], error_code::ARTIFACT_NOT_RETAINED);
    assert_eq!(
        body["error"]["details"]["receipt"]["sha256"],
        sha256_hex(SIGNED_ZIP).as_str()
    );
    assert_eq!(agent.runs().len(), 1);
}

#[laravel::test(app = crate::app::testing)]
async fn proof_route_failure_and_timeout_prevent_arbitrary_retries(app: Application) {
    let mode: Arc<Mutex<&'static str>> = Arc::new(Mutex::new(error_code::IDENTITY_UNAVAILABLE));
    let mode_cb = Arc::clone(&mode);
    let agent = Agent::new_with_node(move |_node, _kind, _params| {
        let code = *mode_cb.lock().expect("mode");
        Err(ActionError::coded(code, format!("simulated {code}")))
    });

    // Install custom failing agent on a fresh test application.
    let failing_app = crate::app::testing_builder(move |s| {
        s.bus =
            Arc::new(Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(Arc::clone(&agent)));
    })
    .create();
    let _ = app;

    failing_app
        .scope(async || {
            let s = state(&failing_app).await;
            let agent = Arc::clone(s.bus.agent().expect("fake agent"));
            seed_mini(&s, &agent).await;
            seed_nick(true, true).await;

            let spec = fixture_proof_spec(UNSIGNED_ZIP);
            let now = TEST_NOW;
            failing_app
                .resolve::<TestProofOverride>()
                .await
                .set(TestProofConfig {
                    spec,
                    timeouts: SigningTimeouts {
                        transfer: Duration::from_secs(2),
                        operation: Duration::from_secs(2),
                        cleanup: Duration::from_secs(2),
                    },
                    now_unix: Some(now),
                    after_body_now_unix: None,
                });

            // 1. Initial signing fails with 503 identity_unavailable.
            let first = proof_request_builder(&spec, now, &test_signing_key())
                .body(Body::from(UNSIGNED_ZIP.to_vec()))
                .expect("first fail");
            let (status, body) =
                decode_http_error(send_router_request(&failing_app, NICK_IP.into(), first).await)
                    .await;
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(body["error"]["code"], error_code::IDENTITY_UNAVAILABLE);
            let op_id = body["error"]["details"]["operation_id"]
                .as_str()
                .expect("op id")
                .to_owned();
            assert_eq!(agent.runs().len(), 1);
            assert_eq!(agent.stored_object_count(), 0);

            // 2. Repeat returns stored 503 without re-running `mini`.
            let repeat = proof_request_builder(&spec, now + 1, &test_signing_key())
                .body(Body::from(UNSIGNED_ZIP.to_vec()))
                .expect("repeat fail");
            let (status, body) =
                decode_http_error(send_router_request(&failing_app, NICK_IP.into(), repeat).await)
                    .await;
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(body["error"]["code"], error_code::IDENTITY_UNAVAILABLE);
            assert_eq!(body["error"]["details"]["operation_id"], op_id);
            assert_eq!(agent.runs().len(), 1);

            // 3. Even after clearing idempotency keys, durable guard blocks arbitrary retry.
            db::sql("DELETE FROM operation_idempotency_keys")
                .expect("delete keys")
                .statement()
                .await
                .expect("delete keys");
            let after_clear = proof_request_builder(&spec, now + 2, &test_signing_key())
                .body(Body::from(UNSIGNED_ZIP.to_vec()))
                .expect("after clear");
            let (status, body) = decode_http_error(
                send_router_request(&failing_app, NICK_IP.into(), after_clear).await,
            )
            .await;
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(body["error"]["code"], error_code::IDENTITY_UNAVAILABLE);
            assert_eq!(body["error"]["details"]["operation_id"], op_id);
            assert_eq!(agent.runs().len(), 1);
        })
        .await;
}

#[laravel::test(app = proof_signing_app)]
async fn proof_route_timeout_returns_504_and_never_retries(app: Application) {
    let s = state(&app).await;
    let agent = Arc::clone(s.bus.agent().expect("fake agent"));
    seed_mini(&s, &agent).await;
    seed_nick(true, true).await;

    let spec = fixture_proof_spec(UNSIGNED_ZIP);
    let now = TEST_NOW;
    app.resolve::<TestProofOverride>()
        .await
        .set(TestProofConfig {
            spec,
            timeouts: SigningTimeouts {
                transfer: Duration::from_secs(2),
                operation: Duration::from_millis(50),
                cleanup: Duration::from_secs(2),
            },
            now_unix: Some(now),
            after_body_now_unix: None,
        });

    agent.hold_kind(action::MACOS_APP_SIGN);
    let req = proof_request_builder(&spec, now, &test_signing_key())
        .body(Body::from(UNSIGNED_ZIP.to_vec()))
        .expect("timeout req");
    let (status, body) =
        decode_http_error(send_router_request(&app, NICK_IP.into(), req).await).await;
    assert_eq!(status, StatusCode::GATEWAY_TIMEOUT);
    assert_eq!(body["error"]["code"], "operation.timed_out");
    agent.hold(false);
    agent.drain_pending();
    assert_eq!(agent.stored_object_count(), 0);

    // Repeating after timeout returns stored 504 without re-dispatching.
    let runs_after = agent.runs().len();
    let repeat = proof_request_builder(&spec, now + 1, &test_signing_key())
        .body(Body::from(UNSIGNED_ZIP.to_vec()))
        .expect("repeat timeout");
    let (status, body) =
        decode_http_error(send_router_request(&app, NICK_IP.into(), repeat).await).await;
    assert_eq!(status, StatusCode::GATEWAY_TIMEOUT);
    assert_eq!(body["error"]["code"], "operation.timed_out");
    assert_eq!(agent.runs().len(), runs_after);
}

#[laravel::test(app = signing_app)]
async fn release_layer_signs_conn_server_refuses_conn_mac_and_enforces_hub_authority(
    app: Application,
) {
    let s = state(&app).await;
    let agent = Arc::clone(s.bus.agent().expect("fake agent"));
    seed_mini(&s, &agent).await;
    seed_nick(true, true).await;

    // Conn release execution is explicitly refused pending owner decision.
    let conn_mac_err = ApprovedRelease::new(
        ReleaseTarget::ConnMac,
        APPROVED_REPOSITORY,
        "0.7.8",
        COMMIT,
        sha256_hex(UNSIGNED_ZIP),
    )
    .unwrap_err();
    assert_eq!(conn_mac_err.code(), error_code::POLICY_VIOLATION);
    let (status, body) = decode_http_error(render_signed_response(Err(conn_mac_err))).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"]["code"], error_code::POLICY_VIOLATION);

    // Core release signing STILL refuses `nick` (even with grants to Hub and mini) and CI peers.
    let ci_ip = Ipv4Addr::new(10, 44, 0, 55);
    db::access::insert_operator_node("ci-peer", &ci_ip.to_string(), "linux", Utc::now())
        .await
        .expect("insert ci-peer");
    db::access::add_grant("ci-peer", SERVING_NODE, Utc::now())
        .await
        .expect("grant ci-peer");
    for denied_ip in [ci_ip, NICK_IP] {
        let denied_caller = crate::access::caller(denied_ip.into())
            .await
            .expect("lookup")
            .expect("caller");
        let err = sign_approved_release_bytes(
            &s,
            &denied_caller,
            approved_conn_server(UNSIGNED_ZIP),
            "release-layer-non-hub-denied",
            UNSIGNED_ZIP,
        )
        .await
        .unwrap_err();
        let (status, body) = decode_http_error(render_signed_response(Err(err))).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body["error"]["code"], error_code::CALLER_FORBIDDEN);
    }
    assert!(agent.runs().is_empty());

    // Hub control-plane caller signs Conn Server through the release layer.
    let dir = tempfile::tempdir().expect("tempdir");
    let in_path = dir
        .path()
        .join("conn-server-0.7.8-macos-arm64-unsigned.zip");
    let out_path = dir.path().join("conn-server-0.7.8-macos-arm64.zip");
    std::fs::write(&in_path, UNSIGNED_ZIP).expect("write unsigned zip");
    let hub = hub_caller(&s).await.expect("hub caller");
    let signed = sign_approved_release_to_path(
        &s,
        &hub,
        approved_conn_server(UNSIGNED_ZIP),
        "release-layer-conn-server-1",
        &in_path,
        &out_path,
    )
    .await
    .expect("Conn Server signing succeeds");
    assert_eq!(signed.archive, SIGNED_ZIP);
    assert_eq!(std::fs::read(&out_path).expect("signed zip"), SIGNED_ZIP);
    assert_eq!(agent.runs().len(), 1);
    assert_eq!(agent.stored_object_count(), 0);
}

#[laravel::test(app = signing_app)]
async fn repeated_requests_never_return_200_json_and_preserve_http_status_and_codes(
    app: Application,
) {
    let s = state(&app).await;
    let agent = Arc::clone(s.bus.agent().expect("fake agent"));
    seed_mini(&s, &agent).await;
    let hub = hub_caller(&s).await.expect("hub caller");

    // 1. Original Conn Server signing succeeds with 200 application/zip.
    let first = sign_approved_release_as_hub(
        &s,
        approved_conn_server(UNSIGNED_ZIP),
        "repeat-contract-1",
        std::io::Cursor::new(UNSIGNED_ZIP),
    )
    .await;
    let op_id = first.as_ref().expect("first sign succeeds").operation.id;
    let first_resp = render_signed_response(first);
    assert_eq!(first_resp.status(), StatusCode::OK);
    assert_eq!(
        first_resp
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("application/zip")
    );
    let zip_bytes = axum::body::to_bytes(first_resp.into_body(), 1024 * 1024)
        .await
        .expect("zip body");
    assert_eq!(zip_bytes.as_ref(), SIGNED_ZIP);
    assert_eq!(agent.runs().len(), 1);

    // 2. Repeating a succeeded key returns explicit non-2xx 410 artifact_not_retained (NEVER 200 JSON).
    let repeat_ok = sign_approved_release_bytes(
        &s,
        &hub,
        approved_conn_server(UNSIGNED_ZIP),
        "repeat-contract-1",
        UNSIGNED_ZIP,
    )
    .await;
    let (status, body) = decode_http_error(render_signed_response(repeat_ok)).await;
    assert_eq!(status, StatusCode::GONE);
    assert_eq!(body["error"]["code"], error_code::ARTIFACT_NOT_RETAINED);
    assert_eq!(body["error"]["details"]["operation_id"], op_id.to_string());
    assert_eq!(
        body["error"]["details"]["receipt"]["sha256"],
        sha256_hex(SIGNED_ZIP).as_str()
    );
    assert_eq!(agent.runs().len(), 1);

    // 3. Reusing the key with different ZIP bytes returns 409 operation.idempotency_conflict.
    let other_zip = b"PK\x03\x04different-unsigned-conn-server-zip";
    let conflict = sign_approved_release_bytes(
        &s,
        &hub,
        approved_conn_server(other_zip),
        "repeat-contract-1",
        other_zip,
    )
    .await;
    let (status, body) = decode_http_error(render_signed_response(conflict)).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"]["code"], "operation.idempotency_conflict");
    assert_eq!(agent.runs().len(), 1);

    // 4. Concurrent same-key request while an operation is in-flight is rejected immediately with 409 operation.in_progress.
    agent.hold_kind(action::MACOS_APP_SIGN);
    let s_bg = s.clone();
    let hub_bg = hub.clone();
    let inflight = laravel::task::spawn(async move {
        sign_approved_release_bytes(
            &s_bg,
            &hub_bg,
            approved_conn_server(UNSIGNED_ZIP),
            "repeat-in-flight-1",
            UNSIGNED_ZIP,
        )
        .await
    });
    agent.wait_for_held_receipt().await;

    let busy_same_key = tokio::time::timeout(
        Duration::from_secs(2),
        sign_approved_release_bytes(
            &s,
            &hub,
            approved_conn_server(UNSIGNED_ZIP),
            "repeat-in-flight-1",
            UNSIGNED_ZIP,
        ),
    )
    .await
    .expect("same-key busy must reject immediately, never block");
    let (status, body) = decode_http_error(render_signed_response(busy_same_key)).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"]["code"], "operation.in_progress");
    assert!(body["error"]["details"]["operation_id"].is_string());

    s.bus.release_held();
    let finished = inflight
        .await
        .expect("join inflight")
        .expect("inflight succeeds");
    assert_eq!(finished.archive, SIGNED_ZIP);

    // 4b. Explicit timeouts through the release layer return 504 operation.timed_out.
    agent.hold_kind(action::MACOS_APP_SIGN);
    let timed_out = sign_approved_release_with_timeouts(
        &s,
        &hub,
        approved_conn_server(UNSIGNED_ZIP),
        "repeat-timeout-1",
        std::io::Cursor::new(UNSIGNED_ZIP),
        SigningTimeouts {
            transfer: Duration::from_millis(50),
            operation: Duration::from_millis(50),
            cleanup: Duration::from_secs(2),
        },
    )
    .await;
    let (status, body) = decode_http_error(render_signed_response(timed_out)).await;
    assert_eq!(status, StatusCode::GATEWAY_TIMEOUT);
    assert_eq!(body["error"]["code"], "operation.timed_out");
    agent.hold(false);
    agent.drain_pending();

    // 5. Stored Running and Queued operations return 409 operation.in_progress (NEVER 200 JSON).
    let stored_record = idb::find(
        &hub.idempotency_scope,
        action::MACOS_APP_SIGN,
        "repeat-contract-1",
    )
    .await
    .expect("lookup")
    .expect("record exists");
    for status_value in [Status::Running, Status::Queued] {
        db::sql("UPDATE operations SET status = ?1 WHERE id = ?2")
            .expect("update status")
            .bind(status_value.as_str())
            .bind(stored_record.operation_id.to_string())
            .update()
            .await
            .expect("set status");
        let res = sign_approved_release_bytes(
            &s,
            &hub,
            approved_conn_server(UNSIGNED_ZIP),
            "repeat-contract-1",
            UNSIGNED_ZIP,
        )
        .await;
        let (status, body) = decode_http_error(render_signed_response(res)).await;
        assert_eq!(
            status,
            StatusCode::CONFLICT,
            "stored {status_value:?} must map to 409"
        );
        assert_eq!(body["error"]["code"], "operation.in_progress");
        assert_eq!(body["error"]["details"]["operation_id"], op_id.to_string());
    }
}

#[laravel::test(app = crate::app::testing)]
async fn repeated_failed_signing_returns_original_code_and_http_status(app: Application) {
    let mode: Arc<Mutex<(&'static str, StatusCode)>> = Arc::new(Mutex::new((
        error_code::IDENTITY_UNAVAILABLE,
        StatusCode::SERVICE_UNAVAILABLE,
    )));
    let mode_cb = Arc::clone(&mode);
    let agent = Agent::new_with_node(move |_node, _kind, _params| {
        let (code, _) = *mode_cb.lock().expect("mode");
        Err(ActionError::coded(code, format!("simulated {code}")))
    });

    let ts = state(&app).await;
    let mut s = (*ts).clone();
    s.bus = Arc::new(Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(Arc::clone(&agent)));
    seed_mini(&s, &agent).await;
    let hub = hub_caller(&s).await.expect("hub caller");

    for (idx, (code, expected_status)) in [
        (
            error_code::IDENTITY_UNAVAILABLE,
            StatusCode::SERVICE_UNAVAILABLE,
        ),
        (
            error_code::POLICY_VIOLATION,
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (error_code::VERIFY_FAILED, StatusCode::BAD_GATEWAY),
        ("operation.timed_out", StatusCode::GATEWAY_TIMEOUT),
        (orbit_proto::rpc::CANCELLED, StatusCode::CONFLICT),
    ]
    .into_iter()
    .enumerate()
    {
        *mode.lock().expect("mode") = (code, expected_status);
        let key = format!("repeat-fail-case-{idx}");

        let first = sign_approved_release_bytes(
            &s,
            &hub,
            approved_conn_server(UNSIGNED_ZIP),
            &key,
            UNSIGNED_ZIP,
        )
        .await;
        let (first_status, first_body) = decode_http_error(render_signed_response(first)).await;
        assert_eq!(first_status, expected_status, "initial {code}");
        assert_eq!(first_body["error"]["code"], code);

        let runs_before = agent.runs().len();
        let repeat = sign_approved_release_bytes(
            &s,
            &hub,
            approved_conn_server(UNSIGNED_ZIP),
            &key,
            UNSIGNED_ZIP,
        )
        .await;
        let (repeat_status, repeat_body) = decode_http_error(render_signed_response(repeat)).await;
        assert_eq!(repeat_status, expected_status, "repeat {code}");
        assert_eq!(repeat_body["error"]["code"], code);
        assert_eq!(
            repeat_body["error"]["details"]["operation_id"],
            first_body["error"]["details"]["operation_id"]
        );
        assert_eq!(
            agent.runs().len(),
            runs_before,
            "failed repeat must not re-run on mini"
        );
        assert_eq!(agent.stored_object_count(), 0);
    }
}
