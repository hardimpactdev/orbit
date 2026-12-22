use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};

use chrono::{DateTime, TimeDelta, Utc};
use laravel::Application;
use orbit_gateway_core::{
    db::{
        self, Status, idempotency as idb,
        macos_app_deliveries::{self, DeliveryStatus},
    },
    locks::{Key, ResourceKind},
    operations,
    release_storage::{ArtifactKey, NewPublication, config as storage_config},
};
use orbit_proto::{
    ActionError, action,
    macos_app_install::{
        AppInstallOrder, AppInstallOutcome, AppInstallReceipt, ApprovedMacApp, MacAppInstallScope,
    },
    macos_signing::{
        CEF_PLATFORM, CEF_VERSION, MIN_CEF_SIGNED_ZIP_BYTES, SIGNING_HOST, Sha256Hex,
        SignedCefRuntimeBinding,
    },
    polar_release::POLAR_HOST,
};
use serde_json::{Value, json};
use uuid::Uuid;

use super::*;
use crate::api::tests::state;
use crate::bus::{Bus, fake::Agent};
use crate::gateway_release::polar::polar_lock_key;

const COMMIT_V1: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const COMMIT_V2: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const COMMIT_V3: &str = "cccccccccccccccccccccccccccccccccccccccc";
const COMMIT_V4: &str = "dddddddddddddddddddddddddddddddddddddddd";
const AGENT_COMMIT: &str = "2222222222222222222222222222222222222222";
const ARCHIVE_SHA_V1: &str = "11223344556677889900aabbccddeeff00112233445566778899aabbccddeeff";
const ARCHIVE_SHA_V2: &str = "223344556677889900aabbccddeeff00112233445566778899aabbccddeeff11";
const ARCHIVE_SHA_V3: &str = "44556677889900aabbccddeeff00112233445566778899aabbccddeeff112233";
const ARCHIVE_SHA_V4: &str = "556677889900aabbccddeeff00112233445566778899aabbccddeeff11223344";
const CEF_SHA: &str = "3344556677889900aabbccddeeff00112233445566778899aabbccddeeff1122";
const S3_HOST: &str = "nl-ams1.upcloudobjects.com";
const S3_ENDPOINT: &str = "https://nl-ams1.upcloudobjects.com";
const S3_ACCESS_KEY: &str = "UPCLOUD_TEST_ACCESS_KEY_999";
const S3_SECRET_KEY: &str = "UPCLOUD_TEST_SECRET_KEY_SUPER_SENSITIVE";

fn test_opts(now: DateTime<Utc>) -> ReconcileOptions<'static> {
    ReconcileOptions {
        now: Some(now),
        local_storage_root: None,
        prune_on_shift: false,
        fetch_manifest_fallback: false,
        cooldown: APP_DELIVERY_COOLDOWN,
        force: false,
    }
}

async fn gateway_with_agent(app: &Application, agent: Arc<Agent>) -> AppState {
    let mut gateway = (*state(app).await).clone();
    gateway.bus =
        Arc::new(Bus::new(gateway.nats.clone(), &gateway.subject_prefix).with_agent(agent));
    gateway
}

async fn configure_s3_storage() {
    let access_enc = db::encrypt(S3_ACCESS_KEY.to_owned())
        .await
        .expect("encrypt access");
    let secret_enc = db::encrypt(S3_SECRET_KEY.to_owned())
        .await
        .expect("encrypt secret");
    db::sql(
        "INSERT INTO release_artifact_storage
            (id, endpoint, region, bucket, access_key_id, secret_access_key_ciphertext,
             max_releases_per_artifact, updated_at, updated_by_node)
         VALUES (1, ?1, 'nl-ams1', 'orbit-releases', ?2, ?3, 5, ?4, NULL)
         ON CONFLICT (id) DO UPDATE SET
            endpoint = excluded.endpoint,
            access_key_id = excluded.access_key_id,
            secret_access_key_ciphertext = excluded.secret_access_key_ciphertext,
            updated_at = excluded.updated_at",
    )
    .expect("sql")
    .bind(S3_ENDPOINT)
    .bind(access_enc)
    .bind(secret_enc)
    .bind(db::ts(Utc::now()))
    .update()
    .await
    .expect("insert release_artifact_storage");
}

async fn publish_commander_release(
    commit: &str,
    release_version: &str,
    archive_sha256: &str,
    archive_bytes: u64,
    published_at: DateTime<Utc>,
) -> Uuid {
    let cef = SignedCefRuntimeBinding::new(
        CEF_VERSION,
        CEF_PLATFORM,
        Sha256Hex::parse(CEF_SHA).expect("cef sha"),
        MIN_CEF_SIGNED_ZIP_BYTES,
    )
    .expect("cef binding");

    // Record the succeeded signing operation so app_delivery resolves release_version + CEF binding.
    let sign_op = operations::record(
        SIGNING_HOST,
        action::MACOS_APP_SIGN,
        json!({
            "bundle": "conn_gpui",
            "release_version": release_version,
            "source_commit": commit,
            "signed_cef_runtime": cef,
        }),
    )
    .await
    .expect("record signing op");
    let mut finished_sign = sign_op.clone();
    finished_sign.status = Status::Succeeded;
    finished_sign.finished_at = Some(published_at);
    db::finish_operation(&finished_sign)
        .await
        .expect("finish signing op");

    let paths = ArtifactKey::MacosCommander
        .object_paths(commit, "conn-commander-macos-arm64.zip")
        .expect("paths");
    let sign_op_id_str = sign_op.id.to_string();
    storage_config::record_publication(&NewPublication {
        artifact_key: &ArtifactKey::MacosCommander.as_str(),
        revision: commit,
        s3_prefix: &paths.prefix,
        archive_filename: "conn-commander-macos-arm64.zip",
        archive_sha256,
        archive_bytes,
        signing_operation_id: Some(&sign_op_id_str),
        published_at,
    })
    .await
    .expect("record publication");

    sign_op.id
}

async fn setup_macos_node(
    gateway: &AppState,
    agent: &Arc<Agent>,
    name: &str,
    ip: &str,
    online: bool,
    runtime_version: Option<&str>,
) {
    let now = Utc::now();
    let seal_key = agent.seal_key(name);
    db::insert_node(name, ip, &[], now)
        .await
        .expect("insert node");
    db::sql("UPDATE nodes SET platform = 'macos', agent = 1, seal_key = ?1 WHERE name = ?2")
        .expect("sql")
        .bind(&seal_key)
        .bind(name)
        .update()
        .await
        .expect("update macos node");

    if online {
        let mut hb = orbit_gateway_core::presence::test_beat(name);
        hb.seal_key = seal_key;
        hb.runtime_version = runtime_version.map(str::to_owned);
        gateway.presence.test_put(hb, now);
    }
}

fn ok_install_receipt(order: &AppInstallOrder, previous_commit: Option<&str>) -> Value {
    serde_json::to_value(AppInstallReceipt {
        app: order.app,
        outcome: AppInstallOutcome::Installed,
        source_commit: order.source_commit.clone(),
        release_version: order.release_version.clone(),
        archive_sha256: order.expected_archive_sha256.clone(),
        install_path: match order.install_scope {
            MacAppInstallScope::Applications => format!("/Applications/{}", order.app.app_name()),
            MacAppInstallScope::UserApplications => {
                format!("/Users/nick/Applications/{}", order.app.app_name())
            }
        },
        previous_commit: previous_commit.map(str::to_owned),
        running_relaunch_needed: false,
    })
    .expect("receipt json")
}

#[laravel::test(app = crate::app::testing)]
async fn noop_when_s3_release_storage_is_unconfigured(app: Application) {
    let dispatches = Arc::new(AtomicUsize::new(0));
    let dispatches_c = Arc::clone(&dispatches);
    let agent = Agent::new(move |kind, _params| {
        assert_eq!(kind, action::MACOS_APP_INSTALL);
        dispatches_c.fetch_add(1, Ordering::SeqCst);
        Err(ActionError::from("should not be called"))
    });
    let gateway = gateway_with_agent(&app, Arc::clone(&agent)).await;

    setup_macos_node(
        &gateway,
        &agent,
        POLAR_HOST,
        "10.44.0.12",
        true,
        Some(AGENT_COMMIT),
    )
    .await;

    let report = reconcile(&gateway, None).await;
    assert!(!report.s3_configured);
    assert!(report.target_revision.is_none());
    assert!(report.errors.is_empty());
    assert_eq!(dispatches.load(Ordering::SeqCst), 0);
    assert!(
        macos_app_deliveries::get(POLAR_HOST, "commander")
            .await
            .unwrap()
            .is_none()
    );
}

#[laravel::test(app = crate::app::testing)]
async fn delivers_skips_converged_and_tracks_previous_revision_on_upgrade(app: Application) {
    let seen_orders: Arc<Mutex<Vec<AppInstallOrder>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_c = Arc::clone(&seen_orders);
    let agent = Agent::new(move |kind, params| {
        assert_eq!(kind, action::MACOS_APP_INSTALL);
        let order: AppInstallOrder =
            serde_json::from_value(params.clone()).expect("valid AppInstallOrder");
        order.validate().expect("order passes strict validation");
        let prev = if order.source_commit == COMMIT_V2 {
            Some(COMMIT_V1)
        } else {
            None
        };
        let receipt = ok_install_receipt(&order, prev);
        seen_c.lock().expect("lock").push(order);
        Ok(receipt)
    });
    let gateway = gateway_with_agent(&app, Arc::clone(&agent)).await;

    let t0 = Utc::now();
    configure_s3_storage().await;
    publish_commander_release(COMMIT_V1, "0.9.1", ARCHIVE_SHA_V1, 50_000_000, t0).await;

    setup_macos_node(
        &gateway,
        &agent,
        POLAR_HOST,
        "10.44.0.12",
        true,
        Some(AGENT_COMMIT),
    )
    .await;
    // Also add an offline Mac, a baseline Mac, and a Linux node — all MUST be ignored.
    setup_macos_node(
        &gateway,
        &agent,
        "offline-mac",
        "10.44.0.13",
        false,
        Some(AGENT_COMMIT),
    )
    .await;
    setup_macos_node(
        &gateway,
        &agent,
        "legacy-mac",
        "10.44.0.14",
        true,
        Some(TRUSTED_BASELINE_SIGNER_COMMIT),
    )
    .await;
    db::insert_node("linux-box", "10.44.0.20", &[], t0)
        .await
        .expect("linux node");
    gateway
        .presence
        .test_heartbeat("linux-box", t0)
        .await
        .expect("linux hb");

    // Pass 1: Initial install of V1 on nick.
    let r1 = reconcile_with_options(&gateway, &test_opts(t0)).await;
    assert!(r1.s3_configured);
    assert_eq!(r1.target_revision.as_deref(), Some(COMMIT_V1));
    assert_eq!(r1.installed, vec![POLAR_HOST]);
    assert!(r1.errors.is_empty(), "errors: {:?}", r1.errors);

    // Verify order details & zero secret persistence in SQLite.
    {
        let orders = seen_orders.lock().expect("lock");
        assert_eq!(orders.len(), 1);
        let ord = &orders[0];
        assert_eq!(ord.app, ApprovedMacApp::Commander);
        assert_eq!(ord.source_commit, COMMIT_V1);
        assert_eq!(ord.release_version, "0.9.1");
        assert_eq!(ord.install_scope, MacAppInstallScope::Applications);
        assert!(!ord.restart_if_running);
        assert_eq!(ord.allowed_download_hosts, vec![S3_HOST]);
        assert!(
            ord.download_url
                .contains("X-Amz-Algorithm=AWS4-HMAC-SHA256")
        );
        assert!(ord.download_url.contains("X-Amz-Expires=900"));
        assert!(ord.expected_cef_runtime.is_some());
    }

    let ledger_v1 = macos_app_deliveries::get(POLAR_HOST, "commander")
        .await
        .unwrap()
        .expect("ledger row");
    assert_eq!(ledger_v1.status, DeliveryStatus::Installed);
    assert_eq!(ledger_v1.desired_revision, COMMIT_V1);
    assert_eq!(ledger_v1.installed_revision.as_deref(), Some(COMMIT_V1));
    assert!(ledger_v1.previous_revision.is_none());
    assert!(ledger_v1.last_error.is_none());
    assert_eq!(ledger_v1.attempts, 0);
    assert!(ledger_v1.installed_at.is_some());

    // Verify operation params NEVER store presigned URL or credentials and deterministic idempotency key exists.
    let op_id = Uuid::parse_str(ledger_v1.last_operation_id.as_deref().unwrap()).unwrap();
    let op = db::get_operation(op_id).await.unwrap().unwrap();
    let params_str = op.input.to_string();
    assert!(!params_str.contains("X-Amz-Signature"));
    assert!(!params_str.contains("download_url"));
    assert!(!params_str.contains(S3_SECRET_KEY));
    let idemp = idb::find(
        IDEMPOTENCY_CALLER,
        action::MACOS_APP_INSTALL,
        &idempotency_key(ApprovedMacApp::Commander, POLAR_HOST, COMMIT_V1),
    )
    .await
    .unwrap()
    .expect("idempotency key recorded");
    assert_eq!(idemp.operation_id, op_id);

    // Pass 2: Already-converged node is skipped cleanly with zero extra dispatches.
    let r2 = reconcile_with_options(&gateway, &test_opts(t0 + TimeDelta::minutes(1))).await;
    assert_eq!(r2.skipped_up_to_date, vec![POLAR_HOST]);
    assert!(r2.installed.is_empty());
    assert_eq!(seen_orders.lock().expect("lock").len(), 1);

    // Pass 3: Publish V2 within 15m cooldown -> deferred cleanly; after 15m -> upgrades nick and
    // shifts V1 into `previous_revision`!
    let t_early = t0 + TimeDelta::minutes(5);
    publish_commander_release(COMMIT_V2, "0.9.2", ARCHIVE_SHA_V2, 51_000_000, t_early).await;

    let r_early = reconcile_with_options(&gateway, &test_opts(t_early)).await;
    assert_eq!(r_early.cooldown_deferred, vec![POLAR_HOST]);
    assert_eq!(
        r_early.next_cooldown_wake,
        Some(Duration::from_secs(10 * 60))
    );
    assert!(r_early.installed.is_empty());
    assert_eq!(seen_orders.lock().expect("lock").len(), 1);

    let t2 = t0 + TimeDelta::minutes(15);
    let r3 = reconcile_with_options(&gateway, &test_opts(t2)).await;
    assert_eq!(r3.installed, vec![POLAR_HOST]);
    assert!(r3.cooldown_deferred.is_empty());
    assert!(r3.next_cooldown_wake.is_none());
    assert_eq!(seen_orders.lock().expect("lock").len(), 2);

    let ledger_v2 = macos_app_deliveries::get(POLAR_HOST, "commander")
        .await
        .unwrap()
        .expect("ledger row");
    assert_eq!(ledger_v2.status, DeliveryStatus::Installed);
    assert_eq!(ledger_v2.desired_revision, COMMIT_V2);
    assert_eq!(ledger_v2.installed_revision.as_deref(), Some(COMMIT_V2));
    assert_eq!(
        ledger_v2.previous_revision.as_deref(),
        Some(COMMIT_V1),
        "upgrade must shift prior installed_revision into previous_revision"
    );
    assert_eq!(ledger_v2.attempts, 0);
}

#[laravel::test(app = crate::app::testing)]
async fn defers_busy_nodes_without_burning_attempts_and_recovers_when_idle(app: Application) {
    let dispatches = Arc::new(AtomicUsize::new(0));
    let dispatches_c = Arc::clone(&dispatches);
    let agent = Agent::new(move |kind, params| {
        assert_eq!(kind, action::MACOS_APP_INSTALL);
        dispatches_c.fetch_add(1, Ordering::SeqCst);
        let order: AppInstallOrder = serde_json::from_value(params.clone()).expect("valid order");
        Ok(ok_install_receipt(&order, None))
    });
    let gateway = gateway_with_agent(&app, Arc::clone(&agent)).await;

    let t0 = Utc::now();
    configure_s3_storage().await;
    publish_commander_release(COMMIT_V1, "0.9.1", ARCHIVE_SHA_V1, 50_000_000, t0).await;

    setup_macos_node(
        &gateway,
        &agent,
        POLAR_HOST,
        "10.44.0.12",
        true,
        Some(AGENT_COMMIT),
    )
    .await;
    setup_macos_node(
        &gateway,
        &agent,
        SIGNING_HOST,
        "10.44.0.11",
        true,
        Some(AGENT_COMMIT),
    )
    .await;

    // Hold Polar lock on `nick` and MacosSigning lock on `mini`.
    let polar_claim = gateway
        .locks
        .try_claim([polar_lock_key()])
        .expect("claim polar lock");
    let signing_claim = gateway
        .locks
        .try_claim([Key::new(ResourceKind::MacosSigning, SIGNING_HOST)])
        .expect("claim signing lock");

    let r1 = reconcile_with_options(&gateway, &test_opts(t0)).await;
    assert_eq!(r1.deferred_busy, vec![POLAR_HOST, SIGNING_HOST]);
    assert!(r1.installed.is_empty());
    assert_eq!(dispatches.load(Ordering::SeqCst), 0);

    // Repeat busy deferral must NOT burn attempts.
    let r2 = reconcile_with_options(&gateway, &test_opts(t0 + TimeDelta::seconds(30))).await;
    assert_eq!(r2.deferred_busy, vec![POLAR_HOST, SIGNING_HOST]);
    for node in [POLAR_HOST, SIGNING_HOST] {
        let row = macos_app_deliveries::get(node, "commander")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.status, DeliveryStatus::DeferredBusy);
        assert_eq!(row.attempts, 0, "busy deferrals must never burn attempts");
    }

    // Release locks -> both nodes immediately converge!
    drop(polar_claim);
    drop(signing_claim);

    let r3 = reconcile_with_options(&gateway, &test_opts(t0 + TimeDelta::minutes(1))).await;
    assert_eq!(r3.installed, vec![POLAR_HOST, SIGNING_HOST]);
    assert_eq!(dispatches.load(Ordering::SeqCst), 2);
}

#[laravel::test(app = crate::app::testing)]
async fn backs_off_after_three_failures_redacts_presigned_url_and_resets_on_new_revision(
    app: Application,
) {
    let attempts = Arc::new(AtomicUsize::new(0));
    let attempts_c = Arc::clone(&attempts);
    let agent = Agent::new(move |kind, params| {
        assert_eq!(kind, action::MACOS_APP_INSTALL);
        let n = attempts_c.fetch_add(1, Ordering::SeqCst);
        let order: AppInstallOrder = serde_json::from_value(params.clone()).expect("order");
        if order.source_commit == COMMIT_V1 && n < 3 {
            // Deliberately echo the raw presigned download_url in the failure message!
            Err(ActionError::coded(
                orbit_proto::macos_app_install::error_code::DOWNLOAD_FAILED,
                format!(
                    "HTTP 403 fetching {} with Bearer supersecret_token_value",
                    order.download_url
                ),
            ))
        } else {
            Ok(ok_install_receipt(&order, None))
        }
    });
    let gateway = gateway_with_agent(&app, Arc::clone(&agent)).await;

    let t0 = Utc::now();
    configure_s3_storage().await;
    publish_commander_release(COMMIT_V1, "0.9.1", ARCHIVE_SHA_V1, 50_000_000, t0).await;
    setup_macos_node(
        &gateway,
        &agent,
        POLAR_HOST,
        "10.44.0.12",
        true,
        Some(AGENT_COMMIT),
    )
    .await;

    // Fail 3 times on V1.
    for i in 1..=3u32 {
        let r = reconcile_with_options(&gateway, &test_opts(t0 + TimeDelta::seconds(i64::from(i))))
            .await;
        assert_eq!(r.failed.len(), 1);
        let row = macos_app_deliveries::get(POLAR_HOST, "commander")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.status, DeliveryStatus::Failed);
        assert_eq!(row.attempts, i);
        let err = row.last_error.as_deref().unwrap();
        assert!(
            !err.contains("X-Amz-Signature"),
            "presigned signature leaked into last_error: {err}"
        );
        assert!(
            !err.contains("X-Amz-Credential"),
            "presigned credential leaked into last_error: {err}"
        );
        assert!(
            !err.contains(S3_ACCESS_KEY),
            "access key leaked into last_error: {err}"
        );
        assert!(
            !err.contains("supersecret_token_value"),
            "bearer token leaked into last_error: {err}"
        );
        assert!(
            err.contains("?<redacted>"),
            "expected redacted URL placeholder in last_error: {err}"
        );
    }

    // 4th attempt 5 minutes later (inside 15m backoff window) MUST be skipped!
    let r_backoff = reconcile_with_options(&gateway, &test_opts(t0 + TimeDelta::minutes(5))).await;
    assert_eq!(r_backoff.skipped_backoff, vec![POLAR_HOST]);
    assert_eq!(attempts.load(Ordering::SeqCst), 3);

    // Publishing a newer V2 revision MUST immediately bypass backoff and reset attempts!
    let t_new = t0 + TimeDelta::minutes(6);
    publish_commander_release(COMMIT_V2, "0.9.2", ARCHIVE_SHA_V2, 51_000_000, t_new).await;
    let r_v2 = reconcile_with_options(&gateway, &test_opts(t_new)).await;
    assert_eq!(r_v2.installed, vec![POLAR_HOST]);
    assert_eq!(attempts.load(Ordering::SeqCst), 4);

    let row = macos_app_deliveries::get(POLAR_HOST, "commander")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.status, DeliveryStatus::Installed);
    assert_eq!(row.installed_revision.as_deref(), Some(COMMIT_V2));
    assert_eq!(row.attempts, 0);
    assert!(row.last_error.is_none());
}

#[laravel::test(app = crate::app::testing)]
async fn backoff_expires_after_15_minutes_and_retries_same_revision(app: Application) {
    let attempts = Arc::new(AtomicUsize::new(0));
    let attempts_c = Arc::clone(&attempts);
    let agent = Agent::new(move |kind, params| {
        assert_eq!(kind, action::MACOS_APP_INSTALL);
        let n = attempts_c.fetch_add(1, Ordering::SeqCst);
        let order: AppInstallOrder = serde_json::from_value(params.clone()).expect("order");
        if n < 3 {
            Err(ActionError::from("transient download timeout"))
        } else {
            Ok(ok_install_receipt(&order, None))
        }
    });
    let gateway = gateway_with_agent(&app, Arc::clone(&agent)).await;

    let t0 = Utc::now();
    configure_s3_storage().await;
    publish_commander_release(COMMIT_V1, "0.9.1", ARCHIVE_SHA_V1, 50_000_000, t0).await;
    setup_macos_node(
        &gateway,
        &agent,
        POLAR_HOST,
        "10.44.0.12",
        true,
        Some(AGENT_COMMIT),
    )
    .await;

    for i in 0..3 {
        let _ = reconcile_with_options(&gateway, &test_opts(t0 + TimeDelta::seconds(i))).await;
    }
    assert_eq!(attempts.load(Ordering::SeqCst), 3);

    // After 16 minutes (> 15m backoff), same revision retries and succeeds!
    let r_retry = reconcile_with_options(&gateway, &test_opts(t0 + TimeDelta::minutes(16))).await;
    assert_eq!(r_retry.installed, vec![POLAR_HOST]);
    assert_eq!(attempts.load(Ordering::SeqCst), 4);
}

#[laravel::test(app = crate::app::testing)]
async fn single_flight_prevents_concurrent_double_dispatch_to_same_node(app: Application) {
    let dispatches = Arc::new(AtomicUsize::new(0));
    let dispatches_c = Arc::clone(&dispatches);
    let agent = Agent::new(move |kind, params| {
        assert_eq!(kind, action::MACOS_APP_INSTALL);
        dispatches_c.fetch_add(1, Ordering::SeqCst);
        let order: AppInstallOrder = serde_json::from_value(params.clone()).expect("order");
        Ok(ok_install_receipt(&order, None))
    });
    agent.hold_kind(action::MACOS_APP_INSTALL);
    let gateway = gateway_with_agent(&app, Arc::clone(&agent)).await;

    let t0 = Utc::now();
    configure_s3_storage().await;
    publish_commander_release(COMMIT_V1, "0.9.1", ARCHIVE_SHA_V1, 50_000_000, t0).await;
    setup_macos_node(
        &gateway,
        &agent,
        POLAR_HOST,
        "10.44.0.12",
        true,
        Some(AGENT_COMMIT),
    )
    .await;

    let g1 = gateway.clone();
    let g2 = gateway.clone();
    let task1 =
        laravel::task::spawn(async move { reconcile_with_options(&g1, &test_opts(t0)).await });

    // Wait until task1 has dispatched the order and the fake agent is holding its receipt.
    agent.wait_for_held_receipt().await;

    // Concurrent reconcile while task1 is in flight MUST skip cleanly without double-dispatching!
    let r2 = reconcile_with_options(&g2, &test_opts(t0)).await;
    assert_eq!(r2.skipped_in_flight, vec![POLAR_HOST]);
    assert!(r2.deferred_busy.is_empty());
    assert!(r2.installed.is_empty());

    // Release task1's receipt and verify exactly 1 dispatch happened total.
    gateway.bus.release_held();
    let r1 = task1.await.expect("task1");
    assert_eq!(r1.installed, vec![POLAR_HOST]);
    assert_eq!(dispatches.load(Ordering::SeqCst), 1);
}

#[laravel::test(app = crate::app::testing)]
async fn interrupt_release_unblocks_running_delivery_after_restart(app: Application) {
    let agent = Agent::new(|_kind, _params| Ok(json!({})));
    let gateway = gateway_with_agent(&app, Arc::clone(&agent)).await;

    let t0 = Utc::now();
    setup_macos_node(
        &gateway,
        &agent,
        POLAR_HOST,
        "10.44.0.12",
        true,
        Some(AGENT_COMMIT),
    )
    .await;

    let op = operations::record(
        POLAR_HOST,
        action::MACOS_APP_INSTALL,
        json!({
            "app": "commander",
            "source_commit": COMMIT_V1,
        }),
    )
    .await
    .expect("record op");
    assert!(
        macos_app_deliveries::claim_running(
            POLAR_HOST,
            "commander",
            COMMIT_V1,
            &op.id.to_string(),
            false,
            t0,
        )
        .await
        .unwrap()
    );

    // Simulate Gateway restart interrupting the running operation.
    operations::interrupt::release(&op).await.unwrap();

    let row = macos_app_deliveries::get(POLAR_HOST, "commander")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.status, DeliveryStatus::Pending);
    assert_eq!(row.attempts, 0);
}

#[test]
fn redact_delivery_error_scrubs_presigned_urls_and_credentials() {
    let raw = "download failed for https://nl-ams1.upcloudobjects.com/orbit-releases/macos/commander/aaa/conn.zip?X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Credential=AKIASECRET/20261217/nl-ams1/s3/aws4_request&X-Amz-Signature=deadbeefcafebabe0123456789 (status 403)";
    let redacted = redact_delivery_error(raw);
    assert!(!redacted.contains("AKIASECRET"));
    assert!(!redacted.contains("deadbeefcafebabe"));
    assert!(!redacted.contains("X-Amz-Signature"));
    assert!(redacted.contains(
        "https://nl-ams1.upcloudobjects.com/orbit-releases/macos/commander/aaa/conn.zip?<redacted>"
    ));
}

#[tokio::test]
async fn single_flight_coalescer_wakes_deferred_wait_immediately_and_never_drops_exit_wake() {
    let coalescer = SingleFlightCoalescer::new();

    // Worker enters; concurrent caller sets rerun and notifies immediately.
    assert!(coalescer.try_enter());
    coalescer.begin_pass();

    // Register notified BEFORE checking rerun_requested (matching spawn_reconcile).
    let notified = coalescer.notified();
    tokio::pin!(notified);
    notified.as_mut().enable();
    assert!(!coalescer.rerun_requested());

    // A fresh trigger arrives while the worker is parked on deferred_busy wait.
    assert!(!coalescer.try_enter());
    assert!(coalescer.rerun_requested());

    // Waiting on `notified` resolves immediately without waiting 60s.
    tokio::time::timeout(Duration::from_millis(50), &mut notified)
        .await
        .expect("fresh trigger must wake deferred_busy wait immediately");

    // Loop consumes the rerun and continues.
    assert!(coalescer.should_continue_or_release());
    coalescer.begin_pass();

    // No further rerun -> cleanly releases `in_flight`.
    assert!(!coalescer.should_continue_or_release());

    // Exit-race simulation: worker sees `rerun == false` and releases `in_flight`, then a caller
    // sets `rerun = true` just before `should_continue_or_release` re-checks `rerun` -> worker
    // re-acquires `in_flight` instead of losing the wake!
    assert!(coalescer.try_enter());
    coalescer.begin_pass();
    coalescer.rerun.store(true, Ordering::Release);
    assert!(coalescer.should_continue_or_release());
    coalescer.begin_pass();
    assert!(!coalescer.should_continue_or_release());

    // After clean exit, a subsequent caller enters normally.
    assert!(coalescer.try_enter());
    assert!(!coalescer.should_continue_or_release());
}

#[tokio::test]
async fn reconcile_options_default_samples_fresh_clock_across_elapsed_time() {
    let opts = ReconcileOptions::default();
    assert!(opts.now.is_none());
    let t1 = opts.current_time();
    tokio::time::sleep(Duration::from_millis(15)).await;
    let t2 = opts.current_time();
    assert!(
        t2 > t1,
        "default ReconcileOptions must sample fresh Utc::now() (t1={t1}, t2={t2})"
    );
}

async fn publish_station_release(
    commit: &str,
    release_version: &str,
    archive_sha256: &str,
    archive_bytes: u64,
    published_at: DateTime<Utc>,
    link_signing_op: bool,
) -> Uuid {
    let sign_op = operations::record(
        SIGNING_HOST,
        action::MACOS_APP_SIGN,
        json!({
            "bundle": "station",
            "release_version": release_version,
            "source_commit": commit,
        }),
    )
    .await
    .expect("record station signing op");
    let mut finished_sign = sign_op.clone();
    finished_sign.status = Status::Succeeded;
    finished_sign.finished_at = Some(published_at);
    db::finish_operation(&finished_sign)
        .await
        .expect("finish station signing op");

    let paths = ArtifactKey::MacosStation
        .object_paths(commit, "conn-station-macos-arm64.zip")
        .expect("station paths");
    let sign_op_id_str = sign_op.id.to_string();
    storage_config::record_publication(&NewPublication {
        artifact_key: &ArtifactKey::MacosStation.as_str(),
        revision: commit,
        s3_prefix: &paths.prefix,
        archive_filename: "conn-station-macos-arm64.zip",
        archive_sha256,
        archive_bytes,
        signing_operation_id: link_signing_op.then_some(sign_op_id_str.as_str()),
        published_at,
    })
    .await
    .expect("record station publication");

    sign_op.id
}

#[laravel::test(app = crate::app::testing)]
async fn station_delivers_upgrades_tracks_previous_and_resolves_unlinked_publications(
    app: Application,
) {
    let seen_orders: Arc<Mutex<Vec<AppInstallOrder>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_c = Arc::clone(&seen_orders);
    let agent = Agent::new(move |kind, params| {
        assert_eq!(kind, action::MACOS_APP_INSTALL);
        let order: AppInstallOrder =
            serde_json::from_value(params.clone()).expect("valid Station AppInstallOrder");
        order.validate().expect("station order passes validation");
        let prev = if order.source_commit == COMMIT_V2 {
            Some(COMMIT_V1)
        } else {
            None
        };
        let receipt = ok_install_receipt(&order, prev);
        seen_c.lock().expect("lock").push(order);
        Ok(receipt)
    });
    let gateway = gateway_with_agent(&app, Arc::clone(&agent)).await;

    let t0 = Utc::now();
    configure_s3_storage().await;
    // Publish V1 with signing_operation_id = None to verify fallback lookup by bundle='station'.
    publish_station_release(COMMIT_V1, "0.8.1", ARCHIVE_SHA_V1, 20_000_000, t0, false).await;

    setup_macos_node(
        &gateway,
        &agent,
        POLAR_HOST,
        "10.44.0.12",
        true,
        Some(AGENT_COMMIT),
    )
    .await;
    setup_macos_node(
        &gateway,
        &agent,
        SIGNING_HOST,
        "10.44.0.11",
        true,
        Some(AGENT_COMMIT),
    )
    .await;

    // Pass 1: Station V1 delivers cleanly to both Macs even though Commander has no publication.
    let r1 = reconcile_with_options(&gateway, &test_opts(t0)).await;
    assert!(r1.s3_configured);
    assert!(r1.errors.is_empty(), "errors: {:?}", r1.errors);
    assert_eq!(r1.target_revision.as_deref(), Some(COMMIT_V1));
    let sta1 = &r1.apps[&ApprovedMacApp::Station];
    assert_eq!(sta1.target_revision.as_deref(), Some(COMMIT_V1));
    assert_eq!(sta1.installed, vec![POLAR_HOST, SIGNING_HOST]);
    assert!(
        r1.apps[&ApprovedMacApp::Commander]
            .target_revision
            .is_none()
    );

    {
        let orders = seen_orders.lock().expect("lock");
        assert_eq!(orders.len(), 2);
        for ord in orders.iter() {
            assert_eq!(ord.app, ApprovedMacApp::Station);
            assert_eq!(ord.source_commit, COMMIT_V1);
            assert_eq!(ord.release_version, "0.8.1");
            assert_eq!(ord.expected_bundle_id, "com.nckrtl.conn-server");
            assert!(ord.expected_cef_runtime.is_none());
            assert_eq!(ord.install_scope, MacAppInstallScope::Applications);
            assert!(ord.restart_if_running);
            assert!(ord.download_url.contains("macos/station/"));
        }
    }

    for node in [POLAR_HOST, SIGNING_HOST] {
        let row = macos_app_deliveries::get(node, "station")
            .await
            .unwrap()
            .expect("station ledger row");
        assert_eq!(row.status, DeliveryStatus::Installed);
        assert_eq!(row.installed_revision.as_deref(), Some(COMMIT_V1));
        assert!(row.previous_revision.is_none());

        let op_id = Uuid::parse_str(row.last_operation_id.as_deref().unwrap()).unwrap();
        let op = db::get_operation(op_id).await.unwrap().unwrap();
        let params_str = op.input.to_string();
        assert!(!params_str.contains("X-Amz-Signature"));
        assert!(!params_str.contains("download_url"));
        assert!(!params_str.contains(S3_SECRET_KEY));

        let idemp = idb::find(
            IDEMPOTENCY_CALLER,
            action::MACOS_APP_INSTALL,
            &idempotency_key(ApprovedMacApp::Station, node, COMMIT_V1),
        )
        .await
        .unwrap()
        .expect("station idempotency key");
        assert_eq!(
            idemp.key,
            format!("auto:app-install:station:{node}:{COMMIT_V1}")
        );
        assert_eq!(idemp.operation_id, op_id);
    }

    // Pass 2: Converged nodes skip cleanly.
    let r2 = reconcile_with_options(&gateway, &test_opts(t0 + TimeDelta::minutes(1))).await;
    assert_eq!(
        r2.apps[&ApprovedMacApp::Station].skipped_up_to_date,
        vec![POLAR_HOST, SIGNING_HOST]
    );
    assert_eq!(seen_orders.lock().expect("lock").len(), 2);

    // Pass 3: Publish Station V2 inside cooldown -> deferred; after 15m -> upgrades both Macs and
    // shifts V1 into previous_revision.
    let t_early = t0 + TimeDelta::minutes(5);
    publish_station_release(
        COMMIT_V2,
        "0.8.2",
        ARCHIVE_SHA_V2,
        21_000_000,
        t_early,
        true,
    )
    .await;
    let r_early = reconcile_with_options(&gateway, &test_opts(t_early)).await;
    assert_eq!(
        r_early.apps[&ApprovedMacApp::Station].cooldown_deferred,
        vec![POLAR_HOST, SIGNING_HOST]
    );
    assert_eq!(
        r_early.next_cooldown_wake,
        Some(Duration::from_secs(10 * 60))
    );

    let t2 = t0 + TimeDelta::minutes(15);
    let r3 = reconcile_with_options(&gateway, &test_opts(t2)).await;
    assert_eq!(
        r3.apps[&ApprovedMacApp::Station].installed,
        vec![POLAR_HOST, SIGNING_HOST]
    );
    for node in [POLAR_HOST, SIGNING_HOST] {
        let row = macos_app_deliveries::get(node, "station")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.installed_revision.as_deref(), Some(COMMIT_V2));
        assert_eq!(row.previous_revision.as_deref(), Some(COMMIT_V1));
    }
}

#[laravel::test(app = crate::app::testing)]
async fn reconciles_commander_and_station_independently_and_backs_off_legacy_agent_rejection(
    app: Application,
) {
    let station_attempts = Arc::new(AtomicUsize::new(0));
    let station_attempts_c = Arc::clone(&station_attempts);
    let reject_station = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let reject_station_c = Arc::clone(&reject_station);

    let agent = Agent::new(move |kind, params| {
        assert_eq!(kind, action::MACOS_APP_INSTALL);
        let order: AppInstallOrder = serde_json::from_value(params.clone()).expect("order");
        order.validate().expect("order valid");
        if order.app == ApprovedMacApp::Station {
            station_attempts_c.fetch_add(1, Ordering::SeqCst);
            if reject_station_c.load(Ordering::SeqCst) {
                // Simulate an older macOS agent predating ApprovedMacApp::Station failing
                // deserialization with validation.failed.
                return Err(ActionError::coded(
                    orbit_proto::macos_app_install::error_code::VALIDATION_FAILED,
                    "invalid macos.app_install order parameters",
                ));
            }
        }
        Ok(ok_install_receipt(&order, None))
    });
    let gateway = gateway_with_agent(&app, Arc::clone(&agent)).await;

    let t0 = Utc::now();
    configure_s3_storage().await;
    publish_commander_release(COMMIT_V1, "0.9.1", ARCHIVE_SHA_V1, 50_000_000, t0).await;
    publish_station_release(COMMIT_V2, "0.8.2", ARCHIVE_SHA_V2, 20_000_000, t0, true).await;
    setup_macos_node(
        &gateway,
        &agent,
        POLAR_HOST,
        "10.44.0.12",
        true,
        Some(AGENT_COMMIT),
    )
    .await;

    // Pass 1: Commander succeeds cleanly even while older agent rejects Station!
    let r1 = reconcile_with_options(&gateway, &test_opts(t0)).await;
    assert_eq!(
        r1.apps[&ApprovedMacApp::Commander].installed,
        vec![POLAR_HOST]
    );
    assert_eq!(r1.apps[&ApprovedMacApp::Station].failed.len(), 1);
    assert_eq!(
        rollout_pause().await,
        None,
        "a pre-Station agent rejection retries; it never pauses rollout"
    );

    let cmd_row = macos_app_deliveries::get(POLAR_HOST, "commander")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(cmd_row.status, DeliveryStatus::Installed);
    assert_eq!(cmd_row.installed_revision.as_deref(), Some(COMMIT_V1));

    // Passes 2 & 3: Station hits 3 attempts and enters 15-minute backoff (no endless fail-loop).
    for i in 1..=2 {
        let r = reconcile_with_options(&gateway, &test_opts(t0 + TimeDelta::seconds(i))).await;
        assert_eq!(
            r.apps[&ApprovedMacApp::Commander].skipped_up_to_date,
            vec![POLAR_HOST]
        );
        assert_eq!(r.apps[&ApprovedMacApp::Station].failed.len(), 1);
    }
    assert_eq!(station_attempts.load(Ordering::SeqCst), 3);

    // Inside 15m backoff window: Station is skipped cleanly.
    let r_backoff = reconcile_with_options(&gateway, &test_opts(t0 + TimeDelta::minutes(5))).await;
    assert_eq!(
        r_backoff.apps[&ApprovedMacApp::Station].skipped_backoff,
        vec![POLAR_HOST]
    );
    assert_eq!(station_attempts.load(Ordering::SeqCst), 3);

    // Once fleet updates orbit-agent past this PR and backoff expires, Station converges!
    reject_station.store(false, Ordering::SeqCst);
    let r_ok = reconcile_with_options(&gateway, &test_opts(t0 + TimeDelta::minutes(16))).await;
    assert_eq!(
        r_ok.apps[&ApprovedMacApp::Station].installed,
        vec![POLAR_HOST]
    );
    assert_eq!(station_attempts.load(Ordering::SeqCst), 4);
    let sta_row = macos_app_deliveries::get(POLAR_HOST, "station")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(sta_row.status, DeliveryStatus::Installed);
    assert_eq!(sta_row.installed_revision.as_deref(), Some(COMMIT_V2));
    assert_eq!(sta_row.attempts, 0);
}

/// The automatic rollout pause's `(reason, node, error_code)`, if any.
async fn rollout_pause() -> Option<(String, Option<String>, Option<String>)> {
    let row = db::sql(
        "SELECT json_extract(pause, '$.reason'), json_extract(pause, '$.node'),
                json_extract(pause, '$.error_code')
         FROM gateway_release_automation WHERE id = 1 AND pause IS NOT NULL",
    )
    .unwrap()
    .select_one()
    .await
    .unwrap()?;
    Some((
        row.try_get(0).unwrap(),
        row.try_get(1).unwrap(),
        row.try_get(2).unwrap(),
    ))
}

#[laravel::test(app = crate::app::testing)]
async fn a_terminal_station_install_failure_stops_station_delivery_to_every_mac_until_resumed(
    app: Application,
) {
    // Attempts per `(node, app)`; nick's Station install fails its signature check.
    let attempts: Arc<Mutex<BTreeMap<(String, ApprovedMacApp), usize>>> = Arc::default();
    let attempts_c = Arc::clone(&attempts);
    let agent = Agent::new_with_node(move |node, kind, params| {
        assert_eq!(kind, action::MACOS_APP_INSTALL);
        let order: AppInstallOrder = serde_json::from_value(params.clone()).expect("order");
        *attempts_c
            .lock()
            .unwrap()
            .entry((node.to_owned(), order.app))
            .or_default() += 1;
        if node == POLAR_HOST && order.app == ApprovedMacApp::Station {
            return Err(ActionError::coded(
                orbit_proto::macos_app_install::error_code::VERIFY_FAILED,
                "codesign verification failed",
            ));
        }
        Ok(ok_install_receipt(&order, None))
    });
    let count = |node: &str, app: ApprovedMacApp| {
        attempts
            .lock()
            .unwrap()
            .get(&(node.to_owned(), app))
            .copied()
            .unwrap_or(0)
    };
    let gateway = gateway_with_agent(&app, Arc::clone(&agent)).await;

    let t0 = Utc::now();
    configure_s3_storage().await;
    publish_commander_release(COMMIT_V1, "0.9.1", ARCHIVE_SHA_V1, 50_000_000, t0).await;
    publish_station_release(COMMIT_V2, "0.8.2", ARCHIVE_SHA_V2, 20_000_000, t0, true).await;
    for (name, ip) in [(POLAR_HOST, "10.44.0.12"), (SIGNING_HOST, "10.44.0.13")] {
        setup_macos_node(&gateway, &agent, name, ip, true, Some(AGENT_COMMIT)).await;
    }

    // Same pass: the canary nick fails terminally, so mini never receives the Station build,
    // while Commander's independent delivery reaches both.
    let r1 = reconcile_with_options(&gateway, &test_opts(t0)).await;
    let station = &r1.apps[&ApprovedMacApp::Station];
    assert_eq!(station.failed.len(), 1);
    assert_eq!(station.skipped_paused, vec![SIGNING_HOST]);
    assert_eq!(count(POLAR_HOST, ApprovedMacApp::Station), 1);
    assert_eq!(count(SIGNING_HOST, ApprovedMacApp::Station), 0);
    assert_eq!(
        r1.apps[&ApprovedMacApp::Commander].installed,
        vec![POLAR_HOST, SIGNING_HOST]
    );
    assert_eq!(
        rollout_pause().await,
        Some((
            "mac_install_failed".to_owned(),
            Some(POLAR_HOST.to_owned()),
            Some(orbit_proto::macos_app_install::error_code::VERIFY_FAILED.to_owned()),
        ))
    );

    // A later pass, a forced pass and a pass after the delivery backoff all dispatch nothing:
    // nick is not retried and mini still waits.
    let mut forced = test_opts(t0 + TimeDelta::seconds(2));
    forced.force = true;
    for opts in [
        test_opts(t0 + TimeDelta::seconds(1)),
        forced,
        test_opts(t0 + TimeDelta::minutes(16)),
    ] {
        let r = reconcile_with_options(&gateway, &opts).await;
        assert_eq!(
            r.apps[&ApprovedMacApp::Station].skipped_paused,
            vec![POLAR_HOST, SIGNING_HOST],
            "{:?}",
            opts.now
        );
        assert!(r.apps[&ApprovedMacApp::Station].failed.is_empty());
    }
    assert_eq!(count(POLAR_HOST, ApprovedMacApp::Station), 1);
    assert_eq!(count(SIGNING_HOST, ApprovedMacApp::Station), 0);
    assert_eq!(rollout_pause().await.unwrap().0, "mac_install_failed");

    // Only an operator resume reopens delivery; the unresolved failure pauses again first.
    db::sql("UPDATE gateway_release_automation SET pause = NULL WHERE id = 1")
        .unwrap()
        .update()
        .await
        .unwrap();
    let r = reconcile_with_options(&gateway, &test_opts(t0 + TimeDelta::minutes(17))).await;
    assert_eq!(r.apps[&ApprovedMacApp::Station].failed.len(), 1);
    assert_eq!(count(POLAR_HOST, ApprovedMacApp::Station), 2);
    assert_eq!(count(SIGNING_HOST, ApprovedMacApp::Station), 0);
    assert_eq!(rollout_pause().await.unwrap().0, "mac_install_failed");
}

#[laravel::test(app = crate::app::testing)]
async fn a_commander_install_failure_never_pauses_rollout(app: Application) {
    let agent = Agent::new(move |kind, params| {
        assert_eq!(kind, action::MACOS_APP_INSTALL);
        let order: AppInstallOrder = serde_json::from_value(params.clone()).expect("order");
        if order.app == ApprovedMacApp::Commander {
            return Err(ActionError::coded(
                orbit_proto::macos_app_install::error_code::VERIFY_FAILED,
                "codesign verification failed",
            ));
        }
        Ok(ok_install_receipt(&order, None))
    });
    let gateway = gateway_with_agent(&app, Arc::clone(&agent)).await;
    let t0 = Utc::now();
    configure_s3_storage().await;
    publish_commander_release(COMMIT_V1, "0.9.1", ARCHIVE_SHA_V1, 50_000_000, t0).await;
    publish_station_release(COMMIT_V2, "0.8.2", ARCHIVE_SHA_V2, 20_000_000, t0, true).await;
    setup_macos_node(
        &gateway,
        &agent,
        POLAR_HOST,
        "10.44.0.12",
        true,
        Some(AGENT_COMMIT),
    )
    .await;

    let r = reconcile_with_options(&gateway, &test_opts(t0)).await;
    assert_eq!(r.apps[&ApprovedMacApp::Commander].failed.len(), 1);
    assert_eq!(r.apps[&ApprovedMacApp::Station].installed, vec![POLAR_HOST]);
    assert_eq!(rollout_pause().await, None);
}

#[test]
fn only_terminal_station_failures_pause_rollout() {
    use orbit_proto::macos_app_install::error_code as code;
    for terminal in [
        code::DOWNLOAD_MISMATCH,
        code::ARCHIVE_INVALID,
        code::VERIFY_FAILED,
        code::SWAP_FAILED,
        code::STATE_FAILED,
        code::POLICY_VIOLATION,
        ERROR_BAD_RECEIPT,
    ] {
        assert!(
            pauses_fleet_rollout(ApprovedMacApp::Station, terminal),
            "{terminal}"
        );
        assert!(
            !pauses_fleet_rollout(ApprovedMacApp::Commander, terminal),
            "{terminal}"
        );
    }
    for retried in [
        code::VALIDATION_FAILED,
        code::DOWNLOAD_FAILED,
        code::HOST_REFUSED,
        "node.busy",
        "operation.interrupted",
        orbit_proto::ACTION_FAILED,
    ] {
        assert!(
            !pauses_fleet_rollout(ApprovedMacApp::Station, retried),
            "{retried}"
        );
    }
}

#[test]
fn extract_meta_from_json_rejects_cef_binding_on_station() {
    let cef = SignedCefRuntimeBinding::new(
        CEF_VERSION,
        CEF_PLATFORM,
        Sha256Hex::parse(CEF_SHA).expect("cef sha"),
        MIN_CEF_SIGNED_ZIP_BYTES,
    )
    .expect("cef binding");

    let station_ok = json!({
        "release_version": "0.8.1",
    });
    let meta = extract_meta_from_json(ApprovedMacApp::Station, &station_ok)
        .expect("station meta without CEF must parse");
    assert_eq!(meta.release_version, "0.8.1");
    assert_eq!(meta.bundle_id, "com.nckrtl.conn-server");
    let mut harmonized = station_ok;
    harmonized["bundle_id"] = json!("dev.hardimpact.conn.server");
    assert_eq!(
        extract_meta_from_json(ApprovedMacApp::Station, &harmonized)
            .unwrap()
            .bundle_id,
        "dev.hardimpact.conn.server"
    );
    assert!(extract_meta_from_json(ApprovedMacApp::Commander, &harmonized).is_none());
    assert!(meta.expected_cef_runtime.is_none());

    let station_with_cef = json!({
        "release_version": "0.8.1",
        "signed_cef_runtime": cef,
    });
    assert!(
        extract_meta_from_json(ApprovedMacApp::Station, &station_with_cef).is_none(),
        "Station metadata with signed_cef_runtime must be rejected"
    );
}

#[laravel::test(app = crate::app::testing)]
async fn cooldown_coalesces_intermediate_commits_and_jumps_straight_to_latest_after_15m(
    app: Application,
) {
    let installed_commits: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let installed_c = Arc::clone(&installed_commits);
    let agent = Agent::new(move |kind, params| {
        assert_eq!(kind, action::MACOS_APP_INSTALL);
        let order: AppInstallOrder = serde_json::from_value(params.clone()).expect("valid order");
        let prev = if order.source_commit == COMMIT_V1 {
            None
        } else {
            Some(COMMIT_V1)
        };
        installed_c
            .lock()
            .expect("lock")
            .push(order.source_commit.clone());
        Ok(ok_install_receipt(&order, prev))
    });
    let gateway = gateway_with_agent(&app, Arc::clone(&agent)).await;

    let t0 = Utc::now();
    configure_s3_storage().await;
    setup_macos_node(
        &gateway,
        &agent,
        POLAR_HOST,
        "10.44.0.12",
        true,
        Some(AGENT_COMMIT),
    )
    .await;

    // First-ever install (`installed_at.is_none()`) bypasses cooldown immediately!
    publish_commander_release(COMMIT_V1, "0.9.1", ARCHIVE_SHA_V1, 50_000_000, t0).await;
    let r1 = reconcile_with_options(&gateway, &test_opts(t0)).await;
    assert_eq!(r1.installed, vec![POLAR_HOST]);
    assert!(r1.cooldown_deferred.is_empty());
    assert!(r1.next_cooldown_wake.is_none());

    // Publish V2 at +3m, V3 at +8m, V4 at +12m inside the 15-minute cooldown window.
    let t_v2 = t0 + TimeDelta::minutes(3);
    publish_commander_release(COMMIT_V2, "0.9.2", ARCHIVE_SHA_V2, 51_000_000, t_v2).await;
    let r_v2 = reconcile_with_options(&gateway, &test_opts(t_v2)).await;
    assert!(r_v2.installed.is_empty());
    assert_eq!(r_v2.cooldown_deferred, vec![POLAR_HOST]);
    assert_eq!(r_v2.next_cooldown_wake, Some(Duration::from_secs(12 * 60)));

    let t_v3 = t0 + TimeDelta::minutes(8);
    publish_commander_release(COMMIT_V3, "0.9.3", ARCHIVE_SHA_V3, 52_000_000, t_v3).await;
    let r_v3 = reconcile_with_options(&gateway, &test_opts(t_v3)).await;
    assert!(r_v3.installed.is_empty());
    assert_eq!(r_v3.cooldown_deferred, vec![POLAR_HOST]);
    assert_eq!(r_v3.next_cooldown_wake, Some(Duration::from_secs(7 * 60)));

    let t_v4 = t0 + TimeDelta::minutes(12);
    publish_commander_release(COMMIT_V4, "0.9.4", ARCHIVE_SHA_V4, 53_000_000, t_v4).await;
    let r_v4 = reconcile_with_options(&gateway, &test_opts(t_v4)).await;
    assert!(r_v4.installed.is_empty());
    assert_eq!(r_v4.cooldown_deferred, vec![POLAR_HOST]);
    assert_eq!(r_v4.next_cooldown_wake, Some(Duration::from_secs(3 * 60)));

    // Verify ledger was NOT mutated into failure/busy and zero attempts were burned.
    let mid_row = macos_app_deliveries::get(POLAR_HOST, "commander")
        .await
        .unwrap()
        .expect("ledger row");
    assert_eq!(mid_row.status, DeliveryStatus::Installed);
    assert_eq!(mid_row.installed_revision.as_deref(), Some(COMMIT_V1));
    assert_eq!(mid_row.attempts, 0);
    assert!(mid_row.last_error.is_none());

    // Exactly at +15m, cooldown expires and jumps straight from V1 -> V4 (skipping V2 & V3)!
    let t_ready = t0 + TimeDelta::minutes(15);
    let r_ready = reconcile_with_options(&gateway, &test_opts(t_ready)).await;
    assert_eq!(r_ready.installed, vec![POLAR_HOST]);
    assert!(r_ready.cooldown_deferred.is_empty());
    assert!(r_ready.next_cooldown_wake.is_none());

    assert_eq!(
        *installed_commits.lock().expect("lock"),
        vec![COMMIT_V1.to_owned(), COMMIT_V4.to_owned()],
        "must skip intermediate V2 and V3 and jump straight to latest V4"
    );
    let final_row = macos_app_deliveries::get(POLAR_HOST, "commander")
        .await
        .unwrap()
        .expect("ledger row");
    assert_eq!(final_row.status, DeliveryStatus::Installed);
    assert_eq!(final_row.installed_revision.as_deref(), Some(COMMIT_V4));
    assert_eq!(final_row.previous_revision.as_deref(), Some(COMMIT_V1));
    assert_eq!(final_row.attempts, 0);
}

#[laravel::test(app = crate::app::testing)]
async fn cooldown_is_independent_per_node_and_app_and_tracks_shortest_wake(app: Application) {
    let agent = Agent::new(move |kind, params| {
        assert_eq!(kind, action::MACOS_APP_INSTALL);
        let order: AppInstallOrder = serde_json::from_value(params.clone()).expect("valid order");
        Ok(ok_install_receipt(&order, None))
    });
    let gateway = gateway_with_agent(&app, Arc::clone(&agent)).await;

    let t0 = Utc::now();
    configure_s3_storage().await;
    setup_macos_node(
        &gateway,
        &agent,
        POLAR_HOST,
        "10.44.0.12",
        true,
        Some(AGENT_COMMIT),
    )
    .await;

    // Install Commander V1 on nick at t0.
    publish_commander_release(COMMIT_V1, "0.9.1", ARCHIVE_SHA_V1, 50_000_000, t0).await;
    let r0 = reconcile_with_options(&gateway, &test_opts(t0)).await;
    assert_eq!(
        r0.apps[&ApprovedMacApp::Commander].installed,
        vec![POLAR_HOST]
    );

    // At t0 + 5m: enroll mini (first-ever Commander install) AND publish Station V1 (first-ever
    // Station install on both Macs). Neither may be delayed by nick's Commander cooldown!
    let t1 = t0 + TimeDelta::minutes(5);
    setup_macos_node(
        &gateway,
        &agent,
        SIGNING_HOST,
        "10.44.0.11",
        true,
        Some(AGENT_COMMIT),
    )
    .await;
    publish_station_release(COMMIT_V1, "0.8.1", ARCHIVE_SHA_V1, 20_000_000, t1, true).await;
    let r1 = reconcile_with_options(&gateway, &test_opts(t1)).await;
    assert_eq!(
        r1.apps[&ApprovedMacApp::Commander].installed,
        vec![SIGNING_HOST]
    );
    assert_eq!(
        r1.apps[&ApprovedMacApp::Commander].skipped_up_to_date,
        vec![POLAR_HOST]
    );
    assert_eq!(
        r1.apps[&ApprovedMacApp::Station].installed,
        vec![POLAR_HOST, SIGNING_HOST]
    );

    // At t0 + 10m: publish Commander V2 and Station V2.
    // - nick/commander installed at t0      -> 5m remaining
    // - mini/commander installed at t0 + 5m -> 10m remaining
    // - nick/station   installed at t0 + 5m -> 10m remaining
    // - mini/station   installed at t0 + 5m -> 10m remaining
    // Shortest wake across all deferred (node, app) pairs MUST be 5m!
    let t2 = t0 + TimeDelta::minutes(10);
    publish_commander_release(COMMIT_V2, "0.9.2", ARCHIVE_SHA_V2, 51_000_000, t2).await;
    publish_station_release(COMMIT_V2, "0.8.2", ARCHIVE_SHA_V2, 21_000_000, t2, true).await;
    let r2 = reconcile_with_options(&gateway, &test_opts(t2)).await;
    assert!(r2.installed.is_empty());
    assert_eq!(
        r2.apps[&ApprovedMacApp::Commander].cooldown_deferred,
        vec![POLAR_HOST, SIGNING_HOST]
    );
    assert_eq!(
        r2.apps[&ApprovedMacApp::Commander].next_cooldown_wake,
        Some(Duration::from_secs(5 * 60))
    );
    assert_eq!(
        r2.apps[&ApprovedMacApp::Station].cooldown_deferred,
        vec![POLAR_HOST, SIGNING_HOST]
    );
    assert_eq!(
        r2.apps[&ApprovedMacApp::Station].next_cooldown_wake,
        Some(Duration::from_secs(10 * 60))
    );
    assert_eq!(r2.next_cooldown_wake, Some(Duration::from_secs(5 * 60)));

    // At t0 + 15m: nick/commander upgrades while mini/commander and both Station installs remain
    // deferred for 5 more minutes!
    let t3 = t0 + TimeDelta::minutes(15);
    let r3 = reconcile_with_options(&gateway, &test_opts(t3)).await;
    assert_eq!(
        r3.apps[&ApprovedMacApp::Commander].installed,
        vec![POLAR_HOST]
    );
    assert_eq!(
        r3.apps[&ApprovedMacApp::Commander].cooldown_deferred,
        vec![SIGNING_HOST]
    );
    assert_eq!(
        r3.apps[&ApprovedMacApp::Station].cooldown_deferred,
        vec![POLAR_HOST, SIGNING_HOST]
    );
    assert_eq!(r3.next_cooldown_wake, Some(Duration::from_secs(5 * 60)));

    // At t0 + 20m: remaining (node, app) pairs converge cleanly!
    let t4 = t0 + TimeDelta::minutes(20);
    let r4 = reconcile_with_options(&gateway, &test_opts(t4)).await;
    assert_eq!(
        r4.apps[&ApprovedMacApp::Commander].installed,
        vec![SIGNING_HOST]
    );
    assert_eq!(
        r4.apps[&ApprovedMacApp::Station].installed,
        vec![POLAR_HOST, SIGNING_HOST]
    );
    assert!(r4.next_cooldown_wake.is_none());
}

#[laravel::test(app = crate::app::testing)]
async fn force_override_bypasses_app_delivery_cooldown_immediately(app: Application) {
    let agent = Agent::new(move |kind, params| {
        assert_eq!(kind, action::MACOS_APP_INSTALL);
        let order: AppInstallOrder = serde_json::from_value(params.clone()).expect("valid order");
        Ok(ok_install_receipt(&order, None))
    });
    let gateway = gateway_with_agent(&app, Arc::clone(&agent)).await;

    let t0 = Utc::now();
    configure_s3_storage().await;
    setup_macos_node(
        &gateway,
        &agent,
        POLAR_HOST,
        "10.44.0.12",
        true,
        Some(AGENT_COMMIT),
    )
    .await;

    publish_commander_release(COMMIT_V1, "0.9.1", ARCHIVE_SHA_V1, 50_000_000, t0).await;
    let r1 = reconcile_with_options(&gateway, &test_opts(t0)).await;
    assert_eq!(r1.installed, vec![POLAR_HOST]);

    // Publish hotfix V2 only 1 minute later.
    let t_hotfix = t0 + TimeDelta::minutes(1);
    publish_commander_release(COMMIT_V2, "0.9.2", ARCHIVE_SHA_V2, 51_000_000, t_hotfix).await;

    // Normal reconcile defers with 14m remaining.
    let r_normal = reconcile_with_options(&gateway, &test_opts(t_hotfix)).await;
    assert_eq!(r_normal.cooldown_deferred, vec![POLAR_HOST]);
    assert_eq!(
        r_normal.next_cooldown_wake,
        Some(Duration::from_secs(14 * 60))
    );

    // Forced reconcile bypasses cooldown immediately!
    let mut forced_opts = test_opts(t_hotfix);
    forced_opts.force = true;
    let r_forced = reconcile_with_options(&gateway, &forced_opts).await;
    assert_eq!(r_forced.installed, vec![POLAR_HOST]);
    assert!(r_forced.cooldown_deferred.is_empty());
    assert!(r_forced.next_cooldown_wake.is_none());

    let row = macos_app_deliveries::get(POLAR_HOST, "commander")
        .await
        .unwrap()
        .expect("row");
    assert_eq!(row.installed_revision.as_deref(), Some(COMMIT_V2));
    assert_eq!(row.previous_revision.as_deref(), Some(COMMIT_V1));
}

#[tokio::test]
async fn single_flight_coalescer_wakes_on_cooldown_expiry_and_preserves_force_override() {
    tokio::time::pause();
    let coalescer = Arc::new(SingleFlightCoalescer::new());

    // 1. Cooldown sleep expiry triggers an automatic follow-up pass without dropping wakes.
    assert!(coalescer.try_enter_with_force(false));
    let worker_c = Arc::clone(&coalescer);
    let pass_flags: Arc<Mutex<Vec<bool>>> = Arc::new(Mutex::new(Vec::new()));
    let flags_c = Arc::clone(&pass_flags);
    let parked = Arc::new(Notify::new());
    let parked_c = Arc::clone(&parked);

    let handle = tokio::spawn(async move {
        let mut pass = 0u32;
        loop {
            let force = worker_c.begin_pass();
            flags_c.lock().expect("lock").push(force);
            pass += 1;

            let next_cooldown = match pass {
                // Pass 1: parks on a 15-minute cooldown; will wake on sleep expiry.
                1 => Some(Duration::from_secs(15 * 60)),
                // Pass 2: parks on a 15-minute cooldown; external `force: true` trigger wakes it early!
                2 => Some(Duration::from_secs(15 * 60)),
                // Pass 3: forced pass succeeds, no further cooldown.
                _ => None,
            };

            if let Some(remaining) = next_cooldown {
                let rerun_notified = worker_c.notified();
                tokio::pin!(rerun_notified);
                rerun_notified.as_mut().enable();
                if !worker_c.rerun_requested() {
                    parked_c.notify_one();
                    tokio::select! {
                        () = tokio::time::sleep(remaining) => {
                            worker_c.request_rerun();
                        }
                        () = &mut rerun_notified => {}
                    }
                }
            }

            if !worker_c.should_continue_or_release() {
                break;
            }
        }
    });

    // Wait deterministically until Pass 1 is parked in `tokio::select!`.
    parked.notified().await;
    assert_eq!(*pass_flags.lock().expect("lock"), vec![false]);

    // Advance paused clock past 15 minutes -> Pass 1's sleep expires -> Pass 2 runs and parks.
    tokio::time::advance(Duration::from_secs(15 * 60) + Duration::from_millis(1)).await;
    parked.notified().await;
    assert_eq!(*pass_flags.lock().expect("lock"), vec![false, false]);

    // Trigger an urgent forced flush while Pass 2 is parked -> wakes immediately with `force = true`!
    assert!(
        !coalescer.try_enter_with_force(true),
        "must coalesce into active worker without spawning a second loop"
    );
    handle.await.expect("worker exits cleanly");
    assert_eq!(
        *pass_flags.lock().expect("lock"),
        vec![false, false, true],
        "pass 3 must observe force = true from the coalesced wake"
    );

    // Slot is cleanly released after exit.
    assert!(coalescer.try_enter_with_force(true));
    assert!(coalescer.begin_pass());
    assert!(!coalescer.should_continue_or_release());
}

#[laravel::test(app = crate::app::testing)]
async fn future_skewed_installed_at_treats_cooldown_as_expired(app: Application) {
    let agent = Agent::new(move |kind, params| {
        assert_eq!(kind, action::MACOS_APP_INSTALL);
        let order: AppInstallOrder = serde_json::from_value(params.clone()).expect("valid order");
        Ok(ok_install_receipt(&order, None))
    });
    let gateway = gateway_with_agent(&app, Arc::clone(&agent)).await;

    let t0 = Utc::now();
    let skewed_future = t0 + TimeDelta::hours(2);
    configure_s3_storage().await;
    setup_macos_node(
        &gateway,
        &agent,
        POLAR_HOST,
        "10.44.0.12",
        true,
        Some(AGENT_COMMIT),
    )
    .await;

    // Install V1 with a future-skewed wall clock (simulating NTP/RTC stepping backward later).
    publish_commander_release(COMMIT_V1, "0.9.1", ARCHIVE_SHA_V1, 50_000_000, t0).await;
    let r1 = reconcile_with_options(&gateway, &test_opts(skewed_future)).await;
    assert_eq!(r1.installed, vec![POLAR_HOST]);

    // Publish V2 and reconcile at `t0` (`now < installed_at`): cooldown MUST be treated as
    // expired rather than stalling for 2h + 15m!
    publish_commander_release(
        COMMIT_V2,
        "0.9.2",
        ARCHIVE_SHA_V2,
        51_000_000,
        t0 + TimeDelta::seconds(10),
    )
    .await;
    let r2 = reconcile_with_options(&gateway, &test_opts(t0 + TimeDelta::seconds(10))).await;
    assert_eq!(r2.installed, vec![POLAR_HOST]);
    assert!(r2.cooldown_deferred.is_empty());
    assert!(r2.next_cooldown_wake.is_none());
}

async fn publish_orbit_release(
    commit: &str,
    release_version: &str,
    archive_sha256: &str,
    archive_bytes: u64,
    published_at: DateTime<Utc>,
) -> Uuid {
    let sign_op = operations::record(
        SIGNING_HOST,
        action::MACOS_APP_SIGN,
        json!({
            "bundle": "orbit",
            "release_version": release_version,
            "source_commit": commit,
        }),
    )
    .await
    .expect("record orbit signing op");
    let mut finished_sign = sign_op.clone();
    finished_sign.status = Status::Succeeded;
    finished_sign.finished_at = Some(published_at);
    db::finish_operation(&finished_sign)
        .await
        .expect("finish orbit signing op");

    let paths = ArtifactKey::MacosOrbit
        .object_paths(commit, "orbit-macos-arm64.zip")
        .expect("orbit paths");
    let sign_op_id_str = sign_op.id.to_string();
    storage_config::record_publication(&NewPublication {
        artifact_key: &ArtifactKey::MacosOrbit.as_str(),
        revision: commit,
        s3_prefix: &paths.prefix,
        archive_filename: "orbit-macos-arm64.zip",
        archive_sha256,
        archive_bytes,
        signing_operation_id: Some(sign_op_id_str.as_str()),
        published_at,
    })
    .await
    .expect("record orbit publication");

    sign_op.id
}

#[laravel::test(app = crate::app::testing)]
async fn orbit_app_auto_delivers_to_nick_and_mini_and_respects_cooldown(app: Application) {
    let seen_orders: Arc<Mutex<Vec<AppInstallOrder>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_c = Arc::clone(&seen_orders);
    let agent = Agent::new(move |kind, params| {
        assert_eq!(kind, action::MACOS_APP_INSTALL);
        let order: AppInstallOrder =
            serde_json::from_value(params.clone()).expect("valid Orbit AppInstallOrder");
        order.validate().expect("orbit order passes validation");
        let prev = if order.source_commit == COMMIT_V2 {
            Some(COMMIT_V1)
        } else {
            None
        };
        let receipt = ok_install_receipt(&order, prev);
        seen_c.lock().expect("lock").push(order);
        Ok(receipt)
    });
    let gateway = gateway_with_agent(&app, Arc::clone(&agent)).await;

    let t0 = Utc::now();
    configure_s3_storage().await;
    publish_orbit_release(COMMIT_V1, "0.1.0", ARCHIVE_SHA_V1, 3_200_000, t0).await;

    setup_macos_node(
        &gateway,
        &agent,
        POLAR_HOST,
        "10.44.0.12",
        true,
        Some(AGENT_COMMIT),
    )
    .await;
    setup_macos_node(
        &gateway,
        &agent,
        SIGNING_HOST,
        "10.44.0.13",
        true,
        Some(AGENT_COMMIT),
    )
    .await;

    let r1 = reconcile_with_options(&gateway, &test_opts(t0)).await;
    let orbit_r1 = r1.apps.get(&ApprovedMacApp::Orbit).expect("orbit report");
    assert_eq!(orbit_r1.target_revision.as_deref(), Some(COMMIT_V1));
    assert_eq!(orbit_r1.installed.len(), 2);
    assert!(orbit_r1.installed.contains(&POLAR_HOST.to_owned()));
    assert!(orbit_r1.installed.contains(&SIGNING_HOST.to_owned()));

    {
        let orders = seen_orders.lock().expect("lock");
        assert_eq!(orders.len(), 2);
        for order in orders.iter() {
            assert_eq!(order.app, ApprovedMacApp::Orbit);
            assert_eq!(order.expected_bundle_id, "dev.hardimpact.orbit");
            assert_eq!(order.release_version, "0.1.0");
            assert!(order.expected_cef_runtime.is_none());
            assert!(!order.restart_if_running);
            assert!(order.download_url.contains("macos/orbit/"));
        }
    }

    // Upgrade within 15m coalescing window defers without burning retry attempts.
    let t_soon = t0 + TimeDelta::minutes(5);
    publish_orbit_release(COMMIT_V2, "0.1.1", ARCHIVE_SHA_V2, 3_300_000, t_soon).await;
    let r2 = reconcile_with_options(&gateway, &test_opts(t_soon)).await;
    let orbit_r2 = r2.apps.get(&ApprovedMacApp::Orbit).expect("orbit report");
    assert_eq!(orbit_r2.cooldown_deferred.len(), 2);
    assert!(orbit_r2.installed.is_empty());

    // After 15m window expires, both nodes upgrade to V2.
    let t_later = t0 + TimeDelta::minutes(16);
    let r3 = reconcile_with_options(&gateway, &test_opts(t_later)).await;
    let orbit_r3 = r3.apps.get(&ApprovedMacApp::Orbit).expect("orbit report");
    assert_eq!(orbit_r3.installed.len(), 2);
}

/// Unsigned and Mini-signed Station ZIP fixtures (distinct digests).
const STATION_UNSIGNED_ZIP: &[u8] = b"PK\x03\x04unsigned-conn-server-app-fixture";
const STATION_SIGNED_ZIP: &[u8] = b"PK\x03\x04mini-signed-conn-server-app-fixture";

fn sha256_of(bytes: &[u8]) -> String {
    use sha2::{Digest as _, Sha256};
    format!("{:x}", Sha256::digest(bytes))
}

/// A fake agent that signs Station on `mini` (returning [`STATION_SIGNED_ZIP`]) and records every
/// `macos.app_install` order it receives.
fn signing_and_install_agent(seen: Arc<Mutex<Vec<AppInstallOrder>>>) -> Arc<Agent> {
    use orbit_proto::macos_signing::{
        AppSignOrder, AppSignReceipt, OutputObjectRef, TRUSTED_TEAM_ID,
    };
    use orbit_proto::object;

    let slot: Arc<Mutex<Option<Arc<Agent>>>> = Arc::new(Mutex::new(None));
    let slot_cb = Arc::clone(&slot);
    let agent = Agent::new_with_node(move |node, kind, params| {
        if kind == action::MACOS_APP_SIGN {
            assert_eq!(node, SIGNING_HOST);
            let order: AppSignOrder = serde_json::from_value(params.clone()).expect("sign order");
            let agent = slot_cb.lock().unwrap().clone().unwrap();
            let out_bucket = object::out_bucket(orbit_proto::DEFAULT_SUBJECT_PREFIX, node);
            agent.put_object(
                &out_bucket,
                order.output_object.as_str(),
                STATION_SIGNED_ZIP.to_vec(),
            );
            let receipt = AppSignReceipt {
                bundle: order.bundle,
                bundle_id: order.expected_bundle_id.clone(),
                team_id: TRUSTED_TEAM_ID.into(),
                signed_helpers: order.helpers.clone(),
                signed_cef_runtime: None,
                sha256: Sha256Hex::parse(&sha256_of(STATION_SIGNED_ZIP)).unwrap(),
                bytes: STATION_SIGNED_ZIP.len() as u64,
                output: OutputObjectRef {
                    bucket: out_bucket,
                    object: order.output_object,
                },
            };
            return Ok(serde_json::to_value(receipt).unwrap());
        }
        assert_eq!(kind, action::MACOS_APP_INSTALL);
        let order: AppInstallOrder = serde_json::from_value(params.clone()).expect("install order");
        let receipt = ok_install_receipt(&order, None);
        seen.lock().unwrap().push(order);
        Ok(receipt)
    });
    *slot.lock().unwrap() = Some(Arc::clone(&agent));
    agent
}

/// Signs [`STATION_UNSIGNED_ZIP`] at `commit` retained on `mini` and returns the signing Operation.
async fn sign_station_retained(
    gateway: &AppState,
    commit: &str,
    storage_root: &std::path::Path,
) -> orbit_gateway_core::macos_signing::RetainedSignedArtifact {
    use orbit_gateway_core::macos_signing::{
        APPROVED_REPOSITORY, ApprovedArtifact, ApprovedRelease, ReleaseTarget, SignArtifactRequest,
        hub_caller, sign_artifact_retained_bytes,
    };
    let caller = hub_caller(gateway).await.expect("hub caller");
    let request = SignArtifactRequest::new(
        ApprovedArtifact::App(
            ApprovedRelease::new(
                ReleaseTarget::AgentStation,
                APPROVED_REPOSITORY,
                "0.9.1",
                commit,
                Sha256Hex::parse(&sha256_of(STATION_UNSIGNED_ZIP)).unwrap(),
            )
            .unwrap(),
        ),
        format!("station-retained-{commit}"),
    )
    .unwrap();
    sign_artifact_retained_bytes(
        gateway,
        &caller,
        request,
        STATION_UNSIGNED_ZIP,
        storage_root,
    )
    .await
    .expect("retained Station signing")
}

/// Records the Station publication of `commit` with `archive_sha256`/`archive_bytes`, linked to
/// `signing_operation`.
async fn record_station_publication(
    commit: &str,
    archive_sha256: &str,
    archive_bytes: u64,
    signing_operation: Option<Uuid>,
    published_at: DateTime<Utc>,
) {
    let paths = ArtifactKey::MacosStation
        .object_paths(commit, "conn-station-macos-arm64.zip")
        .unwrap();
    let op = signing_operation.map(|id| id.to_string());
    storage_config::record_publication(&NewPublication {
        artifact_key: &ArtifactKey::MacosStation.as_str(),
        revision: commit,
        s3_prefix: &paths.prefix,
        archive_filename: "conn-station-macos-arm64.zip",
        archive_sha256,
        archive_bytes,
        signing_operation_id: op.as_deref(),
        published_at,
    })
    .await
    .unwrap();
}

struct PromotedStationFixture {
    gateway: AppState,
    seen: Arc<Mutex<Vec<AppInstallOrder>>>,
    signing_operation: Uuid,
    _storage: tempfile::TempDir,
}

/// A Hub with S3 storage, an online `mini`, a retained Mini-signed Station of [`COMMIT_V1`], and an
/// active promotion whose `station-darwin-arm64` entry is built at `built_at` with `entry_sha`.
async fn promoted_station_fixture(
    app: &Application,
    built_at: &str,
    entry_sha: &str,
) -> PromotedStationFixture {
    use crate::gateway_release::automation::promoted::{STATION_DARWIN, tests};

    let seen = Arc::new(Mutex::new(Vec::new()));
    let agent = signing_and_install_agent(Arc::clone(&seen));
    let gateway = gateway_with_agent(app, Arc::clone(&agent)).await;
    crate::api::tests::record_serving().await;
    configure_s3_storage().await;
    setup_macos_node(
        &gateway,
        &agent,
        SIGNING_HOST,
        "10.44.0.11",
        true,
        Some(AGENT_COMMIT),
    )
    .await;
    let storage = tempfile::tempdir().unwrap();
    let retained =
        sign_station_retained(&gateway, COMMIT_V1, &storage.path().join("signing")).await;
    assert_eq!(
        retained.signed.sha256().as_str(),
        sha256_of(STATION_SIGNED_ZIP)
    );
    tests::store(&tests::promoted_manifest_with(&[(
        STATION_DARWIN,
        built_at,
        entry_sha,
    )]))
    .await;
    PromotedStationFixture {
        gateway,
        seen,
        signing_operation: retained.signed.operation.id,
        _storage: storage,
    }
}

#[laravel::test(app = crate::app::testing)]
async fn promoted_station_delivers_the_mini_signed_output_not_a_newer_publication(
    app: Application,
) {
    let fx = promoted_station_fixture(&app, COMMIT_V1, &sha256_of(STATION_UNSIGNED_ZIP)).await;
    let t0 = Utc::now();
    let signed_sha = sha256_of(STATION_SIGNED_ZIP);
    record_station_publication(
        COMMIT_V1,
        &signed_sha,
        STATION_SIGNED_ZIP.len() as u64,
        Some(fx.signing_operation),
        t0,
    )
    .await;
    // An unrelated newer active Station publication and Commander's own latest publication.
    publish_station_release(COMMIT_V2, "0.9.2", ARCHIVE_SHA_V2, 21_000_000, t0, true).await;
    publish_commander_release(COMMIT_V3, "0.9.3", ARCHIVE_SHA_V3, 30_000_000, t0).await;

    let report = reconcile_with_options(&fx.gateway, &test_opts(t0)).await;
    assert!(report.errors.is_empty(), "errors: {:?}", report.errors);
    let station = &report.apps[&ApprovedMacApp::Station];
    assert_eq!(station.target_revision.as_deref(), Some(COMMIT_V1));
    assert_eq!(station.installed, vec![SIGNING_HOST]);
    // Commander keeps its independent latest-publication delivery.
    let commander = &report.apps[&ApprovedMacApp::Commander];
    assert_eq!(commander.target_revision.as_deref(), Some(COMMIT_V3));
    assert_eq!(commander.installed, vec![SIGNING_HOST]);

    let orders = fx.seen.lock().unwrap();
    let station_order = orders
        .iter()
        .find(|order| order.app == ApprovedMacApp::Station)
        .unwrap();
    assert_eq!(station_order.source_commit, COMMIT_V1);
    assert_eq!(station_order.release_version, "0.9.1");
    assert_eq!(station_order.expected_archive_sha256.as_str(), signed_sha);
}

#[laravel::test(app = crate::app::testing)]
async fn promoted_station_follows_a_carried_entry_at_its_own_build_commit(app: Application) {
    // The promoted entry is carried at COMMIT_V1 while newer Station builds exist.
    let fx = promoted_station_fixture(&app, COMMIT_V1, &sha256_of(STATION_UNSIGNED_ZIP)).await;
    let t0 = Utc::now();
    publish_station_release(COMMIT_V2, "0.9.2", ARCHIVE_SHA_V2, 21_000_000, t0, true).await;
    let report = reconcile_with_options(&fx.gateway, &test_opts(t0)).await;
    // V1 is not published yet: delivery waits and never takes V2.
    let station = &report.apps[&ApprovedMacApp::Station];
    assert_eq!(station.target_revision, None);
    assert!(
        station.errors[0].starts_with("release_promotion.station_not_ready"),
        "{:?}",
        station.errors
    );
    assert!(fx.seen.lock().unwrap().is_empty());

    record_station_publication(
        COMMIT_V1,
        &sha256_of(STATION_SIGNED_ZIP),
        STATION_SIGNED_ZIP.len() as u64,
        Some(fx.signing_operation),
        t0 - TimeDelta::hours(1),
    )
    .await;
    let report = reconcile_with_options(&fx.gateway, &test_opts(t0)).await;
    let station = &report.apps[&ApprovedMacApp::Station];
    assert_eq!(station.target_revision.as_deref(), Some(COMMIT_V1));
    assert_eq!(station.installed, vec![SIGNING_HOST]);
}

/// Asserts Station delivery refuses this pass with `release_promotion.station_not_ready`, takes no
/// target and dispatches nothing.
fn assert_station_refused(report: &ReconcileReport, seen: &Mutex<Vec<AppInstallOrder>>, why: &str) {
    let station = &report.apps[&ApprovedMacApp::Station];
    assert_eq!(station.target_revision, None, "{why}");
    assert!(
        station.errors.iter().any(
            |error| error.starts_with("release_promotion.station_not_ready") && error.contains(why)
        ),
        "{why}: {:?}",
        station.errors
    );
    assert!(seen.lock().unwrap().is_empty(), "{why}");
}

#[laravel::test(app = crate::app::testing)]
async fn promoted_station_refuses_an_unsigned_or_unlinked_publication(app: Application) {
    let fx = promoted_station_fixture(&app, COMMIT_V1, &sha256_of(STATION_UNSIGNED_ZIP)).await;
    let t0 = Utc::now();
    // The unsigned CI bytes published without signing provenance.
    record_station_publication(
        COMMIT_V1,
        &sha256_of(STATION_UNSIGNED_ZIP),
        STATION_UNSIGNED_ZIP.len() as u64,
        None,
        t0,
    )
    .await;
    publish_station_release(COMMIT_V2, "0.9.2", ARCHIVE_SHA_V2, 21_000_000, t0, true).await;
    let report = reconcile_with_options(&fx.gateway, &test_opts(t0)).await;
    assert_station_refused(&report, &fx.seen, "names no signing Operation");
}

#[laravel::test(app = crate::app::testing)]
async fn promoted_station_refuses_a_published_digest_other_than_the_signed_output(
    app: Application,
) {
    let fx = promoted_station_fixture(&app, COMMIT_V1, &sha256_of(STATION_UNSIGNED_ZIP)).await;
    // The publication links the signing run but carries the unsigned input bytes.
    record_station_publication(
        COMMIT_V1,
        &sha256_of(STATION_UNSIGNED_ZIP),
        STATION_UNSIGNED_ZIP.len() as u64,
        Some(fx.signing_operation),
        Utc::now(),
    )
    .await;
    let report = reconcile_with_options(&fx.gateway, &test_opts(Utc::now())).await;
    assert_station_refused(&report, &fx.seen, "is not the Mini-signed output");
}

#[laravel::test(app = crate::app::testing)]
async fn promoted_station_refuses_a_signing_run_of_another_input(app: Application) {
    // The promoted entry names other unsigned bytes than the retained run signed.
    let fx = promoted_station_fixture(&app, COMMIT_V1, &"e".repeat(64)).await;
    record_station_publication(
        COMMIT_V1,
        &sha256_of(STATION_SIGNED_ZIP),
        STATION_SIGNED_ZIP.len() as u64,
        Some(fx.signing_operation),
        Utc::now(),
    )
    .await;
    let report = reconcile_with_options(&fx.gateway, &test_opts(Utc::now())).await;
    assert_station_refused(&report, &fx.seen, "signing provenance does not verify");
}

#[laravel::test(app = crate::app::testing)]
async fn promoted_station_refuses_delivery_when_active_promotion_is_corrupt(app: Application) {
    use crate::gateway_release::automation::promoted::{DNS, tests};

    let fx = promoted_station_fixture(&app, COMMIT_V1, &sha256_of(STATION_UNSIGNED_ZIP)).await;
    let t0 = Utc::now();
    publish_station_release(COMMIT_V2, "0.9.2", ARCHIVE_SHA_V2, 21_000_000, t0, true).await;
    let mut corrupt: Value = serde_json::from_slice(&tests::promoted_manifest()).unwrap();
    corrupt["artifacts"].as_object_mut().unwrap().remove(DNS);
    tests::store(&orbit_gateway_projects::github::release::manifest::canonical(&corrupt)).await;

    let report = reconcile_with_options(&fx.gateway, &test_opts(t0)).await;
    assert_station_refused(&report, &fx.seen, "waits for a readable promotion");
}

async fn publish_annotator_release(
    commit: &str,
    version: &str,
    sha256: &str,
    bytes: u64,
    now: DateTime<Utc>,
) {
    let sign_op = operations::record(
        SIGNING_HOST,
        action::MACOS_APP_SIGN,
        json!({
            "bundle": "annotator",
            "release_version": version,
            "source_commit": commit,
        }),
    )
    .await
    .expect("record annotator signing op");
    let mut finished_sign = sign_op.clone();
    finished_sign.status = Status::Succeeded;
    finished_sign.finished_at = Some(now);
    db::finish_operation(&finished_sign)
        .await
        .expect("finish annotator signing op");

    let paths = ArtifactKey::MacosAnnotator
        .object_paths(commit, "annotator-macos-arm64.zip")
        .expect("annotator paths");
    let sign_op_id_str = sign_op.id.to_string();
    storage_config::record_publication(&NewPublication {
        artifact_key: &ArtifactKey::MacosAnnotator.as_str(),
        revision: commit,
        s3_prefix: &paths.prefix,
        archive_filename: "annotator-macos-arm64.zip",
        archive_sha256: sha256,
        archive_bytes: bytes,
        signing_operation_id: Some(sign_op_id_str.as_str()),
        published_at: now,
    })
    .await
    .expect("record annotator publication");
}

#[laravel::test(app = crate::app::testing)]
async fn annotator_auto_delivery_targets_only_nick_and_skips_mini_and_studio(app: Application) {
    let seen_targets: Arc<Mutex<Vec<(String, AppInstallOrder)>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_c = Arc::clone(&seen_targets);
    let agent = Agent::new_with_node(move |node, kind, params| {
        assert_eq!(kind, action::MACOS_APP_INSTALL);
        let order: AppInstallOrder = serde_json::from_value(params.clone()).expect("order");
        let receipt = ok_install_receipt(&order, None);
        seen_c.lock().expect("lock").push((node.to_owned(), order));
        Ok(receipt)
    });
    let gateway = gateway_with_agent(&app, Arc::clone(&agent)).await;

    let t0 = Utc::now();
    configure_s3_storage().await;
    publish_annotator_release(COMMIT_V1, "0.1.0", ARCHIVE_SHA_V1, 12_400_000, t0).await;

    setup_macos_node(
        &gateway,
        &agent,
        POLAR_HOST,
        "10.44.0.12",
        true,
        Some(AGENT_COMMIT),
    )
    .await;
    setup_macos_node(
        &gateway,
        &agent,
        SIGNING_HOST,
        "10.44.0.13",
        true,
        Some(AGENT_COMMIT),
    )
    .await;
    setup_macos_node(
        &gateway,
        &agent,
        "studio",
        "10.44.0.14",
        true,
        Some(AGENT_COMMIT),
    )
    .await;

    let report = reconcile_with_options(&gateway, &test_opts(t0)).await;
    let ann = report
        .apps
        .get(&ApprovedMacApp::Annotator)
        .expect("annotator report");
    assert_eq!(ann.target_revision.as_deref(), Some(COMMIT_V1));
    assert_eq!(ann.installed, vec![POLAR_HOST.to_owned()]);
    assert!(ann.failed.is_empty());
    assert!(ann.errors.is_empty());

    {
        let seen = seen_targets.lock().expect("lock");
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].0, "nick");
        assert_eq!(seen[0].1.app, ApprovedMacApp::Annotator);
        assert_eq!(seen[0].1.expected_bundle_id, "com.nckrtl.annotator");
        assert_eq!(seen[0].1.release_version, "0.1.0");
        assert_eq!(seen[0].1.install_scope, MacAppInstallScope::Applications);
        assert!(!seen[0].1.restart_if_running);
        assert!(seen[0].1.expected_cef_runtime.is_none());
        assert!(seen[0].1.download_url.contains("macos/annotator/"));
    }

    // Neither `mini` nor `studio` receives a delivery ledger row for Annotator.
    assert!(
        macos_app_deliveries::get(SIGNING_HOST, "annotator")
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        macos_app_deliveries::get("studio", "annotator")
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        macos_app_deliveries::get(POLAR_HOST, "annotator")
            .await
            .unwrap()
            .is_some()
    );
}

async fn publish_operator_release(
    commit: &str,
    version: &str,
    sha256: &str,
    bytes: u64,
    now: DateTime<Utc>,
) {
    let sign_op = operations::record(
        SIGNING_HOST,
        action::MACOS_APP_SIGN,
        json!({
            "bundle": "operator",
            "release_version": version,
            "source_commit": commit,
        }),
    )
    .await
    .expect("record operator signing op");
    let mut finished_sign = sign_op.clone();
    finished_sign.status = Status::Succeeded;
    finished_sign.finished_at = Some(now);
    db::finish_operation(&finished_sign)
        .await
        .expect("finish operator signing op");

    let paths = ArtifactKey::MacosOperator
        .object_paths(commit, "operator-macos-arm64.zip")
        .expect("operator paths");
    let sign_op_id_str = sign_op.id.to_string();
    storage_config::record_publication(&NewPublication {
        artifact_key: &ArtifactKey::MacosOperator.as_str(),
        revision: commit,
        s3_prefix: &paths.prefix,
        archive_filename: "operator-macos-arm64.zip",
        archive_sha256: sha256,
        archive_bytes: bytes,
        signing_operation_id: Some(sign_op_id_str.as_str()),
        published_at: now,
    })
    .await
    .expect("record operator publication");
}

#[laravel::test(app = crate::app::testing)]
async fn operator_auto_delivery_targets_only_nick_with_user_applications_scope(app: Application) {
    let seen_targets: Arc<Mutex<Vec<(String, AppInstallOrder)>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_c = Arc::clone(&seen_targets);
    let agent = Agent::new_with_node(move |node, kind, params| {
        assert_eq!(kind, action::MACOS_APP_INSTALL);
        let order: AppInstallOrder = serde_json::from_value(params.clone()).expect("order");
        let receipt = ok_install_receipt(&order, None);
        seen_c.lock().expect("lock").push((node.to_owned(), order));
        Ok(receipt)
    });
    let gateway = gateway_with_agent(&app, Arc::clone(&agent)).await;

    let t0 = Utc::now();
    configure_s3_storage().await;
    publish_operator_release(COMMIT_V1, "0.1.0", ARCHIVE_SHA_V1, 24_800_000, t0).await;

    setup_macos_node(
        &gateway,
        &agent,
        POLAR_HOST,
        "10.44.0.12",
        true,
        Some(AGENT_COMMIT),
    )
    .await;
    setup_macos_node(
        &gateway,
        &agent,
        SIGNING_HOST,
        "10.44.0.13",
        true,
        Some(AGENT_COMMIT),
    )
    .await;
    setup_macos_node(
        &gateway,
        &agent,
        "studio",
        "10.44.0.14",
        true,
        Some(AGENT_COMMIT),
    )
    .await;

    let report = reconcile_with_options(&gateway, &test_opts(t0)).await;
    let op = report
        .apps
        .get(&ApprovedMacApp::Operator)
        .expect("operator report");
    assert_eq!(op.target_revision.as_deref(), Some(COMMIT_V1));
    assert_eq!(op.installed, vec![POLAR_HOST.to_owned()]);
    assert!(op.failed.is_empty());
    assert!(op.errors.is_empty());

    {
        let seen = seen_targets.lock().expect("lock");
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].0, "nick");
        assert_eq!(seen[0].1.app, ApprovedMacApp::Operator);
        assert_eq!(seen[0].1.expected_bundle_id, "com.nckrtl.operator");
        assert_eq!(seen[0].1.release_version, "0.1.0");
        assert_eq!(
            seen[0].1.install_scope,
            MacAppInstallScope::UserApplications
        );
        assert!(!seen[0].1.restart_if_running);
        assert!(seen[0].1.expected_cef_runtime.is_none());
        assert!(seen[0].1.download_url.contains("macos/operator/"));
    }

    // Neither `mini` nor `studio` receives a delivery ledger row for Operator.
    assert!(
        macos_app_deliveries::get(SIGNING_HOST, "operator")
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        macos_app_deliveries::get("studio", "operator")
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        macos_app_deliveries::get(POLAR_HOST, "operator")
            .await
            .unwrap()
            .is_some()
    );
}

async fn publish_vault_release(
    commit: &str,
    version: &str,
    sha256: &str,
    bytes: u64,
    now: DateTime<Utc>,
) {
    let sign_op = operations::record(
        SIGNING_HOST,
        action::MACOS_APP_SIGN,
        json!({
            "bundle": "vault",
            "release_version": version,
            "source_commit": commit,
        }),
    )
    .await
    .expect("record vault signing op");
    let mut finished_sign = sign_op.clone();
    finished_sign.status = Status::Succeeded;
    finished_sign.finished_at = Some(now);
    db::finish_operation(&finished_sign)
        .await
        .expect("finish vault signing op");

    let paths = ArtifactKey::MacosVault
        .object_paths(commit, "vault-macos-arm64.zip")
        .expect("vault paths");
    let sign_op_id_str = sign_op.id.to_string();
    storage_config::record_publication(&NewPublication {
        artifact_key: &ArtifactKey::MacosVault.as_str(),
        revision: commit,
        s3_prefix: &paths.prefix,
        archive_filename: "vault-macos-arm64.zip",
        archive_sha256: sha256,
        archive_bytes: bytes,
        signing_operation_id: Some(sign_op_id_str.as_str()),
        published_at: now,
    })
    .await
    .expect("record vault publication");
}

#[laravel::test(app = crate::app::testing)]
async fn vault_auto_delivery_targets_only_nick_with_applications_scope_and_no_restart(
    app: Application,
) {
    let seen_targets: Arc<Mutex<Vec<(String, AppInstallOrder)>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_c = Arc::clone(&seen_targets);
    let agent = Agent::new_with_node(move |node, kind, params| {
        assert_eq!(kind, action::MACOS_APP_INSTALL);
        let order: AppInstallOrder = serde_json::from_value(params.clone()).expect("order");
        let receipt = ok_install_receipt(&order, None);
        seen_c.lock().expect("lock").push((node.to_owned(), order));
        Ok(receipt)
    });
    let gateway = gateway_with_agent(&app, Arc::clone(&agent)).await;

    let t0 = Utc::now();
    configure_s3_storage().await;
    publish_vault_release(COMMIT_V1, "0.37.0", ARCHIVE_SHA_V1, 31_400_000, t0).await;

    setup_macos_node(
        &gateway,
        &agent,
        POLAR_HOST,
        "10.44.0.12",
        true,
        Some(AGENT_COMMIT),
    )
    .await;
    setup_macos_node(
        &gateway,
        &agent,
        SIGNING_HOST,
        "10.44.0.13",
        true,
        Some(AGENT_COMMIT),
    )
    .await;
    setup_macos_node(
        &gateway,
        &agent,
        "studio",
        "10.44.0.14",
        true,
        Some(AGENT_COMMIT),
    )
    .await;

    let report = reconcile_with_options(&gateway, &test_opts(t0)).await;
    let vault = report
        .apps
        .get(&ApprovedMacApp::Vault)
        .expect("vault report");
    assert_eq!(vault.target_revision.as_deref(), Some(COMMIT_V1));
    assert_eq!(vault.installed, vec![POLAR_HOST.to_owned()]);
    assert!(vault.failed.is_empty());
    assert!(vault.errors.is_empty());

    {
        let seen = seen_targets.lock().expect("lock");
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].0, "nick");
        assert_eq!(seen[0].1.app, ApprovedMacApp::Vault);
        assert_eq!(seen[0].1.expected_bundle_id, "com.nckrtl.vault.mac");
        assert_eq!(seen[0].1.release_version, "0.37.0");
        assert_eq!(seen[0].1.install_scope, MacAppInstallScope::Applications);
        assert!(!seen[0].1.restart_if_running);
        assert!(seen[0].1.expected_cef_runtime.is_none());
        assert!(seen[0].1.download_url.contains("macos/vault/"));
    }

    assert!(
        macos_app_deliveries::get(SIGNING_HOST, "vault")
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        macos_app_deliveries::get("studio", "vault")
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        macos_app_deliveries::get(POLAR_HOST, "vault")
            .await
            .unwrap()
            .is_some()
    );
}
