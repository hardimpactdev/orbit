use std::sync::{Arc, Mutex};

use chrono::Utc;
use data_encoding::HEXLOWER;
use laravel::Application;
use orbit_proto::macos_signing::{
    AppSignOrder, AppSignReceipt, ApprovedBundle, ApprovedHelper, OutputObjectRef, SIGNING_HOST,
    Sha256Hex, TRUSTED_TEAM_ID,
};
use orbit_proto::{ActionError, action, object};
use serde_json::{Value, json};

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

fn sample_request(target: ReleaseTarget, key: &str) -> SignReleaseRequest {
    SignReleaseRequest {
        target,
        repository: APPROVED_REPOSITORY.into(),
        version: "0.7.8".into(),
        commit: SAMPLE_COMMIT.into(),
        idempotency_key: key.into(),
        expected_input_sha256: Some(sha256_hex(UNSIGNED_ZIP)),
    }
}

async fn register_mini(agent: &Agent, platform: &str, managed_agent: bool, online: bool) {
    let seal = agent.seal_key(SIGNING_HOST);
    db::sql(
        "INSERT INTO nodes (name, host, wireguard_ip, platform, agent, seal_key, created_at)
         VALUES (?1, ?2, ?2, ?3, ?4, ?5, ?6)",
    )
    .expect("prepare mini insert")
    .bind(SIGNING_HOST)
    .bind("10.44.0.20")
    .bind(platform)
    .bind(i64::from(managed_agent))
    .bind(seal)
    .bind(db::ts(Utc::now()))
    .statement()
    .await
    .expect("insert mini node");
    if online {
        crate::presence::test_heartbeat(SIGNING_HOST, Utc::now())
            .await
            .expect("heartbeat mini");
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
    (s, agent)
}

fn happy_mini_handler(
    prefix: &'static str,
    signed_bytes: &'static [u8],
) -> impl Fn(&Agent, &str, &AppSignOrder) -> Result<Value, ActionError> + Send + Sync + 'static {
    move |agent, node, order| {
        assert_eq!(node, SIGNING_HOST);
        let in_bucket = object::in_bucket(prefix, node);
        let out_bucket = object::out_bucket(prefix, node);
        let input_bytes = agent
            .get_object(&in_bucket, order.input.object.as_str())
            .expect("Hub staged input ZIP in mini in-bucket");
        assert_eq!(input_bytes.len() as u64, order.input.bytes);
        assert_eq!(sha256_hex(&input_bytes), order.input.sha256);

        agent.put_object(
            &out_bucket,
            order.output_object.as_str(),
            signed_bytes.to_vec(),
        );

        let receipt = AppSignReceipt {
            bundle: order.bundle,
            bundle_id: order.expected_bundle_id.clone(),
            team_id: TRUSTED_TEAM_ID.into(),
            signed_helpers: order.helpers.clone(),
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

#[test]
fn narrow_static_policies_enforce_certificate_class_team_and_identifier_requirements() {
    let station = ReleaseTarget::AgentStation.policy();
    assert_eq!(station.id, "agent-station");
    assert_eq!(station.repository, "hardimpactdev/orbit");
    assert_eq!(station.signing_node, "mini");
    assert_eq!(station.team_id, "9SVJ4SYB9B");
    assert_eq!(station.certificate_class, "Developer ID Application");
    assert_eq!(station.developer_id_ca_oid, "1.2.840.113635.100.6.2.6");
    assert_eq!(
        station.developer_id_application_oid,
        "1.2.840.113635.100.6.1.13"
    );
    assert_eq!(station.bundle, ApprovedBundle::Station);
    assert_eq!(station.bundle_name(), "Conn Server.app");
    assert_eq!(station.bundle_id(), "com.nckrtl.conn-server");
    assert_eq!(station.executable_name(), "conn-server");
    assert!(station.helpers.is_empty());
    station.verify_requirements().expect("station policy valid");
    assert_eq!(
        station.designated_requirement(),
        r#"anchor apple generic and identifier "com.nckrtl.conn-server" and certificate 1[field.1.2.840.113635.100.6.2.6] exists and certificate leaf[field.1.2.840.113635.100.6.1.13] exists and certificate leaf[subject.OU] = "9SVJ4SYB9B""#
    );

    let commander = ReleaseTarget::Commander.policy();
    assert_eq!(commander.id, "commander");
    assert_eq!(commander.repository, "hardimpactdev/orbit");
    assert_eq!(commander.signing_node, "mini");
    assert_eq!(commander.team_id, "9SVJ4SYB9B");
    assert_eq!(commander.certificate_class, "Developer ID Application");
    assert_eq!(commander.bundle, ApprovedBundle::ConnGpui);
    assert_eq!(commander.bundle_name(), "Conn GPUI.app");
    assert_eq!(commander.bundle_id(), "com.nckrtl.conn");
    assert_eq!(commander.executable_name(), "conn-app");
    assert_eq!(
        commander.helpers,
        &[
            ApprovedHelper::ConnBrowserPanel,
            ApprovedHelper::ConnDatabaseHelper,
        ]
    );
    commander
        .verify_requirements()
        .expect("commander policy valid");
    assert_eq!(
        commander.designated_requirement(),
        r#"anchor apple generic and identifier "com.nckrtl.conn" and certificate 1[field.1.2.840.113635.100.6.2.6] exists and certificate leaf[field.1.2.840.113635.100.6.1.13] exists and certificate leaf[subject.OU] = "9SVJ4SYB9B""#
    );
    assert_eq!(
        ApprovedHelper::ConnBrowserPanel.designated_requirement(),
        r#"anchor apple generic and identifier "com.nckrtl.conn.browser-panel" and certificate 1[field.1.2.840.113635.100.6.2.6] exists and certificate leaf[field.1.2.840.113635.100.6.1.13] exists and certificate leaf[subject.OU] = "9SVJ4SYB9B""#
    );
    assert_eq!(
        ApprovedHelper::ConnDatabaseHelper.designated_requirement(),
        r#"anchor apple generic and identifier "com.nckrtl.conn.database-helper" and certificate 1[field.1.2.840.113635.100.6.2.6] exists and certificate leaf[field.1.2.840.113635.100.6.1.13] exists and certificate leaf[subject.OU] = "9SVJ4SYB9B""#
    );
}

#[test]
fn request_validation_refuses_unapproved_repo_bad_version_commit_and_key() {
    let ok = sample_request(ReleaseTarget::AgentStation, "release-0.7.8:attempt-1");
    assert!(validate_request(&ok).is_ok());

    let mut wrong_repo = ok.clone();
    wrong_repo.repository = "evil/orbit".into();
    let err = validate_request(&wrong_repo).unwrap_err();
    assert_eq!(err.code(), error_code::POLICY_VIOLATION);

    for bad_version in ["", "v0.7.8", "0.7", "01.2.3", "0.7.8+meta", "0.7.8-"] {
        let mut req = ok.clone();
        req.version = bad_version.into();
        assert_eq!(
            validate_request(&req).unwrap_err().code(),
            error_code::VALIDATION_FAILED,
            "version {bad_version:?}"
        );
    }
    let mut prerelease = ok.clone();
    prerelease.version = "0.7.8-rc.1".into();
    assert!(validate_request(&prerelease).is_ok());

    for bad_commit in ["", "abc123", &"A".repeat(40), &"g".repeat(40)] {
        let mut req = ok.clone();
        req.commit = bad_commit.into();
        assert_eq!(
            validate_request(&req).unwrap_err().code(),
            error_code::VALIDATION_FAILED,
            "commit {bad_commit:?}"
        );
    }

    for bad_key in ["", "bad key", "../escape", &"a".repeat(129)] {
        let mut req = ok.clone();
        req.idempotency_key = bad_key.into();
        assert_eq!(
            validate_request(&req).unwrap_err().code(),
            error_code::VALIDATION_FAILED,
            "key {bad_key:?}"
        );
    }
}

#[laravel::test(app = crate::testing::testing)]
async fn hub_only_authorization_refuses_wrong_identities_and_non_control_plane_grants(
    app: Application,
) {
    let agent = make_agent(happy_mini_handler("orbit", SIGNED_ZIP));
    let (s, agent) = state_with_agent(&app, agent).await;
    register_mini(&agent, "macos", true, true).await;

    // Seed an external CI runner / operator peer AND grant it node_access to both gateway-host and mini.
    db::access::insert_operator_node("ci-runner", "10.44.0.50", "linux", Utc::now())
        .await
        .expect("insert ci-runner");
    db::access::add_grant("ci-runner", SERVING_NODE, Utc::now())
        .await
        .expect("grant to gateway");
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
        node: SERVING_NODE.into(),
        idempotency_scope: "10.44.0.99 forged".into(),
    };
    let unknown_caller = Caller {
        node: "stranger".into(),
        idempotency_scope: "10.44.0.99 2026-01-01".into(),
    };

    // Even with gateway/mini grants, non-control-plane peers and mini itself are refused.
    for denied in [ci_caller, mini_caller, forged_hub, unknown_caller] {
        let err = sign_release_bytes(
            &s,
            &denied,
            sample_request(ReleaseTarget::AgentStation, "auth-check-1"),
            UNSIGNED_ZIP,
        )
        .await
        .unwrap_err();
        assert_eq!(
            err.code(),
            error_code::CALLER_FORBIDDEN,
            "{denied:?}: {err}"
        );
    }
    assert!(
        agent.runs().is_empty(),
        "refused callers must send no orders"
    );
    assert_eq!(agent.stored_object_count(), 0);
    assert_eq!(crate::testing::operation_count().await, 0);

    // Before any active `gateway`-role node exists, `hub_caller` resolves the serving node.
    let serving = hub_caller(&s).await.expect("hub caller resolves");
    assert_eq!(serving.node, SERVING_NODE);
    assert_eq!(
        serving,
        access::caller(SERVING_IP.into())
            .await
            .expect("lookup")
            .expect("serving caller")
    );

    // An active `gateway`-role node is admitted as Hub control-plane authority and preferred by `hub_caller`.
    db::insert_node("hub-2", "10.44.0.8", &["gateway".into()], Utc::now())
        .await
        .expect("insert hub-2");
    db::access::set_address("hub-2", Some("10.44.0.8"))
        .await
        .expect("set address");
    db::set_role("hub-2", "gateway", "active", Utc::now())
        .await
        .expect("activate gateway role");
    let hub2 = access::caller("10.44.0.8".parse().expect("ip"))
        .await
        .expect("lookup")
        .expect("hub-2 caller");
    assert!(authorize_caller(&s, &hub2).await.is_ok());
    assert_eq!(hub_caller(&s).await.expect("hub-2 caller"), hub2);
}

#[laravel::test(app = crate::testing::testing)]
async fn signing_signs_station_and_commander_with_sealed_order_cleanup_and_replay(
    app: Application,
) {
    let agent = make_agent(happy_mini_handler("orbit", SIGNED_ZIP));
    let (s, agent) = state_with_agent(&app, agent).await;
    register_mini(&agent, "macos", true, true).await;
    let caller = hub_caller(&s).await.expect("hub caller");

    // 1. Agent Station happy path.
    let station_req = sample_request(ReleaseTarget::AgentStation, "station-0.7.8");
    let outcome = sign_release_bytes(&s, &caller, station_req.clone(), UNSIGNED_ZIP)
        .await
        .expect("station signing succeeds");
    let SignOutcome::Signed(signed) = outcome else {
        panic!("expected Signed outcome, got {outcome:?}");
    };
    assert_eq!(signed.operation.status, Status::Succeeded);
    assert_eq!(signed.operation.node, SIGNING_HOST);
    assert_eq!(signed.operation.kind, action::MACOS_APP_SIGN);
    assert_eq!(signed.policy.bundle, ApprovedBundle::Station);
    assert_eq!(signed.receipt.bundle_id, "com.nckrtl.conn-server");
    assert_eq!(signed.receipt.team_id, TRUSTED_TEAM_ID);
    assert!(signed.receipt.signed_helpers.is_empty());
    assert_eq!(signed.receipt.sha256, sha256_hex(SIGNED_ZIP));
    assert_eq!(signed.archive, SIGNED_ZIP);
    assert_eq!(
        agent.stored_object_count(),
        0,
        "both in-bucket and out-bucket objects are cleaned up"
    );

    // Wire order is sealed and neither wire order nor opened params nor SQLite hold artifact bytes.
    let wire_json = serde_json::to_string(&agent.wire_orders()[0].order).expect("wire json");
    let run_json = serde_json::to_string(&agent.runs()[0].params).expect("run json");
    assert!(!wire_json.contains("unsigned-app-bundle"));
    assert!(!run_json.contains("unsigned-app-bundle"));
    assert!(!run_json.contains("signed-app-bundle"));
    crate::testing::assert_operations_hold_none_of(&["unsigned-app-bundle", "signed-app-bundle"])
        .await;

    // 2. Idempotent replay with identical key + input does NOT re-run on mini.
    let replay = sign_release_bytes(&s, &caller, station_req.clone(), UNSIGNED_ZIP)
        .await
        .expect("replay succeeds");
    let SignOutcome::Replayed(replayed) = replay else {
        panic!("expected Replayed outcome, got {replay:?}");
    };
    assert_eq!(replayed.operation.id, signed.operation.id);
    assert_eq!(replayed.receipt.as_ref(), Some(&signed.receipt));
    assert_eq!(agent.runs().len(), 1, "replay must not re-dispatch to mini");
    assert_eq!(agent.stored_object_count(), 0);

    // 3. Reusing the same key with different ZIP bytes, commit, or target conflicts (409).
    let other_zip = b"PK\x03\x04different-unsigned-zip-bytes";
    let mut changed_zip_req = station_req.clone();
    changed_zip_req.expected_input_sha256 = Some(sha256_hex(other_zip));
    let err = sign_release_bytes(&s, &caller, changed_zip_req, other_zip)
        .await
        .unwrap_err();
    assert_eq!(err.code(), "operation.idempotency_conflict");

    let mut changed_commit = station_req.clone();
    changed_commit.commit = OTHER_COMMIT.into();
    let err = sign_release_bytes(&s, &caller, changed_commit, UNSIGNED_ZIP)
        .await
        .unwrap_err();
    assert_eq!(err.code(), "operation.idempotency_conflict");

    let mut changed_target = station_req;
    changed_target.target = ReleaseTarget::Commander;
    let err = sign_release_bytes(&s, &caller, changed_target, UNSIGNED_ZIP)
        .await
        .unwrap_err();
    assert_eq!(err.code(), "operation.idempotency_conflict");
    assert_eq!(agent.runs().len(), 1, "conflicts must not dispatch to mini");

    // 4. Commander happy path verifies both approved nested helpers.
    let commander_req = sample_request(ReleaseTarget::Commander, "commander-0.7.8");
    let SignOutcome::Signed(commander) =
        sign_release_bytes(&s, &caller, commander_req, UNSIGNED_ZIP)
            .await
            .expect("commander signing succeeds")
    else {
        panic!("expected Signed outcome for commander");
    };
    assert_eq!(commander.receipt.bundle, ApprovedBundle::ConnGpui);
    assert_eq!(commander.receipt.bundle_id, "com.nckrtl.conn");
    assert_eq!(
        commander.receipt.signed_helpers,
        vec![
            ApprovedHelper::ConnBrowserPanel,
            ApprovedHelper::ConnDatabaseHelper,
        ]
    );
    assert_eq!(agent.runs().len(), 2);
    assert_eq!(agent.stored_object_count(), 0);
}

#[laravel::test(app = crate::testing::testing)]
async fn input_digest_mismatch_and_non_zip_refuse_and_clean_up_before_dispatch(app: Application) {
    let agent = make_agent(happy_mini_handler("orbit", SIGNED_ZIP));
    let (s, agent) = state_with_agent(&app, agent).await;
    register_mini(&agent, "macos", true, true).await;
    let caller = hub_caller(&s).await.expect("hub caller");

    // Wrong expected input digest: staged object is deleted immediately, zero orders sent.
    let mut bad_digest = sample_request(ReleaseTarget::AgentStation, "bad-input-sha");
    bad_digest.expected_input_sha256 = Some(sha256_hex(b"not-the-same-bytes"));
    let err = sign_release_bytes(&s, &caller, bad_digest, UNSIGNED_ZIP)
        .await
        .unwrap_err();
    assert_eq!(err.code(), error_code::INPUT_MISMATCH);
    assert_eq!(agent.runs().len(), 0);
    assert_eq!(agent.stored_object_count(), 0);
    assert_eq!(crate::testing::operation_count().await, 0);

    // Non-ZIP input is refused before staging or dispatch.
    let mut non_zip = sample_request(ReleaseTarget::AgentStation, "non-zip");
    non_zip.expected_input_sha256 = None;
    let err = sign_release_bytes(&s, &caller, non_zip, b"not-a-zip-archive")
        .await
        .unwrap_err();
    assert_eq!(err.code(), error_code::ARCHIVE_INVALID);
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
        ("wrong-bundle", json!({"bundle": "orbit"})),
        (
            "wrong-bundle-id",
            json!({"bundle_id": "com.nckrtl.conn.dev"}),
        ),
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
            sample_request(ReleaseTarget::AgentStation, &format!("bad-receipt-{case}")),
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
async fn output_digest_mismatch_and_agent_failure_clean_up_and_replay_failed_operation(
    app: Application,
) {
    let mode: Arc<Mutex<&'static str>> = Arc::new(Mutex::new("mismatch"));
    let mode_cb = Arc::clone(&mode);
    let agent = make_agent(move |agent, node, order| {
        let out_bucket = object::out_bucket("orbit", node);
        match *mode_cb.lock().expect("mode") {
            "mismatch" => {
                // Agent uploads tampered bytes while claiming SIGNED_ZIP's digest in the receipt.
                agent.put_object(
                    &out_bucket,
                    order.output_object.as_str(),
                    b"PK\x03\x04tampered-signed-bytes".to_vec(),
                );
                let receipt = AppSignReceipt {
                    bundle: order.bundle,
                    bundle_id: order.expected_bundle_id.clone(),
                    team_id: TRUSTED_TEAM_ID.into(),
                    signed_helpers: order.helpers.clone(),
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
                // Agent returns receipt without writing output object.
                let receipt = AppSignReceipt {
                    bundle: order.bundle,
                    bundle_id: order.expected_bundle_id.clone(),
                    team_id: TRUSTED_TEAM_ID.into(),
                    signed_helpers: order.helpers.clone(),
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
    let req = sample_request(ReleaseTarget::AgentStation, "out-mismatch-1");
    let err = sign_release_bytes(&s, &caller, req.clone(), UNSIGNED_ZIP)
        .await
        .unwrap_err();
    assert_eq!(err.code(), error_code::OUTPUT_MISMATCH);
    let SignError::OperationFailed { operation, .. } = err else {
        panic!("expected OperationFailed");
    };
    assert_eq!(operation.status, Status::Failed);
    assert_eq!(agent.stored_object_count(), 0);

    // Replaying the failed idempotency key returns the stored failed Operation without re-running.
    let SignOutcome::Replayed(replayed) = sign_release_bytes(&s, &caller, req, UNSIGNED_ZIP)
        .await
        .expect("replay returns failed op")
    else {
        panic!("expected Replayed");
    };
    assert_eq!(replayed.operation.id, operation.id);
    assert_eq!(replayed.operation.status, Status::Failed);
    assert!(replayed.receipt.is_none());
    assert_eq!(agent.runs().len(), 1);

    // 2. Missing output object fails cleanly and removes input object.
    *mode.lock().expect("mode") = "missing";
    let err = sign_release_bytes(
        &s,
        &caller,
        sample_request(ReleaseTarget::AgentStation, "out-missing-1"),
        UNSIGNED_ZIP,
    )
    .await
    .unwrap_err();
    assert_eq!(err.code(), error_code::OUTPUT_UNAVAILABLE);
    assert_eq!(agent.stored_object_count(), 0);

    // 3. Agent failure preserves error code and cleans up both in and partial out objects.
    *mode.lock().expect("mode") = "fail";
    let err = sign_release_bytes(
        &s,
        &caller,
        sample_request(ReleaseTarget::AgentStation, "agent-fail-1"),
        UNSIGNED_ZIP,
    )
    .await
    .unwrap_err();
    assert_eq!(err.code(), error_code::IDENTITY_UNAVAILABLE);
    assert_eq!(agent.stored_object_count(), 0);
}

#[laravel::test(app = crate::testing::testing)]
async fn refuses_offline_or_non_macos_mini_and_busy_signing_lock(app: Application) {
    let agent = make_agent(happy_mini_handler("orbit", SIGNED_ZIP));
    let (s, agent) = state_with_agent(&app, agent).await;
    let caller = hub_caller(&s).await.expect("hub caller");

    // Missing mini node.
    let err = sign_release_bytes(
        &s,
        &caller,
        sample_request(ReleaseTarget::AgentStation, "mini-missing"),
        UNSIGNED_ZIP,
    )
    .await
    .unwrap_err();
    assert_eq!(err.code(), "node.not_found");

    // Non-macOS mini node is refused.
    register_mini(&agent, "linux", true, true).await;
    let err = sign_release_bytes(
        &s,
        &caller,
        sample_request(ReleaseTarget::AgentStation, "mini-linux"),
        UNSIGNED_ZIP,
    )
    .await
    .unwrap_err();
    assert_eq!(err.code(), error_code::HOST_REFUSED);

    // Switch mini to macOS but offline.
    db::sql("UPDATE nodes SET platform = 'macos' WHERE name = ?1")
        .expect("update mini")
        .bind(SIGNING_HOST)
        .update()
        .await
        .expect("update");
    s.presence.forget(SIGNING_HOST);
    let err = sign_release_bytes(
        &s,
        &caller,
        sample_request(ReleaseTarget::AgentStation, "mini-offline"),
        UNSIGNED_ZIP,
    )
    .await
    .unwrap_err();
    assert_eq!(err.code(), "node.offline");

    // Online macOS mini, but MacosSigning lock is already held.
    crate::presence::test_heartbeat(SIGNING_HOST, Utc::now())
        .await
        .expect("heartbeat");
    let _busy = s
        .locks
        .try_claim([Key::new(ResourceKind::MacosSigning, SIGNING_HOST)])
        .expect("claim lock");
    let err = sign_release_bytes(
        &s,
        &caller,
        sample_request(ReleaseTarget::AgentStation, "mini-busy"),
        UNSIGNED_ZIP,
    )
    .await
    .unwrap_err();
    assert_eq!(err.code(), "operation.target_busy");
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

    let req = sample_request(ReleaseTarget::AgentStation, "file-sign-1");
    let SignOutcome::Signed(signed) =
        sign_release_to_path(&s, &caller, req.clone(), &input_path, &output_path)
            .await
            .expect("file sign succeeds")
    else {
        panic!("expected Signed");
    };
    assert_eq!(std::fs::read(&output_path).expect("read out"), SIGNED_ZIP);
    assert_eq!(
        std::fs::read_to_string(&sidecar_path).expect("read sidecar"),
        format!(
            "{}  conn-server-0.7.8-macos-arm64.zip\n",
            signed.receipt.sha256
        )
    );

    // Refuses overwriting an existing signed output path.
    let err = sign_release_to_path(
        &s,
        &caller,
        sample_request(ReleaseTarget::AgentStation, "file-sign-2"),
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
