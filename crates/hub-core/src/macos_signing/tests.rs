use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use axum::http::StatusCode;
use chrono::Utc;
use data_encoding::HEXLOWER;
use laravel::Application;
use orbit_proto::macos_signing::{
    ACTION_TIMEOUT, AppSignOrder, AppSignReceipt, ApprovedBundle, ApprovedHelper,
    MACOS_APP_SIGN_CAPABILITY, OutputObjectRef, Sha256Hex, TRANSFER_TIMEOUT,
};
use orbit_proto::state::KnownRoles;
use orbit_proto::{ActionError, action, object};

const SIGNING_HOST: &str = "signer-mac";
const TRUSTED_TEAM_ID: &str = "TEAMID1234";
use serde_json::{Value, json};
use tokio::io::{AsyncRead, ReadBuf};

use super::*;
use crate::bus::{Bus, fake::Agent};
use crate::db;
use crate::testing::{SERVING_IP, SERVING_NODE, state};

const SAMPLE_COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";
const OTHER_COMMIT: &str = "fedcba9876543210fedcba9876543210fedcba98";
const UNSIGNED_ZIP: &[u8] = b"PK\x03\x04unsigned-app-bundle-fixture-bytes";
const SIGNED_ZIP: &[u8] = b"PK\x03\x04signed-app-bundle-fixture-bytes-verified";

fn sha256_hex(bytes: &[u8]) -> Sha256Hex {
    Sha256Hex::parse(&HEXLOWER.encode(&Sha256::digest(bytes))).expect("valid sha256")
}

fn approved_conn_server(bytes: &[u8]) -> ApprovedRelease {
    ApprovedRelease::new(
        ReleaseTarget::ConnServer,
        APPROVED_REPOSITORY,
        "0.7.8",
        SAMPLE_COMMIT,
        sha256_hex(bytes),
    )
    .expect("valid approved Conn Server release")
}

fn sample_request(key: &str) -> SignReleaseRequest {
    SignReleaseRequest::new(approved_conn_server(UNSIGNED_ZIP), key).expect("valid request")
}

async fn register_mini(agent: &Agent, platform: &str, managed_agent: bool, online: bool) {
    let seal = agent.seal_key(SIGNING_HOST);
    db::sql(
        "INSERT INTO nodes (id, name, host, wireguard_ip, platform, agent, seal_key, created_at)
         VALUES (?7, ?1, ?2, ?2, ?3, ?4, ?5, ?6)",
    )
    .expect("prepare mini insert")
    .bind(SIGNING_HOST)
    .bind("10.44.0.20")
    .bind(platform)
    .bind(i64::from(managed_agent))
    .bind(seal)
    .bind(db::ts(Utc::now()))
    .bind(crate::node_id::NodeId::new().to_string())
    .statement()
    .await
    .expect("insert mini node");
    // The fake agent names its buckets by the node's name, as an agent from before the identities does.
    db::node_wire::test_legacy(SIGNING_HOST, None).await;
    if online {
        crate::presence::test_heartbeat(SIGNING_HOST, Utc::now())
            .await
            .expect("heartbeat mini");
    }
}

/// A signed artifact is verified again long after its Mac moved to the node's identity. Its receipt still names the bucket the
/// Mac had then, and no other one.
#[laravel::test(app = crate::testing::testing)]
async fn a_stored_receipt_counts_after_its_mac_moved_to_its_identity(app: Application) {
    let (state, agent) = state_with_agent(&app, Agent::new(|_, _| Ok(json!({})))).await;
    register_mini(&agent, "macos", true, true).await;
    let prefix = &state.subject_prefix;
    let id = db::node_ids::require(SIGNING_HOST).await.unwrap();
    let (former, present) = (
        object::out_bucket(prefix, SIGNING_HOST),
        object::out_bucket(prefix, &id.to_string()),
    );
    let mut op = operations::record(SIGNING_HOST, action::MACOS_APP_SIGN, json!({}))
        .await
        .unwrap();
    db::node_wire::begin_cutover(id).await.unwrap();
    let moved = db::node_wire::finish_cutover(id, SIGNING_HOST);
    assert!(moved.await.unwrap());
    for (named, expected) in [
        (&*former, &former),
        (&*present, &present),
        ("orbit-out-other", &present),
    ] {
        op.result = Some(json!({"receipt": {"output": {"bucket": named}}}));
        assert_eq!(answered_bucket(&state, &op).await.unwrap(), *expected);
    }
}

type SignHandler = dyn Fn(&Agent, &str, &AppSignOrder) -> Result<Value, ActionError> + Send + Sync;

fn make_agent(
    handler: impl Fn(&Agent, &str, &AppSignOrder) -> Result<Value, ActionError> + Send + Sync + 'static,
) -> Arc<Agent> {
    let slot: Arc<Mutex<Option<Arc<Agent>>>> = Arc::new(Mutex::new(None));
    let slot_for_cb = Arc::clone(&slot);
    let handler: Arc<SignHandler> = Arc::new(handler);
    let agent = Agent::new_with_node(move |node, kind, params| {
        assert_eq!(kind, action::MACOS_APP_SIGN, "unexpected action kind");
        let order: AppSignOrder =
            serde_json::from_value(params.clone()).expect("Hub sent valid AppSignOrder");
        order.validate().expect("Hub order validates");
        let agent = slot_for_cb
            .lock()
            .expect("agent slot")
            .clone()
            .expect("agent registered");
        handler(&agent, node, &order)
    });
    *slot.lock().expect("agent slot") = Some(Arc::clone(&agent));
    agent
}

async fn state_with_agent(app: &Application, agent: Arc<Agent>) -> (AppState, Arc<Agent>) {
    let ts = state(app).await;
    let mut s = (*ts).clone();
    s.bus = Arc::new(Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(Arc::clone(&agent)));
    s.node_states.record_known_roles(
        SIGNING_HOST,
        KnownRoles {
            known_roles: None,
            capabilities: vec![MACOS_APP_SIGN_CAPABILITY.to_owned()],
            apple_signing_team_id: Some(TRUSTED_TEAM_ID.to_owned()),
            apple_signing_targets: Vec::new(),
            app_install_targets: Vec::new(),
            ios_delivery_targets: Default::default(),
        },
    );
    (s, agent)
}

fn happy_mini_handler(
    prefix: &'static str,
    signed_bytes: &'static [u8],
) -> impl Fn(&Agent, &str, &AppSignOrder) -> Result<Value, ActionError> + Send + Sync + 'static {
    move |agent, node, order| {
        assert_eq!(node, SIGNING_HOST);
        let out_bucket = object::out_bucket(prefix, node);
        let input_bytes = agent
            .sent(order.input.object.as_str())
            .expect("Hub staged input ZIP in mini in-bucket");
        assert_eq!(input_bytes.len() as u64, order.input.bytes);
        assert_eq!(sha256_hex(&input_bytes), order.input.sha256);

        agent.put_object(
            &out_bucket,
            order.output_object.as_str(),
            signed_bytes.to_vec(),
        );

        let receipt = AppSignReceipt {
            bundle: order.bundle.clone(),
            bundle_id: order.expected_bundle_id.clone(),
            team_id: TRUSTED_TEAM_ID.into(),
            signed_helpers: order.helpers.clone(),
            signed_cef_runtime: order.signed_cef_runtime.clone(),
            sha256: sha256_hex(signed_bytes),
            bytes: signed_bytes.len() as u64,
            output: OutputObjectRef {
                bucket: out_bucket,
                object: order.output_object.clone(),
            },
        };
        Ok(serde_json::to_value(receipt).expect("serialize receipt"))
    }
}

/// Async reader that emits a ZIP header prefix and then stalls forever to test transfer timeouts
/// and mid-staging disconnects deterministically.
struct StalledZipReader {
    offset: usize,
}

impl AsyncRead for StalledZipReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        const PREFIX: &[u8] = b"PK\x03\x04stalled-zip-prefix";
        if self.offset < PREFIX.len() {
            let take = buf.remaining().min(PREFIX.len() - self.offset);
            buf.put_slice(&PREFIX[self.offset..self.offset + take]);
            self.offset += take;
            return Poll::Ready(Ok(()));
        }
        Poll::Pending
    }
}

#[test]
fn narrow_static_policies_keep_conn_server_operable_and_refuse_conn_mac_execution() {
    let conn_server = ReleaseTarget::ConnServer.policy();
    assert_eq!(conn_server.id, "agent-station");
    assert_eq!(conn_server.repository, "hardimpactdev/orbit");
    assert_eq!(conn_server.certificate_class, "Developer ID Application");
    assert_eq!(conn_server.developer_id_ca_oid, "1.2.840.113635.100.6.2.6");
    assert_eq!(
        conn_server.developer_id_application_oid,
        "1.2.840.113635.100.6.1.13"
    );
    assert_eq!(conn_server.bundle, ApprovedBundle::ConnServer);
    assert_eq!(conn_server.bundle_name(), "Conn Server.app");
    assert_eq!(conn_server.bundle_id(), "dev.hardimpact.conn.server");
    assert_eq!(conn_server.executable_name(), "conn-server");
    assert_eq!(conn_server.source_commit_plist_key(), "ConnServerCommit");
    assert_eq!(conn_server.helper_layouts, &[&[][..]]);
    assert!(conn_server.is_release_signing_enabled());
    assert!(!conn_server.requires_signed_cef_runtime());
    assert!(ReleaseTarget::ConnServer.is_release_signing_enabled());
    conn_server
        .verify_requirements()
        .expect("Conn Server policy valid");
    assert_eq!(
        conn_server.designated_requirement(TRUSTED_TEAM_ID),
        format!(
            r#"anchor apple generic and identifier "dev.hardimpact.conn.server" and certificate 1[field.1.2.840.113635.100.6.2.6] exists and certificate leaf[field.1.2.840.113635.100.6.1.13] exists and certificate leaf[subject.OU] = "{TRUSTED_TEAM_ID}""#
        )
    );

    // Conn is operable only via ApprovedRelease::new_conn_mac with a verified
    // SignedCefRuntimeBinding; bare ApprovedRelease::new(ReleaseTarget::ConnMac, ...) fails closed.
    let conn_mac = ReleaseTarget::ConnMac.policy();
    assert_eq!(conn_mac.id, "commander");
    assert_eq!(conn_mac.repository, "hardimpactdev/orbit");
    assert_eq!(conn_mac.certificate_class, "Developer ID Application");
    assert_eq!(conn_mac.bundle, ApprovedBundle::Conn);
    assert_eq!(conn_mac.bundle_name(), "Conn.app");
    assert_eq!(conn_mac.bundle_id(), "dev.hardimpact.conn");
    assert_eq!(conn_mac.executable_name(), "conn");
    assert_eq!(conn_mac.source_commit_plist_key(), "OrbitSourceCommit");
    assert!(conn_mac.allowed_entitlements().is_empty());
    assert!(conn_mac.is_release_signing_enabled());
    assert!(conn_mac.requires_signed_cef_runtime());
    assert!(ReleaseTarget::ConnMac.is_release_signing_enabled());
    assert_eq!(
        conn_mac.helper_layouts,
        &[
            &[
                ApprovedHelper::ConnBrowserPanel,
                ApprovedHelper::ConnDatabaseHelper,
                ApprovedHelper::ConnCefHelper,
                ApprovedHelper::ConnCefRenderer,
            ][..],
            &[
                ApprovedHelper::ConnBrowserPanel,
                ApprovedHelper::ConnDatabaseHelper,
                ApprovedHelper::ConnCefHelper,
                ApprovedHelper::ConnCefRenderer,
                ApprovedHelper::ConnPanelService,
            ][..],
            &[
                ApprovedHelper::ConnBrowserPanel,
                ApprovedHelper::ConnDatabaseHelper,
                ApprovedHelper::ConnCefHostHelper,
                ApprovedHelper::ConnCefHostRenderer,
                ApprovedHelper::ConnCefHost,
            ][..],
            &[
                ApprovedHelper::ConnBrowserPanel,
                ApprovedHelper::ConnDatabaseHelper,
                ApprovedHelper::ConnPanelService,
                ApprovedHelper::ConnCefHostHelper,
                ApprovedHelper::ConnCefHostRenderer,
                ApprovedHelper::ConnCefHost,
            ][..],
        ]
    );
    conn_mac
        .verify_requirements()
        .expect("Conn policy with all four layouts valid");
    // Every layout lists its helpers in inside-out signing order (derived `Ord`).
    for layout in conn_mac.helper_layouts {
        let mut sorted = layout.to_vec();
        sorted.sort();
        assert_eq!(&sorted, layout);
    }
    // The optional panel service daemon is hardened-runtime only: never allow-jit, never part of
    // an identical pre-sign pair.
    assert!(
        ApprovedHelper::ConnPanelService
            .allowed_entitlements()
            .is_empty()
    );
    assert_eq!(
        ApprovedHelper::ConnPanelService.identifier(),
        "dev.hardimpact.conn.panel-service"
    );
    assert_eq!(
        ApprovedHelper::ConnPanelService.relative_path(),
        "Contents/MacOS/conn-panel-service"
    );
    let jit_helpers: Vec<ApprovedHelper> = conn_mac
        .helper_layouts
        .iter()
        .flat_map(|layout| layout.iter().copied())
        .filter(|helper| {
            helper
                .allowed_entitlements()
                .contains(&ALLOW_JIT_ENTITLEMENT)
        })
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    assert_eq!(
        jit_helpers,
        vec![
            ApprovedHelper::ConnCefRenderer,
            ApprovedHelper::ConnCefHostRenderer
        ]
    );
    assert_eq!(
        conn_mac.identical_presign_helper_pairs(),
        &[
            (
                ApprovedHelper::ConnCefHelper,
                ApprovedHelper::ConnCefRenderer
            ),
            (
                ApprovedHelper::ConnCefHostHelper,
                ApprovedHelper::ConnCefHostRenderer
            ),
        ]
    );
    // The nested CEF host is hardened-runtime only: never allow-jit.
    assert!(
        ApprovedHelper::ConnCefHost
            .allowed_entitlements()
            .is_empty()
    );
    assert_eq!(
        ApprovedHelper::ConnCefHost.identifier(),
        "dev.hardimpact.conn.cef-host"
    );
    assert!(
        ApprovedHelper::ConnCefHostHelper
            .allowed_entitlements()
            .is_empty()
    );
    assert_eq!(
        ApprovedHelper::ConnCefHostRenderer.allowed_entitlements(),
        &[ALLOW_JIT_ENTITLEMENT]
    );
    // A policy whose layouts drift from the closed contract is refused.
    let drifted = ApprovedPolicy {
        helper_layouts: &[CONN_MAC_NESTED_CEF_HOST_HELPERS],
        ..*conn_mac
    };
    assert!(drifted.verify_requirements().is_err());
    let drifted_without_panel_service = ApprovedPolicy {
        helper_layouts: &[CONN_MAC_FLAT_CEF_HELPERS, CONN_MAC_NESTED_CEF_HOST_HELPERS],
        ..*conn_mac
    };
    assert!(drifted_without_panel_service.verify_requirements().is_err());
    assert_eq!(
        conn_mac.cef_distribution_plist_keys(),
        Some(CONN_MAC_CEF_PLIST_KEYS)
    );
    assert_eq!(CONN_MAC_CEF_PLIST_KEYS.version, "OrbitCefVersion");
    assert_eq!(
        CONN_MAC_CEF_PLIST_KEYS.archive_sha256,
        "OrbitCefArchiveSha256"
    );

    let remote = ReleaseTarget::RemoteControl.policy();
    remote.verify_requirements().unwrap();
    assert_eq!(remote.bundle_id(), "dev.hardimpact.orbit.remote-control");
    assert_eq!(
        remote.helper_layouts,
        &[&[ApprovedHelper::RemoteControlHelper][..]]
    );
    assert!(
        ApprovedPolicy {
            helper_layouts: conn_server.helper_layouts,
            ..*remote
        }
        .verify_requirements()
        .is_err()
    );

    let orbit = ReleaseTarget::OrbitMacApp.policy();
    assert_eq!(orbit.id, "orbit-app");
    assert_eq!(orbit.repository, "hardimpactdev/orbit");
    assert_eq!(orbit.bundle, ApprovedBundle::Orbit);
    assert_eq!(orbit.bundle_name(), "Orbit.app");
    assert_eq!(orbit.bundle_id(), "dev.hardimpact.orbit");
    assert_eq!(orbit.executable_name(), "Orbit");
    assert_eq!(orbit.source_commit_plist_key(), "OrbitAppCommit");
    assert_eq!(orbit.helper_layouts, &[&[][..]]);
    assert!(orbit.allowed_entitlements().is_empty());
    assert!(orbit.is_release_signing_enabled());
    assert!(!orbit.requires_signed_cef_runtime());
    assert!(orbit.cef_distribution_plist_keys().is_none());
    assert!(ReleaseTarget::OrbitMacApp.is_release_signing_enabled());
    orbit.verify_requirements().expect("orbit policy valid");
    let orbit_release = ApprovedRelease::new(
        ReleaseTarget::OrbitMacApp,
        APPROVED_REPOSITORY,
        "0.1.0",
        "0123456789abcdef0123456789abcdef01234567",
        Sha256Hex::parse("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
            .unwrap(),
    )
    .expect("valid Orbit.app release binding");
    assert_eq!(orbit_release.target(), ReleaseTarget::OrbitMacApp);
    assert_eq!(
        CONN_MAC_CEF_PLIST_KEYS.archive_bytes,
        "OrbitCefArchiveBytes"
    );
    assert!(conn_server.cef_distribution_plist_keys().is_none());
    assert!(conn_server.identical_presign_helper_pairs().is_empty());
    assert!(conn_server.allowed_entitlements().is_empty());
    assert!(
        ApprovedHelper::ConnBrowserPanel
            .allowed_entitlements()
            .is_empty()
    );
    assert!(
        ApprovedHelper::ConnDatabaseHelper
            .allowed_entitlements()
            .is_empty()
    );
    assert!(
        ApprovedHelper::ConnCefHelper
            .allowed_entitlements()
            .is_empty()
    );
    assert_eq!(
        ApprovedHelper::ConnCefRenderer.allowed_entitlements(),
        &[ALLOW_JIT_ENTITLEMENT]
    );
    conn_mac
        .verify_requirements()
        .expect("Conn policy retains strict Developer ID requirements");

    let err = ApprovedRelease::new(
        ReleaseTarget::ConnMac,
        APPROVED_REPOSITORY,
        "0.7.8",
        SAMPLE_COMMIT,
        sha256_hex(UNSIGNED_ZIP),
    )
    .unwrap_err();
    assert_eq!(err.code(), error_code::POLICY_VIOLATION);
    assert_eq!(err.http_status(), StatusCode::UNPROCESSABLE_ENTITY);

    // Timeout budgets account for both agent transfers (in + out) and Hub output retrieval.
    let order_budget = operations::action_timeout(action::MACOS_APP_SIGN);
    assert!(
        order_budget >= ACTION_TIMEOUT + TRANSFER_TIMEOUT * 2 + operations::ACTION_TIMEOUT,
        "order budget {order_budget:?} must cover agent signing + both transfers + margin"
    );
    let defaults = SigningTimeouts::default();
    assert_eq!(defaults.transfer, TRANSFER_TIMEOUT);
    assert!(
        defaults.operation >= order_budget + TRANSFER_TIMEOUT,
        "operation budget {:?} must exceed order budget + Hub output transfer",
        defaults.operation
    );
}

#[test]
fn release_binding_refuses_unapproved_repo_conn_mac_bad_version_commit_and_key() {
    let digest = sha256_hex(UNSIGNED_ZIP);

    let ok = ApprovedRelease::new(
        ReleaseTarget::ConnServer,
        APPROVED_REPOSITORY,
        "0.7.8",
        SAMPLE_COMMIT,
        digest.clone(),
    )
    .expect("valid binding");
    assert_eq!(ok.release_version(), "0.7.8");
    assert_eq!(ok.source_commit(), SAMPLE_COMMIT);
    assert_eq!(ok.expected_input_sha256(), &digest);

    let wrong_repo = ApprovedRelease::new(
        ReleaseTarget::ConnServer,
        "evil/orbit",
        "0.7.8",
        SAMPLE_COMMIT,
        digest.clone(),
    )
    .unwrap_err();
    assert_eq!(wrong_repo.code(), error_code::POLICY_VIOLATION);

    for bad_version in ["", "v0.7.8", "0.7", "01.2.3", "0.7.8+meta", "0.7.8-"] {
        let err = ApprovedRelease::new(
            ReleaseTarget::ConnServer,
            APPROVED_REPOSITORY,
            bad_version,
            SAMPLE_COMMIT,
            digest.clone(),
        )
        .unwrap_err();
        assert_eq!(
            err.code(),
            error_code::VALIDATION_FAILED,
            "version {bad_version:?}"
        );
    }

    assert!(
        ApprovedRelease::new(
            ReleaseTarget::ConnServer,
            APPROVED_REPOSITORY,
            "0.7.8-rc.1",
            SAMPLE_COMMIT,
            digest.clone(),
        )
        .is_ok()
    );

    for bad_commit in ["", "abc123", &"A".repeat(40), &"g".repeat(40)] {
        let err = ApprovedRelease::new(
            ReleaseTarget::ConnServer,
            APPROVED_REPOSITORY,
            "0.7.8",
            bad_commit,
            digest.clone(),
        )
        .unwrap_err();
        assert_eq!(
            err.code(),
            error_code::VALIDATION_FAILED,
            "commit {bad_commit:?}"
        );
    }

    for bad_key in ["", "bad key", "../escape", &"a".repeat(129)] {
        let err = SignReleaseRequest::new(ok.clone(), bad_key).unwrap_err();
        assert_eq!(err.code(), error_code::VALIDATION_FAILED, "key {bad_key:?}");
    }
}

#[laravel::test(app = crate::testing::testing)]
async fn hub_only_authorization_refuses_wrong_identities_and_non_control_plane_grants(
    app: Application,
) {
    let agent = make_agent(happy_mini_handler("orbit", SIGNED_ZIP));
    let (s, agent) = state_with_agent(&app, agent).await;
    register_mini(&agent, "macos", true, true).await;

    db::access::insert_operator_node("ci-runner", "10.44.0.50", "linux", Utc::now())
        .await
        .expect("insert ci-runner");
    db::access::add_grant("ci-runner", SERVING_NODE, Utc::now())
        .await
        .expect("grant to Hub");
    db::access::add_grant("ci-runner", SIGNING_HOST, Utc::now())
        .await
        .expect("grant to mini");

    let ci_caller = access::caller("10.44.0.50".parse().expect("ip"))
        .await
        .expect("lookup")
        .expect("ci caller");
    let mini_caller = access::caller("10.44.0.20".parse().expect("ip"))
        .await
        .expect("lookup")
        .expect("mini caller");
    let forged_hub = Caller {
        node_id: crate::node_id::NodeId::new(),
        node: SERVING_NODE.into(),
        idempotency_scope: "10.44.0.99 forged".into(),
        generation: Default::default(),
    };
    let unknown_caller = Caller {
        node_id: crate::node_id::NodeId::new(),
        node: "stranger".into(),
        idempotency_scope: "10.44.0.99 2026-01-01".into(),
        generation: Default::default(),
    };

    for denied in [ci_caller, mini_caller, forged_hub, unknown_caller] {
        let err = sign_release_bytes(&s, &denied, sample_request("auth-check-1"), UNSIGNED_ZIP)
            .await
            .unwrap_err();
        assert_eq!(
            err.code(),
            error_code::CALLER_FORBIDDEN,
            "{denied:?}: {err}"
        );
        assert_eq!(err.http_status(), StatusCode::FORBIDDEN);
    }
    assert!(agent.runs().is_empty());
    assert_eq!(agent.stored_object_count(), 0);
    assert_eq!(crate::testing::operation_count().await, 0);

    let serving = hub_caller(&s).await.expect("hub caller resolves");
    assert_eq!(serving.node, SERVING_NODE);
    assert_eq!(
        serving,
        access::caller(SERVING_IP.into())
            .await
            .expect("lookup")
            .expect("serving caller")
    );

    db::insert_node("hub-2", "10.44.0.8", &["hub".into()], Utc::now())
        .await
        .expect("insert hub-2");
    db::access::set_address("hub-2", Some("10.44.0.8"))
        .await
        .expect("set address");
    db::set_role("hub-2", "hub", "active", Utc::now())
        .await
        .expect("activate Hub role");
    let hub2 = access::caller("10.44.0.8".parse().expect("ip"))
        .await
        .expect("lookup")
        .expect("hub-2 caller");
    // An active `hub` role confers no Hub authority: only the serving host signs.
    let err = authorize_caller(&s, &hub2).await.unwrap_err();
    assert_eq!(err.code(), error_code::CALLER_FORBIDDEN, "{err}");
    assert_eq!(hub_caller(&s).await.expect("hub caller"), serving);
}

/// A Mac that is on the message bus while it still has a name on NATS signs as its identity there, and its receipt says so. One that
/// names the bucket of the name, or anybody else's, is no receipt of that order. An order that went over NATS is the other way round.
#[laravel::test(app = crate::testing::testing)]
async fn a_receipt_names_the_mac_as_it_is_where_it_got_the_order(app: Application) {
    use orbit_bus_proto::{fleet, order::Order};

    use crate::live_bus::LiveBus;

    // What the Mac calls itself in its receipt.
    let says: Arc<Mutex<String>> = Arc::default();
    let store = state(&app).await.artifacts.clone();
    let id: Arc<std::sync::OnceLock<String>> = Arc::default();
    let signs = {
        let (says, id) = (Arc::clone(&says), Arc::clone(&id));
        move |order: &AppSignOrder| {
            assert_eq!(order.input.carrier, Carrier::Bulk);
            let id = id.get().expect("the node's identity");
            store.uploaded(id, order.output_object.as_str(), SIGNED_ZIP);
            let receipt = AppSignReceipt {
                bundle: order.bundle.clone(),
                bundle_id: order.expected_bundle_id.clone(),
                team_id: TRUSTED_TEAM_ID.into(),
                signed_helpers: order.helpers.clone(),
                signed_cef_runtime: order.signed_cef_runtime.clone(),
                sha256: sha256_hex(SIGNED_ZIP),
                bytes: SIGNED_ZIP.len() as u64,
                output: OutputObjectRef {
                    bucket: object::out_bucket("orbit", &says.lock().unwrap()),
                    object: order.output_object.clone(),
                },
            };
            serde_json::to_value(receipt).expect("serialize receipt")
        }
    };
    let over_nats = signs.clone();
    let agent = make_agent(move |_, _, order| Ok(over_nats(order)));
    let (s, agent) = state_with_agent(&app, agent).await;
    register_mini(&agent, "macos", true, true).await;
    let own = db::node_ids::require(SIGNING_HOST)
        .await
        .unwrap()
        .to_string();
    id.set(own.clone()).unwrap();
    crate::bulk::test_ready(&s, &[SIGNING_HOST]).await;
    let caller = hub_caller(&s).await.expect("hub caller");
    let sign = async |key: &str, name: &str| {
        name.clone_into(&mut says.lock().unwrap());
        let signed = sign_release_bytes(&s, &caller, sample_request(key), UNSIGNED_ZIP).await;
        signed
            .map(|signed| signed.archive)
            .map_err(|error| error.code().to_owned())
    };
    let bad = Err(error_code::BAD_RECEIPT.to_owned());

    assert_eq!(sign("nats-name", SIGNING_HOST).await.unwrap(), SIGNED_ZIP);
    assert_eq!(sign("nats-identity", &own).await, bad);
    let sent = agent.runs().len();

    let bus = LiveBus::serving(&s).await;
    // The Mac finishes its move before it gets on the bus. There it is its identity, whatever name NATS may still have for it.
    db::node_wire::test_moved(SIGNING_HOST).await;
    let mac = bus.join(&s, SIGNING_HOST).await;
    db::node_wire::test_legacy(SIGNING_HOST, None).await;
    let hub = db::hub_key::signing_key().await.unwrap().verifying_key();
    let orders = {
        let own = own.clone();
        mac.serve_calls(
            &fleet::to_node(&own.clone(), fleet::ORDER),
            move |request| {
                let now = Utc::now().timestamp();
                let order = Order::verify(&request.payload, hub.as_bytes(), &own, now);
                let answer = order.map(|order| {
                    let order: AppSignOrder = serde_json::from_slice(&order.params).unwrap();
                    orbit_proto::ActionResult::success(uuid::Uuid::nil(), signs(&order))
                });
                async move { Ok(serde_json::to_vec(&answer?).unwrap().into()) }
            },
        )
        .await
        .unwrap()
    };
    assert_eq!(sign("bus-identity", &own).await.unwrap(), SIGNED_ZIP);
    for (key, stranger) in [("bus-name", SIGNING_HOST), ("bus-other", "other")] {
        assert_eq!(sign(key, stranger).await, bad, "{stranger}");
    }
    assert_eq!(agent.runs().len(), sent, "the others went over the bus");
    drop(orders);
}

/// What carries a signing's archives follows the signing node. A ready one gets them from the Hub's store and uploads
/// there; one that pinned no key goes on over NATS; one with another Hub's key signs nothing.
#[laravel::test(app = crate::testing::testing)]
async fn signing_archives_take_the_way_the_signing_node_is_ready_for(app: Application) {
    let store = state(&app).await.artifacts.clone();
    let id: Arc<std::sync::OnceLock<String>> = Arc::default();
    let over_nats = happy_mini_handler("orbit", SIGNED_ZIP);
    let agent = make_agent({
        let (store, id) = (store.clone(), Arc::clone(&id));
        move |agent, node, order| {
            if order.input.carrier == Carrier::Nats {
                return over_nats(agent, node, order);
            }
            let id = id.get().expect("the node's identity");
            let input = store.open(Place::In(id), order.input.object.as_str());
            assert_eq!(input.expect("a staged input").1.bytes, order.input.bytes);
            store.uploaded(id, order.output_object.as_str(), SIGNED_ZIP);
            let receipt = AppSignReceipt {
                bundle: order.bundle.clone(),
                bundle_id: order.expected_bundle_id.clone(),
                team_id: TRUSTED_TEAM_ID.into(),
                signed_helpers: order.helpers.clone(),
                signed_cef_runtime: order.signed_cef_runtime.clone(),
                sha256: sha256_hex(SIGNED_ZIP),
                bytes: SIGNED_ZIP.len() as u64,
                output: OutputObjectRef {
                    bucket: object::out_bucket("orbit", node),
                    object: order.output_object.clone(),
                },
            };
            Ok(serde_json::to_value(receipt).expect("serialize receipt"))
        }
    });
    let (s, agent) = state_with_agent(&app, agent).await;
    register_mini(&agent, "macos", true, true).await;
    let own = db::node_ids::require(SIGNING_HOST)
        .await
        .unwrap()
        .to_string();
    id.set(own.clone()).unwrap();
    let caller = hub_caller(&s).await.expect("hub caller");
    let sign =
        async |key: &str| sign_release_bytes(&s, &caller, sample_request(key), UNSIGNED_ZIP).await;

    crate::bulk::test_ready(&s, &[SIGNING_HOST]).await;
    assert_eq!(
        sign("over-bulk-1").await.expect("signed").archive,
        SIGNED_ZIP
    );
    assert!(agent.object_moves().is_empty());
    let order: AppSignOrder = serde_json::from_value(agent.runs()[0].params.clone()).unwrap();
    for (place, name) in [
        (Place::In(&own), order.input.object.as_str()),
        (Place::Out(&own), order.output_object.as_str()),
    ] {
        assert!(s.artifacts.open(place, name).is_err(), "{place:?}");
    }

    crate::bulk::test_report(&s, SIGNING_HOST, true, None);
    assert_eq!(
        sign("over-nats-1").await.expect("signed").archive,
        SIGNED_ZIP
    );
    assert!(agent.runs()[1].params["input"].get("carrier").is_none());
    let moves = agent.object_moves();
    assert!(!moves.is_empty());

    crate::bulk::test_report(&s, SIGNING_HOST, true, Some(&"A".repeat(43)));
    let error = sign("refused-1").await.unwrap_err();
    assert_eq!(error.code(), crate::bulk::PIN_MISMATCH);
    assert_eq!(agent.runs().len(), 2);
    assert_eq!(agent.object_moves(), moves);
}

#[laravel::test(app = crate::testing::testing)]
async fn conn_server_signing_sends_release_metadata_cleans_objects_and_rejects_repeats_with_non_2xx(
    app: Application,
) {
    let agent = make_agent(happy_mini_handler("orbit", SIGNED_ZIP));
    let (s, agent) = state_with_agent(&app, agent).await;
    register_mini(&agent, "macos", true, true).await;
    let caller = hub_caller(&s).await.expect("hub caller");

    // 1. Conn Server happy path.
    let conn_server_req = sample_request("conn-server-0.7.8");
    let signed = sign_release_bytes(&s, &caller, conn_server_req.clone(), UNSIGNED_ZIP)
        .await
        .expect("Conn Server signing succeeds");
    assert_eq!(signed.operation.status, Status::Succeeded);
    assert_eq!(signed.operation.node, SIGNING_HOST);
    assert_eq!(signed.operation.kind, action::MACOS_APP_SIGN);
    assert_eq!(signed.policy.bundle, ApprovedBundle::ConnServer);
    assert_eq!(signed.receipt.bundle_id, "dev.hardimpact.conn.server");
    assert_eq!(signed.receipt.team_id, TRUSTED_TEAM_ID);
    assert!(signed.receipt.signed_helpers.is_empty());
    assert_eq!(signed.receipt.sha256, sha256_hex(SIGNED_ZIP));
    assert_eq!(signed.archive, SIGNED_ZIP);
    assert_eq!(agent.stored_object_count(), 0);

    // Order carries exact release_version and source_commit; no raw archive bytes appear anywhere.
    let sent_order: AppSignOrder =
        serde_json::from_value(agent.runs()[0].params.clone()).expect("sent AppSignOrder");
    assert!(sent_order.helpers.is_empty());
    assert_eq!(sent_order.release_version, "0.7.8");
    assert_eq!(sent_order.source_commit, SAMPLE_COMMIT);
    let wire_json = serde_json::to_string(&agent.wire_orders()[0].order).expect("wire json");
    let run_json = serde_json::to_string(&agent.runs()[0].params).expect("run json");
    assert!(!wire_json.contains("unsigned-app-bundle"));
    assert!(!run_json.contains("unsigned-app-bundle"));
    assert!(!run_json.contains("signed-app-bundle"));
    crate::testing::assert_operations_hold_none_of(&["unsigned-app-bundle", "signed-app-bundle"])
        .await;

    // 2. Repeating the succeeded key refuses with explicit non-2xx 410 artifact_not_retained.
    let err = sign_release_bytes(&s, &caller, conn_server_req.clone(), UNSIGNED_ZIP)
        .await
        .unwrap_err();
    assert_eq!(err.code(), error_code::ARTIFACT_NOT_RETAINED);
    assert_eq!(err.http_status(), StatusCode::GONE);
    let SignError::ArtifactNotRetained { operation, receipt } = err else {
        panic!("expected ArtifactNotRetained");
    };
    assert_eq!(operation.id, signed.operation.id);
    assert_eq!(receipt.as_deref(), Some(&signed.receipt));
    assert_eq!(agent.runs().len(), 1, "repeat must not re-dispatch to mini");

    // 3. Reusing the key with different ZIP bytes, version, or commit conflicts (409).
    let other_zip = b"PK\x03\x04different-unsigned-zip-bytes";
    let changed_zip_req =
        SignReleaseRequest::new(approved_conn_server(other_zip), "conn-server-0.7.8")
            .expect("valid changed zip req");
    let err = sign_release_bytes(&s, &caller, changed_zip_req, other_zip)
        .await
        .unwrap_err();
    assert_eq!(err.code(), "operation.idempotency_conflict");
    assert_eq!(err.http_status(), StatusCode::CONFLICT);

    let changed_commit_release = ApprovedRelease::new(
        ReleaseTarget::ConnServer,
        APPROVED_REPOSITORY,
        "0.7.8",
        OTHER_COMMIT,
        sha256_hex(UNSIGNED_ZIP),
    )
    .expect("valid release");
    let err = sign_release_bytes(
        &s,
        &caller,
        SignReleaseRequest::new(changed_commit_release, "conn-server-0.7.8").expect("req"),
        UNSIGNED_ZIP,
    )
    .await
    .unwrap_err();
    assert_eq!(err.code(), "operation.idempotency_conflict");

    let changed_version_release = ApprovedRelease::new(
        ReleaseTarget::ConnServer,
        APPROVED_REPOSITORY,
        "0.7.9",
        SAMPLE_COMMIT,
        sha256_hex(UNSIGNED_ZIP),
    )
    .expect("valid release");
    let err = sign_release_bytes(
        &s,
        &caller,
        SignReleaseRequest::new(changed_version_release, "conn-server-0.7.8").expect("req"),
        UNSIGNED_ZIP,
    )
    .await
    .unwrap_err();
    assert_eq!(err.code(), "operation.idempotency_conflict");
    assert_eq!(agent.runs().len(), 1);

    // 4. Stored Running and Queued operations return 409 operation.in_progress.
    for status in [Status::Running, Status::Queued] {
        db::sql("UPDATE operations SET status = ?1 WHERE id = ?2")
            .expect("update status")
            .bind(status.as_str())
            .bind(signed.operation.id.to_string())
            .update()
            .await
            .expect("set status");
        let err = sign_release_bytes(&s, &caller, conn_server_req.clone(), UNSIGNED_ZIP)
            .await
            .unwrap_err();
        assert_eq!(err.code(), "operation.in_progress");
        assert_eq!(err.http_status(), StatusCode::CONFLICT);
    }
}

#[laravel::test(app = crate::testing::testing)]
async fn disconnect_keeps_mini_and_key_claims_until_spawned_operation_settles_and_cleans_up(
    app: Application,
) {
    let agent = make_agent(happy_mini_handler("orbit", SIGNED_ZIP));
    let (s, agent) = state_with_agent(&app, agent).await;
    register_mini(&agent, "macos", true, true).await;
    let caller = hub_caller(&s).await.expect("hub caller");

    agent.hold_kind(action::MACOS_APP_SIGN);

    let s_bg = s.clone();
    let caller_bg = caller.clone();
    let request_handle = laravel::task::spawn(async move {
        sign_release_bytes(
            &s_bg,
            &caller_bg,
            sample_request("disconnect-key-1"),
            UNSIGNED_ZIP,
        )
        .await
    });

    agent.wait_for_held_receipt().await;

    // Simulate client disconnect by aborting/dropping the request future while mini is still running.
    request_handle.abort();
    let _ = request_handle.await;

    // Mini claim and idempotency key claim MUST remain held by the spawned Operation task.
    let mini_lock = Key::new(ResourceKind::MacosSigning, SIGNING_HOST);
    assert!(
        s.locks.held(&mini_lock),
        "mini signing claim must survive request disconnect"
    );

    // A different key is rejected with 409 operation.target_busy.
    let busy_err = sign_release_bytes(
        &s,
        &caller,
        sample_request("disconnect-other-key"),
        UNSIGNED_ZIP,
    )
    .await
    .unwrap_err();
    assert_eq!(busy_err.code(), "operation.target_busy");
    assert_eq!(busy_err.http_status(), StatusCode::CONFLICT);

    // The same key is rejected immediately with 409 operation.in_progress (never waits).
    let same_key_err = tokio::time::timeout(
        Duration::from_secs(2),
        sign_release_bytes(
            &s,
            &caller,
            sample_request("disconnect-key-1"),
            UNSIGNED_ZIP,
        ),
    )
    .await
    .expect("same-key busy rejects immediately")
    .unwrap_err();
    assert_eq!(same_key_err.code(), "operation.in_progress");
    assert_eq!(same_key_err.http_status(), StatusCode::CONFLICT);

    // Release mini's receipt so the detached spawned Operation completes and cleans up.
    let rec = idb::find(
        &caller.idempotency_scope,
        action::MACOS_APP_SIGN,
        "disconnect-key-1",
    )
    .await
    .expect("lookup")
    .expect("recorded key");
    s.bus.release_held();
    let settled = operations::wait_settled(&s, rec.operation_id, Duration::from_secs(5))
        .await
        .expect("spawned operation settles");
    assert_eq!(settled.status, Status::Succeeded);

    // Wait briefly for the spawned task to drop its guard after `finish`.
    assert!(
        s.locks
            .wait_until(Some(Duration::from_secs(5)), || {
                if s.locks.held(&mini_lock) {
                    Err(())
                } else {
                    Ok(())
                }
            })
            .await
            .is_ok(),
        "mini claim releases once spawned operation finishes"
    );
    assert_eq!(
        agent.stored_object_count(),
        0,
        "both transfer objects cleaned up after disconnected operation finishes"
    );

    // Repeating the disconnected key now reports 410 artifact_not_retained.
    let err = sign_release_bytes(
        &s,
        &caller,
        sample_request("disconnect-key-1"),
        UNSIGNED_ZIP,
    )
    .await
    .unwrap_err();
    assert_eq!(err.code(), error_code::ARTIFACT_NOT_RETAINED);
    assert_eq!(err.http_status(), StatusCode::GONE);

    // A fresh key can now sign normally on mini.
    let fresh = sign_release_bytes(
        &s,
        &caller,
        sample_request("after-disconnect-2"),
        UNSIGNED_ZIP,
    )
    .await
    .expect("mini is free for new signing after cleanup");
    assert_eq!(fresh.archive, SIGNED_ZIP);
    assert_eq!(agent.stored_object_count(), 0);
}

#[laravel::test(app = crate::testing::testing)]
async fn timeouts_bound_input_transfers_and_spawned_operations_with_full_cleanup(app: Application) {
    let agent = make_agent(happy_mini_handler("orbit", SIGNED_ZIP));
    let (s, agent) = state_with_agent(&app, agent).await;
    register_mini(&agent, "macos", true, true).await;
    let caller = hub_caller(&s).await.expect("hub caller");

    let short = SigningTimeouts {
        transfer: Duration::from_millis(50),
        operation: Duration::from_millis(50),
        cleanup: Duration::from_secs(2),
    };

    // 1. Stalled input stream times out during staging, cleans up, and frees claims.
    let err = sign_release_with_timeouts(
        &s,
        &caller,
        sample_request("timeout-input-1"),
        StalledZipReader { offset: 0 },
        short,
    )
    .await
    .unwrap_err();
    assert_eq!(err.code(), "operation.timed_out");
    assert_eq!(err.http_status(), StatusCode::GATEWAY_TIMEOUT);
    assert_eq!(agent.runs().len(), 0);
    assert_eq!(agent.stored_object_count(), 0);
    assert!(
        !s.locks
            .held(&Key::new(ResourceKind::MacosSigning, SIGNING_HOST))
    );

    // 2. Disconnecting mid-staging releases claims cleanly without leaking objects.
    let s_stage = s.clone();
    let caller_stage = caller.clone();
    let stage_task = laravel::task::spawn(async move {
        sign_release_with_timeouts(
            &s_stage,
            &caller_stage,
            sample_request("disconnect-staging-1"),
            StalledZipReader { offset: 0 },
            SigningTimeouts::default(),
        )
        .await
    });
    tokio::task::yield_now().await;
    stage_task.abort();
    let _ = stage_task.await;
    assert!(
        !s.locks
            .held(&Key::new(ResourceKind::MacosSigning, SIGNING_HOST))
    );
    assert_eq!(agent.stored_object_count(), 0);

    // 3. Stalled spawned operation (agent/transfer timeout) settles as failed with
    //    `operation.timed_out`, cleans up both transfer objects, releases claims, and repeats with
    //    the exact same 504 `operation.timed_out`.
    agent.hold_kind(action::MACOS_APP_SIGN);
    let err = sign_release_with_timeouts(
        &s,
        &caller,
        sample_request("timeout-op-1"),
        std::io::Cursor::new(UNSIGNED_ZIP),
        short,
    )
    .await
    .unwrap_err();
    assert_eq!(err.code(), "operation.timed_out");
    assert_eq!(err.http_status(), StatusCode::GATEWAY_TIMEOUT);
    assert!(
        !s.locks
            .held(&Key::new(ResourceKind::MacosSigning, SIGNING_HOST))
    );
    assert_eq!(agent.stored_object_count(), 0);
    agent.hold(false);
    agent.drain_pending();

    // Repeat of timed-out key returns original 504 operation.timed_out without re-dispatching.
    let runs_before = agent.runs().len();
    let repeat_err = sign_release_bytes(&s, &caller, sample_request("timeout-op-1"), UNSIGNED_ZIP)
        .await
        .unwrap_err();
    assert_eq!(repeat_err.code(), "operation.timed_out");
    assert_eq!(repeat_err.http_status(), StatusCode::GATEWAY_TIMEOUT);
    assert_eq!(agent.runs().len(), runs_before);
}

#[laravel::test(app = crate::testing::testing)]
async fn input_digest_mismatch_and_non_zip_refuse_and_clean_up_before_dispatch(app: Application) {
    let agent = make_agent(happy_mini_handler("orbit", SIGNED_ZIP));
    let (s, agent) = state_with_agent(&app, agent).await;
    register_mini(&agent, "macos", true, true).await;
    let caller = hub_caller(&s).await.expect("hub caller");

    // Wrong expected input digest: staged object is deleted immediately, zero orders sent.
    let bad_release = ApprovedRelease::new(
        ReleaseTarget::ConnServer,
        APPROVED_REPOSITORY,
        "0.7.8",
        SAMPLE_COMMIT,
        sha256_hex(b"not-the-same-bytes"),
    )
    .expect("valid release");
    let err = sign_release_bytes(
        &s,
        &caller,
        SignReleaseRequest::new(bad_release, "bad-input-sha").expect("req"),
        UNSIGNED_ZIP,
    )
    .await
    .unwrap_err();
    assert_eq!(err.code(), error_code::INPUT_MISMATCH);
    assert_eq!(err.http_status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(agent.runs().len(), 0);
    assert_eq!(agent.stored_object_count(), 0);
    assert_eq!(crate::testing::operation_count().await, 0);

    // Non-ZIP input is refused before staging or dispatch.
    let non_zip_bytes = b"not-a-zip-archive";
    let non_zip_release = ApprovedRelease::new(
        ReleaseTarget::ConnServer,
        APPROVED_REPOSITORY,
        "0.7.8",
        SAMPLE_COMMIT,
        sha256_hex(non_zip_bytes),
    )
    .expect("valid release");
    let err = sign_release_bytes(
        &s,
        &caller,
        SignReleaseRequest::new(non_zip_release, "non-zip").expect("req"),
        non_zip_bytes,
    )
    .await
    .unwrap_err();
    assert_eq!(err.code(), error_code::ARCHIVE_INVALID);
    assert_eq!(err.http_status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(agent.runs().len(), 0);
    assert_eq!(agent.stored_object_count(), 0);
    assert_eq!(crate::testing::operation_count().await, 0);
}

#[laravel::test(app = crate::testing::testing)]
async fn bad_receipts_are_rejected_and_clean_up_both_transfer_objects(app: Application) {
    let tampered: Arc<Mutex<Option<Value>>> = Arc::new(Mutex::new(None));
    let tampered_cb = Arc::clone(&tampered);
    let agent = make_agent(move |agent, node, order| {
        let out_bucket = object::out_bucket("orbit", node);
        agent.put_object(
            &out_bucket,
            order.output_object.as_str(),
            SIGNED_ZIP.to_vec(),
        );
        let mut receipt = json!({
            "bundle": order.bundle,
            "bundle_id": order.expected_bundle_id,
            "team_id": TRUSTED_TEAM_ID,
            "signed_helpers": order.helpers,
            "sha256": sha256_hex(SIGNED_ZIP),
            "bytes": SIGNED_ZIP.len(),
            "output": {
                "bucket": out_bucket,
                "object": order.output_object,
            }
        });
        if let Some(patch) = tampered_cb.lock().expect("tamper").clone() {
            for (k, v) in patch.as_object().expect("patch object") {
                receipt[k] = v.clone();
            }
        }
        Ok(receipt)
    });
    let (s, agent) = state_with_agent(&app, agent).await;
    register_mini(&agent, "macos", true, true).await;
    let caller = hub_caller(&s).await.expect("hub caller");

    let bad_cases = [
        ("wrong-team", json!({"team_id": "EVILTEAM00"})),
        ("wrong-bundle-conn", json!({"bundle": "conn"})),
        ("out-of-scope-bundle", json!({"bundle": "orbit"})),
        ("wrong-bundle-id", json!({"bundle_id": "com.evil.app"})),
        (
            "extra-helper",
            json!({"signed_helpers": ["conn_browser_panel"]}),
        ),
        (
            "spoofed-bucket",
            json!({"output": {"bucket": "orbit-out-other", "object": "sign-out-00000001"}}),
        ),
        ("extra-field", json!({"raw_zip_base64": "AAAA"})),
        ("zero-bytes", json!({"bytes": 0})),
    ];

    for (case, patch) in bad_cases {
        *tampered.lock().expect("tamper") = Some(patch);
        let err = sign_release_bytes(
            &s,
            &caller,
            sample_request(&format!("bad-receipt-{case}")),
            UNSIGNED_ZIP,
        )
        .await
        .unwrap_err();
        assert_eq!(err.code(), error_code::BAD_RECEIPT, "case {case}: {err}");
        assert_eq!(
            agent.stored_object_count(),
            0,
            "case {case}: must clean up both in and out objects"
        );
    }
}

#[laravel::test(app = crate::testing::testing)]
async fn output_digest_mismatch_and_agent_failure_clean_up_and_repeat_original_error(
    app: Application,
) {
    let mode: Arc<Mutex<&'static str>> = Arc::new(Mutex::new("mismatch"));
    let mode_cb = Arc::clone(&mode);
    let agent = make_agent(move |agent, node, order| {
        let out_bucket = object::out_bucket("orbit", node);
        match *mode_cb.lock().expect("mode") {
            "mismatch" => {
                agent.put_object(
                    &out_bucket,
                    order.output_object.as_str(),
                    b"PK\x03\x04tampered-signed-bytes".to_vec(),
                );
                let receipt = AppSignReceipt {
                    bundle: order.bundle.clone(),
                    bundle_id: order.expected_bundle_id.clone(),
                    team_id: TRUSTED_TEAM_ID.into(),
                    signed_helpers: order.helpers.clone(),
                    signed_cef_runtime: order.signed_cef_runtime.clone(),
                    sha256: sha256_hex(SIGNED_ZIP),
                    bytes: SIGNED_ZIP.len() as u64,
                    output: OutputObjectRef {
                        bucket: out_bucket,
                        object: order.output_object.clone(),
                    },
                };
                Ok(serde_json::to_value(receipt).expect("serialize"))
            }
            "missing" => {
                let receipt = AppSignReceipt {
                    bundle: order.bundle.clone(),
                    bundle_id: order.expected_bundle_id.clone(),
                    team_id: TRUSTED_TEAM_ID.into(),
                    signed_helpers: order.helpers.clone(),
                    signed_cef_runtime: order.signed_cef_runtime.clone(),
                    sha256: sha256_hex(SIGNED_ZIP),
                    bytes: SIGNED_ZIP.len() as u64,
                    output: OutputObjectRef {
                        bucket: out_bucket,
                        object: order.output_object.clone(),
                    },
                };
                Ok(serde_json::to_value(receipt).expect("serialize"))
            }
            _ => {
                agent.put_object(
                    &out_bucket,
                    order.output_object.as_str(),
                    b"partial".to_vec(),
                );
                Err(ActionError::coded(
                    error_code::IDENTITY_UNAVAILABLE,
                    "no Developer ID Application identity for team 9SVJ4SYB9B",
                ))
            }
        }
    });
    let (s, agent) = state_with_agent(&app, agent).await;
    register_mini(&agent, "macos", true, true).await;
    let caller = hub_caller(&s).await.expect("hub caller");

    // 1. Output digest mismatch fails Operation and cleans up both objects.
    let req = sample_request("out-mismatch-1");
    let err = sign_release_bytes(&s, &caller, req.clone(), UNSIGNED_ZIP)
        .await
        .unwrap_err();
    assert_eq!(err.code(), error_code::OUTPUT_MISMATCH);
    assert_eq!(err.http_status(), StatusCode::BAD_GATEWAY);
    let SignError::OperationFailed { operation, .. } = err else {
        panic!("expected OperationFailed");
    };
    assert_eq!(operation.status, Status::Failed);
    assert_eq!(agent.stored_object_count(), 0);

    // Repeating the failed idempotency key returns the original error code and status without re-running.
    let repeat_err = sign_release_bytes(&s, &caller, req, UNSIGNED_ZIP)
        .await
        .unwrap_err();
    assert_eq!(repeat_err.code(), error_code::OUTPUT_MISMATCH);
    assert_eq!(repeat_err.http_status(), StatusCode::BAD_GATEWAY);
    let SignError::OperationFailed {
        operation: repeated_op,
        ..
    } = repeat_err
    else {
        panic!("expected OperationFailed on repeat");
    };
    assert_eq!(repeated_op.id, operation.id);
    assert_eq!(agent.runs().len(), 1);

    // 2. Missing output object fails cleanly and removes input object.
    *mode.lock().expect("mode") = "missing";
    let err = sign_release_bytes(&s, &caller, sample_request("out-missing-1"), UNSIGNED_ZIP)
        .await
        .unwrap_err();
    assert_eq!(err.code(), error_code::OUTPUT_UNAVAILABLE);
    assert_eq!(err.http_status(), StatusCode::BAD_GATEWAY);
    assert_eq!(agent.stored_object_count(), 0);

    // 3. Agent failure preserves original error code & status (503) and cleans up both objects.
    *mode.lock().expect("mode") = "fail";
    let fail_req = sample_request("agent-fail-1");
    let err = sign_release_bytes(&s, &caller, fail_req.clone(), UNSIGNED_ZIP)
        .await
        .unwrap_err();
    assert_eq!(err.code(), error_code::IDENTITY_UNAVAILABLE);
    assert_eq!(err.http_status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(agent.stored_object_count(), 0);

    let repeat_fail = sign_release_bytes(&s, &caller, fail_req, UNSIGNED_ZIP)
        .await
        .unwrap_err();
    assert_eq!(repeat_fail.code(), error_code::IDENTITY_UNAVAILABLE);
    assert_eq!(repeat_fail.http_status(), StatusCode::SERVICE_UNAVAILABLE);
}

#[laravel::test(app = crate::testing::testing)]
async fn refuses_offline_or_non_macos_mini_and_busy_signing_lock(app: Application) {
    let agent = make_agent(happy_mini_handler("orbit", SIGNED_ZIP));
    let (s, agent) = state_with_agent(&app, agent).await;
    let caller = hub_caller(&s).await.expect("hub caller");

    let err = sign_release_bytes(&s, &caller, sample_request("mini-missing"), UNSIGNED_ZIP)
        .await
        .unwrap_err();
    assert_eq!(err.code(), "node.not_found");
    assert_eq!(err.http_status(), StatusCode::SERVICE_UNAVAILABLE);

    register_mini(&agent, "linux", true, true).await;
    let err = sign_release_bytes(&s, &caller, sample_request("mini-linux"), UNSIGNED_ZIP)
        .await
        .unwrap_err();
    assert_eq!(err.code(), error_code::HOST_REFUSED);
    assert_eq!(err.http_status(), StatusCode::UNPROCESSABLE_ENTITY);

    db::sql("UPDATE nodes SET platform = 'macos' WHERE name = ?1")
        .expect("update mini")
        .bind(SIGNING_HOST)
        .update()
        .await
        .expect("update");
    s.presence.forget(SIGNING_HOST);
    let err = sign_release_bytes(&s, &caller, sample_request("mini-offline"), UNSIGNED_ZIP)
        .await
        .unwrap_err();
    assert_eq!(err.code(), "node.offline");
    assert_eq!(err.http_status(), StatusCode::SERVICE_UNAVAILABLE);

    crate::presence::test_heartbeat(SIGNING_HOST, Utc::now())
        .await
        .expect("heartbeat");
    let _busy = s
        .locks
        .try_claim([Key::new(ResourceKind::MacosSigning, SIGNING_HOST)])
        .expect("claim lock");
    let err = sign_release_bytes(&s, &caller, sample_request("mini-busy"), UNSIGNED_ZIP)
        .await
        .unwrap_err();
    assert_eq!(err.code(), "operation.target_busy");
    assert_eq!(err.http_status(), StatusCode::CONFLICT);
    assert!(agent.runs().is_empty());
}

#[laravel::test(app = crate::testing::testing)]
async fn file_entry_point_writes_verified_signed_zip_and_sha256_sidecar(app: Application) {
    let agent = make_agent(happy_mini_handler("orbit", SIGNED_ZIP));
    let (s, agent) = state_with_agent(&app, agent).await;
    register_mini(&agent, "macos", true, true).await;
    let caller = hub_caller(&s).await.expect("hub caller");

    let dir = tempfile::tempdir().expect("tempdir");
    let input_path = dir
        .path()
        .join("conn-server-0.7.8-macos-arm64-unsigned.zip");
    let output_path = dir.path().join("conn-server-0.7.8-macos-arm64.zip");
    let sidecar_path = dir.path().join("conn-server-0.7.8-macos-arm64.zip.sha256");
    std::fs::write(&input_path, UNSIGNED_ZIP).expect("write input");

    let req = sample_request("file-sign-1");
    let signed = sign_release_to_path(&s, &caller, req.clone(), &input_path, &output_path)
        .await
        .expect("file sign succeeds");
    assert_eq!(std::fs::read(&output_path).expect("read out"), SIGNED_ZIP);
    assert_eq!(
        std::fs::read_to_string(&sidecar_path).expect("read sidecar"),
        format!(
            "{}  conn-server-0.7.8-macos-arm64.zip\n",
            signed.receipt.sha256
        )
    );

    // Repeating the same key refuses with 410 artifact_not_retained and writes nothing.
    let out_repeat = dir.path().join("repeat.zip");
    let err = sign_release_to_path(&s, &caller, req.clone(), &input_path, &out_repeat)
        .await
        .unwrap_err();
    assert_eq!(err.code(), error_code::ARTIFACT_NOT_RETAINED);
    assert!(!out_repeat.exists());

    // Refuses overwriting an existing signed output path.
    let err = sign_release_to_path(
        &s,
        &caller,
        sample_request("file-sign-2"),
        &input_path,
        &output_path,
    )
    .await
    .unwrap_err();
    assert_eq!(err.code(), error_code::VALIDATION_FAILED);

    // Refuses symlinked unsigned inputs.
    let link_path = dir.path().join("symlink.zip");
    std::os::unix::fs::symlink(&input_path, &link_path).expect("symlink");
    let out2 = dir.path().join("out2.zip");
    let err = sign_release_to_path(&s, &caller, req, &link_path, &out2)
        .await
        .unwrap_err();
    assert_eq!(err.code(), error_code::ARCHIVE_INVALID);
    assert!(!out2.exists());
}

#[test]
fn static_error_code_and_status_preserve_interruption_and_cancellation() {
    assert_eq!(
        static_error_code(operations::interrupt::CODE),
        operations::interrupt::CODE
    );
    assert_eq!(
        status_for_error_code(operations::interrupt::CODE),
        StatusCode::SERVICE_UNAVAILABLE
    );

    assert_eq!(
        static_error_code(operations::interrupt::RESTORE_CODE),
        operations::interrupt::RESTORE_CODE
    );
    assert_eq!(
        status_for_error_code(operations::interrupt::RESTORE_CODE),
        StatusCode::SERVICE_UNAVAILABLE
    );

    assert_eq!(
        static_error_code(orbit_proto::rpc::CANCELLED),
        orbit_proto::rpc::CANCELLED
    );
    assert_eq!(
        status_for_error_code(orbit_proto::rpc::CANCELLED),
        StatusCode::CONFLICT
    );
}

#[laravel::test(app = crate::testing::testing)]
async fn interruption_and_cancellation_preserve_codes_on_failure_and_replay_without_duplicate_signing(
    app: Application,
) {
    let mode: Arc<Mutex<&'static str>> = Arc::new(Mutex::new("interrupted"));
    let mode_cb = Arc::clone(&mode);
    let agent = make_agent(
        move |_agent, _node, _order| match *mode_cb.lock().expect("mode") {
            "interrupted" => Err(ActionError::coded(
                operations::interrupt::CODE,
                "macos.app_sign was interrupted before completion; send a fresh signing order with a new output key",
            )),
            "cancelled" => Err(ActionError::coded(
                orbit_proto::rpc::CANCELLED,
                "The Operation was cancelled.",
            )),
            other => panic!("unexpected test agent mode {other}"),
        },
    );
    let (s, agent) = state_with_agent(&app, agent).await;
    register_mini(&agent, "macos", true, true).await;
    let caller = hub_caller(&s).await.expect("hub caller");

    // 1. Agent-reported interruption fails with 503 operation.interrupted (never sign_failed or 2xx)
    //    and replaying the same key preserves the exact code without re-dispatching to mini.
    let interrupted_req = sample_request("interrupted-agent-1");
    let err = sign_release_bytes(&s, &caller, interrupted_req.clone(), UNSIGNED_ZIP)
        .await
        .unwrap_err();
    assert_eq!(err.code(), operations::interrupt::CODE);
    assert_eq!(err.http_status(), StatusCode::SERVICE_UNAVAILABLE);
    let interrupted_op_id = match &err {
        SignError::OperationFailed { operation, .. } => {
            assert_eq!(operation.status, Status::Failed);
            operation.id
        }
        other => panic!("expected OperationFailed, got {other:?}"),
    };
    let api_err = sign_error_to_api(err);
    assert!(!api_err.status().is_success());
    assert_eq!(api_err.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(api_err.body()["error"]["code"], operations::interrupt::CODE);
    assert_eq!(
        api_err.body()["error"]["details"]["operation_id"],
        interrupted_op_id.to_string()
    );
    assert_eq!(agent.runs().len(), 1);
    assert_eq!(agent.stored_object_count(), 0);

    let replay_err = sign_release_bytes(&s, &caller, interrupted_req.clone(), UNSIGNED_ZIP)
        .await
        .unwrap_err();
    assert_eq!(replay_err.code(), operations::interrupt::CODE);
    assert_eq!(replay_err.http_status(), StatusCode::SERVICE_UNAVAILABLE);
    let replay_api = sign_error_to_api(replay_err);
    assert!(!replay_api.status().is_success());
    assert_eq!(replay_api.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        replay_api.body()["error"]["code"],
        operations::interrupt::CODE
    );
    assert_eq!(
        replay_api.body()["error"]["details"]["operation_id"],
        interrupted_op_id.to_string()
    );
    assert_eq!(
        agent.runs().len(),
        1,
        "replaying an interrupted key must not trigger duplicate signing"
    );

    // 2. Hub restart recovery (`operations::resume`) marks a running signing Operation failed
    //    with `operation.interrupted`; replaying the key preserves `operation.interrupted` and
    //    never re-runs signing or returns success.
    db::sql(
        "UPDATE operations SET status = 'running', finished_at = NULL, error = NULL, error_code = NULL
         WHERE id = ?1",
    )
    .expect("mark running")
    .bind(interrupted_op_id.to_string())
    .update()
    .await
    .expect("set running");
    operations::resume(&s, |_, _| None)
        .await
        .expect("resume marks running macos.app_sign interrupted");
    let resumed = db::get_operation(interrupted_op_id)
        .await
        .expect("get op")
        .expect("op exists");
    assert_eq!(resumed.status, Status::Failed);
    assert_eq!(
        resumed.error_code.as_deref(),
        Some(operations::interrupt::CODE)
    );

    let after_restart = sign_release_bytes(&s, &caller, interrupted_req.clone(), UNSIGNED_ZIP)
        .await
        .unwrap_err();
    assert_eq!(after_restart.code(), operations::interrupt::CODE);
    assert_eq!(after_restart.http_status(), StatusCode::SERVICE_UNAVAILABLE);
    let after_restart_api = sign_error_to_api(after_restart);
    assert!(!after_restart_api.status().is_success());
    assert_eq!(after_restart_api.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        after_restart_api.body()["error"]["code"],
        operations::interrupt::CODE
    );
    assert_eq!(agent.runs().len(), 1);

    // 3. Database-restore interruption and legacy error-text-only interruption preserve explicit codes.
    db::sql("UPDATE operations SET error_code = ?1, error = ?1 WHERE id = ?2")
        .expect("set restore interruption")
        .bind(operations::interrupt::RESTORE_CODE)
        .bind(interrupted_op_id.to_string())
        .update()
        .await
        .expect("update restore code");
    let restore_err = sign_release_bytes(&s, &caller, interrupted_req.clone(), UNSIGNED_ZIP)
        .await
        .unwrap_err();
    assert_eq!(restore_err.code(), operations::interrupt::RESTORE_CODE);
    let restore_api = sign_error_to_api(restore_err);
    assert!(!restore_api.status().is_success());
    assert_eq!(restore_api.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        restore_api.body()["error"]["code"],
        operations::interrupt::RESTORE_CODE
    );

    db::sql("UPDATE operations SET error_code = NULL, error = ?1 WHERE id = ?2")
        .expect("clear error_code")
        .bind(operations::interrupt::ERROR)
        .bind(interrupted_op_id.to_string())
        .update()
        .await
        .expect("clear error_code");
    let inferred_err = sign_release_bytes(&s, &caller, interrupted_req, UNSIGNED_ZIP)
        .await
        .unwrap_err();
    assert_eq!(inferred_err.code(), operations::interrupt::CODE);
    let inferred_api = sign_error_to_api(inferred_err);
    assert_eq!(inferred_api.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        inferred_api.body()["error"]["code"],
        operations::interrupt::CODE
    );
    assert_eq!(agent.runs().len(), 1);

    // 4. Explicit cancellation preserves 409 operation.cancelled on initial failure and replay
    //    (both with stored error_code and with status=cancelled + NULL error_code), with no
    //    duplicate signing and no false success.
    *mode.lock().expect("mode") = "cancelled";
    let cancelled_req = sample_request("cancelled-agent-1");
    let err = sign_release_bytes(&s, &caller, cancelled_req.clone(), UNSIGNED_ZIP)
        .await
        .unwrap_err();
    assert_eq!(err.code(), orbit_proto::rpc::CANCELLED);
    assert_eq!(err.http_status(), StatusCode::CONFLICT);
    let cancelled_op_id = match &err {
        SignError::OperationFailed { operation, .. } => {
            assert_eq!(operation.status, Status::Cancelled);
            operation.id
        }
        other => panic!("expected OperationFailed, got {other:?}"),
    };
    let cancel_api = sign_error_to_api(err);
    assert!(!cancel_api.status().is_success());
    assert_eq!(cancel_api.status(), StatusCode::CONFLICT);
    assert_eq!(
        cancel_api.body()["error"]["code"],
        orbit_proto::rpc::CANCELLED
    );
    assert_eq!(
        cancel_api.body()["error"]["details"]["operation_id"],
        cancelled_op_id.to_string()
    );
    assert_eq!(agent.runs().len(), 2);
    assert_eq!(agent.stored_object_count(), 0);

    let replay_cancel = sign_release_bytes(&s, &caller, cancelled_req.clone(), UNSIGNED_ZIP)
        .await
        .unwrap_err();
    assert_eq!(replay_cancel.code(), orbit_proto::rpc::CANCELLED);
    let replay_cancel_api = sign_error_to_api(replay_cancel);
    assert!(!replay_cancel_api.status().is_success());
    assert_eq!(replay_cancel_api.status(), StatusCode::CONFLICT);
    assert_eq!(
        replay_cancel_api.body()["error"]["code"],
        orbit_proto::rpc::CANCELLED
    );
    assert_eq!(
        replay_cancel_api.body()["error"]["details"]["operation_id"],
        cancelled_op_id.to_string()
    );
    assert_eq!(
        agent.runs().len(),
        2,
        "replaying a cancelled key must not trigger duplicate signing"
    );

    db::sql("UPDATE operations SET error_code = NULL WHERE id = ?1")
        .expect("clear cancelled error_code")
        .bind(cancelled_op_id.to_string())
        .update()
        .await
        .expect("clear cancelled error_code");
    let replay_null_cancel = sign_release_bytes(&s, &caller, cancelled_req, UNSIGNED_ZIP)
        .await
        .unwrap_err();
    assert_eq!(replay_null_cancel.code(), orbit_proto::rpc::CANCELLED);
    let replay_null_cancel_api = sign_error_to_api(replay_null_cancel);
    assert_eq!(replay_null_cancel_api.status(), StatusCode::CONFLICT);
    assert_eq!(
        replay_null_cancel_api.body()["error"]["code"],
        orbit_proto::rpc::CANCELLED
    );
    assert_eq!(agent.runs().len(), 2);
}

const UNSIGNED_TAR_GZ: &[u8] = b"\x1f\x8b\x08\x00unsigned-orbit-agent-darwin-arm64-tar-gz";
const SIGNED_TAR_GZ: &[u8] = b"\x1f\x8b\x08\x00signed-orbit-agent-darwin-arm64-tar-gz-verified";
const SIGNED_AGENT_BIN: &[u8] = b"\xcf\xfa\xed\xfesigned-orbit-agent-macho-fixture";
const UNSIGNED_CEF_TAR_BZ2: &[u8] =
    b"BZh91AY&SYunsigned-cef-macosarm64-minimal-tar-bz2-fixture-bytes";
const SIGNED_CEF_ZIP: &[u8] = b"PK\x03\x04signed-conn-cef-macos-arm64-zip-fixture-verified";

fn approved_chromium_fixture(commit: &str, bytes: &[u8]) -> ApprovedChromiumRelease {
    ApprovedChromiumRelease::with_test_upstream(commit, sha256_hex(bytes), bytes.len() as u64)
        .expect("valid test Chromium release")
}

fn sample_chromium_request(commit: &str, key: &str) -> SignArtifactRequest {
    SignArtifactRequest::new(approved_chromium_fixture(commit, UNSIGNED_CEF_TAR_BZ2), key)
        .expect("valid chromium request")
}

fn approved_agent(bytes: &[u8]) -> ApprovedBinaryRelease {
    ApprovedBinaryRelease::new(
        BinaryTarget::DarwinAgent,
        APPROVED_REPOSITORY,
        SAMPLE_COMMIT,
        sha256_hex(bytes),
    )
    .expect("valid approved Darwin Agent release")
}

/// The fingerprint of a signing request outlives the rename: it is stored with the idempotency key and in every retained
/// binding, so another one for the same request would refuse a commit that is already signed.
#[test]
fn a_signing_fingerprint_keeps_the_names_it_was_stored_with() {
    let sha = "a".repeat(64);
    for (request, stored) in [
        (
            sample_conn_server_artifact_request("k"),
            format!(
                r#"{{"scope":"macos.app_sign","policy":"agent-station","bundle":"station","repository":"{APPROVED_REPOSITORY}","release_version":"0.7.8","source_commit":"{SAMPLE_COMMIT}","input_sha256":"{sha}","input_bytes":7}}"#
            ),
        ),
        (
            sample_agent_request("k"),
            format!(
                r#"{{"scope":"macos.app_sign","policy":"darwin-technician","binary":"darwin_technician","repository":"{APPROVED_REPOSITORY}","source_commit":"{SAMPLE_COMMIT}","input_sha256":"{sha}","input_bytes":7}}"#
            ),
        ),
    ] {
        assert_eq!(
            artifact_fingerprint(&request.artifact, &sha, 7),
            HEXLOWER.encode(&Sha256::digest(stored.as_bytes())),
            "{stored}"
        );
    }
    // It is the only thing that still reads them: a stored name counts only as the wire name.
    for (recorded, target, named) in [
        ("conn", ApprovedBundle::Conn, true),
        ("conn_gpui", ApprovedBundle::Conn, false),
        ("conn_server", ApprovedBundle::ConnServer, true),
        ("station", ApprovedBundle::ConnServer, false),
        ("orbit", ApprovedBundle::ConnServer, false),
    ] {
        assert_eq!(
            stored_as(Some(&json!(recorded)), target),
            named,
            "{recorded}"
        );
    }
}

fn sample_agent_request(key: &str) -> SignArtifactRequest {
    SignArtifactRequest::new(approved_agent(UNSIGNED_TAR_GZ), key).expect("valid request")
}

fn sample_conn_server_artifact_request(key: &str) -> SignArtifactRequest {
    SignArtifactRequest::new(approved_conn_server(UNSIGNED_ZIP), key).expect("valid request")
}

type UnifiedSignHandler =
    dyn Fn(&Agent, &str, &SignOrder) -> Result<Value, ActionError> + Send + Sync;

fn make_unified_agent(
    handler: impl Fn(&Agent, &str, &SignOrder) -> Result<Value, ActionError> + Send + Sync + 'static,
) -> Arc<Agent> {
    let slot: Arc<Mutex<Option<Arc<Agent>>>> = Arc::new(Mutex::new(None));
    let slot_for_cb = Arc::clone(&slot);
    let handler: Arc<UnifiedSignHandler> = Arc::new(handler);
    let agent = Agent::new_with_node(move |node, kind, params| {
        assert_eq!(kind, action::MACOS_APP_SIGN, "unexpected action kind");
        let order: SignOrder =
            serde_json::from_value(params.clone()).expect("Hub sent valid SignOrder");
        match &order {
            SignOrder::Chromium(cef) => cef
                .validate_with_upstream(cef.input.sha256.as_str(), cef.input.bytes)
                .expect("Hub ChromiumSignOrder validates"),
            SignOrder::App(_) | SignOrder::Binary(_) => {
                order.validate().expect("Hub SignOrder validates");
            }
        }
        let agent = slot_for_cb
            .lock()
            .expect("agent slot")
            .clone()
            .expect("agent registered");
        handler(&agent, node, &order)
    });
    *slot.lock().expect("agent slot") = Some(Arc::clone(&agent));
    agent
}

fn happy_unified_mini_handler(
    prefix: &'static str,
    signed_zip: &'static [u8],
    signed_tar_gz: &'static [u8],
) -> impl Fn(&Agent, &str, &SignOrder) -> Result<Value, ActionError> + Send + Sync + 'static {
    move |agent, node, order| {
        assert_eq!(node, SIGNING_HOST);
        let out_bucket = object::out_bucket(prefix, node);
        match order {
            SignOrder::App(app) => {
                let input_bytes = agent
                    .sent(app.input.object.as_str())
                    .expect("Hub staged unsigned ZIP in mini in-bucket");
                assert_eq!(input_bytes.len() as u64, app.input.bytes);
                assert_eq!(sha256_hex(&input_bytes), app.input.sha256);

                agent.put_object(&out_bucket, app.output_object.as_str(), signed_zip.to_vec());
                let receipt = AppSignReceipt {
                    bundle: app.bundle.clone(),
                    bundle_id: app.expected_bundle_id.clone(),
                    team_id: TRUSTED_TEAM_ID.into(),
                    signed_helpers: app.helpers.clone(),
                    signed_cef_runtime: app.signed_cef_runtime.clone(),
                    sha256: sha256_hex(signed_zip),
                    bytes: signed_zip.len() as u64,
                    output: OutputObjectRef {
                        bucket: out_bucket,
                        object: app.output_object.clone(),
                    },
                };
                Ok(serde_json::to_value(receipt).expect("serialize app receipt"))
            }
            SignOrder::Binary(bin) => {
                let input_bytes = agent
                    .sent(bin.input.object.as_str())
                    .expect("Hub staged unsigned tar.gz in mini in-bucket");
                assert_eq!(input_bytes.len() as u64, bin.input.bytes);
                assert_eq!(sha256_hex(&input_bytes), bin.input.sha256);

                agent.put_object(
                    &out_bucket,
                    bin.output_object.as_str(),
                    signed_tar_gz.to_vec(),
                );
                let receipt = BinarySignReceipt {
                    binary: bin.binary.clone(),
                    binary_name: bin
                        .binary
                        .as_builtin()
                        .expect("builtin binary")
                        .binary_name()
                        .into(),
                    identifier: bin.expected_identifier.clone(),
                    team_id: TRUSTED_TEAM_ID.into(),
                    source_commit: bin.source_commit.clone(),
                    binary_sha256: sha256_hex(SIGNED_AGENT_BIN),
                    binary_bytes: SIGNED_AGENT_BIN.len() as u64,
                    sha256: sha256_hex(signed_tar_gz),
                    bytes: signed_tar_gz.len() as u64,
                    output: OutputObjectRef {
                        bucket: out_bucket,
                        object: bin.output_object.clone(),
                    },
                };
                Ok(serde_json::to_value(receipt).expect("serialize binary receipt"))
            }
            SignOrder::Chromium(cef) => {
                let input_bytes = agent
                    .sent(cef.input.object.as_str())
                    .expect("Hub staged unsigned CEF tar.bz2 in mini in-bucket");
                assert_eq!(input_bytes.len() as u64, cef.input.bytes);
                assert_eq!(sha256_hex(&input_bytes), cef.input.sha256);

                agent.put_object(
                    &out_bucket,
                    cef.output_object.as_str(),
                    SIGNED_CEF_ZIP.to_vec(),
                );
                let receipt = ChromiumSignReceipt {
                    chromium: cef.chromium,
                    cef_version: cef.cef_version.clone(),
                    platform: cef.platform.clone(),
                    package_root_name: cef.chromium.package_root_name().into(),
                    framework_name: cef.chromium.framework_name().into(),
                    identifier: cef.expected_identifier.clone(),
                    team_id: TRUSTED_TEAM_ID.into(),
                    signed_identifiers: cef
                        .chromium
                        .signed_identifiers()
                        .iter()
                        .map(|s| (*s).to_owned())
                        .collect(),
                    upstream_sha256: cef.input.sha256.clone(),
                    sha256: sha256_hex(SIGNED_CEF_ZIP),
                    bytes: SIGNED_CEF_ZIP.len() as u64,
                    output: OutputObjectRef {
                        bucket: out_bucket,
                        object: cef.output_object.clone(),
                    },
                };
                Ok(serde_json::to_value(receipt).expect("serialize chromium receipt"))
            }
        }
    }
}

fn set_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).expect("chmod");
}

fn file_mode(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::symlink_metadata(path)
        .expect("lstat")
        .permissions()
        .mode()
        & 0o7777
}

#[test]
fn darwin_agent_policy_and_binding_validation_keep_conn_mac_refused() {
    let tech = BinaryTarget::DarwinAgent.policy();
    assert_eq!(tech.id, "darwin-technician");
    assert_eq!(tech.repository, "hardimpactdev/orbit");
    assert_eq!(tech.certificate_class, "Developer ID Application");
    assert_eq!(tech.binary, ApprovedBinary::DarwinAgent);
    assert_eq!(tech.binary_name(), "orbit-agent");
    assert_eq!(tech.identifier(), "dev.hardimpact.orbit.agent");
    assert!(tech.is_release_signing_enabled());
    assert!(BinaryTarget::DarwinAgent.is_release_signing_enabled());
    tech.verify_requirements()
        .expect("Darwin Agent policy valid");
    assert_eq!(
        tech.designated_requirement(TRUSTED_TEAM_ID),
        format!(
            r#"anchor apple generic and identifier "dev.hardimpact.orbit.agent" and certificate 1[field.1.2.840.113635.100.6.2.6] exists and certificate leaf[field.1.2.840.113635.100.6.1.13] exists and certificate leaf[subject.OU] = "{TRUSTED_TEAM_ID}""#
        )
    );

    let digest = sha256_hex(UNSIGNED_TAR_GZ);
    let ok = ApprovedBinaryRelease::new(
        BinaryTarget::DarwinAgent,
        APPROVED_REPOSITORY,
        SAMPLE_COMMIT,
        digest.clone(),
    )
    .expect("valid Orbit Agent binding");
    assert_eq!(ok.source_commit(), SAMPLE_COMMIT);
    assert_eq!(ok.expected_input_sha256(), &digest);

    let id = "dev.hardimpact.orbit.agent";
    let earlier = "com.example.orbit-agent";
    for other in ["dev.hardimpact.orbit", earlier] {
        assert!(ok.clone().with_identifier(other).is_err(), "{other}");
    }
    let artifact = ApprovedArtifact::Binary(ok.with_identifier(id).unwrap());
    let input = InputArchive {
        object: ObjectKey::parse("in-object").unwrap(),
        sha256: digest.clone(),
        bytes: UNSIGNED_TAR_GZ.len() as u64,
        carrier: Carrier::Nats,
    };
    let mut order = build_sign_order(&artifact, input, ObjectKey::parse("out-object").unwrap());
    validate_sign_order(&artifact, &order).unwrap();
    let SignOrder::Binary(binary) = &mut order else {
        panic!("expected binary order")
    };
    assert_eq!(binary.expected_identifier, id);
    binary.expected_identifier = earlier.into();
    assert!(validate_sign_order(&artifact, &order).is_err());

    let wrong_repo = ApprovedBinaryRelease::new(
        BinaryTarget::DarwinAgent,
        "evil/orbit",
        SAMPLE_COMMIT,
        digest.clone(),
    )
    .unwrap_err();
    assert_eq!(wrong_repo.code(), error_code::POLICY_VIOLATION);

    for bad_commit in ["", "abc123", &"A".repeat(40), &"g".repeat(40)] {
        let err = ApprovedBinaryRelease::new(
            BinaryTarget::DarwinAgent,
            APPROVED_REPOSITORY,
            bad_commit,
            digest.clone(),
        )
        .unwrap_err();
        assert_eq!(err.code(), error_code::VALIDATION_FAILED);
    }

    // Conn stays explicitly refused pending its CEF proof.
    let conn_mac_err = ApprovedRelease::new(
        ReleaseTarget::ConnMac,
        APPROVED_REPOSITORY,
        "0.7.8",
        SAMPLE_COMMIT,
        sha256_hex(UNSIGNED_ZIP),
    )
    .unwrap_err();
    assert_eq!(conn_mac_err.code(), error_code::POLICY_VIOLATION);
    assert_eq!(conn_mac_err.http_status(), StatusCode::UNPROCESSABLE_ENTITY);
}

#[laravel::test(app = crate::testing::testing)]
async fn darwin_agent_ephemeral_signing_verifies_receipt_rejects_wrong_format_and_preserves_410_repeat(
    app: Application,
) {
    let agent = make_unified_agent(happy_unified_mini_handler(
        "orbit",
        SIGNED_ZIP,
        SIGNED_TAR_GZ,
    ));
    let (s, agent) = state_with_agent(&app, agent).await;
    register_mini(&agent, "macos", true, true).await;
    let caller = hub_caller(&s).await.expect("hub caller");

    // Wrong archive magic (ZIP fed to Orbit Agent, or gzip fed to Conn Server) refuses before staging.
    let zip_as_tech =
        SignArtifactRequest::new(approved_agent(UNSIGNED_ZIP), "tech-wrong-format").expect("req");
    let err = sign_artifact_bytes(&s, &caller, zip_as_tech, UNSIGNED_ZIP)
        .await
        .unwrap_err();
    assert_eq!(err.code(), error_code::ARCHIVE_INVALID);
    assert_eq!(err.http_status(), StatusCode::UNPROCESSABLE_ENTITY);

    let gz_as_conn_server = SignArtifactRequest::new(
        approved_conn_server(UNSIGNED_TAR_GZ),
        "conn-server-wrong-format",
    )
    .expect("req");
    let err = sign_artifact_bytes(&s, &caller, gz_as_conn_server, UNSIGNED_TAR_GZ)
        .await
        .unwrap_err();
    assert_eq!(err.code(), error_code::ARCHIVE_INVALID);
    assert_eq!(agent.runs().len(), 0);
    assert_eq!(agent.stored_object_count(), 0);

    // Darwin Agent happy path over shared macos.app_sign transport.
    let req = sample_agent_request("agent-ephemeral-1");
    let signed = sign_artifact_bytes(&s, &caller, req.clone(), UNSIGNED_TAR_GZ)
        .await
        .expect("Orbit Agent signing succeeds");
    assert_eq!(signed.operation.status, Status::Succeeded);
    assert_eq!(signed.operation.node, SIGNING_HOST);
    assert_eq!(signed.operation.kind, action::MACOS_APP_SIGN);
    assert_eq!(signed.archive, SIGNED_TAR_GZ);
    assert_eq!(signed.identifier(), "dev.hardimpact.orbit.agent");
    assert_eq!(signed.team_id(), TRUSTED_TEAM_ID);
    assert_eq!(signed.sha256(), &sha256_hex(SIGNED_TAR_GZ));
    assert_eq!(signed.bytes(), SIGNED_TAR_GZ.len() as u64);
    let bin_receipt = signed.binary_receipt().expect("expected BinarySignReceipt");
    assert_eq!(bin_receipt.binary, ApprovedBinary::DarwinAgent);
    assert_eq!(bin_receipt.binary_name, "orbit-agent");
    assert_eq!(bin_receipt.source_commit, SAMPLE_COMMIT);
    assert_eq!(bin_receipt.binary_sha256, sha256_hex(SIGNED_AGENT_BIN));
    assert_eq!(bin_receipt.binary_bytes, SIGNED_AGENT_BIN.len() as u64);
    assert_eq!(agent.stored_object_count(), 0);

    // Wire order is flat BinarySignOrder with no bundle/release_version and no raw bytes anywhere.
    let sent_params = &agent.runs()[0].params;
    assert_eq!(sent_params["binary"], json!("darwin_agent"));
    assert_eq!(
        sent_params["expected_identifier"],
        json!("dev.hardimpact.orbit.agent")
    );
    assert!(sent_params.get("bundle").is_none());
    assert!(sent_params.get("release_version").is_none());
    crate::testing::assert_operations_hold_none_of(&["unsigned-orbit-agent", "signed-orbit-agent"])
        .await;

    // Ephemeral repeat returns 410 artifact_not_retained with typed BinarySignReceipt.
    let repeat_err = sign_artifact_bytes(&s, &caller, req.clone(), UNSIGNED_TAR_GZ)
        .await
        .unwrap_err();
    assert_eq!(repeat_err.code(), error_code::ARTIFACT_NOT_RETAINED);
    assert_eq!(repeat_err.http_status(), StatusCode::GONE);
    let SignError::BinaryArtifactNotRetained { operation, receipt } = repeat_err else {
        panic!("expected BinaryArtifactNotRetained");
    };
    assert_eq!(operation.id, signed.operation.id);
    assert_eq!(receipt.as_deref(), Some(bin_receipt));
    assert_eq!(agent.runs().len(), 1);

    // Calling retained signing against an ephemeral-only succeeded key also fails closed with 410.
    let dir = tempfile::tempdir().expect("tempdir");
    let store = dir.path().join("private-store");
    let err = sign_artifact_retained_bytes(&s, &caller, req, UNSIGNED_TAR_GZ, &store)
        .await
        .unwrap_err();
    assert_eq!(err.code(), error_code::ARTIFACT_NOT_RETAINED);
    assert_eq!(err.http_status(), StatusCode::GONE);
    assert!(
        !store.exists(),
        "replay against non-retained key must not create storage root"
    );
    assert_eq!(agent.runs().len(), 1);

    // Reusing the same key for Conn Server conflicts (409 operation.idempotency_conflict).
    let conn_server_conflict = sign_artifact_bytes(
        &s,
        &caller,
        sample_conn_server_artifact_request("agent-ephemeral-1"),
        UNSIGNED_ZIP,
    )
    .await
    .unwrap_err();
    assert_eq!(
        conn_server_conflict.code(),
        "operation.idempotency_conflict"
    );
    assert_eq!(conn_server_conflict.http_status(), StatusCode::CONFLICT);
    assert_eq!(agent.runs().len(), 1);
}

#[laravel::test(app = crate::testing::testing)]
async fn darwin_agent_bad_receipts_and_non_gzip_output_are_rejected_and_cleaned_up(
    app: Application,
) {
    let tampered: Arc<Mutex<Option<Value>>> = Arc::new(Mutex::new(None));
    let tampered_cb = Arc::clone(&tampered);
    let bad_output: Arc<Mutex<Option<Vec<u8>>>> = Arc::new(Mutex::new(None));
    let bad_output_cb = Arc::clone(&bad_output);

    let agent = make_unified_agent(move |agent, node, order| {
        let SignOrder::Binary(bin) = order else {
            panic!("expected BinarySignOrder");
        };
        let out_bucket = object::out_bucket("orbit", node);
        let out_bytes = bad_output_cb
            .lock()
            .expect("bad_output")
            .clone()
            .unwrap_or_else(|| SIGNED_TAR_GZ.to_vec());
        agent.put_object(&out_bucket, bin.output_object.as_str(), out_bytes.clone());
        let mut receipt = json!({
            "binary": bin.binary,
            "binary_name": "orbit-agent",
            "identifier": "dev.hardimpact.orbit.agent",
            "team_id": TRUSTED_TEAM_ID,
            "source_commit": bin.source_commit,
            "binary_sha256": sha256_hex(SIGNED_AGENT_BIN),
            "binary_bytes": SIGNED_AGENT_BIN.len(),
            "sha256": sha256_hex(&out_bytes),
            "bytes": out_bytes.len(),
            "output": {
                "bucket": out_bucket,
                "object": bin.output_object,
            }
        });
        if let Some(patch) = tampered_cb.lock().expect("tamper").clone() {
            if patch.get("_replace").is_some() {
                receipt = patch["_replace"].clone();
            } else {
                for (k, v) in patch.as_object().expect("patch object") {
                    receipt[k] = v.clone();
                }
            }
        }
        Ok(receipt)
    });

    let (s, agent) = state_with_agent(&app, agent).await;
    register_mini(&agent, "macos", true, true).await;
    let caller = hub_caller(&s).await.expect("hub caller");

    let bad_cases = [
        ("wrong-team", json!({"team_id": "EVILTEAM00"})),
        ("wrong-identifier", json!({"identifier": "com.evil.agent"})),
        ("wrong-binary-name", json!({"binary_name": "evil-agent"})),
        ("wrong-commit", json!({"source_commit": OTHER_COMMIT})),
        ("zero-binary-bytes", json!({"binary_bytes": 0})),
        ("zero-bytes", json!({"bytes": 0})),
        ("extra-field", json!({"unexpected": "boom"})),
        (
            "app-receipt-for-binary-order",
            json!({
                "_replace": {
                    "bundle": "conn_server",
                    "bundle_id": "dev.hardimpact.conn.server",
                    "team_id": TRUSTED_TEAM_ID,
                    "signed_helpers": [],
                    "sha256": sha256_hex(SIGNED_TAR_GZ),
                    "bytes": SIGNED_TAR_GZ.len(),
                    "output": {
                        "bucket": "orbit-out-mini",
                        "object": "sign-out-00000001"
                    }
                }
            }),
        ),
    ];

    for (case, patch) in bad_cases {
        *tampered.lock().expect("tamper") = Some(patch);
        let err = sign_artifact_bytes(
            &s,
            &caller,
            sample_agent_request(&format!("tech-bad-receipt-{case}")),
            UNSIGNED_TAR_GZ,
        )
        .await
        .unwrap_err();
        assert_eq!(err.code(), error_code::BAD_RECEIPT, "case {case}: {err}");
        assert_eq!(
            agent.stored_object_count(),
            0,
            "case {case}: must clean up both transfer objects"
        );
    }

    // Valid receipt matching non-gzip output bytes is rejected with OUTPUT_MISMATCH.
    *tampered.lock().expect("tamper") = None;
    *bad_output.lock().expect("bad_output") = Some(b"PK\x03\x04not-a-tar-gz".to_vec());
    let err = sign_artifact_bytes(
        &s,
        &caller,
        sample_agent_request("tech-non-gzip-output"),
        UNSIGNED_TAR_GZ,
    )
    .await
    .unwrap_err();
    assert_eq!(err.code(), error_code::OUTPUT_MISMATCH);
    assert_eq!(err.http_status(), StatusCode::BAD_GATEWAY);
    assert_eq!(agent.stored_object_count(), 0);
}

#[laravel::test(app = crate::testing::testing)]
async fn retained_signing_persists_owner_only_files_replays_conn_server_and_agent_and_preserves_ephemeral_410(
    app: Application,
) {
    let agent = make_unified_agent(happy_unified_mini_handler(
        "orbit",
        SIGNED_ZIP,
        SIGNED_TAR_GZ,
    ));
    let (s, agent) = state_with_agent(&app, agent).await;
    register_mini(&agent, "macos", true, true).await;
    let caller = hub_caller(&s).await.expect("hub caller");

    let temp = tempfile::tempdir().expect("tempdir");
    let store = temp.path().join("hub-private-signing");

    // 1. Retained Conn Server signing + durable replay.
    let conn_server_req = sample_conn_server_artifact_request("retained-conn-server-1");
    let first =
        sign_artifact_retained_bytes(&s, &caller, conn_server_req.clone(), UNSIGNED_ZIP, &store)
            .await
            .expect("retained Conn Server signing succeeds");
    assert_eq!(first.outcome, RetainedOutcome::Signed);
    assert_eq!(first.signed.archive, SIGNED_ZIP);
    assert_eq!(first.signed.operation.status, Status::Succeeded);
    assert_eq!(
        first
            .signed
            .operation
            .result
            .as_ref()
            .and_then(|r| r.get("retained")),
        Some(&Value::Bool(true))
    );
    assert_eq!(agent.runs().len(), 1);
    assert_eq!(agent.stored_object_count(), 0);

    // Paths are keyed strictly by Hub-generated Operation UUID, never idempotency key.
    assert_eq!(
        first.retained.directory,
        store.join(first.signed.operation.id.to_string())
    );
    assert_eq!(file_mode(&store) & 0o077, 0);
    assert_eq!(file_mode(&first.retained.directory), 0o700);
    assert_eq!(file_mode(&first.retained.artifact), 0o600);
    assert_eq!(file_mode(&first.retained.checksum), 0o600);
    assert_eq!(file_mode(&first.retained.binding), 0o600);
    assert_eq!(
        std::fs::read(&first.retained.artifact).expect("read artifact"),
        SIGNED_ZIP
    );
    assert_eq!(
        std::fs::read_to_string(&first.retained.checksum).expect("read checksum"),
        format!("{}  signed.zip\n", first.signed.sha256())
    );
    crate::testing::assert_operations_hold_none_of(&["unsigned-app-bundle", "signed-app-bundle"])
        .await;

    // Durable same-input retry loads authenticated verified bytes without touching mini.
    let replayed =
        sign_artifact_retained_bytes(&s, &caller, conn_server_req.clone(), UNSIGNED_ZIP, &store)
            .await
            .expect("retained Conn Server replay succeeds");
    assert_eq!(replayed.outcome, RetainedOutcome::Replayed);
    assert_eq!(replayed.signed.operation.id, first.signed.operation.id);
    assert_eq!(replayed.signed.receipt, first.signed.receipt);
    assert_eq!(replayed.signed.archive, SIGNED_ZIP);
    assert_eq!(replayed.retained, first.retained);
    assert_eq!(
        agent.runs().len(),
        1,
        "durable replay must never re-dispatch to mini"
    );

    // Original ephemeral entry point still returns 410 artifact_not_retained even when retained!
    let ephemeral_err = sign_release_bytes(
        &s,
        &caller,
        sample_request("retained-conn-server-1"),
        UNSIGNED_ZIP,
    )
    .await
    .unwrap_err();
    assert_eq!(ephemeral_err.code(), error_code::ARTIFACT_NOT_RETAINED);
    assert_eq!(ephemeral_err.http_status(), StatusCode::GONE);
    assert_eq!(agent.runs().len(), 1);

    // 2. Retained Darwin Agent signing + durable replay.
    let tech_req = sample_agent_request("retained-tech-1");
    let tech_first =
        sign_artifact_retained_bytes(&s, &caller, tech_req.clone(), UNSIGNED_TAR_GZ, &store)
            .await
            .expect("retained Orbit Agent signing succeeds");
    assert_eq!(tech_first.outcome, RetainedOutcome::Signed);
    assert_eq!(tech_first.signed.archive, SIGNED_TAR_GZ);
    assert_eq!(
        tech_first.retained.artifact,
        tech_first.retained.directory.join("signed.tar.gz")
    );
    assert_eq!(
        std::fs::read_to_string(&tech_first.retained.checksum).expect("read tech checksum"),
        format!("{}  signed.tar.gz\n", tech_first.signed.sha256())
    );
    assert_eq!(agent.runs().len(), 2);

    let tech_replay = sign_artifact_retained_bytes(&s, &caller, tech_req, UNSIGNED_TAR_GZ, &store)
        .await
        .expect("retained Orbit Agent replay succeeds");
    assert_eq!(tech_replay.outcome, RetainedOutcome::Replayed);
    assert_eq!(
        tech_replay.signed.operation.id,
        tech_first.signed.operation.id
    );
    assert_eq!(tech_replay.signed.receipt, tech_first.signed.receipt);
    assert_eq!(tech_replay.signed.archive, SIGNED_TAR_GZ);
    assert_eq!(agent.runs().len(), 2);
}

#[laravel::test(app = crate::testing::testing)]
async fn retained_signing_disconnect_settles_and_allows_durable_same_input_replay(
    app: Application,
) {
    let agent = make_unified_agent(happy_unified_mini_handler(
        "orbit",
        SIGNED_ZIP,
        SIGNED_TAR_GZ,
    ));
    let (s, agent) = state_with_agent(&app, agent).await;
    register_mini(&agent, "macos", true, true).await;
    let caller = hub_caller(&s).await.expect("hub caller");

    let temp = tempfile::tempdir().expect("tempdir");
    let store = temp.path().join("disconnect-store");
    let req = sample_agent_request("retained-disconnect-1");

    agent.hold_kind(action::MACOS_APP_SIGN);

    let s_bg = s.clone();
    let caller_bg = caller.clone();
    let req_bg = req.clone();
    let store_bg = store.clone();
    let handle = laravel::task::spawn(async move {
        sign_artifact_retained_bytes(&s_bg, &caller_bg, req_bg, UNSIGNED_TAR_GZ, &store_bg).await
    });

    agent.wait_for_held_receipt().await;

    // Drop caller future while mini is signing (simulates lost response / client disconnect).
    handle.abort();
    let _ = handle.await;

    let rec = idb::find(
        &caller.idempotency_scope,
        action::MACOS_APP_SIGN,
        "retained-disconnect-1",
    )
    .await
    .expect("lookup")
    .expect("recorded key");

    // Release mini so the detached Operation finishes retaining to disk and settles `succeeded`.
    s.bus.release_held();
    let settled = operations::wait_settled(&s, rec.operation_id, Duration::from_secs(5))
        .await
        .expect("detached operation settles");
    assert_eq!(settled.status, Status::Succeeded);
    assert_eq!(agent.stored_object_count(), 0);

    let mini_lock = Key::new(ResourceKind::MacosSigning, SIGNING_HOST);
    assert!(
        s.locks
            .wait_until(Some(Duration::from_secs(5)), || {
                if s.locks.held(&mini_lock) {
                    Err(())
                } else {
                    Ok(())
                }
            })
            .await
            .is_ok()
    );

    // Durable retry after lost response safely loads verified bytes without re-dispatching.
    let replayed = sign_artifact_retained_bytes(&s, &caller, req, UNSIGNED_TAR_GZ, &store)
        .await
        .expect("replay after disconnect succeeds");
    assert_eq!(replayed.outcome, RetainedOutcome::Replayed);
    assert_eq!(replayed.signed.operation.id, rec.operation_id);
    assert_eq!(replayed.signed.archive, SIGNED_TAR_GZ);
    assert_eq!(agent.runs().len(), 1);
}

#[laravel::test(app = crate::testing::testing)]
async fn retained_signing_refuses_unsafe_storage_roots_and_settles_failed_without_redispatch_on_disk_error(
    app: Application,
) {
    let agent = make_unified_agent(happy_unified_mini_handler(
        "orbit",
        SIGNED_ZIP,
        SIGNED_TAR_GZ,
    ));
    let (s, agent) = state_with_agent(&app, agent).await;
    register_mini(&agent, "macos", true, true).await;
    let caller = hub_caller(&s).await.expect("hub caller");

    let temp = tempfile::tempdir().expect("tempdir");

    // 1. Syntactically invalid storage_root paths refuse with 422 before touching mini.
    let parent_escape = temp.path().join("../escape");
    let dot_segment = temp.path().join("./orbit");
    for bad_root in [
        Path::new("relative/store"),
        Path::new("/"),
        parent_escape.as_path(),
        dot_segment.as_path(),
    ] {
        let err = sign_artifact_retained_bytes(
            &s,
            &caller,
            sample_agent_request("bad-root-syntax"),
            UNSIGNED_TAR_GZ,
            bad_root,
        )
        .await
        .unwrap_err();
        assert_eq!(
            err.code(),
            error_code::VALIDATION_FAILED,
            "root {bad_root:?}: {err}"
        );
    }

    // 2. Symlink, regular file, and group/world-readable storage_root refuse before dispatch.
    let real_dir = temp.path().join("real-dir");
    std::fs::create_dir(&real_dir).expect("mkdir");
    set_mode(&real_dir, 0o700);
    let link_root = temp.path().join("link-root");
    std::os::unix::fs::symlink(&real_dir, &link_root).expect("symlink");

    let file_root = temp.path().join("file-root");
    std::fs::write(&file_root, b"not a dir").expect("write");

    let loose_root = temp.path().join("loose-root");
    std::fs::create_dir(&loose_root).expect("mkdir");
    set_mode(&loose_root, 0o755);

    for bad_root in [&link_root, &file_root, &loose_root] {
        let err = sign_artifact_retained_bytes(
            &s,
            &caller,
            sample_agent_request("bad-root-fs"),
            UNSIGNED_TAR_GZ,
            bad_root,
        )
        .await
        .unwrap_err();
        assert_eq!(
            err.code(),
            error_code::OUTPUT_FAILED,
            "root {bad_root:?}: {err}"
        );
    }
    assert_eq!(agent.runs().len(), 0);
    assert_eq!(crate::testing::operation_count().await, 0);

    // 3. Disk / permission failure DURING retention (after mini signs, BEFORE settling success)
    //    settles the Operation as `failed` (`macos_signing.output_failed`), cleans up NATS objects,
    //    and a subsequent retry NEVER re-dispatches to mini even after disk is restored!
    let midflight_store = temp.path().join("midflight-store");
    std::fs::create_dir(&midflight_store).expect("mkdir");
    set_mode(&midflight_store, 0o700);

    agent.hold_kind(action::MACOS_APP_SIGN);
    let req = sample_agent_request("disk-fail-midflight-1");
    let s_bg = s.clone();
    let caller_bg = caller.clone();
    let req_bg = req.clone();
    let store_bg = midflight_store.clone();
    let handle = laravel::task::spawn(async move {
        sign_artifact_retained_bytes(&s_bg, &caller_bg, req_bg, UNSIGNED_TAR_GZ, &store_bg).await
    });

    agent.wait_for_held_receipt().await;

    // Make storage_root read-only (0500) so `persist_retained` fails when mini returns!
    set_mode(&midflight_store, 0o500);
    s.bus.release_held();

    let err = handle.await.expect("task join").unwrap_err();
    set_mode(&midflight_store, 0o700);

    assert_eq!(err.code(), error_code::OUTPUT_FAILED);
    assert_eq!(err.http_status(), StatusCode::BAD_GATEWAY);
    let SignError::OperationFailed { operation, .. } = err else {
        panic!("expected OperationFailed on mid-flight retention failure");
    };
    assert_eq!(operation.status, Status::Failed);
    assert_eq!(agent.runs().len(), 1);
    assert_eq!(agent.stored_object_count(), 0);

    // Retry with same key MUST return stored `macos_signing.output_failed` and NEVER re-dispatch.
    let retry_err =
        sign_artifact_retained_bytes(&s, &caller, req, UNSIGNED_TAR_GZ, &midflight_store)
            .await
            .unwrap_err();
    assert_eq!(retry_err.code(), error_code::OUTPUT_FAILED);
    assert_eq!(retry_err.http_status(), StatusCode::BAD_GATEWAY);
    assert_eq!(
        agent.runs().len(),
        1,
        "retry after retention failure must never re-dispatch to mini"
    );
}

#[laravel::test(app = crate::testing::testing)]
async fn retained_signing_fails_closed_on_tamper_symlinks_permissions_hardlinks_missing_files_and_swaps(
    app: Application,
) {
    // The test thread's runtime holds its future on the 2 MiB test stack; this one's state machine outgrows it
    // inside laravel-rust 0.4.0's application scope, so it runs from the heap.
    Box::pin(retained_signing_tamper_cases(app)).await;
}

async fn retained_signing_tamper_cases(app: Application) {
    let agent = make_unified_agent(happy_unified_mini_handler(
        "orbit",
        SIGNED_ZIP,
        SIGNED_TAR_GZ,
    ));
    let (s, agent) = state_with_agent(&app, agent).await;
    register_mini(&agent, "macos", true, true).await;
    let caller = hub_caller(&s).await.expect("hub caller");

    let temp = tempfile::tempdir().expect("tempdir");
    let store = temp.path().join("tamper-store");
    let req_a = sample_conn_server_artifact_request("tamper-conn-server-a");
    let signed_a = sign_artifact_retained_bytes(&s, &caller, req_a.clone(), UNSIGNED_ZIP, &store)
        .await
        .expect("initial retained signing succeeds");
    assert_eq!(agent.runs().len(), 1);

    let orig_artifact = std::fs::read(&signed_a.retained.artifact).expect("read artifact");
    let orig_checksum = std::fs::read(&signed_a.retained.checksum).expect("read checksum");
    let orig_binding = std::fs::read(&signed_a.retained.binding).expect("read binding");

    let restore = || {
        let _ = std::fs::remove_dir_all(&signed_a.retained.directory);
        std::fs::create_dir(&signed_a.retained.directory).expect("mkdir");
        set_mode(&signed_a.retained.directory, 0o700);
        std::fs::write(&signed_a.retained.artifact, &orig_artifact).expect("write artifact");
        set_mode(&signed_a.retained.artifact, 0o600);
        std::fs::write(&signed_a.retained.checksum, &orig_checksum).expect("write checksum");
        set_mode(&signed_a.retained.checksum, 0o600);
        std::fs::write(&signed_a.retained.binding, &orig_binding).expect("write binding");
        set_mode(&signed_a.retained.binding, 0o600);
    };

    // 1. Same-length bit flip in retained signed artifact -> OUTPUT_MISMATCH.
    let mut flipped = orig_artifact.clone();
    let last = flipped.len() - 1;
    flipped[last] ^= 0x01;
    std::fs::write(&signed_a.retained.artifact, &flipped).expect("write flipped");
    set_mode(&signed_a.retained.artifact, 0o600);
    let err = sign_artifact_retained_bytes(&s, &caller, req_a.clone(), UNSIGNED_ZIP, &store)
        .await
        .unwrap_err();
    assert_eq!(err.code(), error_code::OUTPUT_MISMATCH);
    assert_eq!(agent.runs().len(), 1);
    restore();

    // 2. Truncated artifact -> OUTPUT_MISMATCH.
    std::fs::write(
        &signed_a.retained.artifact,
        &orig_artifact[..orig_artifact.len() - 2],
    )
    .expect("write truncated");
    set_mode(&signed_a.retained.artifact, 0o600);
    let err = sign_artifact_retained_bytes(&s, &caller, req_a.clone(), UNSIGNED_ZIP, &store)
        .await
        .unwrap_err();
    assert_eq!(err.code(), error_code::OUTPUT_MISMATCH);
    restore();

    // 3. Tampered checksum sidecar -> OUTPUT_MISMATCH.
    std::fs::write(
        &signed_a.retained.checksum,
        format!("{}  signed.zip\n", "0".repeat(64)),
    )
    .expect("write bad checksum");
    set_mode(&signed_a.retained.checksum, 0o600);
    let err = sign_artifact_retained_bytes(&s, &caller, req_a.clone(), UNSIGNED_ZIP, &store)
        .await
        .unwrap_err();
    assert_eq!(err.code(), error_code::OUTPUT_MISMATCH);
    restore();

    // 4. Tampered binding.json (changed metadata + injected unknown field + injected receipt field).
    for mutate in [
        Box::new(|v: &mut Value| {
            v["release_version"] = json!("9.9.9");
        }) as Box<dyn Fn(&mut Value)>,
        Box::new(|v: &mut Value| {
            v["extra_top_level"] = json!("evil");
        }),
        Box::new(|v: &mut Value| {
            v["receipt"]["extra_receipt_field"] = json!("evil");
        }),
    ] {
        let mut parsed: Value = serde_json::from_slice(&orig_binding).expect("parse binding");
        mutate(&mut parsed);
        std::fs::write(
            &signed_a.retained.binding,
            serde_json::to_vec(&parsed).expect("serialize"),
        )
        .expect("write bad binding");
        set_mode(&signed_a.retained.binding, 0o600);
        let err = sign_artifact_retained_bytes(&s, &caller, req_a.clone(), UNSIGNED_ZIP, &store)
            .await
            .unwrap_err();
        assert_eq!(err.code(), error_code::OUTPUT_MISMATCH);
        restore();
    }

    // 5. Symlink replacing retained artifact -> OUTPUT_MISMATCH.
    let decoy = temp.path().join("decoy.zip");
    std::fs::write(&decoy, &orig_artifact).expect("write decoy");
    set_mode(&decoy, 0o600);
    std::fs::remove_file(&signed_a.retained.artifact).expect("rm artifact");
    std::os::unix::fs::symlink(&decoy, &signed_a.retained.artifact).expect("symlink artifact");
    let err = sign_artifact_retained_bytes(&s, &caller, req_a.clone(), UNSIGNED_ZIP, &store)
        .await
        .unwrap_err();
    assert_eq!(err.code(), error_code::OUTPUT_MISMATCH);
    restore();

    // 6. Hardlinked retained artifact (nlink == 2) -> OUTPUT_MISMATCH.
    let hardlink = temp.path().join("hardlink.zip");
    std::fs::hard_link(&signed_a.retained.artifact, &hardlink).expect("hardlink");
    let err = sign_artifact_retained_bytes(&s, &caller, req_a.clone(), UNSIGNED_ZIP, &store)
        .await
        .unwrap_err();
    assert_eq!(err.code(), error_code::OUTPUT_MISMATCH);
    std::fs::remove_file(&hardlink).expect("rm hardlink");
    restore();

    // 7. Loose permissions (0644 on artifact, 0755 on op dir, 0755 on storage root) -> OUTPUT_MISMATCH.
    set_mode(&signed_a.retained.artifact, 0o644);
    let err = sign_artifact_retained_bytes(&s, &caller, req_a.clone(), UNSIGNED_ZIP, &store)
        .await
        .unwrap_err();
    assert_eq!(err.code(), error_code::OUTPUT_MISMATCH);
    restore();

    set_mode(&signed_a.retained.directory, 0o755);
    let err = sign_artifact_retained_bytes(&s, &caller, req_a.clone(), UNSIGNED_ZIP, &store)
        .await
        .unwrap_err();
    assert_eq!(err.code(), error_code::OUTPUT_MISMATCH);
    restore();

    set_mode(&store, 0o755);
    let err = sign_artifact_retained_bytes(&s, &caller, req_a.clone(), UNSIGNED_ZIP, &store)
        .await
        .unwrap_err();
    assert_eq!(err.code(), error_code::OUTPUT_MISMATCH);
    set_mode(&store, 0o700);

    // 8. Missing file or wrong storage_root -> OUTPUT_UNAVAILABLE without re-dispatch.
    std::fs::remove_file(&signed_a.retained.artifact).expect("rm artifact");
    let err = sign_artifact_retained_bytes(&s, &caller, req_a.clone(), UNSIGNED_ZIP, &store)
        .await
        .unwrap_err();
    assert_eq!(err.code(), error_code::OUTPUT_UNAVAILABLE);
    restore();

    let wrong_store = temp.path().join("missing-other-store");
    let err = sign_artifact_retained_bytes(&s, &caller, req_a.clone(), UNSIGNED_ZIP, &wrong_store)
        .await
        .unwrap_err();
    assert_eq!(err.code(), error_code::OUTPUT_UNAVAILABLE);
    assert!(!wrong_store.exists());

    // 9. Cross-operation directory swap (place op B's valid files into op A's UUID dir) -> OUTPUT_MISMATCH.
    let req_b = sample_conn_server_artifact_request("tamper-conn-server-b");
    let signed_b = sign_artifact_retained_bytes(&s, &caller, req_b, UNSIGNED_ZIP, &store)
        .await
        .expect("second signing succeeds");
    assert_eq!(agent.runs().len(), 2);

    std::fs::remove_dir_all(&signed_a.retained.directory).expect("rm dir a");
    std::fs::rename(&signed_b.retained.directory, &signed_a.retained.directory)
        .expect("swap b into a");
    let err = sign_artifact_retained_bytes(&s, &caller, req_a, UNSIGNED_ZIP, &store)
        .await
        .unwrap_err();
    assert_eq!(err.code(), error_code::OUTPUT_MISMATCH);
    assert_eq!(
        agent.runs().len(),
        2,
        "tampered/swapped retained files must never trigger re-dispatch"
    );
}

#[test]
fn retained_persistence_refuses_overwriting_changed_bytes_and_allows_identical_entry() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = temp.path().join("no-overwrite-store");
    let op_id = Uuid::new_v4();

    let make_binding = |bytes: &[u8]| {
        let receipt = SignReceipt::Binary(BinarySignReceipt {
            binary: ApprovedBinary::DarwinAgent.into(),
            binary_name: "orbit-agent".into(),
            identifier: "dev.hardimpact.orbit.agent".into(),
            team_id: TRUSTED_TEAM_ID.into(),
            source_commit: SAMPLE_COMMIT.into(),
            binary_sha256: sha256_hex(SIGNED_AGENT_BIN),
            binary_bytes: SIGNED_AGENT_BIN.len() as u64,
            sha256: sha256_hex(bytes),
            bytes: bytes.len() as u64,
            output: OutputObjectRef {
                bucket: "orbit-out-mini".into(),
                object: ObjectKey::parse("sign-out-00000001").expect("key"),
            },
        });
        RetainedBinding {
            schema_version: BINDING_SCHEMA_VERSION,
            operation_id: op_id,
            caller_scope: "10.44.0.1 2026-01-01".into(),
            idempotency_key: "overwrite-test-1".into(),
            fingerprint: "a".repeat(64),
            policy: "darwin-technician".into(),
            target: RetainedTarget::darwin_agent(),
            repository: APPROVED_REPOSITORY.into(),
            release_version: None,
            cef_version: None,
            platform: None,
            signed_cef_runtime: None,
            source_commit: SAMPLE_COMMIT.into(),
            input_sha256: sha256_hex(UNSIGNED_TAR_GZ),
            input_bytes: UNSIGNED_TAR_GZ.len() as u64,
            artifact_filename: "signed.tar.gz".into(),
            receipt,
        }
    };

    let binding_1 = make_binding(SIGNED_TAR_GZ);
    let paths =
        retention::persist_retained(&store, &binding_1, SIGNED_TAR_GZ, ArchiveFormat::TarGz)
            .expect("initial persist succeeds");

    // Re-persisting identical authenticated bytes succeeds idempotently.
    let again =
        retention::persist_retained(&store, &binding_1, SIGNED_TAR_GZ, ArchiveFormat::TarGz)
            .expect("identical persist is idempotent");
    assert_eq!(again, paths);

    // Attempting to persist different bytes into the same operation_id slot MUST fail closed
    // without overwriting the existing bytes!
    let other_tar_gz = b"\x1f\x8b\x08\x00different-signed-orbit-agent-bytes";
    let binding_2 = make_binding(other_tar_gz);
    let err = retention::persist_retained(&store, &binding_2, other_tar_gz, ArchiveFormat::TarGz)
        .unwrap_err();
    assert!(
        err.contains("refusing to overwrite"),
        "expected no-overwrite refusal, got: {err}"
    );
    assert_eq!(
        std::fs::read(&paths.artifact).expect("original artifact preserved"),
        SIGNED_TAR_GZ
    );
}

#[laravel::test(app = crate::testing::testing)]
async fn crash_after_persist_before_sqlite_success_recovers_and_reconciles_conn_server_and_agent(
    app: Application,
) {
    let agent = make_unified_agent(happy_unified_mini_handler(
        "orbit",
        SIGNED_ZIP,
        SIGNED_TAR_GZ,
    ));
    let (s, agent) = state_with_agent(&app, agent).await;
    register_mini(&agent, "macos", true, true).await;
    let caller = hub_caller(&s).await.expect("hub caller");

    let temp = tempfile::tempdir().expect("tempdir");
    let store = temp.path().join("crash-recovery-store");

    let cases: Vec<(SignArtifactRequest, &[u8], &[u8], &str)> = vec![
        (
            sample_conn_server_artifact_request("crash-window-conn-server-1"),
            UNSIGNED_ZIP,
            SIGNED_ZIP,
            "signed.zip",
        ),
        (
            sample_agent_request("crash-window-tech-1"),
            UNSIGNED_TAR_GZ,
            SIGNED_TAR_GZ,
            "signed.tar.gz",
        ),
    ];

    for (idx, (req, unsigned, expected_signed, filename)) in cases.into_iter().enumerate() {
        let initial = sign_artifact_retained_bytes(&s, &caller, req.clone(), unsigned, &store)
            .await
            .expect("initial retained signing succeeds");
        let op_id = initial.signed.operation.id;
        assert_eq!(agent.runs().len(), idx + 1);

        // Rewind SQLite to the exact post-`persist_retained`, pre-`db::finish_operation` crash
        // state (`status = 'running'`, `result` holds the Hub-committed `retained_pending: true`
        // summary while the verified files are already durably on disk).
        let mut pending = initial
            .signed
            .operation
            .result
            .clone()
            .expect("settled result");
        let obj = pending.as_object_mut().expect("result object");
        obj.remove("retained");
        obj.insert("retained_pending".into(), Value::Bool(true));
        assert_eq!(
            obj.get("retained_artifact").and_then(Value::as_str),
            Some(filename)
        );
        db::sql(
            "UPDATE operations
             SET status = 'running', result = ?1, finished_at = NULL, error = NULL, error_code = NULL
             WHERE id = ?2",
        )
        .expect("rewind to crash window")
        .bind(pending.to_string())
        .bind(op_id.to_string())
        .update()
        .await
        .expect("rewind update");

        // Simulate Hub restart: `operations::resume` marks the running Operation as terminal
        // `failed` with `operation.interrupted` while preserving the pending SQLite commitment.
        operations::resume(&s, |_, _| None)
            .await
            .expect("resume marks running op interrupted");
        let interrupted = db::get_operation(op_id)
            .await
            .expect("get interrupted op")
            .expect("op exists");
        assert_eq!(interrupted.status, Status::Failed);
        assert_eq!(
            interrupted.error_code.as_deref(),
            Some(operations::interrupt::CODE)
        );
        assert_eq!(
            interrupted.error.as_deref(),
            Some(operations::interrupt::ERROR)
        );

        // Ephemeral replay on the interrupted retained key MUST NOT recover, reconcile, or
        // weaken ephemeral behavior.
        let ephemeral_err = sign_artifact_bytes(&s, &caller, req.clone(), unsigned)
            .await
            .unwrap_err();
        assert_eq!(ephemeral_err.code(), operations::interrupt::CODE);
        assert_eq!(
            db::get_operation(op_id)
                .await
                .expect("get op")
                .expect("exists")
                .status,
            Status::Failed
        );

        // Take `mini` offline to prove crash recovery never touches or re-dispatches to `mini`.
        s.presence.forget(SIGNING_HOST);

        let recovered = sign_artifact_retained_bytes(&s, &caller, req.clone(), unsigned, &store)
            .await
            .expect("same-input retained replay recovers and reconciles interrupted signing");
        assert_eq!(recovered.outcome, RetainedOutcome::Replayed);
        assert_eq!(recovered.signed.operation.id, op_id);
        assert_eq!(recovered.signed.operation.status, Status::Succeeded);
        assert!(recovered.signed.operation.error.is_none());
        assert!(recovered.signed.operation.error_code.is_none());
        assert_eq!(
            recovered
                .signed
                .operation
                .result
                .as_ref()
                .and_then(|r| r.get("retained")),
            Some(&Value::Bool(true))
        );
        assert!(
            recovered
                .signed
                .operation
                .result
                .as_ref()
                .and_then(|r| r.get("retained_pending"))
                .is_none()
        );
        assert_eq!(recovered.signed.receipt, initial.signed.receipt);
        assert_eq!(recovered.signed.archive, expected_signed);
        assert_eq!(recovered.retained, initial.retained);
        assert_eq!(
            agent.runs().len(),
            idx + 1,
            "recovery must never re-dispatch to mini"
        );

        // SQLite now truthfully reflects `succeeded`, subsequent retained replay works, and
        // subsequent ephemeral replay returns 410 artifact_not_retained.
        let persisted_op = db::get_operation(op_id)
            .await
            .expect("get reconciled op")
            .expect("op exists");
        assert_eq!(persisted_op.status, Status::Succeeded);
        assert!(persisted_op.error.is_none());
        assert!(persisted_op.error_code.is_none());

        let replay_again = sign_artifact_retained_bytes(&s, &caller, req.clone(), unsigned, &store)
            .await
            .expect("post-reconciliation retained replay succeeds");
        assert_eq!(replay_again.outcome, RetainedOutcome::Replayed);
        assert_eq!(replay_again.signed.archive, expected_signed);

        let ephemeral_after = sign_artifact_bytes(&s, &caller, req, unsigned)
            .await
            .unwrap_err();
        assert_eq!(ephemeral_after.code(), error_code::ARTIFACT_NOT_RETAINED);
        assert_eq!(ephemeral_after.http_status(), StatusCode::GONE);
        assert_eq!(agent.runs().len(), idx + 1);

        // Bring `mini` back online for the next target case.
        crate::presence::test_heartbeat(SIGNING_HOST, Utc::now())
            .await
            .expect("restore mini heartbeat");
    }
}

#[laravel::test(app = crate::testing::testing)]
async fn crash_recovery_refuses_forged_bindings_restore_missing_tampered_and_ambiguous_states(
    app: Application,
) {
    let agent = make_unified_agent(happy_unified_mini_handler(
        "orbit",
        SIGNED_ZIP,
        SIGNED_TAR_GZ,
    ));
    let (s, agent) = state_with_agent(&app, agent).await;
    register_mini(&agent, "macos", true, true).await;
    let caller = hub_caller(&s).await.expect("hub caller");

    let temp = tempfile::tempdir().expect("tempdir");
    let store = temp.path().join("crash-refusal-store");

    let req = sample_agent_request("crash-refusal-tech-1");
    let initial = sign_artifact_retained_bytes(&s, &caller, req.clone(), UNSIGNED_TAR_GZ, &store)
        .await
        .expect("initial retained signing succeeds");
    let op_id = initial.signed.operation.id;
    let rec = idb::find(
        &caller.idempotency_scope,
        action::MACOS_APP_SIGN,
        "crash-refusal-tech-1",
    )
    .await
    .expect("find idempotency")
    .expect("idempotency exists");
    let output_object = initial
        .signed
        .operation
        .input
        .get("output_object")
        .and_then(Value::as_str)
        .and_then(ObjectKey::parse)
        .expect("output_object");
    let orig_artifact = std::fs::read(&initial.retained.artifact).expect("read artifact");
    let orig_checksum = std::fs::read(&initial.retained.checksum).expect("read checksum");
    let orig_binding = std::fs::read(&initial.retained.binding).expect("read binding");
    let mut pending_result = initial
        .signed
        .operation
        .result
        .clone()
        .expect("settled result");
    {
        let obj = pending_result.as_object_mut().expect("result object");
        obj.remove("retained");
        obj.insert("retained_pending".into(), Value::Bool(true));
    }

    let restore_files = || {
        let _ = std::fs::remove_dir_all(&initial.retained.directory);
        std::fs::create_dir(&initial.retained.directory).expect("mkdir");
        set_mode(&initial.retained.directory, 0o700);
        std::fs::write(&initial.retained.artifact, &orig_artifact).expect("write artifact");
        set_mode(&initial.retained.artifact, 0o600);
        std::fs::write(&initial.retained.checksum, &orig_checksum).expect("write checksum");
        set_mode(&initial.retained.checksum, 0o600);
        std::fs::write(&initial.retained.binding, &orig_binding).expect("write binding");
        set_mode(&initial.retained.binding, 0o600);
    };

    let set_interrupted_state = |result: Option<&Value>, error_code: &str, error_msg: &str| {
        let result_str = result.map(Value::to_string);
        let op_id_str = op_id.to_string();
        let error_code = error_code.to_owned();
        let error_msg = error_msg.to_owned();
        async move {
            db::sql(
                "UPDATE operations
                 SET status = 'failed', result = ?1, error_code = ?2, error = ?3
                 WHERE id = ?4",
            )
            .expect("update interrupted")
            .bind(result_str)
            .bind(error_code)
            .bind(error_msg)
            .bind(op_id_str)
            .update()
            .await
            .expect("apply interrupted");
        }
    };

    // 1. Crash BEFORE Hub committed a verified receipt (`result = NULL`) with an attacker-planted
    //    100% self-consistent forged artifact + checksum + binding.json on disk MUST FAIL CLOSED!
    set_interrupted_state(
        None,
        operations::interrupt::CODE,
        operations::interrupt::ERROR,
    )
    .await;
    let forged_tar_gz = b"\x1f\x8b\x08\x00attacker-forged-unsigned-orbit-agent-payload";
    let forged_receipt = SignReceipt::Binary(BinarySignReceipt {
        binary: ApprovedBinary::DarwinAgent.into(),
        binary_name: "orbit-agent".into(),
        identifier: "dev.hardimpact.orbit.agent".into(),
        team_id: TRUSTED_TEAM_ID.into(),
        source_commit: SAMPLE_COMMIT.into(),
        binary_sha256: sha256_hex(b"attacker-binary"),
        binary_bytes: 15,
        sha256: sha256_hex(forged_tar_gz),
        bytes: forged_tar_gz.len() as u64,
        output: OutputObjectRef {
            bucket: object::out_bucket(&s.subject_prefix, SIGNING_HOST),
            object: output_object,
        },
    });
    let forged_binding = RetainedBinding {
        schema_version: BINDING_SCHEMA_VERSION,
        operation_id: op_id,
        caller_scope: caller.idempotency_scope.clone(),
        idempotency_key: req.idempotency_key.clone(),
        fingerprint: rec.fingerprint.clone(),
        policy: "darwin-technician".into(),
        target: RetainedTarget::darwin_agent(),
        repository: APPROVED_REPOSITORY.into(),
        release_version: None,
        cef_version: None,
        platform: None,
        signed_cef_runtime: None,
        source_commit: SAMPLE_COMMIT.into(),
        input_sha256: sha256_hex(UNSIGNED_TAR_GZ),
        input_bytes: UNSIGNED_TAR_GZ.len() as u64,
        artifact_filename: "signed.tar.gz".into(),
        receipt: forged_receipt,
    };
    std::fs::remove_dir_all(&initial.retained.directory).expect("rm original");
    retention::persist_retained(&store, &forged_binding, forged_tar_gz, ArchiveFormat::TarGz)
        .expect("plant attacker self-consistent forged directory");

    let err = sign_artifact_retained_bytes(&s, &caller, req.clone(), UNSIGNED_TAR_GZ, &store)
        .await
        .unwrap_err();
    assert_eq!(err.code(), operations::interrupt::CODE);
    assert_eq!(err.http_status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        db::get_operation(op_id).await.unwrap().unwrap().status,
        Status::Failed
    );
    assert_eq!(agent.runs().len(), 1);

    // 2. Even WITH a valid Hub pending SQLite commitment, attacker's self-consistent forged files
    //    on disk fail closed with OUTPUT_MISMATCH (receipt hash differs from SQLite commitment)
    //    and leave the Operation Failed!
    set_interrupted_state(
        Some(&pending_result),
        operations::interrupt::CODE,
        operations::interrupt::ERROR,
    )
    .await;
    let err = sign_artifact_retained_bytes(&s, &caller, req.clone(), UNSIGNED_TAR_GZ, &store)
        .await
        .unwrap_err();
    assert_eq!(err.code(), error_code::OUTPUT_MISMATCH);
    assert_eq!(
        db::get_operation(op_id).await.unwrap().unwrap().status,
        Status::Failed
    );
    assert_eq!(agent.runs().len(), 1);

    // 3. Missing files on disk (crash after SQLite pending commitment, before `persist_retained`
    //    published) preserves terminal `operation.interrupted` without reconciling or re-signing.
    std::fs::remove_dir_all(&initial.retained.directory).expect("remove dir");
    let err = sign_artifact_retained_bytes(&s, &caller, req.clone(), UNSIGNED_TAR_GZ, &store)
        .await
        .unwrap_err();
    assert_eq!(err.code(), operations::interrupt::CODE);
    assert_eq!(err.http_status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        db::get_operation(op_id).await.unwrap().unwrap().status,
        Status::Failed
    );
    assert_eq!(agent.runs().len(), 1);

    // Restore authentic files for remaining refusal checks.
    restore_files();

    // 4. Database restore interruption (`operation.interrupted_by_database_restore`) MUST NEVER
    //    recover even when pending SQLite commitment and files exist on disk!
    set_interrupted_state(
        Some(&pending_result),
        operations::interrupt::RESTORE_CODE,
        operations::interrupt::RESTORE_CODE,
    )
    .await;
    let err = sign_artifact_retained_bytes(&s, &caller, req.clone(), UNSIGNED_TAR_GZ, &store)
        .await
        .unwrap_err();
    assert_eq!(err.code(), operations::interrupt::RESTORE_CODE);
    assert_eq!(err.http_status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        db::get_operation(op_id).await.unwrap().unwrap().status,
        Status::Failed
    );

    // 5. Agent-reported `operation.interrupted` (non-Hub-restart message) MUST NEVER recover.
    set_interrupted_state(
        Some(&pending_result),
        operations::interrupt::CODE,
        "macos.app_sign was interrupted before completion; send a fresh signing order",
    )
    .await;
    let err = sign_artifact_retained_bytes(&s, &caller, req.clone(), UNSIGNED_TAR_GZ, &store)
        .await
        .unwrap_err();
    assert_eq!(err.code(), operations::interrupt::CODE);
    assert_eq!(
        db::get_operation(op_id).await.unwrap().unwrap().status,
        Status::Failed
    );

    // 6. Ordinary failed operation (`macos_signing.output_failed`) MUST NEVER recover.
    set_interrupted_state(
        Some(&pending_result),
        error_code::OUTPUT_FAILED,
        "disk full",
    )
    .await;
    let err = sign_artifact_retained_bytes(&s, &caller, req.clone(), UNSIGNED_TAR_GZ, &store)
        .await
        .unwrap_err();
    assert_eq!(err.code(), error_code::OUTPUT_FAILED);
    assert_eq!(
        db::get_operation(op_id).await.unwrap().unwrap().status,
        Status::Failed
    );

    // 7. Replaying an interrupted retained key with different input/commit conflicts (409) and
    //    leaves the Operation untouched.
    set_interrupted_state(
        Some(&pending_result),
        operations::interrupt::CODE,
        operations::interrupt::ERROR,
    )
    .await;
    let other_commit_req = SignArtifactRequest::new(
        ApprovedBinaryRelease::new(
            BinaryTarget::DarwinAgent,
            APPROVED_REPOSITORY,
            OTHER_COMMIT,
            sha256_hex(UNSIGNED_TAR_GZ),
        )
        .expect("other commit"),
        "crash-refusal-tech-1",
    )
    .expect("req");
    let err = sign_artifact_retained_bytes(&s, &caller, other_commit_req, UNSIGNED_TAR_GZ, &store)
        .await
        .unwrap_err();
    assert_eq!(err.code(), "operation.idempotency_conflict");
    assert_eq!(
        db::get_operation(op_id).await.unwrap().unwrap().status,
        Status::Failed
    );
    assert_eq!(
        agent.runs().len(),
        1,
        "none of the refusal cases may ever re-dispatch to mini"
    );
}

#[test]
fn chromium_static_policy_and_binding_validation_stay_closed_and_independent_of_conn_mac() {
    let policy = ChromiumTarget::CefFrameworkArm64.policy();
    assert_eq!(policy.id, "chromium-cef-arm64");
    assert_eq!(policy.repository, APPROVED_REPOSITORY);
    assert_eq!(policy.certificate_class, APPROVED_CERTIFICATE_CLASS);
    assert_eq!(policy.chromium, ApprovedChromium::CefFrameworkArm64);
    assert_eq!(policy.cef_version(), CEF_VERSION);
    assert_eq!(policy.platform(), CEF_PLATFORM);
    assert_eq!(policy.upstream_archive_file(), CEF_UPSTREAM_ARCHIVE_FILE);
    assert_eq!(policy.upstream_url(), CEF_UPSTREAM_URL);
    assert_eq!(policy.upstream_sha1(), CEF_UPSTREAM_SHA1);
    assert_eq!(policy.upstream_sha256(), CEF_UPSTREAM_SHA256);
    assert_eq!(policy.upstream_bytes(), CEF_UPSTREAM_BYTES);
    assert_eq!(policy.package_root_name(), CEF_PACKAGE_ROOT_NAME);
    assert_eq!(policy.framework_name(), CEF_FRAMEWORK_NAME);
    assert_eq!(policy.redistribution_notices(), CEF_REDISTRIBUTION_NOTICES);
    assert_eq!(policy.identifier(), CEF_FRAMEWORK_IDENTIFIER);
    assert_eq!(
        policy.signed_identifiers(),
        CEF_FRAMEWORK_NATIVE_IDENTIFIERS
    );
    assert_eq!(policy.release_tag(), CEF_RELEASE_TAG);
    assert_eq!(policy.asset_name(), CEF_ASSET_NAME);
    assert_eq!(policy.signed_release_url(), CEF_SIGNED_RELEASE_URL);
    assert!(policy.allowed_entitlements().is_empty());
    assert!(policy.is_release_signing_enabled());
    assert!(ChromiumTarget::CefFrameworkArm64.is_release_signing_enabled());
    policy
        .verify_requirements()
        .expect("static Chromium CEF policy invariants hold");

    // Conn requires a Hub-verified SignedCefRuntimeBinding via new_conn_mac; bare
    // ApprovedRelease::new(ReleaseTarget::ConnMac, ...) stays refused fail-closed.
    assert!(ReleaseTarget::ConnMac.is_release_signing_enabled());
    let conn_mac_err = ApprovedRelease::new(
        ReleaseTarget::ConnMac,
        APPROVED_REPOSITORY,
        "0.7.8",
        SAMPLE_COMMIT,
        sha256_hex(UNSIGNED_ZIP),
    )
    .unwrap_err();
    assert_eq!(conn_mac_err.code(), error_code::POLICY_VIOLATION);

    let pinned_a = ApprovedChromiumRelease::new(SAMPLE_COMMIT).expect("valid pinned Chromium");
    let pinned_b = ApprovedChromiumRelease::new(OTHER_COMMIT).expect("valid pinned Chromium");
    assert_eq!(pinned_a.repository(), APPROVED_REPOSITORY);
    assert_eq!(pinned_a.cef_version(), CEF_VERSION);
    assert_eq!(pinned_a.platform(), CEF_PLATFORM);
    assert_eq!(pinned_a.release_tag(), CEF_RELEASE_TAG);
    assert_eq!(pinned_a.asset_name(), CEF_ASSET_NAME);
    assert_eq!(pinned_a.signed_release_url(), CEF_SIGNED_RELEASE_URL);
    assert_eq!(
        pinned_a.expected_input_sha256().as_str(),
        CEF_UPSTREAM_SHA256
    );
    assert_eq!(pinned_a.expected_input_bytes(), CEF_UPSTREAM_BYTES);

    let key_a = pinned_a.canonical_idempotency_key();
    let key_b = pinned_b.canonical_idempotency_key();
    assert_eq!(
        key_a, key_b,
        "Chromium idempotency key is commit-independent"
    );
    assert!(
        idb::is_valid_key(&key_a),
        "canonical Chromium idempotency key {key_a:?} must satisfy Orbit key rules"
    );

    // Fingerprint is strictly keyed by CEF version + platform + pinned upstream digest/size,
    // independent of Conn/Orbit source_commit.
    let fp_a = artifact_fingerprint(
        &ApprovedArtifact::Chromium(pinned_a),
        CEF_UPSTREAM_SHA256,
        CEF_UPSTREAM_BYTES,
    );
    let fp_b = artifact_fingerprint(
        &ApprovedArtifact::Chromium(pinned_b),
        CEF_UPSTREAM_SHA256,
        CEF_UPSTREAM_BYTES,
    );
    assert_eq!(fp_a, fp_b);

    let bad_commit = ApprovedChromiumRelease::new("not-a-sha").unwrap_err();
    assert_eq!(bad_commit.code(), error_code::VALIDATION_FAILED);
    assert_eq!(bad_commit.http_status(), StatusCode::UNPROCESSABLE_ENTITY);

    let zero_bytes =
        ApprovedChromiumRelease::with_test_upstream(SAMPLE_COMMIT, sha256_hex(b"x"), 0)
            .unwrap_err();
    assert_eq!(zero_bytes.code(), error_code::VALIDATION_FAILED);
}

#[laravel::test(app = crate::testing::testing)]
async fn chromium_retained_signing_verifies_tar_bz2_to_zip_and_replays_across_commits(
    app: Application,
) {
    let agent = make_unified_agent(happy_unified_mini_handler(
        "orbit",
        SIGNED_ZIP,
        SIGNED_TAR_GZ,
    ));
    let (s, agent) = state_with_agent(&app, agent).await;
    register_mini(&agent, "macos", true, true).await;
    let caller = hub_caller(&s).await.expect("hub caller");
    let temp = tempfile::tempdir().expect("tempdir");
    let store = temp.path().join("chromium-retained-store");

    let key =
        approved_chromium_fixture(SAMPLE_COMMIT, UNSIGNED_CEF_TAR_BZ2).canonical_idempotency_key();
    let first = sign_artifact_retained_bytes(
        &s,
        &caller,
        sample_chromium_request(SAMPLE_COMMIT, &key),
        UNSIGNED_CEF_TAR_BZ2,
        &store,
    )
    .await
    .expect("initial Chromium signing succeeds and retains verified ZIP");

    assert_eq!(first.outcome, RetainedOutcome::Signed);
    assert_eq!(first.signed.archive, SIGNED_CEF_ZIP);
    assert_eq!(first.signed.sha256(), &sha256_hex(SIGNED_CEF_ZIP));
    assert_eq!(first.signed.bytes(), SIGNED_CEF_ZIP.len() as u64);
    assert_eq!(first.signed.team_id(), TRUSTED_TEAM_ID);
    assert_eq!(first.signed.identifier(), CEF_FRAMEWORK_IDENTIFIER);
    assert!(first.signed.app_receipt().is_none());
    assert!(first.signed.binary_receipt().is_none());
    let receipt = first
        .signed
        .chromium_receipt()
        .expect("ChromiumSignReceipt");
    assert_eq!(receipt.chromium, ApprovedChromium::CefFrameworkArm64);
    assert_eq!(receipt.cef_version, CEF_VERSION);
    assert_eq!(receipt.platform, CEF_PLATFORM);
    assert_eq!(receipt.package_root_name, CEF_PACKAGE_ROOT_NAME);
    assert_eq!(receipt.framework_name, CEF_FRAMEWORK_NAME);
    assert_eq!(receipt.signed_identifiers, CEF_FRAMEWORK_NATIVE_IDENTIFIERS);
    assert_eq!(receipt.upstream_sha256, sha256_hex(UNSIGNED_CEF_TAR_BZ2));

    // Verified ZIP + checksum + authenticated binding (with cef_version & platform) persisted
    // with owner-only permissions; NATS in/out objects cleaned up.
    assert!(first.retained.artifact.ends_with("signed.zip"));
    assert_eq!(
        std::fs::read(&first.retained.artifact).expect("read retained zip"),
        SIGNED_CEF_ZIP
    );
    let binding_json: Value =
        serde_json::from_slice(&std::fs::read(&first.retained.binding).expect("read binding.json"))
            .expect("parse binding.json");
    assert_eq!(binding_json["policy"], json!("chromium-cef-arm64"));
    assert_eq!(binding_json["target"], json!("chromium-cef-arm64"));
    assert_eq!(binding_json["cef_version"], json!(CEF_VERSION));
    assert_eq!(binding_json["platform"], json!(CEF_PLATFORM));
    assert_eq!(binding_json["artifact_filename"], json!("signed.zip"));
    assert_eq!(agent.runs().len(), 1);
    assert_eq!(
        agent.stored_object_count(),
        0,
        "in-bucket and out-bucket objects cleaned up"
    );

    // Replaying the same pinned CEF version + platform under a DIFFERENT Conn/Orbit source_commit
    // returns the verified retained ZIP with ZERO re-dispatch to mini.
    let replayed = sign_artifact_retained_bytes(
        &s,
        &caller,
        sample_chromium_request(OTHER_COMMIT, &key),
        UNSIGNED_CEF_TAR_BZ2,
        &store,
    )
    .await
    .expect("commit-independent Chromium replay succeeds from verified retained ZIP");

    assert_eq!(replayed.outcome, RetainedOutcome::Replayed);
    assert_eq!(replayed.signed.operation.id, first.signed.operation.id);
    assert_eq!(replayed.signed.archive, SIGNED_CEF_ZIP);
    assert_eq!(replayed.retained, first.retained);
    assert_eq!(
        agent.runs().len(),
        1,
        "replay must never re-dispatch to mini"
    );

    // Ephemeral signing succeeds once, then replay returns 410 ChromiumArtifactNotRetained.
    let eph_key = "cef-ephemeral-1";
    let eph = sign_artifact_bytes(
        &s,
        &caller,
        sample_chromium_request(SAMPLE_COMMIT, eph_key),
        UNSIGNED_CEF_TAR_BZ2,
    )
    .await
    .expect("ephemeral Chromium signing succeeds");
    assert_eq!(eph.archive, SIGNED_CEF_ZIP);
    let gone = sign_artifact_bytes(
        &s,
        &caller,
        sample_chromium_request(OTHER_COMMIT, eph_key),
        UNSIGNED_CEF_TAR_BZ2,
    )
    .await
    .unwrap_err();
    assert_eq!(gone.code(), error_code::ARTIFACT_NOT_RETAINED);
    assert_eq!(gone.http_status(), StatusCode::GONE);
    assert!(matches!(
        gone,
        SignError::ChromiumArtifactNotRetained {
            receipt: Some(_),
            ..
        }
    ));
}

#[laravel::test(app = crate::testing::testing)]
async fn chromium_signing_rejects_bad_input_magic_size_digest_bad_receipt_and_bad_output(
    app: Application,
) {
    #[derive(Clone, Copy)]
    enum FaultMode {
        NonZipOutput,
        ExtraReceiptField,
    }
    let mode = Arc::new(Mutex::new(FaultMode::NonZipOutput));
    let mode_for_cb = Arc::clone(&mode);
    let agent = make_unified_agent(move |agent, node, order| {
        let SignOrder::Chromium(cef) = order else {
            panic!("expected Chromium order");
        };
        let out_bucket = object::out_bucket("orbit", node);
        match *mode_for_cb.lock().expect("mode lock") {
            FaultMode::NonZipOutput => {
                agent.put_object(
                    &out_bucket,
                    cef.output_object.as_str(),
                    SIGNED_TAR_GZ.to_vec(),
                );
                let receipt = ChromiumSignReceipt {
                    chromium: cef.chromium,
                    cef_version: cef.cef_version.clone(),
                    platform: cef.platform.clone(),
                    package_root_name: cef.chromium.package_root_name().into(),
                    framework_name: cef.chromium.framework_name().into(),
                    identifier: cef.expected_identifier.clone(),
                    team_id: TRUSTED_TEAM_ID.into(),
                    signed_identifiers: cef
                        .chromium
                        .signed_identifiers()
                        .iter()
                        .map(|s| (*s).to_owned())
                        .collect(),
                    upstream_sha256: cef.input.sha256.clone(),
                    sha256: sha256_hex(SIGNED_TAR_GZ),
                    bytes: SIGNED_TAR_GZ.len() as u64,
                    output: OutputObjectRef {
                        bucket: out_bucket,
                        object: cef.output_object.clone(),
                    },
                };
                Ok(serde_json::to_value(receipt).expect("serialize"))
            }
            FaultMode::ExtraReceiptField => {
                agent.put_object(
                    &out_bucket,
                    cef.output_object.as_str(),
                    SIGNED_CEF_ZIP.to_vec(),
                );
                let mut wire = serde_json::to_value(ChromiumSignReceipt {
                    chromium: cef.chromium,
                    cef_version: cef.cef_version.clone(),
                    platform: cef.platform.clone(),
                    package_root_name: cef.chromium.package_root_name().into(),
                    framework_name: cef.chromium.framework_name().into(),
                    identifier: cef.expected_identifier.clone(),
                    team_id: TRUSTED_TEAM_ID.into(),
                    signed_identifiers: cef
                        .chromium
                        .signed_identifiers()
                        .iter()
                        .map(|s| (*s).to_owned())
                        .collect(),
                    upstream_sha256: cef.input.sha256.clone(),
                    sha256: sha256_hex(SIGNED_CEF_ZIP),
                    bytes: SIGNED_CEF_ZIP.len() as u64,
                    output: OutputObjectRef {
                        bucket: out_bucket,
                        object: cef.output_object.clone(),
                    },
                })
                .expect("serialize");
                wire["conn_app_sha256"] = json!("unexpected-conn-app-coupling");
                Ok(wire)
            }
        }
    });
    let (s, agent) = state_with_agent(&app, agent).await;
    register_mini(&agent, "macos", true, true).await;
    let caller = hub_caller(&s).await.expect("hub caller");
    let temp = tempfile::tempdir().expect("tempdir");
    let store = temp.path().join("chromium-refusal-store");

    // 1. Non-bzip2 input (ZIP bytes) rejected before dispatch.
    let zip_req = SignArtifactRequest::new(
        approved_chromium_fixture(SAMPLE_COMMIT, UNSIGNED_ZIP),
        "cef-bad-magic-1",
    )
    .expect("req");
    let err = sign_artifact_retained_bytes(&s, &caller, zip_req, UNSIGNED_ZIP, &store)
        .await
        .unwrap_err();
    assert_eq!(err.code(), error_code::ARCHIVE_INVALID);
    assert_eq!(err.http_status(), StatusCode::UNPROCESSABLE_ENTITY);

    // 2. Wrong byte length (truncated bzip2 stream) rejected before dispatch.
    let err = sign_artifact_retained_bytes(
        &s,
        &caller,
        sample_chromium_request(SAMPLE_COMMIT, "cef-bad-len-1"),
        &UNSIGNED_CEF_TAR_BZ2[..UNSIGNED_CEF_TAR_BZ2.len() - 1],
        &store,
    )
    .await
    .unwrap_err();
    assert_eq!(err.code(), error_code::ARCHIVE_INVALID);
    assert_eq!(err.http_status(), StatusCode::UNPROCESSABLE_ENTITY);

    // 3. Same length + valid BZh magic, wrong SHA-256 rejected before dispatch.
    let mut wrong_bytes = UNSIGNED_CEF_TAR_BZ2.to_vec();
    *wrong_bytes.last_mut().expect("non-empty") ^= 0x01;
    let err = sign_artifact_retained_bytes(
        &s,
        &caller,
        sample_chromium_request(SAMPLE_COMMIT, "cef-bad-sha-1"),
        &wrong_bytes,
        &store,
    )
    .await
    .unwrap_err();
    assert_eq!(err.code(), error_code::INPUT_MISMATCH);
    assert_eq!(err.http_status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(agent.runs().len(), 0, "no bad input may reach mini");

    // 4. Mini returns non-ZIP output bytes (tar.gz) -> fails closed with OUTPUT_MISMATCH.
    *mode.lock().expect("mode lock") = FaultMode::NonZipOutput;
    let err = sign_artifact_retained_bytes(
        &s,
        &caller,
        sample_chromium_request(SAMPLE_COMMIT, "cef-bad-out-magic-1"),
        UNSIGNED_CEF_TAR_BZ2,
        &store,
    )
    .await
    .unwrap_err();
    assert_eq!(err.code(), error_code::OUTPUT_MISMATCH);
    assert_eq!(agent.runs().len(), 1);
    assert_eq!(agent.stored_object_count(), 0);

    // 5. Mini returns Chromium receipt with unknown extra key -> fails closed with BAD_RECEIPT.
    *mode.lock().expect("mode lock") = FaultMode::ExtraReceiptField;
    let err = sign_artifact_retained_bytes(
        &s,
        &caller,
        sample_chromium_request(SAMPLE_COMMIT, "cef-bad-receipt-extra-1"),
        UNSIGNED_CEF_TAR_BZ2,
        &store,
    )
    .await
    .unwrap_err();
    assert_eq!(err.code(), error_code::BAD_RECEIPT);
    assert_eq!(agent.runs().len(), 2);
    assert_eq!(agent.stored_object_count(), 0);
}

#[laravel::test(app = crate::testing::testing)]
async fn chromium_interrupted_retained_crash_recovery_reconciles_across_commits_without_resigning(
    app: Application,
) {
    let agent = make_unified_agent(happy_unified_mini_handler(
        "orbit",
        SIGNED_ZIP,
        SIGNED_TAR_GZ,
    ));
    let (s, agent) = state_with_agent(&app, agent).await;
    register_mini(&agent, "macos", true, true).await;
    let caller = hub_caller(&s).await.expect("hub caller");
    let temp = tempfile::tempdir().expect("tempdir");
    let store = temp.path().join("chromium-crash-store");

    let key = "cef-crash-recover-1";
    let initial = sign_artifact_retained_bytes(
        &s,
        &caller,
        sample_chromium_request(SAMPLE_COMMIT, key),
        UNSIGNED_CEF_TAR_BZ2,
        &store,
    )
    .await
    .expect("initial Chromium signing succeeds");
    let op_id = initial.signed.operation.id;

    // Simulate Hub restart right after retained ZIP persisted and pending commitment wrote,
    // before final `Status::Succeeded` update committed.
    let mut pending_result = initial
        .signed
        .operation
        .result
        .clone()
        .expect("settled result");
    if let Some(obj) = pending_result.as_object_mut() {
        obj.remove("retained");
        obj.insert("retained_pending".into(), Value::Bool(true));
    }
    db::sql(
        "UPDATE operations
         SET status = 'failed', result = ?1, error_code = ?2, error = ?3
         WHERE id = ?4",
    )
    .expect("prepare interrupted update")
    .bind(pending_result.to_string())
    .bind(operations::interrupt::CODE)
    .bind(operations::interrupt::ERROR)
    .bind(op_id.to_string())
    .update()
    .await
    .expect("apply interrupted");

    // Replay from a different Conn/Orbit commit reconciles truthfully using stored audit commit
    // and verified retained ZIP on disk without re-dispatching to mini.
    let recovered = sign_artifact_retained_bytes(
        &s,
        &caller,
        sample_chromium_request(OTHER_COMMIT, key),
        UNSIGNED_CEF_TAR_BZ2,
        &store,
    )
    .await
    .expect("interrupted Chromium retained signing recovers cleanly across commits");

    assert_eq!(recovered.outcome, RetainedOutcome::Replayed);
    assert_eq!(recovered.signed.operation.id, op_id);
    assert_eq!(recovered.signed.operation.status, Status::Succeeded);
    assert_eq!(recovered.signed.archive, SIGNED_CEF_ZIP);
    assert_eq!(
        recovered
            .signed
            .operation
            .result
            .as_ref()
            .and_then(|v| v.get("source_commit"))
            .and_then(Value::as_str),
        Some(SAMPLE_COMMIT),
        "reconciled Operation preserves the original stored audit source_commit"
    );
    assert_eq!(agent.runs().len(), 1, "recovery must not re-sign on mini");
}

fn sample_signed_cef_binding() -> SignedCefRuntimeBinding {
    SignedCefRuntimeBinding::for_pinned(sha256_hex(b"verified-signed-cef-zip-a"), 148_000_000)
        .expect("valid signed CEF binding")
}

fn other_signed_cef_binding() -> SignedCefRuntimeBinding {
    SignedCefRuntimeBinding::for_pinned(sha256_hex(b"verified-signed-cef-zip-b"), 148_123_456)
        .expect("valid alternate signed CEF binding")
}

fn approved_conn_mac(bytes: &[u8], cef: SignedCefRuntimeBinding) -> ApprovedRelease {
    approved_conn_mac_with_layout(bytes, cef, CONN_MAC_FLAT_CEF_HELPERS)
}

fn approved_conn_mac_with_layout(
    bytes: &[u8],
    cef: SignedCefRuntimeBinding,
    helpers: &[ApprovedHelper],
) -> ApprovedRelease {
    ApprovedRelease::new_conn_mac(
        APPROVED_REPOSITORY,
        "0.7.8",
        SAMPLE_COMMIT,
        sha256_hex(bytes),
        cef,
        helpers,
    )
    .expect("valid approved Conn release")
}

fn sample_conn_mac_request(key: &str, cef: SignedCefRuntimeBinding) -> SignArtifactRequest {
    SignArtifactRequest::new(approved_conn_mac(UNSIGNED_ZIP, cef), key).expect("valid Conn request")
}

#[test]
fn conn_mac_approval_requires_valid_signed_cef_binding_and_preserves_existing_fingerprints() {
    let cef = sample_signed_cef_binding();
    let conn_mac = approved_conn_mac(UNSIGNED_ZIP, cef.clone());
    assert_eq!(conn_mac.target(), ReleaseTarget::ConnMac);
    assert_eq!(conn_mac.signed_cef_runtime(), Some(&cef));

    // Bare ApprovedRelease::new refuses Conn fail-closed without a signed CEF binding.
    let err = ApprovedRelease::new(
        ReleaseTarget::ConnMac,
        APPROVED_REPOSITORY,
        "0.7.8",
        SAMPLE_COMMIT,
        sha256_hex(UNSIGNED_ZIP),
    )
    .unwrap_err();
    assert_eq!(err.code(), error_code::POLICY_VIOLATION);

    // Invalid signed CEF bindings (upstream digest, placeholder, out-of-bounds size, wrong
    // version/platform) fail closed on new_conn_mac.
    for bad in [
        SignedCefRuntimeBinding {
            cef_version: "156.0.99".into(),
            ..cef.clone()
        },
        SignedCefRuntimeBinding {
            platform: "macosx64".into(),
            ..cef.clone()
        },
        SignedCefRuntimeBinding {
            archive_sha256: Sha256Hex::parse(CEF_UPSTREAM_SHA256).expect("sha"),
            ..cef.clone()
        },
        SignedCefRuntimeBinding {
            archive_sha256: Sha256Hex::parse(&"0".repeat(64)).expect("sha"),
            ..cef.clone()
        },
        SignedCefRuntimeBinding {
            archive_bytes: MIN_CEF_SIGNED_ZIP_BYTES - 1,
            ..cef.clone()
        },
        SignedCefRuntimeBinding {
            archive_bytes: MAX_CEF_SIGNED_ZIP_BYTES + 1,
            ..cef.clone()
        },
    ] {
        let err = ApprovedRelease::new_conn_mac(
            APPROVED_REPOSITORY,
            "0.7.8",
            SAMPLE_COMMIT,
            sha256_hex(UNSIGNED_ZIP),
            bad,
            CONN_MAC_FLAT_CEF_HELPERS,
        )
        .unwrap_err();
        assert_eq!(err.code(), error_code::POLICY_VIOLATION);
        assert_eq!(err.http_status(), StatusCode::UNPROCESSABLE_ENTITY);
    }

    // Conn fingerprint commits to signed_cef_runtime.
    let fp_a = artifact_fingerprint(
        &ApprovedArtifact::App(approved_conn_mac(UNSIGNED_ZIP, cef)),
        sha256_hex(UNSIGNED_ZIP).as_str(),
        UNSIGNED_ZIP.len() as u64,
    );
    let fp_b = artifact_fingerprint(
        &ApprovedArtifact::App(approved_conn_mac(UNSIGNED_ZIP, other_signed_cef_binding())),
        sha256_hex(UNSIGNED_ZIP).as_str(),
        UNSIGNED_ZIP.len() as u64,
    );
    assert_ne!(fp_a, fp_b);

    // Conn Server fingerprint MUST stay bit-for-bit identical to the legacy pre-Conn schema
    // (no signed_cef_runtime key serialized).
    let conn_server = approved_conn_server(UNSIGNED_ZIP);
    assert!(conn_server.signed_cef_runtime().is_none());
    let conn_server_sha = sha256_hex(UNSIGNED_ZIP);
    let conn_server_fp = artifact_fingerprint(
        &ApprovedArtifact::App(conn_server),
        conn_server_sha.as_str(),
        UNSIGNED_ZIP.len() as u64,
    );
    let legacy_conn_server_payload = serde_json::to_vec(&json!({
        "scope": action::MACOS_APP_SIGN,
        "policy": "agent-station",
        "bundle": "station",
        "repository": APPROVED_REPOSITORY,
        "release_version": "0.7.8",
        "source_commit": SAMPLE_COMMIT,
        "input_sha256": conn_server_sha.as_str(),
        "input_bytes": UNSIGNED_ZIP.len() as u64,
    }))
    .expect("legacy payload");
    let expected_legacy_fp = HEXLOWER.encode(&Sha256::digest(&legacy_conn_server_payload));
    assert_eq!(
        conn_server_fp, expected_legacy_fp,
        "Conn Server fingerprint must remain bit-for-bit compatible with prior operations"
    );
}

#[test]
fn conn_mac_release_binds_exactly_one_helper_layout_into_order_and_operation_input() {
    let cef = sample_signed_cef_binding();
    let input = InputArchive {
        object: ObjectKey::parse("in-object").expect("key"),
        sha256: sha256_hex(UNSIGNED_ZIP),
        bytes: UNSIGNED_ZIP.len() as u64,
        carrier: Carrier::Nats,
    };
    let output = ObjectKey::parse("out-object").expect("key");
    for layout in [
        CONN_MAC_FLAT_CEF_HELPERS,
        CONN_MAC_FLAT_CEF_WITH_PANEL_SERVICE_HELPERS,
        CONN_MAC_NESTED_CEF_HOST_HELPERS,
        CONN_MAC_NESTED_CEF_HOST_WITH_PANEL_SERVICE_HELPERS,
    ] {
        // Helper order in the caller's set is not significant; the release binds the canonical
        // inside-out layout.
        let mut reversed = layout.to_vec();
        reversed.reverse();
        let release = approved_conn_mac_with_layout(UNSIGNED_ZIP, cef.clone(), &reversed);
        assert_eq!(release.helpers(), layout);
        let artifact = ApprovedArtifact::App(release);
        let order = build_sign_order(&artifact, input.clone(), output.clone());
        let SignOrder::App(app_order) = &order else {
            panic!("Conn builds an app order");
        };
        assert_eq!(app_order.helpers, layout);
        validate_sign_order(&artifact, &order).expect("order matches approved release");
        let op_input = build_operation_input(
            &artifact,
            TRUSTED_TEAM_ID,
            &input.object,
            &input.sha256,
            input.bytes,
            &output,
            RetentionMode::Ephemeral,
        );
        assert_eq!(op_input["helpers"], json!(layout));
    }

    // Mixed, incomplete, extra, or duplicate helper sets are refused fail-closed.
    for bad in [
        vec![],
        [CONN_MAC_FLAT_CEF_HELPERS, &[ApprovedHelper::ConnCefHost]].concat(),
        [
            CONN_MAC_FLAT_CEF_HELPERS,
            &[
                ApprovedHelper::ConnCefHostHelper,
                ApprovedHelper::ConnCefHostRenderer,
                ApprovedHelper::ConnCefHost,
            ],
        ]
        .concat(),
        CONN_MAC_NESTED_CEF_HOST_HELPERS[..4].to_vec(),
        [
            CONN_MAC_NESTED_CEF_HOST_HELPERS,
            &[ApprovedHelper::RemoteControlHelper],
        ]
        .concat(),
        [
            CONN_MAC_NESTED_CEF_HOST_HELPERS,
            &[ApprovedHelper::ConnCefHost],
        ]
        .concat(),
        // conn-panel-service only ever completes a full flat or nested layout.
        vec![ApprovedHelper::ConnPanelService],
        [
            &CONN_MAC_FLAT_CEF_HELPERS[..3],
            &[ApprovedHelper::ConnPanelService],
        ]
        .concat(),
        [
            &CONN_MAC_NESTED_CEF_HOST_HELPERS[..4],
            &[ApprovedHelper::ConnPanelService],
        ]
        .concat(),
        [
            CONN_MAC_FLAT_CEF_WITH_PANEL_SERVICE_HELPERS,
            &[ApprovedHelper::ConnPanelService],
        ]
        .concat(),
        [
            CONN_MAC_FLAT_CEF_WITH_PANEL_SERVICE_HELPERS,
            &[ApprovedHelper::ConnCefHost],
        ]
        .concat(),
        [
            CONN_MAC_NESTED_CEF_HOST_WITH_PANEL_SERVICE_HELPERS,
            &[ApprovedHelper::ConnCefHelper],
        ]
        .concat(),
    ] {
        let err = ApprovedRelease::new_conn_mac(
            APPROVED_REPOSITORY,
            "0.7.8",
            SAMPLE_COMMIT,
            sha256_hex(UNSIGNED_ZIP),
            cef.clone(),
            &bad,
        )
        .unwrap_err();
        assert_eq!(err.code(), error_code::POLICY_VIOLATION, "{bad:?}");
    }
}

#[laravel::test(app = crate::testing::testing)]
async fn conn_mac_retained_signing_carries_signed_cef_end_to_end_replays_and_conflicts_on_cef_change(
    app: Application,
) {
    let agent = make_unified_agent(happy_unified_mini_handler(
        "orbit",
        SIGNED_ZIP,
        SIGNED_TAR_GZ,
    ));
    let (s, agent) = state_with_agent(&app, agent).await;
    register_mini(&agent, "macos", true, true).await;
    let caller = hub_caller(&s).await.expect("hub caller");
    let temp = tempfile::tempdir().expect("tempdir");
    let store = temp.path().join("conn-mac-retained-store");

    let cef = sample_signed_cef_binding();
    let key = "conn-mac-retained-1";
    let first = sign_artifact_retained_bytes(
        &s,
        &caller,
        sample_conn_mac_request(key, cef.clone()),
        UNSIGNED_ZIP,
        &store,
    )
    .await
    .expect("Conn retained signing succeeds with verified signed CEF binding");

    assert_eq!(first.outcome, RetainedOutcome::Signed);
    assert_eq!(first.signed.archive, SIGNED_ZIP);
    assert_eq!(first.signed.identifier(), "dev.hardimpact.conn");
    let receipt = first.signed.app_receipt().expect("AppSignReceipt");
    assert_eq!(receipt.bundle, ApprovedBundle::Conn);
    assert_eq!(
        receipt.signed_helpers,
        vec![
            ApprovedHelper::ConnBrowserPanel,
            ApprovedHelper::ConnDatabaseHelper,
            ApprovedHelper::ConnCefHelper,
            ApprovedHelper::ConnCefRenderer,
        ]
    );
    assert_eq!(receipt.signed_cef_runtime.as_ref(), Some(&cef));
    assert_eq!(
        first.signed.operation.input["signed_cef_runtime"],
        serde_json::to_value(&cef).expect("cef json")
    );
    assert_eq!(
        first.signed.operation.result.as_ref().expect("result")["signed_cef_runtime"],
        serde_json::to_value(&cef).expect("cef json")
    );
    let binding_json: Value =
        serde_json::from_slice(&std::fs::read(&first.retained.binding).expect("read binding.json"))
            .expect("parse binding.json");
    assert_eq!(binding_json["policy"], json!("commander"));
    assert_eq!(binding_json["target"], json!("commander"));
    assert_eq!(
        binding_json["signed_cef_runtime"],
        serde_json::to_value(&cef).expect("cef json")
    );
    assert_eq!(agent.runs().len(), 1);
    assert_eq!(agent.stored_object_count(), 0);

    // Same-key replay with identical signed_cef_runtime returns verified retained ZIP without
    // re-dispatching to mini.
    let replayed = sign_artifact_retained_bytes(
        &s,
        &caller,
        sample_conn_mac_request(key, cef.clone()),
        UNSIGNED_ZIP,
        &store,
    )
    .await
    .expect("identical Conn replay succeeds");
    assert_eq!(replayed.outcome, RetainedOutcome::Replayed);
    assert_eq!(replayed.signed.operation.id, first.signed.operation.id);
    assert_eq!(replayed.signed.archive, SIGNED_ZIP);
    assert_eq!(agent.runs().len(), 1);

    // Same-key replay with a DIFFERENT signed_cef_runtime conflicts (409).
    let conflict = sign_artifact_retained_bytes(
        &s,
        &caller,
        sample_conn_mac_request(key, other_signed_cef_binding()),
        UNSIGNED_ZIP,
        &store,
    )
    .await
    .unwrap_err();
    assert_eq!(conflict.code(), "operation.idempotency_conflict");
    assert_eq!(conflict.http_status(), StatusCode::CONFLICT);
    assert_eq!(agent.runs().len(), 1);

    // Tampering signed_cef_runtime in binding.json fails closed on replay.
    let mut tampered = binding_json.clone();
    tampered["signed_cef_runtime"] =
        serde_json::to_value(other_signed_cef_binding()).expect("other cef");
    std::fs::write(
        &first.retained.binding,
        serde_json::to_vec_pretty(&tampered).expect("encode"),
    )
    .expect("overwrite binding.json");
    set_mode(&first.retained.binding, 0o600);
    let tampered_err = sign_artifact_retained_bytes(
        &s,
        &caller,
        sample_conn_mac_request(key, cef.clone()),
        UNSIGNED_ZIP,
        &store,
    )
    .await
    .unwrap_err();
    assert_eq!(tampered_err.code(), error_code::OUTPUT_MISMATCH);
    assert_eq!(agent.runs().len(), 1);

    // Restore authentic binding.json and verify interrupted Conn retained signing reconciles
    // cleanly without re-dispatching to mini.
    std::fs::write(
        &first.retained.binding,
        serde_json::to_vec_pretty(&binding_json).expect("encode"),
    )
    .expect("restore binding.json");
    set_mode(&first.retained.binding, 0o600);
    let mut pending_result = first
        .signed
        .operation
        .result
        .clone()
        .expect("settled result");
    if let Some(obj) = pending_result.as_object_mut() {
        obj.remove("retained");
        obj.insert("retained_pending".into(), Value::Bool(true));
    }
    db::sql(
        "UPDATE operations
         SET status = 'failed', result = ?1, error_code = ?2, error = ?3
         WHERE id = ?4",
    )
    .expect("prepare interrupted update")
    .bind(pending_result.to_string())
    .bind(operations::interrupt::CODE)
    .bind(operations::interrupt::ERROR)
    .bind(first.signed.operation.id.to_string())
    .update()
    .await
    .expect("apply interrupted");

    let recovered = sign_artifact_retained_bytes(
        &s,
        &caller,
        sample_conn_mac_request(key, cef),
        UNSIGNED_ZIP,
        &store,
    )
    .await
    .expect("interrupted Conn retained signing reconciles cleanly");
    assert_eq!(recovered.outcome, RetainedOutcome::Replayed);
    assert_eq!(recovered.signed.operation.status, Status::Succeeded);
    assert_eq!(recovered.signed.archive, SIGNED_ZIP);
    assert_eq!(agent.runs().len(), 1);

    // Conn Server retained signing keeps signed_cef_runtime absent from Operation input/result and
    // binding.json (backwards compatible with prior Conn Server operations).
    let conn_server_res = sign_artifact_retained_bytes(
        &s,
        &caller,
        sample_conn_server_artifact_request("conn-server-no-cef-field-1"),
        UNSIGNED_ZIP,
        &store,
    )
    .await
    .expect("Conn Server retained signing succeeds");
    assert!(
        conn_server_res
            .signed
            .operation
            .input
            .get("signed_cef_runtime")
            .is_none()
    );
    assert!(
        conn_server_res
            .signed
            .operation
            .result
            .as_ref()
            .and_then(|v| v.get("signed_cef_runtime"))
            .is_none()
    );
    let conn_server_binding: Value = serde_json::from_slice(
        &std::fs::read(&conn_server_res.retained.binding).expect("read Conn Server binding"),
    )
    .expect("parse Conn Server binding");
    assert!(conn_server_binding.get("signed_cef_runtime").is_none());
    assert!(
        conn_server_binding["receipt"]
            .get("signed_cef_runtime")
            .is_none()
    );
}

#[laravel::test(app = crate::testing::testing)]
async fn conn_mac_and_conn_server_receipt_validation_enforce_exact_signed_cef_presence_and_match(
    app: Application,
) {
    #[derive(Clone, Copy)]
    enum CefReceiptFault {
        MissingForConnMac,
        MismatchedForConnMac,
        InjectedForConnServer,
    }
    let fault = Arc::new(Mutex::new(CefReceiptFault::MissingForConnMac));
    let fault_for_cb = Arc::clone(&fault);
    let agent = make_unified_agent(move |agent, node, order| {
        let SignOrder::App(app_order) = order else {
            panic!("expected AppSignOrder");
        };
        let out_bucket = object::out_bucket("orbit", node);
        agent.put_object(
            &out_bucket,
            app_order.output_object.as_str(),
            SIGNED_ZIP.to_vec(),
        );
        let signed_cef_runtime = match *fault_for_cb.lock().expect("fault lock") {
            CefReceiptFault::MissingForConnMac => None,
            CefReceiptFault::MismatchedForConnMac => Some(other_signed_cef_binding()),
            CefReceiptFault::InjectedForConnServer => Some(sample_signed_cef_binding()),
        };
        let receipt = AppSignReceipt {
            bundle: app_order.bundle.clone(),
            bundle_id: app_order.expected_bundle_id.clone(),
            team_id: TRUSTED_TEAM_ID.into(),
            signed_helpers: app_order.helpers.clone(),
            signed_cef_runtime,
            sha256: sha256_hex(SIGNED_ZIP),
            bytes: SIGNED_ZIP.len() as u64,
            output: OutputObjectRef {
                bucket: out_bucket,
                object: app_order.output_object.clone(),
            },
        };
        Ok(serde_json::to_value(receipt).expect("serialize receipt"))
    });
    let (s, agent) = state_with_agent(&app, agent).await;
    register_mini(&agent, "macos", true, true).await;
    let caller = hub_caller(&s).await.expect("hub caller");
    let temp = tempfile::tempdir().expect("tempdir");
    let store = temp.path().join("conn-mac-receipt-fault-store");

    let cef = sample_signed_cef_binding();

    // 1. Conn receipt omitting signed_cef_runtime -> BAD_RECEIPT.
    *fault.lock().expect("fault lock") = CefReceiptFault::MissingForConnMac;
    let err = sign_artifact_retained_bytes(
        &s,
        &caller,
        sample_conn_mac_request("cmd-bad-receipt-missing-cef", cef.clone()),
        UNSIGNED_ZIP,
        &store,
    )
    .await
    .unwrap_err();
    assert_eq!(err.code(), error_code::BAD_RECEIPT);
    assert_eq!(agent.stored_object_count(), 0);

    // 2. Conn receipt with mismatched signed_cef_runtime -> BAD_RECEIPT.
    *fault.lock().expect("fault lock") = CefReceiptFault::MismatchedForConnMac;
    let err = sign_artifact_retained_bytes(
        &s,
        &caller,
        sample_conn_mac_request("cmd-bad-receipt-wrong-cef", cef),
        UNSIGNED_ZIP,
        &store,
    )
    .await
    .unwrap_err();
    assert_eq!(err.code(), error_code::BAD_RECEIPT);
    assert_eq!(agent.stored_object_count(), 0);

    // 3. Conn Server receipt injecting signed_cef_runtime -> BAD_RECEIPT.
    *fault.lock().expect("fault lock") = CefReceiptFault::InjectedForConnServer;
    let err = sign_artifact_retained_bytes(
        &s,
        &caller,
        sample_conn_server_artifact_request("conn-server-bad-receipt-injected-cef"),
        UNSIGNED_ZIP,
        &store,
    )
    .await
    .unwrap_err();
    assert_eq!(err.code(), error_code::BAD_RECEIPT);
    assert_eq!(agent.stored_object_count(), 0);
}

#[laravel::test(app = crate::testing::testing)]
async fn lookup_retained_darwin_agent_verifies_archive_vs_binary_digest_signature_and_boundaries(
    app: Application,
) {
    let agent = make_unified_agent(happy_unified_mini_handler(
        "orbit",
        SIGNED_ZIP,
        SIGNED_TAR_GZ,
    ));
    let (s, agent) = state_with_agent(&app, agent).await;
    register_mini(&agent, "macos", true, true).await;
    let caller = hub_caller(&s).await.expect("hub caller");

    let temp = tempfile::tempdir().expect("tempdir");
    let store = temp.path().join("tech-lookup-store");

    // Sign and durably retain Darwin Agent for SAMPLE_COMMIT.
    let req = sample_agent_request("auto:darwin-agent:lookup-valid");
    let retained = sign_artifact_retained_bytes(&s, &caller, req, UNSIGNED_TAR_GZ, &store)
        .await
        .expect("retained Orbit Agent signing succeeds");
    assert_eq!(agent.runs().len(), 1);

    // Take `mini` offline to prove lookup is strictly local, read-only, and never re-signs.
    s.presence.forget(SIGNING_HOST);

    let found = lookup_retained_darwin_agent(&s, &caller, SAMPLE_COMMIT, &store)
        .await
        .expect("lookup succeeds")
        .expect("confirmed retained Darwin Agent found");
    assert_eq!(found.operation_id(), retained.signed.operation.id);
    assert_eq!(found.policy_id(), "darwin-technician");
    assert!(!found.is_app_bundle());
    assert_eq!(found.release_source(), "orbit-agent");
    assert_eq!(found.content_type(), "application/gzip");
    assert_eq!(found.repository(), APPROVED_REPOSITORY);
    assert_eq!(found.source_commit(), SAMPLE_COMMIT);

    // Signed archive digest & size bind the verified tar.gz bytes, distinct from the extracted
    // signed orbit-agent Mach-O binary digest & size.
    assert_eq!(found.archive(), SIGNED_TAR_GZ);
    assert_eq!(found.archive_bytes(), SIGNED_TAR_GZ.len() as u64);
    assert_eq!(found.archive_sha256(), &sha256_hex(SIGNED_TAR_GZ));
    assert_eq!(found.binary_bytes(), SIGNED_AGENT_BIN.len() as u64);
    assert_eq!(found.binary_sha256(), &sha256_hex(SIGNED_AGENT_BIN));
    assert_ne!(found.archive_sha256(), found.binary_sha256());

    // Static policy binds identifier, binary name, certificate class, OIDs, and DR.
    let policy = found.binary_policy().expect("legacy binary policy");
    assert_eq!(policy.binary, ApprovedBinary::DarwinAgent);
    assert_eq!(policy.binary_name(), "orbit-agent");
    assert_eq!(policy.identifier(), "dev.hardimpact.orbit.agent");
    assert_eq!(policy.certificate_class, APPROVED_CERTIFICATE_CLASS);
    assert_eq!(policy.developer_id_ca_oid, APPROVED_DEVELOPER_ID_CA_OID);
    assert_eq!(
        policy.developer_id_application_oid,
        APPROVED_DEVELOPER_ID_APPLICATION_OID
    );
    assert_eq!(
        policy.designated_requirement(TRUSTED_TEAM_ID),
        BinaryTarget::DarwinAgent
            .policy()
            .designated_requirement(TRUSTED_TEAM_ID)
    );

    // Debug output must expose neither private storage paths nor raw archive bytes.
    let debug_str = format!("{found:?}");
    assert!(
        !debug_str.contains(&store.display().to_string()),
        "Debug output must not expose private storage root path: {debug_str}"
    );
    assert!(
        !debug_str.contains("signed-orbit-agent-darwin-arm64"),
        "Debug output must not dump raw archive bytes: {debug_str}"
    );
    assert_eq!(found.into_archive(), SIGNED_TAR_GZ);
    assert_eq!(agent.runs().len(), 1, "lookup must never dispatch to mini");

    // A release retained before nodes had identities names the Hub's node by its address and creation time.
    let binding = std::fs::read_dir(&store)
        .expect("read the store")
        .map(|entry| entry.expect("read an entry").path().join("binding.json"))
        .find(|path| path.is_file())
        .expect("the retained binding");
    let recorded = std::fs::read_to_string(&binding).expect("read binding.json");
    assert!(recorded.contains(&caller.node_id.to_string()));
    let former = db::node_ids::former_scope(caller.node_id)
        .await
        .expect("read the node")
        .expect("the serving node has an address");
    for (scope, reads) in [(former.as_str(), true), ("10.44.0.99 2026-01-01", false)] {
        let binding_of = recorded.replace(&caller.idempotency_scope, scope);
        std::fs::write(&binding, binding_of).expect("write binding.json");
        let found = lookup_retained_darwin_agent(&s, &caller, SAMPLE_COMMIT, &store).await;
        assert_eq!(matches!(found, Ok(Some(_))), reads, "{scope}");
    }
    std::fs::write(&binding, &recorded).expect("restore binding.json");

    // Unauthorized caller (non-control-plane peer) is refused with 403.
    let non_hub = Caller {
        node_id: crate::node_id::NodeId::new(),
        node: SIGNING_HOST.into(),
        idempotency_scope: "10.44.0.20 2026-01-01".into(),
        generation: Default::default(),
    };
    let err = lookup_retained_darwin_agent(&s, &non_hub, SAMPLE_COMMIT, &store)
        .await
        .unwrap_err();
    assert_eq!(err.code(), error_code::CALLER_FORBIDDEN);
    assert_eq!(err.http_status(), StatusCode::FORBIDDEN);

    // Malformed source SHAs and unsafe storage_root paths fail validation.
    for bad_commit in ["", "0123456789abcdef", &"A".repeat(40), &"z".repeat(40)] {
        let err = lookup_retained_darwin_agent(&s, &caller, bad_commit, &store)
            .await
            .unwrap_err();
        assert_eq!(err.code(), error_code::VALIDATION_FAILED);
    }
    let err = lookup_retained_darwin_agent(&s, &caller, SAMPLE_COMMIT, Path::new("relative/store"))
        .await
        .unwrap_err();
    assert_eq!(err.code(), error_code::VALIDATION_FAILED);
    let err = lookup_retained_darwin_agent(&s, &caller, SAMPLE_COMMIT, Path::new("/tmp/../store"))
        .await
        .unwrap_err();
    assert_eq!(err.code(), error_code::VALIDATION_FAILED);
}

#[laravel::test(app = crate::testing::testing)]
async fn lookup_retained_darwin_agent_ignores_other_products_commits_and_missing_success(
    app: Application,
) {
    let agent = make_unified_agent(happy_unified_mini_handler(
        "orbit",
        SIGNED_ZIP,
        SIGNED_TAR_GZ,
    ));
    let (s, agent) = state_with_agent(&app, agent).await;
    register_mini(&agent, "macos", true, true).await;
    let caller = hub_caller(&s).await.expect("hub caller");

    let temp = tempfile::tempdir().expect("tempdir");
    let nonexistent_store = temp.path().join("never-created-store");

    // 1. Empty DB -> Ok(None) and never creates storage_root.
    let none = lookup_retained_darwin_agent(&s, &caller, SAMPLE_COMMIT, &nonexistent_store)
        .await
        .expect("empty lookup succeeds");
    assert!(none.is_none());
    assert!(
        !nonexistent_store.exists(),
        "read-only lookup must not create storage_root"
    );

    // 2. Different products (ConnServer + Chromium) retained on SAMPLE_COMMIT -> Ok(None).
    let store = temp.path().join("mixed-product-store");
    sign_artifact_retained_bytes(
        &s,
        &caller,
        sample_conn_server_artifact_request("conn-server-same-commit"),
        UNSIGNED_ZIP,
        &store,
    )
    .await
    .expect("Conn Server retained signing");
    sign_artifact_retained_bytes(
        &s,
        &caller,
        sample_chromium_request(SAMPLE_COMMIT, "chromium-same-commit"),
        UNSIGNED_CEF_TAR_BZ2,
        &store,
    )
    .await
    .expect("chromium retained signing");
    assert!(
        lookup_retained_darwin_agent(&s, &caller, SAMPLE_COMMIT, &store)
            .await
            .expect("lookup with other products succeeds")
            .is_none(),
        "Conn Server and Chromium retained outputs must not satisfy Darwin Agent lookup"
    );

    // 3. Retained Darwin Agent on OTHER_COMMIT does not match SAMPLE_COMMIT.
    let other_commit_req = SignArtifactRequest::new(
        ApprovedBinaryRelease::new(
            BinaryTarget::DarwinAgent,
            APPROVED_REPOSITORY,
            OTHER_COMMIT,
            sha256_hex(UNSIGNED_TAR_GZ),
        )
        .expect("other commit"),
        "tech-other-commit",
    )
    .expect("req");
    let other_retained =
        sign_artifact_retained_bytes(&s, &caller, other_commit_req, UNSIGNED_TAR_GZ, &store)
            .await
            .expect("other commit signing");
    assert!(
        lookup_retained_darwin_agent(&s, &caller, SAMPLE_COMMIT, &store)
            .await
            .expect("lookup different commit")
            .is_none()
    );
    let found_other = lookup_retained_darwin_agent(&s, &caller, OTHER_COMMIT, &store)
        .await
        .expect("lookup matching other commit")
        .expect("other commit found");
    assert_eq!(
        found_other.operation_id(),
        other_retained.signed.operation.id
    );
    assert_eq!(found_other.source_commit(), OTHER_COMMIT);

    // 4. Non-succeeded Darwin Agent records (queued, running, cancelled, failed) -> Ok(None).
    let insert_unconfirmed = |status: &'static str, error_code: Option<&'static str>| {
        let params = json!({
            "policy": "darwin-technician",
            "binary": "darwin_agent",
            "binary_name": "orbit-agent",
            "identifier": "dev.hardimpact.orbit.agent",
            "team_id": TRUSTED_TEAM_ID,
            "repository": APPROVED_REPOSITORY,
            "source_commit": SAMPLE_COMMIT,
            "retained": true,
            "input": {
                "object": "sign-in-unconfirmed1",
                "sha256": sha256_hex(UNSIGNED_TAR_GZ),
                "bytes": UNSIGNED_TAR_GZ.len(),
            },
            "output_object": "sign-out-unconfirmed1",
        });
        async move {
            let id = Uuid::new_v4();
            db::sql(
                "INSERT INTO operations (id, node, kind, params, status, error_code, created_at)
                 VALUES (?1, (SELECT id FROM nodes WHERE name = ?2), ?3, ?4, ?5, ?6, ?7)",
            )
            .expect("prepare insert")
            .bind(id.to_string())
            .bind(SIGNING_HOST)
            .bind(action::MACOS_APP_SIGN)
            .bind(params.to_string())
            .bind(status)
            .bind(error_code)
            .bind(db::ts(Utc::now()))
            .statement()
            .await
            .expect("insert unconfirmed op");
            id
        }
    };
    insert_unconfirmed("queued", None).await;
    insert_unconfirmed("running", None).await;
    insert_unconfirmed("cancelled", Some(orbit_proto::rpc::CANCELLED)).await;
    insert_unconfirmed("failed", Some(error_code::SIGN_FAILED)).await;
    insert_unconfirmed("failed", Some(error_code::SESSION_UNAVAILABLE)).await;
    assert!(
        lookup_retained_darwin_agent(&s, &caller, SAMPLE_COMMIT, &store)
            .await
            .expect("unconfirmed ops return None")
            .is_none()
    );

    // 5. Ephemeral-only succeeded Darwin Agent (never retained) fails closed with 410.
    let commit_ephemeral = "1111111111111111111111111111111111111111";
    let eph_req = SignArtifactRequest::new(
        ApprovedBinaryRelease::new(
            BinaryTarget::DarwinAgent,
            APPROVED_REPOSITORY,
            commit_ephemeral,
            sha256_hex(UNSIGNED_TAR_GZ),
        )
        .expect("ephemeral release"),
        "tech-ephemeral-only",
    )
    .expect("req");
    let eph_signed = sign_artifact_bytes(&s, &caller, eph_req, UNSIGNED_TAR_GZ)
        .await
        .expect("ephemeral signing");
    let err = lookup_retained_darwin_agent(&s, &caller, commit_ephemeral, &store)
        .await
        .unwrap_err();
    assert_eq!(err.code(), error_code::ARTIFACT_NOT_RETAINED);
    assert_eq!(err.http_status(), StatusCode::GONE);
    let SignError::BinaryArtifactNotRetained { operation, .. } = err else {
        panic!("expected BinaryArtifactNotRetained");
    };
    assert_eq!(operation.id, eph_signed.operation.id);
}

#[laravel::test(app = crate::testing::testing)]
async fn lookup_retained_darwin_agent_handles_environmental_and_crash_recovery(app: Application) {
    let attempt = Arc::new(Mutex::new(0u32));
    let attempt_for_cb = Arc::clone(&attempt);
    let agent = make_unified_agent(move |agent, node, order| {
        let SignOrder::Binary(bin) = order else {
            panic!("expected BinarySignOrder");
        };
        let mut count = attempt_for_cb.lock().expect("attempt lock");
        *count += 1;
        match *count {
            1 => Err(ActionError::coded(
                error_code::SESSION_UNAVAILABLE,
                "primary_user GUI session logged out",
            )),
            2 => Err(ActionError::coded(
                error_code::IDENTITY_UNAVAILABLE,
                "login keychain locked",
            )),
            _ => {
                let out_bucket = object::out_bucket("orbit", node);
                agent.put_object(
                    &out_bucket,
                    bin.output_object.as_str(),
                    SIGNED_TAR_GZ.to_vec(),
                );
                Ok(serde_json::to_value(BinarySignReceipt {
                    binary: bin.binary.clone(),
                    binary_name: bin
                        .binary
                        .as_builtin()
                        .expect("builtin binary")
                        .binary_name()
                        .into(),
                    identifier: bin.expected_identifier.clone(),
                    team_id: TRUSTED_TEAM_ID.into(),
                    source_commit: bin.source_commit.clone(),
                    binary_sha256: sha256_hex(SIGNED_AGENT_BIN),
                    binary_bytes: SIGNED_AGENT_BIN.len() as u64,
                    sha256: sha256_hex(SIGNED_TAR_GZ),
                    bytes: SIGNED_TAR_GZ.len() as u64,
                    output: OutputObjectRef {
                        bucket: out_bucket,
                        object: bin.output_object.clone(),
                    },
                })
                .expect("serialize receipt"))
            }
        }
    });
    let (s, agent) = state_with_agent(&app, agent).await;
    register_mini(&agent, "macos", true, true).await;
    let caller = hub_caller(&s).await.expect("hub caller");

    let temp = tempfile::tempdir().expect("tempdir");
    let store = temp.path().join("recovery-lookup-store");

    // 1. Environmental recovery across bounded slots: slot 0 -> session_unavailable,
    //    slot :r1 -> identity_unavailable, slot :r2 -> succeeded & retained.
    let key0 = format!("auto:darwin-agent:{SAMPLE_COMMIT}");
    let key1 = format!("{key0}:r1");
    let key2 = format!("{key0}:r2");

    let err0 = sign_artifact_retained_bytes(
        &s,
        &caller,
        sample_agent_request(&key0),
        UNSIGNED_TAR_GZ,
        &store,
    )
    .await
    .unwrap_err();
    assert_eq!(err0.code(), error_code::SESSION_UNAVAILABLE);

    let err1 = sign_artifact_retained_bytes(
        &s,
        &caller,
        sample_agent_request(&key1),
        UNSIGNED_TAR_GZ,
        &store,
    )
    .await
    .unwrap_err();
    assert_eq!(err1.code(), error_code::IDENTITY_UNAVAILABLE);

    // Before slot :r2 succeeds, lookup returns Ok(None).
    assert!(
        lookup_retained_darwin_agent(&s, &caller, SAMPLE_COMMIT, &store)
            .await
            .expect("lookup before recovery succeeds")
            .is_none()
    );

    let recovered_slot = sign_artifact_retained_bytes(
        &s,
        &caller,
        sample_agent_request(&key2),
        UNSIGNED_TAR_GZ,
        &store,
    )
    .await
    .expect("slot :r2 succeeds and retains");
    assert_eq!(recovered_slot.outcome, RetainedOutcome::Signed);

    // Take `mini` offline and verify lookup finds the confirmed :r2 retained output.
    s.presence.forget(SIGNING_HOST);
    let found = lookup_retained_darwin_agent(&s, &caller, SAMPLE_COMMIT, &store)
        .await
        .expect("lookup after environmental recovery succeeds")
        .expect("confirmed :r2 retained artifact found");
    assert_eq!(found.operation_id(), recovered_slot.signed.operation.id);
    assert_eq!(found.archive(), SIGNED_TAR_GZ);
    assert_eq!(found.archive_sha256(), &sha256_hex(SIGNED_TAR_GZ));
    assert_eq!(found.binary_sha256(), &sha256_hex(SIGNED_AGENT_BIN));

    // 2. Crash-interrupted retained recovery: while unreconciled (`status = 'failed'`,
    //    `retained_pending = true`), read-only lookup MUST treat it as unconfirmed (Ok(None))
    //    and MUST NOT mutate SQLite; once `sign_artifact_retained_bytes` reconciles it to
    //    `Status::Succeeded`, lookup returns the verified artifact.
    let op_id = recovered_slot.signed.operation.id;
    let mut pending_result = recovered_slot
        .signed
        .operation
        .result
        .clone()
        .expect("settled result");
    let map = pending_result.as_object_mut().expect("result object");
    map.remove("retained");
    map.insert("retained_pending".into(), Value::Bool(true));
    db::sql(
        "UPDATE operations
         SET status = 'failed',
             result = ?1,
             error_code = ?2,
             error = ?3
         WHERE id = ?4",
    )
    .expect("prepare interrupted state")
    .bind(pending_result.to_string())
    .bind(operations::interrupt::CODE)
    .bind(operations::interrupt::ERROR)
    .bind(op_id.to_string())
    .update()
    .await
    .expect("apply interrupted state");

    assert!(
        lookup_retained_darwin_agent(&s, &caller, SAMPLE_COMMIT, &store)
            .await
            .expect("unreconciled retained_pending returns None")
            .is_none(),
        "unreconciled retained_pending operation must not be treated as confirmed"
    );
    assert_eq!(
        db::get_operation(op_id).await.unwrap().unwrap().status,
        Status::Failed,
        "read-only lookup must not mutate SQLite"
    );

    let reconciled = sign_artifact_retained_bytes(
        &s,
        &caller,
        sample_agent_request(&key2),
        UNSIGNED_TAR_GZ,
        &store,
    )
    .await
    .expect("same-input retained replay reconciles interrupted op");
    assert_eq!(reconciled.outcome, RetainedOutcome::Replayed);
    assert_eq!(reconciled.signed.operation.status, Status::Succeeded);

    let after_reconcile = lookup_retained_darwin_agent(&s, &caller, SAMPLE_COMMIT, &store)
        .await
        .expect("lookup after crash reconciliation succeeds")
        .expect("reconciled artifact found");
    assert_eq!(after_reconcile.operation_id(), op_id);
    assert_eq!(after_reconcile.archive(), SIGNED_TAR_GZ);
    assert_eq!(
        after_reconcile.binary_sha256(),
        &sha256_hex(SIGNED_AGENT_BIN)
    );
    assert_eq!(agent.runs().len(), 3, "no extra signing dispatched to mini");
}

#[laravel::test(app = crate::testing::testing)]
async fn lookup_retained_darwin_agent_rejects_byte_corruption_tampering_and_bad_records(
    app: Application,
) {
    use std::os::unix::fs::PermissionsExt as _;

    let agent = make_unified_agent(happy_unified_mini_handler(
        "orbit",
        SIGNED_ZIP,
        SIGNED_TAR_GZ,
    ));
    let (s, agent) = state_with_agent(&app, agent).await;
    register_mini(&agent, "macos", true, true).await;
    let caller = hub_caller(&s).await.expect("hub caller");

    let temp = tempfile::tempdir().expect("tempdir");
    let store = temp.path().join("corrupt-lookup-store");

    let req = sample_agent_request("auto:darwin-agent:corrupt-check");
    let retained = sign_artifact_retained_bytes(&s, &caller, req, UNSIGNED_TAR_GZ, &store)
        .await
        .expect("initial retained signing");
    let op_id = retained.signed.operation.id;
    let orig_artifact = std::fs::read(&retained.retained.artifact).expect("read artifact");
    let orig_checksum = std::fs::read(&retained.retained.checksum).expect("read checksum");
    let orig_binding = std::fs::read(&retained.retained.binding).expect("read binding");
    let orig_op = db::get_operation(op_id).await.unwrap().unwrap();
    let orig_result = orig_op.result.clone().expect("result");

    let restore_disk = || {
        let _ = std::fs::remove_dir_all(&retained.retained.directory);
        std::fs::create_dir_all(&retained.retained.directory).expect("mkdir");
        std::fs::set_permissions(
            &retained.retained.directory,
            std::fs::Permissions::from_mode(0o700),
        )
        .expect("chmod dir");
        for (path, data) in [
            (&retained.retained.artifact, &orig_artifact),
            (&retained.retained.checksum, &orig_checksum),
            (&retained.retained.binding, &orig_binding),
        ] {
            std::fs::write(path, data).expect("write");
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
                .expect("chmod file");
        }
    };

    // 1. Single-byte corruption in signed.tar.gz (same byte length) -> OUTPUT_MISMATCH.
    let mut flipped = orig_artifact.clone();
    let last = flipped.len() - 1;
    flipped[last] ^= 0xff;
    std::fs::write(&retained.retained.artifact, &flipped).expect("corrupt artifact byte");
    std::fs::set_permissions(
        &retained.retained.artifact,
        std::fs::Permissions::from_mode(0o600),
    )
    .expect("chmod 0600");
    let err = lookup_retained_darwin_agent(&s, &caller, SAMPLE_COMMIT, &store)
        .await
        .unwrap_err();
    assert_eq!(err.code(), error_code::OUTPUT_MISMATCH);
    restore_disk();

    // 2. Corrupted .sha256 sidecar -> OUTPUT_MISMATCH.
    std::fs::write(
        &retained.retained.checksum,
        format!("{}  signed.tar.gz\n", "0".repeat(64)),
    )
    .expect("corrupt checksum");
    let err = lookup_retained_darwin_agent(&s, &caller, SAMPLE_COMMIT, &store)
        .await
        .unwrap_err();
    assert_eq!(err.code(), error_code::OUTPUT_MISMATCH);
    restore_disk();

    // 3. Tampered binding.json (altered binary_sha256) -> OUTPUT_MISMATCH.
    let mut bad_binding: Value = serde_json::from_slice(&orig_binding).expect("parse binding");
    bad_binding["receipt"]["binary_sha256"] = json!("a".repeat(64));
    std::fs::write(
        &retained.retained.binding,
        serde_json::to_vec_pretty(&bad_binding).expect("encode binding"),
    )
    .expect("write bad binding");
    let err = lookup_retained_darwin_agent(&s, &caller, SAMPLE_COMMIT, &store)
        .await
        .unwrap_err();
    assert_eq!(err.code(), error_code::OUTPUT_MISMATCH);
    restore_disk();

    // 4. Loose permissions (0644) and symlinked artifact -> OUTPUT_MISMATCH.
    std::fs::set_permissions(
        &retained.retained.artifact,
        std::fs::Permissions::from_mode(0o644),
    )
    .expect("chmod 0644");
    let err = lookup_retained_darwin_agent(&s, &caller, SAMPLE_COMMIT, &store)
        .await
        .unwrap_err();
    assert_eq!(err.code(), error_code::OUTPUT_MISMATCH);
    restore_disk();

    let external_file = temp.path().join("external.tar.gz");
    std::fs::write(&external_file, &orig_artifact).expect("write external");
    std::fs::remove_file(&retained.retained.artifact).expect("rm artifact");
    std::os::unix::fs::symlink(&external_file, &retained.retained.artifact).expect("symlink");
    let err = lookup_retained_darwin_agent(&s, &caller, SAMPLE_COMMIT, &store)
        .await
        .unwrap_err();
    assert_eq!(err.code(), error_code::OUTPUT_MISMATCH);
    restore_disk();

    // 5. Missing retained directory -> OUTPUT_UNAVAILABLE without leaking storage_root path.
    std::fs::remove_dir_all(&retained.retained.directory).expect("remove op dir");
    let err = lookup_retained_darwin_agent(&s, &caller, SAMPLE_COMMIT, &store)
        .await
        .unwrap_err();
    assert_eq!(err.code(), error_code::OUTPUT_UNAVAILABLE);
    assert!(
        !err.to_string().contains(&store.display().to_string()),
        "error message must not leak storage_root path: {err}"
    );
    restore_disk();

    // 6. Corrupted SQLite operation/receipt records: wrong product, mismatched commit, wrong team,
    //    wrong identifier, archive digest == binary digest, and signed == unsigned input digest.
    let bad_results: Vec<(&str, Value)> = vec![
        ("wrong result policy", {
            let mut v = orig_result.clone();
            v["policy"] = json!("agent-station");
            v
        }),
        ("mismatched result source_commit", {
            let mut v = orig_result.clone();
            v["source_commit"] = json!(OTHER_COMMIT);
            v
        }),
        ("wrong receipt team_id", {
            let mut v = orig_result.clone();
            v["receipt"]["team_id"] = json!("EVILTEAM00");
            v
        }),
        ("wrong receipt identifier", {
            let mut v = orig_result.clone();
            v["receipt"]["identifier"] = json!("com.evil.agent");
            v
        }),
        ("binary_sha256 equals archive sha256", {
            let mut v = orig_result.clone();
            v["receipt"]["binary_sha256"] = v["receipt"]["sha256"].clone();
            v
        }),
        ("signed archive sha256 equals unsigned input sha256", {
            let mut v = orig_result.clone();
            v["receipt"]["sha256"] = json!(sha256_hex(UNSIGNED_TAR_GZ));
            v
        }),
    ];
    for (label, mutated) in bad_results {
        db::sql("UPDATE operations SET result = ?1 WHERE id = ?2")
            .expect("prepare update")
            .bind(mutated.to_string())
            .bind(op_id.to_string())
            .update()
            .await
            .expect("update result");
        let err = lookup_retained_darwin_agent(&s, &caller, SAMPLE_COMMIT, &store)
            .await
            .expect_err(label);
        assert_eq!(err.code(), error_code::BAD_RECEIPT, "case: {label}");
    }
    db::sql("UPDATE operations SET result = ?1 WHERE id = ?2")
        .expect("restore result")
        .bind(orig_result.to_string())
        .bind(op_id.to_string())
        .update()
        .await
        .expect("restore result");

    // 7. Corrupted idempotency fingerprint -> BAD_RECEIPT.
    let orig_rec = idb::find_by_operation(op_id)
        .await
        .expect("find idempotency")
        .pop()
        .expect("record exists");
    db::sql("UPDATE operation_idempotency_keys SET fingerprint = ?1 WHERE operation_id = ?2")
        .expect("tamper fingerprint")
        .bind("f".repeat(64))
        .bind(op_id.to_string())
        .update()
        .await
        .expect("update fingerprint");
    let err = lookup_retained_darwin_agent(&s, &caller, SAMPLE_COMMIT, &store)
        .await
        .unwrap_err();
    assert_eq!(err.code(), error_code::BAD_RECEIPT);

    // Restoring original fingerprint restores valid lookup.
    db::sql("UPDATE operation_idempotency_keys SET fingerprint = ?1 WHERE operation_id = ?2")
        .expect("restore fingerprint")
        .bind(&orig_rec.fingerprint)
        .bind(op_id.to_string())
        .update()
        .await
        .expect("restore fingerprint");
    assert!(
        lookup_retained_darwin_agent(&s, &caller, SAMPLE_COMMIT, &store)
            .await
            .expect("restored lookup succeeds")
            .is_some()
    );
}

#[laravel::test(app = crate::testing::testing)]
async fn lookup_retained_darwin_agent_rejects_conflicting_records_for_same_source_commit(
    app: Application,
) {
    let agent = make_unified_agent(happy_unified_mini_handler(
        "orbit",
        SIGNED_ZIP,
        SIGNED_TAR_GZ,
    ));
    let (s, agent) = state_with_agent(&app, agent).await;
    register_mini(&agent, "macos", true, true).await;
    let caller = hub_caller(&s).await.expect("hub caller");

    let temp = tempfile::tempdir().expect("tempdir");
    let store = temp.path().join("conflict-lookup-store");

    // Baseline confirmed retained Darwin Agent for SAMPLE_COMMIT.
    let retained_1 = sign_artifact_retained_bytes(
        &s,
        &caller,
        sample_agent_request("auto:darwin-agent:conflict-1"),
        UNSIGNED_TAR_GZ,
        &store,
    )
    .await
    .expect("first retained signing");
    assert!(
        lookup_retained_darwin_agent(&s, &caller, SAMPLE_COMMIT, &store)
            .await
            .expect("baseline lookup")
            .is_some()
    );

    // 1. In-progress (`running` or `queued`) sibling for the same commit -> retryable InProgress.
    for status in ["running", "queued"] {
        let active_id = Uuid::new_v4();
        db::sql(
            "INSERT INTO operations (id, node, kind, params, status, created_at)
             VALUES (?1, (SELECT id FROM nodes WHERE name = ?2), ?3, ?4, ?5, ?6)",
        )
        .expect("insert active sibling")
        .bind(active_id.to_string())
        .bind(SIGNING_HOST)
        .bind(action::MACOS_APP_SIGN)
        .bind(retained_1.signed.operation.input.to_string())
        .bind(status)
        .bind(db::ts(Utc::now()))
        .statement()
        .await
        .expect("insert active");
        let err = lookup_retained_darwin_agent(&s, &caller, SAMPLE_COMMIT, &store)
            .await
            .unwrap_err();
        assert_eq!(err.code(), "operation.in_progress", "status={status}");
        assert!(
            matches!(
                err,
                SignError::InProgress {
                    operation_id: Some(id),
                    ..
                } if id == active_id
            ),
            "expected SignError::InProgress({active_id}) for {status}, got {err:?}"
        );
        db::sql("DELETE FROM operations WHERE id = ?1")
            .expect("cleanup active")
            .bind(active_id.to_string())
            .update()
            .await
            .expect("delete active");
    }

    // 2. Non-authoritative failed/cancelled siblings (no retained/receipt metadata) are ignored
    //    when a fully verified unique `Status::Succeeded` retained operation exists.
    let mut diff_params = retained_1.signed.operation.input.clone();
    diff_params["input"]["sha256"] = json!("b".repeat(64));
    for (status, err_code, params) in [
        (
            "failed",
            error_code::SIGN_FAILED,
            retained_1.signed.operation.input.clone(),
        ),
        (
            "cancelled",
            orbit_proto::rpc::CANCELLED,
            retained_1.signed.operation.input.clone(),
        ),
        ("failed", error_code::SESSION_UNAVAILABLE, diff_params),
    ] {
        let non_auth_id = Uuid::new_v4();
        db::sql(
            "INSERT INTO operations (id, node, kind, params, status, error_code, error, created_at)
             VALUES (?1, (SELECT id FROM nodes WHERE name = ?2), ?3, ?4, ?5, ?6, 'prior failed attempt', ?7)",
        )
        .expect("insert non-authoritative sibling")
        .bind(non_auth_id.to_string())
        .bind(SIGNING_HOST)
        .bind(action::MACOS_APP_SIGN)
        .bind(params.to_string())
        .bind(status)
        .bind(err_code)
        .bind(db::ts(Utc::now()))
        .statement()
        .await
        .expect("insert non-authoritative");
        let found = lookup_retained_darwin_agent(&s, &caller, SAMPLE_COMMIT, &store)
            .await
            .expect("non-authoritative failed sibling must be ignored")
            .expect("unique verified succeeded record returned");
        assert_eq!(found.operation_id(), retained_1.signed.operation.id);
        db::sql("DELETE FROM operations WHERE id = ?1")
            .expect("cleanup non-authoritative")
            .bind(non_auth_id.to_string())
            .update()
            .await
            .expect("delete non-authoritative");
    }

    // 3. Ambiguous failed sibling carrying recoverable `retained_pending` or receipt metadata
    //    fails closed with IdempotencyConflict.
    let mut pending_result = retained_1
        .signed
        .operation
        .result
        .clone()
        .expect("retained result");
    let obj = pending_result.as_object_mut().expect("result object");
    obj.remove("retained");
    obj.insert("retained_pending".into(), json!(true));
    let ambiguous_id = Uuid::new_v4();
    db::sql(
        "INSERT INTO operations (id, node, kind, params, status, result, error_code, error, created_at)
         VALUES (?1, (SELECT id FROM nodes WHERE name = ?2), ?3, ?4, 'failed', ?5, ?6, ?7, ?8)",
    )
    .expect("insert ambiguous recoverable sibling")
    .bind(ambiguous_id.to_string())
    .bind(SIGNING_HOST)
    .bind(action::MACOS_APP_SIGN)
    .bind(retained_1.signed.operation.input.to_string())
    .bind(pending_result.to_string())
    .bind(operations::interrupt::CODE)
    .bind(operations::interrupt::ERROR)
    .bind(db::ts(Utc::now()))
    .statement()
    .await
    .expect("insert ambiguous");
    let err = lookup_retained_darwin_agent(&s, &caller, SAMPLE_COMMIT, &store)
        .await
        .unwrap_err();
    assert_eq!(err.code(), "operation.idempotency_conflict");
    db::sql("DELETE FROM operations WHERE id = ?1")
        .expect("cleanup ambiguous")
        .bind(ambiguous_id.to_string())
        .update()
        .await
        .expect("delete ambiguous");

    // 4. Two `Status::Succeeded` retained Darwin Agent operations for the same commit ->
    //    IdempotencyConflict.
    let other_unsigned = b"\x1f\x8b\x08\x00second-unsigned-orbit-agent-darwin-arm64-tar-gz";
    let req_2 = SignArtifactRequest::new(
        ApprovedBinaryRelease::new(
            BinaryTarget::DarwinAgent,
            APPROVED_REPOSITORY,
            SAMPLE_COMMIT,
            sha256_hex(other_unsigned),
        )
        .expect("second release"),
        "auto:darwin-agent:conflict-2",
    )
    .expect("second req");
    sign_artifact_retained_bytes(&s, &caller, req_2, other_unsigned, &store)
        .await
        .expect("second retained signing succeeds under separate key");

    let err = lookup_retained_darwin_agent(&s, &caller, SAMPLE_COMMIT, &store)
        .await
        .unwrap_err();
    assert_eq!(err.code(), "operation.idempotency_conflict");
    assert_eq!(err.http_status(), StatusCode::CONFLICT);
}

#[laravel::test(app = crate::testing::testing)]
async fn verify_retained_conn_server_signing_refuses_the_retired_helper_and_a_mismatch(
    app: Application,
) {
    let agent = make_unified_agent(happy_unified_mini_handler(
        "orbit",
        SIGNED_ZIP,
        SIGNED_TAR_GZ,
    ));
    let (s, agent) = state_with_agent(&app, agent).await;
    register_mini(&agent, "macos", true, true).await;
    let caller = hub_caller(&s).await.expect("hub caller");

    let dir = tempfile::tempdir().expect("tempdir");
    let store = dir.path().join("conn-server-legacy-store");
    let req = sample_conn_server_artifact_request("conn-server-legacy-0.7.8");
    let retained = sign_artifact_retained_bytes(&s, &caller, req, UNSIGNED_ZIP, &store)
        .await
        .expect("retained Conn Server signing succeeds");

    let helper_free = ApprovedRelease::new(
        ReleaseTarget::ConnServer,
        APPROVED_REPOSITORY,
        "0.7.8",
        SAMPLE_COMMIT,
        sha256_hex(UNSIGNED_ZIP),
    )
    .unwrap()
    .with_bundle_id("dev.hardimpact.conn.server")
    .unwrap();
    let req = SignArtifactRequest::new(helper_free, "conn-server-helper-free").unwrap();
    let signed = sign_artifact_retained_bytes(
        &s,
        &caller,
        req,
        UNSIGNED_ZIP,
        &dir.path().join("helper-free"),
    )
    .await
    .unwrap();
    let operation = &signed.signed.operation;
    assert_eq!(operation.input["helpers"], json!([]));
    assert_eq!(operation.input["bundle_id"], "dev.hardimpact.conn.server");
    verify_retained_conn_server_signing(
        &s,
        &caller,
        operation,
        SAMPLE_COMMIT,
        sha256_hex(UNSIGNED_ZIP).as_str(),
    )
    .await
    .unwrap();
    let mut mixed = operation.clone();
    mixed.input["bundle_id"] = json!("com.example.conn-server");
    assert!(
        verify_retained_conn_server_signing(
            &s,
            &caller,
            &mixed,
            SAMPLE_COMMIT,
            sha256_hex(UNSIGNED_ZIP).as_str()
        )
        .await
        .is_err()
    );

    // A release signed before its target had the present name stays deliverable: the migration names the Operation's
    // target, and the binding on disk is read by the name it was written with.
    let operation = &retained.signed.operation;
    let mut recorded = operation.clone();
    recorded.input["bundle"] = json!("station");
    recorded.result.as_mut().expect("result")["receipt"]["bundle"] = json!("station");
    let check = async |operation: &Operation| {
        verify_retained_conn_server_signing(
            &s,
            &caller,
            operation,
            SAMPLE_COMMIT,
            sha256_hex(UNSIGNED_ZIP).as_str(),
        )
        .await
    };
    assert_eq!(
        check(&recorded).await.unwrap_err().code(),
        error_code::BAD_RECEIPT
    );
    db::sql("UPDATE operations SET params = ?2, result = ?3 WHERE id = ?1")
        .unwrap()
        .bind(operation.id.to_string())
        .bind(recorded.input.to_string())
        .bind(recorded.result.as_ref().expect("result").to_string())
        .statement()
        .await
        .unwrap();
    db::sql("DELETE FROM migrations WHERE migration = '2026_12_28_110000_mac_app_names'")
        .unwrap()
        .statement()
        .await
        .unwrap();
    crate::app::migrate().await.unwrap();
    let migrated = db::get_operation(operation.id).await.unwrap().unwrap();
    assert_eq!(migrated.input, operation.input);
    assert_eq!(migrated.result, operation.result);
    let verified = check(&migrated).await.expect("stays deliverable");
    assert_eq!(verified.signed_sha256, sha256_hex(SIGNED_ZIP));
    assert_eq!(verified.signed_bytes, SIGNED_ZIP.len() as u64);

    let binding = store.join(operation.id.to_string()).join("binding.json");
    let written = std::fs::read_to_string(&binding).unwrap();
    for (name, replays) in [
        (recorded_target_name("conn_server"), true),
        (recorded_target_name("conn"), false),
    ] {
        let earlier = written.replace(
            r#""bundle": "conn_server""#,
            &format!(r#""bundle": "{name}""#),
        );
        assert_ne!(earlier, written);
        std::fs::write(&binding, earlier).unwrap();
        let req = sample_conn_server_artifact_request("conn-server-legacy-0.7.8");
        let replayed = sign_artifact_retained_bytes(&s, &caller, req, UNSIGNED_ZIP, &store).await;
        assert_eq!(replayed.is_ok(), replays, "{name}");
    }

    // One that still has the retired helper does not, whether or not its receipt lists it.
    let mut unlisted = retained.signed.operation.clone();
    unlisted.input["helpers"] = json!(["retired_helper"]);
    let mut listed = unlisted.clone();
    listed.result.as_mut().expect("result")["receipt"]["signed_helpers"] =
        json!(["retired_helper"]);
    for operation in [&unlisted, &listed] {
        let err = verify_retained_conn_server_signing(
            &s,
            &caller,
            operation,
            SAMPLE_COMMIT,
            sha256_hex(UNSIGNED_ZIP).as_str(),
        )
        .await
        .unwrap_err();
        assert_eq!(err.code(), error_code::BAD_RECEIPT);
    }
}

#[test]
fn retained_target_round_trips_legacy_and_custom_ids_and_rejects_invalid() {
    let legacy_cases = [
        (RetainedTarget::conn_server(), "agent-station"),
        (RetainedTarget::conn_mac(), "commander"),
        (RetainedTarget::orbit_app(), "orbit-app"),
        (RetainedTarget::remote_control(), "remote-control"),
        (RetainedTarget::darwin_agent(), "darwin-technician"),
        (RetainedTarget::chromium_cef_arm64(), "chromium-cef-arm64"),
    ];
    for (target, expected_wire) in legacy_cases {
        let encoded = serde_json::to_string(&target).expect("serialize");
        assert_eq!(encoded, format!("\"{expected_wire}\""));
        let decoded: RetainedTarget = serde_json::from_str(&encoded).expect("deserialize");
        assert_eq!(decoded, target);
        assert_eq!(decoded.as_str(), expected_wire);
    }

    // Arbitrary valid pipeline TargetIds round-trip cleanly.
    for custom in ["acme-app", "acme.tool_v2", "a0"] {
        let parsed = RetainedTarget::parse(custom).expect("valid custom target");
        let encoded = serde_json::to_string(&parsed).expect("serialize");
        assert_eq!(encoded, format!("\"{custom}\""));
        let decoded: RetainedTarget = serde_json::from_str(&encoded).expect("deserialize");
        assert_eq!(decoded, parsed);
    }

    // Malformed TargetIds fail closed on both parse and serde deserialize.
    let overlong = "a".repeat(65);
    for bad in [
        "",
        "../escape",
        "UPPER",
        "a..b",
        "-bad",
        "a/b",
        overlong.as_str(),
    ] {
        assert!(
            RetainedTarget::parse(bad).is_err(),
            "parse must reject {bad:?}"
        );
        let raw_json = serde_json::to_string(bad).expect("json string");
        assert!(
            serde_json::from_str::<RetainedTarget>(&raw_json).is_err(),
            "deserialize must reject {bad:?}"
        );
    }
}

#[laravel::test(app = crate::testing::testing)]
async fn resolves_generic_signing_node_by_advertised_target_and_selector_and_signs_wire_clean(
    app: Application,
) {
    use crate::release_pipelines::NodeSelector;
    use orbit_proto::macos_signing::{SignBundleTarget, TargetId};

    let received_params: Arc<Mutex<Vec<serde_json::Value>>> = Arc::new(Mutex::new(Vec::new()));
    let received_c = Arc::clone(&received_params);
    let agent = make_agent(move |agent, node, order| {
        assert_eq!(node, "signing-mac");
        received_c
            .lock()
            .expect("params")
            .push(serde_json::to_value(order).expect("serialize order"));
        assert_eq!(order.bundle.as_str(), "acme-app");
        assert_eq!(order.expected_bundle_id, "com.example.acme");
        assert!(order.helpers.is_empty());
        assert!(order.signed_cef_runtime.is_none());

        let out_bucket = object::out_bucket("orbit", node);
        agent.put_object(
            &out_bucket,
            order.output_object.as_str(),
            SIGNED_ZIP.to_vec(),
        );
        let receipt = AppSignReceipt {
            bundle: order.bundle.clone(),
            bundle_id: order.expected_bundle_id.clone(),
            team_id: "TEAM123456".into(),
            signed_helpers: vec![],
            signed_cef_runtime: None,
            sha256: sha256_hex(SIGNED_ZIP),
            bytes: SIGNED_ZIP.len() as u64,
            output: OutputObjectRef {
                bucket: out_bucket,
                object: order.output_object.clone(),
            },
        };
        Ok(serde_json::to_value(receipt).expect("serialize receipt"))
    });
    let (s, agent) = state_with_agent(&app, agent).await;
    let caller = hub_caller(&s).await.expect("hub caller");

    let selector = NodeSelector {
        capability: Some("macos.app_sign".into()),
        platform: Some("macos".into()),
        names: vec![],
        tags: vec!["signing-pool".into()],
    };

    // 1. Zero matching nodes fails closed with node.not_found.
    let err = resolve_signing_node_for(&s, "acme-app", &selector)
        .await
        .unwrap_err();
    assert_eq!(err.code(), "node.not_found");

    // Helper to register a managed macOS node with tags and known roles.
    let register_node = async |name: &str,
                               ip: &str,
                               tags: &[&str],
                               targets: &[&str],
                               online: bool| {
        let seal = agent.seal_key(name);
        db::sql(
                "INSERT INTO nodes (id, name, host, wireguard_ip, platform, agent, seal_key, created_at)
             VALUES (?5, ?1, ?2, ?2, 'macos', 1, ?3, ?4)",
            )
            .expect("insert node")
            .bind(name)
            .bind(ip)
            .bind(&seal)
            .bind(db::ts(Utc::now()))
            .bind(crate::node_id::NodeId::new().to_string())
            .statement()
            .await
            .expect("insert node");
        db::node_wire::test_legacy(name, None).await;
        let tag_vec: Vec<String> = tags.iter().map(|t| (*t).to_owned()).collect();
        db::node_settings::set_tags(name, &tag_vec)
            .await
            .expect("set tags");
        s.node_states.record_known_roles(
            name,
            KnownRoles {
                known_roles: None,
                capabilities: vec![MACOS_APP_SIGN_CAPABILITY.into()],
                apple_signing_team_id: Some("TEAM123456".into()),
                apple_signing_targets: targets.iter().map(|t| (*t).to_owned()).collect(),
                app_install_targets: vec![],
                ios_delivery_targets: Default::default(),
            },
        );
        if online {
            let mut hb = crate::presence::test_beat(name);
            hb.seal_key = seal;
            s.presence.test_put(hb, Utc::now());
        }
    };

    // 2. Register two macOS nodes: `workstation-mac` (no acme-app target) and `signing-mac`
    //    (advertises `macos.app_sign` + `acme-app` + tag `signing-pool`).
    register_node(
        "workstation-mac",
        "10.44.0.30",
        &["workstation"],
        &["other-app"],
        true,
    )
    .await;
    register_node(
        "signing-mac",
        "10.44.0.31",
        &["signing-pool"],
        &["acme-app"],
        true,
    )
    .await;

    let resolved = resolve_signing_node_for(&s, "acme-app", &selector)
        .await
        .expect("resolve signing-mac");
    assert_eq!(resolved.node, "signing-mac");

    // 3. Signing a generic app with `sign_artifact_retained_with_selector` dispatches cleanly
    //    to `signing-mac` with zero entitlements, Team IDs, or local paths on the wire.
    let target_id = TargetId::parse("acme-app").expect("target id");
    let release = ApprovedGenericAppRelease::new(
        target_id.clone(),
        "acme/desktop-app",
        "com.example.acme",
        vec![],
        "1.4.0",
        SAMPLE_COMMIT,
        sha256_hex(UNSIGNED_ZIP),
    )
    .expect("generic app release");
    let dir = tempfile::tempdir().expect("tempdir");
    let storage_root = dir.path().join("retained");
    let req = SignArtifactRequest::new(
        ApprovedArtifact::GenericApp(release),
        "auto:acme-app:generic-test",
    )
    .expect("valid request");
    let retained = sign_artifact_retained_with_selector(
        &s,
        &caller,
        req,
        "acme-app",
        &selector,
        UNSIGNED_ZIP,
        &storage_root,
        SigningTimeouts::default(),
    )
    .await
    .expect("sign generic app retained");
    assert_eq!(retained.signed.sha256(), &sha256_hex(SIGNED_ZIP));
    match &retained.signed.receipt {
        SignReceipt::App(receipt) => {
            assert_eq!(
                receipt.bundle,
                SignBundleTarget::parse("acme-app").expect("bundle")
            );
            assert_eq!(receipt.team_id, "TEAM123456");
        }
        other => panic!("expected App receipt, got {other:?}"),
    }
    assert_eq!(retained.signed.team_id(), "TEAM123456");

    {
        let wire = received_params.lock().expect("wire");
        assert_eq!(wire.len(), 1);
        let wire_text = wire[0].to_string();
        assert!(
            !wire_text.contains("TEAM123456"),
            "wire order must not carry Team ID"
        );
        assert!(
            !wire_text.contains("entitlement"),
            "wire order must not carry entitlements"
        );
        assert!(
            !wire_text.contains("/Applications"),
            "wire order must not carry local paths"
        );
    }

    // 4. Adding a second matching signing node fails closed as ambiguous.
    register_node(
        "signing-mac-2",
        "10.44.0.32",
        &["signing-pool"],
        &["acme-app"],
        true,
    )
    .await;
    let ambiguous = resolve_signing_node_for(&s, "acme-app", &selector)
        .await
        .unwrap_err();
    assert_eq!(ambiguous.code(), error_code::POLICY_VIOLATION);
}
