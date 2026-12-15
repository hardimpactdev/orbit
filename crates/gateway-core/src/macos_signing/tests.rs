use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use axum::http::StatusCode;
use chrono::Utc;
use data_encoding::HEXLOWER;
use laravel::Application;
use orbit_proto::macos_signing::{
    ACTION_TIMEOUT, AppSignOrder, AppSignReceipt, ApprovedBundle, ApprovedHelper, OutputObjectRef,
    SIGNING_HOST, Sha256Hex, TRANSFER_TIMEOUT, TRUSTED_TEAM_ID,
};
use orbit_proto::{ActionError, action, object};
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

fn approved_station(bytes: &[u8]) -> ApprovedRelease {
    ApprovedRelease::new(
        ReleaseTarget::AgentStation,
        APPROVED_REPOSITORY,
        "0.7.8",
        SAMPLE_COMMIT,
        sha256_hex(bytes),
    )
    .expect("valid approved Agent Station release")
}

fn sample_request(key: &str) -> SignReleaseRequest {
    SignReleaseRequest::new(approved_station(UNSIGNED_ZIP), key).expect("valid request")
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
fn narrow_static_policies_keep_station_operable_and_refuse_commander_execution() {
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
    assert_eq!(station.source_commit_plist_key(), "ConnServerCommit");
    assert!(station.helpers.is_empty());
    assert!(station.is_release_signing_enabled());
    assert!(ReleaseTarget::AgentStation.is_release_signing_enabled());
    station.verify_requirements().expect("station policy valid");
    assert_eq!(
        station.designated_requirement(),
        r#"anchor apple generic and identifier "com.nckrtl.conn-server" and certificate 1[field.1.2.840.113635.100.6.2.6] exists and certificate leaf[field.1.2.840.113635.100.6.1.13] exists and certificate leaf[subject.OU] = "9SVJ4SYB9B""#
    );

    // Commander schema is retained for unsigned preparation, but release signing execution is
    // explicitly refused pending owner decision (no weakened entitlements or library validation).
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
    assert_eq!(commander.source_commit_plist_key(), "OrbitSourceCommit");
    assert!(!commander.is_release_signing_enabled());
    assert!(!ReleaseTarget::Commander.is_release_signing_enabled());
    assert_eq!(
        commander.helpers,
        &[
            ApprovedHelper::ConnBrowserPanel,
            ApprovedHelper::ConnDatabaseHelper,
        ]
    );
    commander
        .verify_requirements()
        .expect("commander policy retains strict Developer ID requirements");

    let err = ApprovedRelease::new(
        ReleaseTarget::Commander,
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
fn release_binding_refuses_unapproved_repo_commander_bad_version_commit_and_key() {
    let digest = sha256_hex(UNSIGNED_ZIP);

    let ok = ApprovedRelease::new(
        ReleaseTarget::AgentStation,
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
        ReleaseTarget::AgentStation,
        "evil/orbit",
        "0.7.8",
        SAMPLE_COMMIT,
        digest.clone(),
    )
    .unwrap_err();
    assert_eq!(wrong_repo.code(), error_code::POLICY_VIOLATION);

    for bad_version in ["", "v0.7.8", "0.7", "01.2.3", "0.7.8+meta", "0.7.8-"] {
        let err = ApprovedRelease::new(
            ReleaseTarget::AgentStation,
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
            ReleaseTarget::AgentStation,
            APPROVED_REPOSITORY,
            "0.7.8-rc.1",
            SAMPLE_COMMIT,
            digest.clone(),
        )
        .is_ok()
    );

    for bad_commit in ["", "abc123", &"A".repeat(40), &"g".repeat(40)] {
        let err = ApprovedRelease::new(
            ReleaseTarget::AgentStation,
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
async fn station_signing_sends_release_metadata_cleans_objects_and_rejects_repeats_with_non_2xx(
    app: Application,
) {
    let agent = make_agent(happy_mini_handler("orbit", SIGNED_ZIP));
    let (s, agent) = state_with_agent(&app, agent).await;
    register_mini(&agent, "macos", true, true).await;
    let caller = hub_caller(&s).await.expect("hub caller");

    // 1. Agent Station happy path.
    let station_req = sample_request("station-0.7.8");
    let signed = sign_release_bytes(&s, &caller, station_req.clone(), UNSIGNED_ZIP)
        .await
        .expect("station signing succeeds");
    assert_eq!(signed.operation.status, Status::Succeeded);
    assert_eq!(signed.operation.node, SIGNING_HOST);
    assert_eq!(signed.operation.kind, action::MACOS_APP_SIGN);
    assert_eq!(signed.policy.bundle, ApprovedBundle::Station);
    assert_eq!(signed.receipt.bundle_id, "com.nckrtl.conn-server");
    assert_eq!(signed.receipt.team_id, TRUSTED_TEAM_ID);
    assert!(signed.receipt.signed_helpers.is_empty());
    assert_eq!(signed.receipt.sha256, sha256_hex(SIGNED_ZIP));
    assert_eq!(signed.archive, SIGNED_ZIP);
    assert_eq!(agent.stored_object_count(), 0);

    // Order carries exact release_version and source_commit; no raw archive bytes appear anywhere.
    let sent_order: AppSignOrder =
        serde_json::from_value(agent.runs()[0].params.clone()).expect("sent AppSignOrder");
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
    let err = sign_release_bytes(&s, &caller, station_req.clone(), UNSIGNED_ZIP)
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
    let changed_zip_req = SignReleaseRequest::new(approved_station(other_zip), "station-0.7.8")
        .expect("valid changed zip req");
    let err = sign_release_bytes(&s, &caller, changed_zip_req, other_zip)
        .await
        .unwrap_err();
    assert_eq!(err.code(), "operation.idempotency_conflict");
    assert_eq!(err.http_status(), StatusCode::CONFLICT);

    let changed_commit_release = ApprovedRelease::new(
        ReleaseTarget::AgentStation,
        APPROVED_REPOSITORY,
        "0.7.8",
        OTHER_COMMIT,
        sha256_hex(UNSIGNED_ZIP),
    )
    .expect("valid release");
    let err = sign_release_bytes(
        &s,
        &caller,
        SignReleaseRequest::new(changed_commit_release, "station-0.7.8").expect("req"),
        UNSIGNED_ZIP,
    )
    .await
    .unwrap_err();
    assert_eq!(err.code(), "operation.idempotency_conflict");

    let changed_version_release = ApprovedRelease::new(
        ReleaseTarget::AgentStation,
        APPROVED_REPOSITORY,
        "0.7.9",
        SAMPLE_COMMIT,
        sha256_hex(UNSIGNED_ZIP),
    )
    .expect("valid release");
    let err = sign_release_bytes(
        &s,
        &caller,
        SignReleaseRequest::new(changed_version_release, "station-0.7.8").expect("req"),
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
        let err = sign_release_bytes(&s, &caller, station_req.clone(), UNSIGNED_ZIP)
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
        ReleaseTarget::AgentStation,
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
        ReleaseTarget::AgentStation,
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
        ("wrong-bundle-conn-gpui", json!({"bundle": "conn_gpui"})),
        ("out-of-scope-bundle", json!({"bundle": "orbit"})),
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

    // 2. Gateway restart recovery (`operations::resume`) marks a running signing Operation failed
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
