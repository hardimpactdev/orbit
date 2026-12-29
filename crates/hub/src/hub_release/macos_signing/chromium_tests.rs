use std::fs::{self, Permissions};
use std::path::Path;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;

use chrono::{TimeDelta, Utc};
use data_encoding::HEXLOWER;
use laravel::Application;
use orbit_hub_core::db::{self, activities, idempotency as idb, tools};
use orbit_hub_core::macos_signing::{
    APPROVED_REPOSITORY, ApprovedChromiumRelease, SigningTimeouts, error_code, hub_caller,
};
use orbit_proto::macos_signing::{
    CEF_ASSET_NAME, CEF_FRAMEWORK_IDENTIFIER, CEF_FRAMEWORK_NAME, CEF_FRAMEWORK_NATIVE_IDENTIFIERS,
    CEF_PLATFORM, CEF_RELEASE_TAG, CEF_VERSION, ChromiumSignReceipt, MACOS_APP_SIGN_CAPABILITY,
    OutputObjectRef, Sha256Hex, SignOrder,
};
use orbit_proto::state::KnownRoles;
use orbit_proto::{action, object};

const SIGNING_HOST: &str = "signer-mac";
const TRUSTED_TEAM_ID: &str = "TEAMID1234";
use sha2::Sha256;

use super::*;
use crate::api::tests::{record_serving, state};
use crate::bus::{Bus, fake::Agent};
use crate::github::release::{
    ChromiumDiscovery, ChromiumInspection, ChromiumPinFile, ChromiumPinPolicy,
    ChromiumPublishError, DownloadedUpstreamTarball, ExistingChromiumRelease,
    PublishedChromiumAsset, VerifiedChromiumRelease,
};

const OLD_AGENT: &str = "1111111111111111111111111111111111111111";
const PIN_COMMIT: &str = "2222222222222222222222222222222222222222";
const NEWER_COMMIT: &str = "3333333333333333333333333333333333333333";
const BINARY_DIGEST: &str = "4444444444444444444444444444444444444444444444444444444444444444";
const WRONG_DIGEST: &str = "9999999999999999999999999999999999999999999999999999999999999999";
const SYNTHETIC_UPSTREAM_TAR_BZ2: &[u8] = b"BZh91AY&SYsynthetic-pinned-cef-upstream-tar-bz2";
const SIGNED_CHROMIUM_ZIP: &[u8] = b"PK\x03\x04signed-conn-cef-macos-arm64-zip-payload";

fn sha256_hex(bytes: &[u8]) -> Sha256Hex {
    Sha256Hex::parse(&HEXLOWER.encode(&Sha256::digest(bytes))).expect("valid sha256")
}

fn synthetic_policy() -> ChromiumPinPolicy {
    ChromiumPinPolicy {
        cef_version: CEF_VERSION.into(),
        platform: CEF_PLATFORM.into(),
        upstream_sha256: sha256_hex(SYNTHETIC_UPSTREAM_TAR_BZ2).as_str().to_owned(),
        upstream_bytes: SYNTHETIC_UPSTREAM_TAR_BZ2.len() as u64,
        release_tag: CEF_RELEASE_TAG.into(),
        asset_name: CEF_ASSET_NAME.into(),
    }
}

fn build_test_release(commit: String) -> Result<ApprovedChromiumRelease, SignError> {
    ApprovedChromiumRelease::with_test_upstream(
        commit,
        sha256_hex(SYNTHETIC_UPSTREAM_TAR_BZ2),
        SYNTHETIC_UPSTREAM_TAR_BZ2.len() as u64,
    )
}

fn verified_inspection(policy: &ChromiumPinPolicy) -> ChromiumInspection {
    ChromiumInspection {
        branch_head: NEWER_COMMIT.into(),
        main_commits: vec![NEWER_COMMIT.into(), PIN_COMMIT.into(), OLD_AGENT.into()],
        discovery: ChromiumDiscovery::Candidate(VerifiedChromiumRelease {
            repository: APPROVED_REPOSITORY.into(),
            repository_id: 42,
            source_commit: PIN_COMMIT.into(),
            workflow_path: ".github/workflows/ci.yml".into(),
            run_id: 8001,
            run_number: 400,
            run_attempt: 1,
            checks_verdict_job_id: 80011,
            required_checks_job_id: 80012,
            pin: ChromiumPinFile {
                cef_version: policy.cef_version.clone(),
                platform: policy.platform.clone(),
                upstream_sha256: policy.upstream_sha256.clone(),
                upstream_bytes: policy.upstream_bytes,
            },
        }),
    }
}

fn write_staged_upstream(dir: &Path) -> DownloadedUpstreamTarball {
    let mut file = tempfile::NamedTempFile::new_in(dir).expect("create upstream temp");
    file.write_all(SYNTHETIC_UPSTREAM_TAR_BZ2)
        .expect("write upstream bytes");
    file.as_file().sync_all().expect("sync upstream temp");
    DownloadedUpstreamTarball {
        file,
        bytes: SYNTHETIC_UPSTREAM_TAR_BZ2.len() as u64,
        sha256: sha256_hex(SYNTHETIC_UPSTREAM_TAR_BZ2),
    }
}

fn private_test_db_dir() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().expect("create private temp dir");
    fs::set_permissions(dir.path(), Permissions::from_mode(0o700)).expect("chmod 0700");
    let db_path = dir.path().join("orbit.db");
    (dir, db_path)
}

fn fast_timeouts() -> SigningTimeouts {
    SigningTimeouts {
        transfer: Duration::from_secs(5),
        operation: Duration::from_secs(10),
        cleanup: Duration::from_secs(2),
    }
}

fn make_chromium_agent(
    calls: Arc<AtomicUsize>,
    fail_before_success: Option<&'static str>,
) -> Arc<Agent> {
    let slot: Arc<Mutex<Option<Arc<Agent>>>> = Arc::new(Mutex::new(None));
    let slot_cb = Arc::clone(&slot);
    let agent = Agent::new_with_node(move |node, kind, params| {
        assert_eq!(node, SIGNING_HOST);
        assert_eq!(kind, action::MACOS_APP_SIGN);
        let n = calls.fetch_add(1, Ordering::SeqCst);
        if let Some(code) = fail_before_success
            && n == 0
        {
            return Err(orbit_proto::ActionError::coded(
                code,
                format!("simulated {code} on mini"),
            ));
        }
        let order: SignOrder = serde_json::from_value(params.clone()).expect("valid SignOrder");
        let SignOrder::Chromium(cef_order) = order else {
            panic!("expected SignOrder::Chromium, got {order:?}");
        };
        let agent = slot_cb
            .lock()
            .expect("agent slot")
            .clone()
            .expect("agent installed");
        let out_bucket = object::out_bucket("orbit", node);
        agent.put_object(
            &out_bucket,
            cef_order.output_object.as_str(),
            SIGNED_CHROMIUM_ZIP.to_vec(),
        );
        let receipt = ChromiumSignReceipt {
            chromium: cef_order.chromium,
            cef_version: cef_order.cef_version,
            platform: cef_order.platform,
            package_root_name: format!("conn-cef-{CEF_VERSION}-{CEF_PLATFORM}"),
            framework_name: CEF_FRAMEWORK_NAME.into(),
            identifier: CEF_FRAMEWORK_IDENTIFIER.into(),
            team_id: TRUSTED_TEAM_ID.into(),
            signed_identifiers: CEF_FRAMEWORK_NATIVE_IDENTIFIERS
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
            upstream_sha256: cef_order.input.sha256,
            sha256: sha256_hex(SIGNED_CHROMIUM_ZIP),
            bytes: SIGNED_CHROMIUM_ZIP.len() as u64,
            output: OutputObjectRef {
                bucket: out_bucket,
                object: cef_order.output_object,
            },
        };
        Ok(serde_json::to_value(receipt).expect("serialize chromium receipt"))
    });
    *slot.lock().expect("agent slot") = Some(Arc::clone(&agent));
    agent
}

async fn register_mini(
    app_state: &AppState,
    online: bool,
    running_sha: Option<&str>,
    running_digest: Option<&str>,
    tool_sha: Option<&str>,
    confirmed_digest: Option<&str>,
) {
    let now = Utc::now();
    db::insert_node(SIGNING_HOST, "mini.local", &[], now)
        .await
        .expect("insert mini");
    db::sql("UPDATE nodes SET platform = 'macos', agent = 1, version = '0.1.0' WHERE name = ?1")
        .expect("update mini platform")
        .bind(SIGNING_HOST)
        .update()
        .await
        .expect("execute mini update");
    let seal_key = app_state
        .bus
        .agent()
        .map(|agent| agent.seal_key(SIGNING_HOST))
        .unwrap_or_else(|| "a".repeat(64));
    db::record_seal_key(SIGNING_HOST, &seal_key)
        .await
        .expect("record mini seal key");
    // The fake agent names its buckets by the node's name, as an agent from before the identities does.
    db::node_wire::test_legacy(SIGNING_HOST, None).await;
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
    if online {
        let mut beat = crate::presence::test_beat(SIGNING_HOST);
        beat.version = "0.1.0".into();
        beat.seal_key = seal_key;
        beat.runtime_version = running_sha.map(str::to_owned);
        beat.sha256 = running_digest.map(str::to_owned);
        app_state.presence.test_put(beat, now);
    }
    if let Some(sha) = tool_sha {
        let release = tools::Release {
            url: format!(
                "https://hub.orbit/api/v1/hub/agent-assets/{sha}/download?platform=darwin-arm64"
            ),
            sha256: "a".repeat(64),
            source: "orbit-agent".into(),
            unit: None,
            manifest: None,
        };
        let tool = tools::find(SIGNING_HOST, tools::ORBIT_MANAGER, tools::AGENT_PACKAGE)
            .await
            .expect("find mini agent tool")
            .expect("core agent tool exists");
        tools::set_intent(tool.id, Some(sha), None, Some(&release), "installed", now)
            .await
            .expect("set mini agent intent");
        tools::set_installed(tool.id, Some(sha), confirmed_digest, now)
            .await
            .expect("mark mini agent installed");
    }
}

#[laravel::test(app = crate::app::testing)]
async fn end_to_end_chromium_sign_retain_publish_verify_and_zero_api_steady_state(
    app: Application,
) {
    record_serving().await;
    let (_dir, db_path) = private_test_db_dir();
    let mini_calls = Arc::new(AtomicUsize::new(0));
    let agent = make_chromium_agent(Arc::clone(&mini_calls), None);

    let mut app_state = (*state(&app).await).clone();
    app_state.bus = Arc::new(
        Bus::new(app_state.nats.clone(), &app_state.subject_prefix).with_agent(Arc::clone(&agent)),
    );
    // Mini is already running NEWER_COMMIT (safe descendant of PIN_COMMIT on main).
    register_mini(
        &app_state,
        true,
        Some(NEWER_COMMIT),
        Some(BINARY_DIGEST),
        Some(NEWER_COMMIT),
        Some(BINARY_DIGEST),
    )
    .await;

    let policy = synthetic_policy();
    let inspection = verified_inspection(&policy);
    let published_uploads = Arc::new(AtomicUsize::new(0));
    let public_verifies = Arc::new(AtomicUsize::new(0));

    let pub_cb = Arc::clone(&published_uploads);
    let ver_cb = Arc::clone(&public_verifies);
    let public_url = policy.public_download_url();
    let outcome = reconcile_with_release_builder(
        &app_state,
        &db_path,
        Some(NEWER_COMMIT),
        &policy,
        fast_timeouts(),
        RecoveryPolicy::default(),
        || async { Ok(true) },
        build_test_release,
        || {
            let insp = inspection.clone();
            async move { Ok(insp) }
        },
        |dir| {
            let dir = dir.to_path_buf();
            async move { Ok(write_staged_upstream(&dir)) }
        },
        || async { Ok(ExistingChromiumRelease::MissingRelease) },
        move |commit, bytes| {
            assert_eq!(commit, PIN_COMMIT);
            assert_eq!(bytes, SIGNED_CHROMIUM_ZIP);
            pub_cb.fetch_add(1, Ordering::SeqCst);
            let url = public_url.clone();
            async move {
                Ok(PublishedChromiumAsset {
                    release_id: 300,
                    asset_id: 500,
                    asset_name: CEF_ASSET_NAME.into(),
                    size: SIGNED_CHROMIUM_ZIP.len() as u64,
                    browser_download_url: url,
                    already_existed: false,
                })
            }
        },
        move |sha, bytes| {
            assert_eq!(sha, sha256_hex(SIGNED_CHROMIUM_ZIP));
            assert_eq!(bytes, SIGNED_CHROMIUM_ZIP.len() as u64);
            ver_cb.fetch_add(1, Ordering::SeqCst);
            async move { Ok(()) }
        },
    )
    .await
    .unwrap();

    assert_eq!(outcome, ReconcileOutcome::Idle);
    assert_eq!(mini_calls.load(Ordering::SeqCst), 1);
    assert_eq!(published_uploads.load(Ordering::SeqCst), 1);
    assert_eq!(public_verifies.load(Ordering::SeqCst), 1);

    // Verify private metadata persisted cleanly with 0600 permissions for downstream consumers.
    let policy = synthetic_policy();
    let meta = read_verified_chromium_metadata(&db_path, &policy)
        .unwrap()
        .expect("verified Chromium metadata persisted");
    assert_eq!(meta.cef_version, CEF_VERSION);
    assert_eq!(meta.platform, CEF_PLATFORM);
    assert_eq!(meta.release_tag, CEF_RELEASE_TAG);
    assert_eq!(meta.asset_name, CEF_ASSET_NAME);
    assert_eq!(
        meta.public_url,
        "https://github.com/hardimpactdev/orbit/releases/download/cef-156.0.26-g8ea0c73/conn-cef-macos-arm64.zip"
    );
    assert_eq!(meta.signed_sha256, sha256_hex(SIGNED_CHROMIUM_ZIP).as_str());
    assert_eq!(meta.signed_bytes, SIGNED_CHROMIUM_ZIP.len() as u64);

    // Verify the REAL SQLite Operation written by `sign_artifact_retained_with_timeouts` matches
    // every persisted field checked by `resolve_verified_published_cef_binding` (only the final
    // `SignedCefRuntimeBinding::new` byte-floor check rejects the tiny 41-byte synthetic ZIP).
    let hub = hub_caller(&app_state).await.unwrap();
    let op = db::get_operation(meta.operation_id)
        .await
        .unwrap()
        .expect("real Chromium operation in SQLite");
    assert_eq!(op.input["policy"], "chromium-cef-arm64");
    assert_eq!(op.input["retained"], true);
    assert_eq!(op.input["input"]["sha256"], policy.upstream_sha256);
    assert_eq!(op.input["input"]["bytes"], policy.upstream_bytes);
    let op_res = op.result.as_ref().expect("real Chromium operation result");
    assert_eq!(op_res["policy"], "chromium-cef-arm64");
    assert_eq!(op_res["retained"], true);
    assert_eq!(op_res["input_sha256"], policy.upstream_sha256);
    assert_eq!(op_res["input_bytes"], policy.upstream_bytes);
    assert!(
        op_res["receipt"].get("upstream_bytes").is_none(),
        "ChromiumSignReceipt carries upstream_sha256 only; upstream bytes live on input.input.bytes and result.input_bytes"
    );
    let resolved =
        resolve_verified_published_cef_binding(&db_path, &hub.idempotency_scope, &policy)
            .await
            .unwrap();
    assert!(
        matches!(
            resolved,
            PublishedCefRuntime::Invalid {
                code: error_code::POLICY_VIOLATION,
                ref message,
            } if message.contains("archive_bytes")
        ),
        "real persisted SQLite record must pass all DB/activity/idempotency/input/result/receipt checks and reach only the synthetic ZIP byte floor, got {resolved:?}"
    );

    // Steady-state tick (or subsequent Conn/Orbit app changes) MUST make ZERO GitHub API calls,
    // ZERO upstream downloads, ZERO mini calls, and ZERO publish calls!
    let outcome = reconcile_with_release_builder(
        &app_state,
        &db_path,
        Some(NEWER_COMMIT),
        &policy,
        fast_timeouts(),
        RecoveryPolicy::default(),
        || async { Ok(true) },
        build_test_release,
        || async { panic!("steady-state Chromium tick must not call GitHub CI API") },
        |_| async { panic!("steady-state Chromium tick must not download upstream") },
        || async { panic!("steady-state Chromium tick must not inspect GitHub release") },
        |_, _| async { panic!("steady-state Chromium tick must not publish") },
        |_, _| async { panic!("steady-state Chromium tick must not verify public download") },
    )
    .await
    .unwrap();
    assert_eq!(outcome, ReconcileOutcome::Idle);
    assert_eq!(mini_calls.load(Ordering::SeqCst), 1);
}

#[laravel::test(app = crate::app::testing)]
async fn recovers_missing_upload_from_retained_bytes_without_resigning_and_fails_closed_on_mismatch(
    app: Application,
) {
    record_serving().await;
    let (_dir, db_path) = private_test_db_dir();
    let mini_calls = Arc::new(AtomicUsize::new(0));
    let agent = make_chromium_agent(Arc::clone(&mini_calls), None);

    let mut app_state = (*state(&app).await).clone();
    app_state.bus = Arc::new(
        Bus::new(app_state.nats.clone(), &app_state.subject_prefix).with_agent(Arc::clone(&agent)),
    );
    register_mini(
        &app_state,
        true,
        Some(PIN_COMMIT),
        Some(BINARY_DIGEST),
        Some(PIN_COMMIT),
        Some(BINARY_DIGEST),
    )
    .await;

    let policy = synthetic_policy();
    let inspection = verified_inspection(&policy);

    // 1. Signing succeeds and retains on disk, then GitHub upload fails transiently -> RetryAfter!
    let outcome = reconcile_with_release_builder(
        &app_state,
        &db_path,
        Some(PIN_COMMIT),
        &policy,
        fast_timeouts(),
        RecoveryPolicy::default(),
        || async { Ok(true) },
        build_test_release,
        || {
            let insp = inspection.clone();
            async move { Ok(insp) }
        },
        |dir| {
            let dir = dir.to_path_buf();
            async move { Ok(write_staged_upstream(&dir)) }
        },
        || async { Ok(ExistingChromiumRelease::MissingRelease) },
        |_, _| async { Err(ChromiumPublishError::Unavailable("502 Bad Gateway".into())) },
        |_, _| async { panic!("must not verify public download after failed upload") },
    )
    .await
    .unwrap();
    assert!(matches!(outcome, ReconcileOutcome::RetryAfter { .. }));
    assert_eq!(mini_calls.load(Ordering::SeqCst), 1);
    assert!(
        read_verified_chromium_metadata(&db_path, &policy)
            .unwrap()
            .is_none()
    );

    // 1b. While the interrupted upload's 0-byte starter asset is still fresh (< 10 min),
    //     reconciliation schedules a transient RetryAfter WITHOUT calling publish/delete or mini!
    let pending_outcome = reconcile_with_release_builder(
        &app_state,
        &db_path,
        Some(PIN_COMMIT),
        &policy,
        fast_timeouts(),
        RecoveryPolicy::default(),
        || async { Ok(true) },
        build_test_release,
        || async { panic!("pending starter recovery must not re-inspect CI") },
        |_| async { panic!("pending starter recovery must not re-download upstream") },
        || async move {
            Ok(ExistingChromiumRelease::PendingStarterAsset {
                release_id: 300,
                asset_id: 501,
            })
        },
        |_, _| async { panic!("must not delete or overwrite a fresh/concurrent starter asset") },
        |_, _| async { unreachable!() },
    )
    .await
    .unwrap();
    assert!(matches!(
        pending_outcome,
        ReconcileOutcome::RetryAfter { .. }
    ));
    assert_eq!(mini_calls.load(Ordering::SeqCst), 1, "must NEVER re-sign");

    // 2. Once the starter asset is definitively stale, recovers strictly from verified retained
    //    bytes on disk — ZERO CI inspection, ZERO upstream download, ZERO mini call!
    let published_uploads = Arc::new(AtomicUsize::new(0));
    let pub_cb = Arc::clone(&published_uploads);
    let url = policy.public_download_url();
    let outcome = reconcile_with_release_builder(
        &app_state,
        &db_path,
        Some(PIN_COMMIT),
        &policy,
        fast_timeouts(),
        RecoveryPolicy::default(),
        || async { Ok(true) },
        build_test_release,
        || async { panic!("retained recovery must not re-inspect CI") },
        |_| async { panic!("retained recovery must not re-download upstream") },
        || {
            async move {
                Ok(ExistingChromiumRelease::StaleStarterAsset {
                    release_id: 300,
                    asset_id: 501,
                    upload_url: "https://uploads.github.com/repos/hardimpactdev/orbit/releases/300/assets{?name,label}".into(),
                })
            }
        },
        move |_, bytes| {
            assert_eq!(bytes, SIGNED_CHROMIUM_ZIP);
            pub_cb.fetch_add(1, Ordering::SeqCst);
            let url = url.clone();
            async move {
                Ok(PublishedChromiumAsset {
                    release_id: 300,
                    asset_id: 500,
                    asset_name: CEF_ASSET_NAME.into(),
                    size: SIGNED_CHROMIUM_ZIP.len() as u64,
                    browser_download_url: url,
                    already_existed: false,
                })
            }
        },
        |_, _| async { Ok(()) },
    )
    .await
    .unwrap();
    assert_eq!(outcome, ReconcileOutcome::Idle);
    assert_eq!(mini_calls.load(Ordering::SeqCst), 1, "must NEVER re-sign");
    assert_eq!(published_uploads.load(Ordering::SeqCst), 1);
    assert!(
        read_verified_chromium_metadata(&db_path, &policy)
            .unwrap()
            .is_some()
    );

    // 3. Remove metadata & published activity to test existing GitHub asset mismatch failing closed
    //    without overwriting or requesting a write token!
    fs::remove_file(metadata_path(&db_path, &policy).unwrap()).unwrap();
    db::sql("DELETE FROM activities WHERE command = ?1")
        .unwrap()
        .bind(AUDIT_COMMAND)
        .update()
        .await
        .unwrap();

    let outcome = reconcile_with_release_builder(
        &app_state,
        &db_path,
        Some(PIN_COMMIT),
        &policy,
        fast_timeouts(),
        RecoveryPolicy::default(),
        || async { Ok(true) },
        build_test_release,
        || async { panic!("retained asset check must not re-inspect CI") },
        |_| async { panic!("retained asset check must not re-download upstream") },
        || {
            let url = policy.public_download_url();
            async move {
                Ok(ExistingChromiumRelease::AssetPresent {
                    release_id: 300,
                    asset_id: 500,
                    size: SIGNED_CHROMIUM_ZIP.len() as u64,
                    browser_download_url: url,
                })
            }
        },
        |_, _| async { panic!("MUST NEVER reupload/overwrite an existing GitHub release asset!") },
        |expected_sha, expected_bytes| async move {
            Err(ChromiumPublishError::PublishedAssetMismatch {
                expected_sha256: expected_sha.as_str().to_owned(),
                actual_sha256: "f".repeat(64),
                expected_bytes,
                actual_bytes: expected_bytes,
            })
        },
    )
    .await
    .unwrap();
    assert_eq!(outcome, ReconcileOutcome::Idle);
    assert_eq!(mini_calls.load(Ordering::SeqCst), 1);
    assert!(
        read_verified_chromium_metadata(&db_path, &policy)
            .unwrap()
            .is_none(),
        "mismatching GitHub bytes must NEVER be persisted as trusted"
    );

    // Subsequent tick after terminal mismatch must NOT re-scan or reupload!
    let outcome = reconcile_with_release_builder(
        &app_state,
        &db_path,
        Some(PIN_COMMIT),
        &policy,
        fast_timeouts(),
        RecoveryPolicy::default(),
        || async { Ok(true) },
        build_test_release,
        || async { panic!("terminal mismatch must not re-scan CI") },
        |_| async { panic!("terminal mismatch must not download upstream") },
        || async { panic!("terminal mismatch must not re-inspect release") },
        |_, _| async { panic!("terminal mismatch must not publish") },
        |_, _| async { panic!("terminal mismatch must not re-verify") },
    )
    .await
    .unwrap();
    assert_eq!(outcome, ReconcileOutcome::Idle);
}

#[laravel::test(app = crate::app::testing)]
async fn guards_fresh_mini_readiness_without_spending_key_and_recovers_session_unavailable(
    app: Application,
) {
    record_serving().await;
    let (_dir, db_path) = private_test_db_dir();
    let mini_calls = Arc::new(AtomicUsize::new(0));
    let agent = make_chromium_agent(
        Arc::clone(&mini_calls),
        Some(error_code::SESSION_UNAVAILABLE),
    );

    let mut app_state = (*state(&app).await).clone();
    app_state.bus = Arc::new(
        Bus::new(app_state.nats.clone(), &app_state.subject_prefix).with_agent(Arc::clone(&agent)),
    );
    // Start with mini reporting live `version = "0.1.0"`, `runtime_version = None` (old agent!).
    register_mini(
        &app_state,
        true,
        None,
        None,
        Some(OLD_AGENT),
        Some(BINARY_DIGEST),
    )
    .await;

    let policy = synthetic_policy();
    let inspection = verified_inspection(&policy);
    const TEST_SCHEDULE: &[Duration] = &[Duration::from_secs(60)];
    let recovery = RecoveryPolicy {
        max_recovery_attempts: 4,
        schedule: TEST_SCHEDULE,
        cap: Duration::from_secs(60),
    };

    // 1. Old/unversioned `mini` -> WaitForMiniPresence, ZERO upstream download, ZERO key spent!
    let outcome = reconcile_with_release_builder(
        &app_state,
        &db_path,
        Some(PIN_COMMIT),
        &policy,
        fast_timeouts(),
        recovery,
        || async { Ok(true) },
        build_test_release,
        || {
            let insp = inspection.clone();
            async move { Ok(insp) }
        },
        |_| async { panic!("must not download 135 MiB upstream before mini is ready") },
        || async { panic!("must not inspect release before signing") },
        |_, _| async { panic!("must not publish before signing") },
        |_, _| async { panic!("must not verify before signing") },
    )
    .await
    .unwrap();
    assert!(matches!(outcome, ReconcileOutcome::WaitForMiniPresence(_)));
    assert_eq!(mini_calls.load(Ordering::SeqCst), 0);
    let hub = hub_caller(&app_state).await.unwrap();
    assert!(
        idb::find(
            &hub.idempotency_scope,
            action::MACOS_APP_SIGN,
            &policy.idempotency_key()
        )
        .await
        .unwrap()
        .is_none(),
        "Chromium primary key must NOT be spent on outdated mini"
    );

    // 2. Digest mismatch even after runtime_version updates -> WaitForMiniPresence, ZERO key spent!
    let tool = tools::find(SIGNING_HOST, tools::ORBIT_MANAGER, tools::AGENT_PACKAGE)
        .await
        .unwrap()
        .unwrap();
    let release = tools::Release {
        url: format!(
            "https://hub.orbit/api/v1/hub/agent-assets/{PIN_COMMIT}/download?platform=darwin-arm64"
        ),
        sha256: "b".repeat(64),
        source: "orbit-agent".into(),
        unit: None,
        manifest: None,
    };
    tools::set_intent(
        tool.id,
        Some(PIN_COMMIT),
        None,
        Some(&release),
        "installed",
        Utc::now(),
    )
    .await
    .unwrap();
    tools::set_installed(tool.id, Some(PIN_COMMIT), Some(BINARY_DIGEST), Utc::now())
        .await
        .unwrap();

    let mut beat = crate::presence::test_beat(SIGNING_HOST);
    beat.version = "0.1.0".into();
    beat.seal_key = agent.seal_key(SIGNING_HOST);
    beat.runtime_version = Some(PIN_COMMIT.into());
    beat.sha256 = Some(WRONG_DIGEST.into());
    app_state.presence.test_put(beat, Utc::now());

    let outcome = reconcile_with_release_builder(
        &app_state,
        &db_path,
        Some(PIN_COMMIT),
        &policy,
        fast_timeouts(),
        recovery,
        || async { Ok(true) },
        build_test_release,
        || {
            let insp = inspection.clone();
            async move { Ok(insp) }
        },
        |_| async { panic!("must not download upstream on digest mismatch") },
        || async { unreachable!() },
        |_, _| async { unreachable!() },
        |_, _| async { unreachable!() },
    )
    .await
    .unwrap();
    assert!(matches!(outcome, ReconcileOutcome::WaitForMiniPresence(_)));
    assert_eq!(mini_calls.load(Ordering::SeqCst), 0);

    // 3. Matching fresh heartbeat -> primary key hits `session_unavailable` -> RetryAfter!
    let mut beat = crate::presence::test_beat(SIGNING_HOST);
    beat.version = "0.1.0".into();
    beat.seal_key = agent.seal_key(SIGNING_HOST);
    beat.runtime_version = Some(PIN_COMMIT.into());
    beat.sha256 = Some(BINARY_DIGEST.into());
    app_state.presence.test_put(beat, Utc::now());

    let outcome = reconcile_with_release_builder(
        &app_state,
        &db_path,
        Some(PIN_COMMIT),
        &policy,
        fast_timeouts(),
        recovery,
        || async { Ok(true) },
        build_test_release,
        || {
            let insp = inspection.clone();
            async move { Ok(insp) }
        },
        |dir| {
            let dir = dir.to_path_buf();
            async move { Ok(write_staged_upstream(&dir)) }
        },
        || async { unreachable!() },
        |_, _| async { unreachable!() },
        |_, _| async { unreachable!() },
    )
    .await
    .unwrap();
    assert!(matches!(outcome, ReconcileOutcome::RetryAfter { .. }));
    assert_eq!(mini_calls.load(Ordering::SeqCst), 1);

    // Backdate finished_at past cooldown, then `:r1` succeeds, publishes, and verifies!
    let past = (Utc::now() - TimeDelta::seconds(120)).to_rfc3339();
    db::sql("UPDATE operations SET finished_at = ?1")
        .unwrap()
        .bind(&past)
        .update()
        .await
        .unwrap();

    let url = policy.public_download_url();
    let outcome = reconcile_with_release_builder(
        &app_state,
        &db_path,
        Some(PIN_COMMIT),
        &policy,
        fast_timeouts(),
        recovery,
        || async { Ok(true) },
        build_test_release,
        || {
            let insp = inspection.clone();
            async move { Ok(insp) }
        },
        |dir| {
            let dir = dir.to_path_buf();
            async move { Ok(write_staged_upstream(&dir)) }
        },
        || async { Ok(ExistingChromiumRelease::MissingRelease) },
        move |_, _| {
            let url = url.clone();
            async move {
                Ok(PublishedChromiumAsset {
                    release_id: 300,
                    asset_id: 500,
                    asset_name: CEF_ASSET_NAME.into(),
                    size: SIGNED_CHROMIUM_ZIP.len() as u64,
                    browser_download_url: url,
                    already_existed: false,
                })
            }
        },
        |_, _| async { Ok(()) },
    )
    .await
    .unwrap();
    assert_eq!(outcome, ReconcileOutcome::Idle);
    assert_eq!(mini_calls.load(Ordering::SeqCst), 2);
    assert!(
        read_verified_chromium_metadata(&db_path, &policy)
            .unwrap()
            .is_some()
    );

    let rows = activities::list(
        &activities::Filter {
            command: Some(AUDIT_COMMAND),
            ..Default::default()
        },
        10,
    )
    .await
    .unwrap();
    assert!(rows.iter().any(|r| r.properties["outcome"] == "recoverable"
        && r.error_code.as_deref() == Some(error_code::SESSION_UNAVAILABLE)));
    assert!(rows.iter().any(|r| r.properties["outcome"] == "published"
        && r.properties["idempotency_key"] == format!("{}:r1", policy.idempotency_key())));
}

#[laravel::test(app = crate::app::testing)]
async fn non_recoverable_chromium_failure_stays_terminal_without_blocking_conn_server_signing(
    app: Application,
) {
    record_serving().await;
    let (_dir, db_path) = private_test_db_dir();
    let mini_calls = Arc::new(AtomicUsize::new(0));
    let calls_cb = Arc::clone(&mini_calls);
    let slot: Arc<Mutex<Option<Arc<Agent>>>> = Arc::new(Mutex::new(None));
    let slot_cb = Arc::clone(&slot);

    // Chromium fails with non-recoverable `sign_failed`; Conn Server succeeds cleanly on the same mini!
    let agent = Agent::new_with_node(move |node, kind, params| {
        assert_eq!(node, SIGNING_HOST);
        assert_eq!(kind, action::MACOS_APP_SIGN);
        calls_cb.fetch_add(1, Ordering::SeqCst);
        let order: SignOrder = serde_json::from_value(params.clone()).expect("valid SignOrder");
        match order {
            SignOrder::Chromium(_) => Err(orbit_proto::ActionError::coded(
                error_code::SIGN_FAILED,
                "simulated Chromium codesign failure",
            )),
            SignOrder::App(app_order) => {
                let agent = slot_cb
                    .lock()
                    .expect("agent slot")
                    .clone()
                    .expect("agent installed");
                let out_bucket = object::out_bucket("orbit", node);
                let signed = b"PK\x03\x04signed-conn-server-unblocked";
                agent.put_object(
                    &out_bucket,
                    app_order.output_object.as_str(),
                    signed.to_vec(),
                );
                let receipt = orbit_proto::macos_signing::AppSignReceipt {
                    bundle: app_order.bundle,
                    bundle_id: app_order.expected_bundle_id,
                    team_id: TRUSTED_TEAM_ID.into(),
                    signed_helpers: app_order.helpers,
                    signed_cef_runtime: app_order.signed_cef_runtime,
                    sha256: sha256_hex(signed),
                    bytes: signed.len() as u64,
                    output: OutputObjectRef {
                        bucket: out_bucket,
                        object: app_order.output_object,
                    },
                };
                Ok(serde_json::to_value(receipt).expect("serialize app receipt"))
            }
            SignOrder::Binary(_) => panic!("unexpected binary order"),
        }
    });
    *slot.lock().expect("agent slot") = Some(Arc::clone(&agent));

    let mut app_state = (*state(&app).await).clone();
    app_state.bus = Arc::new(
        Bus::new(app_state.nats.clone(), &app_state.subject_prefix).with_agent(Arc::clone(&agent)),
    );
    register_mini(
        &app_state,
        true,
        Some(PIN_COMMIT),
        Some(BINARY_DIGEST),
        Some(PIN_COMMIT),
        Some(BINARY_DIGEST),
    )
    .await;

    let policy = synthetic_policy();
    let inspection = verified_inspection(&policy);

    // 1. Chromium hits non-recoverable `sign_failed` -> settles Idle terminally.
    let outcome = reconcile_with_release_builder(
        &app_state,
        &db_path,
        Some(PIN_COMMIT),
        &policy,
        fast_timeouts(),
        RecoveryPolicy::default(),
        || async { Ok(true) },
        build_test_release,
        || {
            let insp = inspection.clone();
            async move { Ok(insp) }
        },
        |dir| {
            let dir = dir.to_path_buf();
            async move { Ok(write_staged_upstream(&dir)) }
        },
        || async { unreachable!() },
        |_, _| async { unreachable!() },
        |_, _| async { unreachable!() },
    )
    .await
    .unwrap();
    assert_eq!(outcome, ReconcileOutcome::Idle);
    assert_eq!(mini_calls.load(Ordering::SeqCst), 1);

    // 2. Subsequent Chromium tick makes ZERO GitHub calls and NEVER allocates `:r1`!
    let outcome = reconcile_with_release_builder(
        &app_state,
        &db_path,
        Some(PIN_COMMIT),
        &policy,
        fast_timeouts(),
        RecoveryPolicy::default(),
        || async { Ok(true) },
        build_test_release,
        || async { panic!("terminal Chromium failure must not re-scan GitHub") },
        |_| async { panic!("terminal Chromium failure must not re-download upstream") },
        || async { unreachable!() },
        |_, _| async { unreachable!() },
        |_, _| async { unreachable!() },
    )
    .await
    .unwrap();
    assert_eq!(outcome, ReconcileOutcome::Idle);
    assert_eq!(mini_calls.load(Ordering::SeqCst), 1);

    // 3. Conn Server still signs cleanly on the same `mini` and database!
    let unsigned_conn_server = b"PK\x03\x04unsigned-conn-server-after-chromium-fail";
    let zip_name = "conn-server-0.8.5-macos-arm64-unsigned.zip";
    let manifest_name = "conn-server-0.8.5-macos-arm64-unsigned.json";
    let manifest = serde_json::json!({
        "schema": 1,
        "kind": "conn-server-macos-arm64-unsigned",
        "version": "0.8.5",
        "tag": null,
        "commit": NEWER_COMMIT,
        "repository": APPROVED_REPOSITORY,
        "run": {"id": "7701", "attempt": "1"},
        "zip": {
            "name": zip_name,
            "sha256": sha256_hex(unsigned_conn_server).as_str(),
            "bytes": unsigned_conn_server.len(),
        },
        "bundle": {
            "identifier": "dev.hardimpact.conn.server",
            "shortVersion": "0.8.5",
            "build": "1",
            "commit": NEWER_COMMIT,
        },
        "entries": [
            {"path": "Conn Server.app/Contents/Info.plist", "type": "file", "mode": 420, "size": 10, "sha256": null},
            {"path": "Conn Server.app/Contents/Resources/AppIcon.icns", "type": "file", "mode": 420, "size": 64, "sha256": null},
            {"path": "Conn Server.app/Contents/MacOS/conn-server", "type": "file", "mode": 493, "size": 128, "sha256": null}
        ],
    })
    .to_string()
    .into_bytes();
    let outer_bytes = {
        let cursor = std::io::Cursor::new(Vec::new());
        let mut writer = zip::ZipWriter::new(cursor);
        let opts = zip::write::SimpleFileOptions::default().unix_permissions(0o100_644);
        writer.start_file(zip_name, opts).unwrap();
        writer.write_all(unsigned_conn_server).unwrap();
        writer.start_file(manifest_name, opts).unwrap();
        writer.write_all(&manifest).unwrap();
        writer.finish().unwrap().into_inner()
    };
    let conn_server_cand = crate::github::release::VerifiedCiSigningInput {
        pipeline_id: crate::github::release::SigningProduct::ConnServer
            .id()
            .into(),
        product: Some(crate::github::release::SigningProduct::ConnServer),
        repository: APPROVED_REPOSITORY.into(),
        repository_id: 42,
        source_commit: NEWER_COMMIT.into(),
        workflow_path: ".github/workflows/ci.yml".into(),
        run_id: 7701,
        run_number: 7701,
        run_attempt: 1,
        producer_job_id: 1,
        producer_job_name: "Apple signing inputs / Build Conn Server unsigned app".into(),
        attest_job_id: 2,
        attest_job_name: "Apple signing inputs / Attest Conn Server unsigned provenance".into(),
        verify_job_id: 3,
        verify_job_name: "Apple signing inputs / Verify Conn Server unsigned provenance".into(),
        checks_verdict_job_id: 4,
        required_checks_job_id: 5,
        artifact_id: 9901,
        artifact_name: "apple-signing-verified-conn-server-darwin-arm64-7701-1".into(),
        artifact_size_bytes: outer_bytes.len() as u64,
        artifact_digest_sha256: sha256_hex(&outer_bytes),
        artifact_created_at: Utc::now() - TimeDelta::seconds(30),
        artifact_updated_at: Utc::now() - TimeDelta::seconds(29),
    };
    let conn_server_inspection = crate::github::release::SigningInspection::new(
        NEWER_COMMIT.into(),
        vec![NEWER_COMMIT.into(), PIN_COMMIT.into()],
    )
    .with_discovery(
        crate::github::release::SigningProduct::ConnServer.id(),
        crate::github::release::ProductDiscovery::Candidate(conn_server_cand),
    );
    let conn_server_outcome = super::super::auto::reconcile(
        &app_state,
        &db_path,
        Some(PIN_COMMIT),
        &conn_server_inspection,
        fast_timeouts(),
        || async { Ok(true) },
        |_, dir| {
            let bytes = outer_bytes.clone();
            let dir = dir.to_path_buf();
            async move {
                let mut f = tempfile::NamedTempFile::new_in(&dir).unwrap();
                f.write_all(&bytes).unwrap();
                f.as_file().sync_all().unwrap();
                Ok(crate::github::release::DownloadedArtifactZip {
                    file: f,
                    bytes: bytes.len() as u64,
                    sha256: sha256_hex(&bytes),
                })
            }
        },
    )
    .await
    .unwrap();
    assert_eq!(conn_server_outcome, ReconcileOutcome::Idle);
    assert_eq!(
        mini_calls.load(Ordering::SeqCst),
        2,
        "Conn Server must sign cleanly despite prior Chromium failure"
    );
}
