use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};

use chrono::{DateTime, TimeDelta, Utc};
use laravel::Application;
use orbit_hub_core::{
    db::{self, Status, idempotency as idb, tools},
    locks::{Key, ResourceKind},
    operations,
    release_storage::{ArtifactKey, NewPublication, RETIRED_KEYS, config as storage_config},
};
use orbit_proto::{
    ActionError, action,
    macos_app_install::{
        AppInstallOrder, AppInstallOutcome, AppInstallReceipt, ApprovedMacApp, MacAppInstallScope,
    },
    macos_signing::{
        CEF_PLATFORM, CEF_VERSION, MACOS_APP_INSTALL_CAPABILITY,
        MACOS_APP_INSTALL_DRIFT_SCAN_CAPABILITY, MACOS_APP_INSTALL_TEAM_ANCHOR_CAPABILITY,
        MACOS_APP_SIGN_CAPABILITY, MIN_CEF_SIGNED_ZIP_BYTES, Sha256Hex, SignedCefRuntimeBinding,
    },
    state::{KnownRoles, NodeState},
};
use serde_json::{Value, json};
use uuid::Uuid;

use super::*;
use crate::api::tests::state;
use crate::bus::{Bus, fake::Agent};
use crate::hub_release::ios_delivery::delivery_lock_key;

const SIGNING_HOST: &str = "signer-mac";
const DELIVERY_HOST: &str = "workstation-mac";
const TRUSTED_TEAM_ID: &str = "TEAMID1234";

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

/// How `app` is delivered while no pipeline configures it.
fn builtin_spec(app: ApprovedMacApp) -> ManagedAppSpec {
    managed_mac_apps(&[])
        .into_iter()
        .find(|managed| managed.builtin == Some(app))
        .and_then(ManagedAppSpec::new)
        .expect("built-in app")
}

async fn hub_with_agent(app: &Application, agent: Arc<Agent>) -> AppState {
    let mut app_state = (*state(app).await).clone();
    app_state.bus =
        Arc::new(Bus::new(app_state.nats.clone(), &app_state.subject_prefix).with_agent(agent));
    app_state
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

async fn publish_conn_mac_release(
    commit: &str,
    release_version: &str,
    archive_sha256: &str,
    archive_bytes: u64,
    published_at: DateTime<Utc>,
) -> Uuid {
    publish_conn_mac_release_under(
        &ArtifactKey::macos_conn(),
        "conn-macos-arm64.zip",
        commit,
        release_version,
        archive_sha256,
        archive_bytes,
        published_at,
    )
    .await
}

async fn publish_conn_mac_release_under(
    artifact_key: &ArtifactKey,
    archive_filename: &str,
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
    orbit_hub_core::testing::ensure_node(SIGNING_HOST).await;
    let sign_op = operations::record(
        SIGNING_HOST,
        action::MACOS_APP_SIGN,
        json!({
            "bundle": ApprovedMacApp::ConnMac.bundle().wire_name(),
            "bundle_id": ApprovedMacApp::ConnMac.bundle_id(),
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

    let paths = artifact_key
        .object_paths(commit, archive_filename)
        .expect("paths");
    let sign_op_id_str = sign_op.id.to_string();
    storage_config::record_publication(&NewPublication {
        artifact_key: &artifact_key.as_str(),
        revision: commit,
        s3_prefix: &paths.prefix,
        archive_filename,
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
    app_state: &AppState,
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
        let mut hb = orbit_hub_core::presence::test_beat(name);
        hb.seal_key = seal_key;
        hb.runtime_version = runtime_version.map(str::to_owned);
        app_state.presence.test_put(hb, now);
    }
    if name == SIGNING_HOST {
        app_state.node_states.record_known_roles(
            name,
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
}

/// Registers an offline signing node advertising `macos.app_sign` and `TRUSTED_TEAM_ID`
/// so single-node delivery tests resolve the expected Apple Team ID without adding an extra
/// online delivery target.
async fn register_offline_signing_identity(app_state: &AppState, agent: &Arc<Agent>) {
    setup_macos_node(app_state, agent, SIGNING_HOST, "10.44.0.11", false, None).await;
}

fn ok_install_receipt(order: &AppInstallOrder, previous_commit: Option<&str>) -> Value {
    let app_name = order
        .app
        .as_builtin()
        .map_or("Custom.app", ApprovedMacApp::app_name);
    let install_path = match order.install_scope {
        MacAppInstallScope::Applications => format!("/Applications/{app_name}"),
        MacAppInstallScope::UserApplications => format!("/Users/testuser/Applications/{app_name}"),
    };
    serde_json::to_value(AppInstallReceipt {
        app: order.app.clone(),
        outcome: AppInstallOutcome::Installed,
        source_commit: order.source_commit.clone(),
        release_version: order.release_version.clone(),
        archive_sha256: order.expected_archive_sha256.clone(),
        install_path,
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
    let app_state = hub_with_agent(&app, Arc::clone(&agent)).await;

    setup_macos_node(
        &app_state,
        &agent,
        DELIVERY_HOST,
        "10.44.0.12",
        true,
        Some(AGENT_COMMIT),
    )
    .await;

    let report = reconcile(&app_state, None).await;
    assert!(!report.s3_configured);
    assert!(report.target_revision.is_none());
    assert!(report.errors.is_empty());
    assert_eq!(dispatches.load(Ordering::SeqCst), 0);
    assert!(
        tools::find_orbit_app(DELIVERY_HOST, "conn")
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
    let app_state = hub_with_agent(&app, Arc::clone(&agent)).await;

    let t0 = Utc::now();
    configure_s3_storage().await;
    register_offline_signing_identity(&app_state, &agent).await;
    publish_conn_mac_release(COMMIT_V1, "0.9.1", ARCHIVE_SHA_V1, 50_000_000, t0).await;

    setup_macos_node(
        &app_state,
        &agent,
        DELIVERY_HOST,
        "10.44.0.12",
        true,
        Some(AGENT_COMMIT),
    )
    .await;
    // Also add an offline Mac, a baseline Mac, and a Linux node — all MUST be ignored.
    setup_macos_node(
        &app_state,
        &agent,
        "offline-mac",
        "10.44.0.13",
        false,
        Some(AGENT_COMMIT),
    )
    .await;
    setup_macos_node(
        &app_state,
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
    app_state
        .presence
        .test_heartbeat("linux-box", t0)
        .await
        .expect("linux hb");

    // Pass 1: Initial install of V1 on nick.
    let r1 = reconcile_with_options(&app_state, &test_opts(t0)).await;
    assert!(r1.s3_configured);
    assert_eq!(r1.target_revision.as_deref(), Some(COMMIT_V1));
    assert_eq!(r1.installed, vec![DELIVERY_HOST]);
    assert!(r1.errors.is_empty(), "errors: {:?}", r1.errors);

    // Verify order details & zero secret persistence in SQLite.
    {
        let orders = seen_orders.lock().expect("lock");
        assert_eq!(orders.len(), 1);
        let ord = &orders[0];
        assert_eq!(ord.app, ApprovedMacApp::ConnMac);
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

    let ledger_v1 = tools::find_orbit_app(DELIVERY_HOST, "conn")
        .await
        .unwrap()
        .expect("tool row");
    assert_eq!(ledger_v1.status, "installed");
    assert_eq!(ledger_v1.desired_version.as_deref(), Some(COMMIT_V1));
    assert_eq!(ledger_v1.installed_version.as_deref(), Some(COMMIT_V1));
    assert!(ledger_v1.previous_version.is_none());
    assert!(ledger_v1.error_code.is_none());
    assert_eq!(ledger_v1.delivery_attempts, 0);
    assert!(ledger_v1.installed_at.is_some());

    // Verify operation params NEVER store presigned URL or credentials and deterministic idempotency key exists.
    let idemp = idb::find(
        IDEMPOTENCY_CALLER,
        action::MACOS_APP_INSTALL,
        &idempotency_key(ApprovedMacApp::ConnMac, DELIVERY_HOST, COMMIT_V1),
    )
    .await
    .unwrap()
    .expect("idempotency key recorded");
    let op = db::get_operation(idemp.operation_id)
        .await
        .unwrap()
        .unwrap();
    // The public input, the receipt and the ledger name the app alike.
    assert_eq!(
        (&op.input["app"], &op.input["package"]),
        (&json!("conn"), &json!("conn"))
    );
    assert_eq!(op.result.as_ref().unwrap()["app"], op.input["app"]);
    let params_str = op.input.to_string();
    assert!(!params_str.contains("X-Amz-Signature"));
    assert!(!params_str.contains("download_url"));
    assert!(!params_str.contains(S3_SECRET_KEY));

    // Pass 2: Already-converged node is skipped cleanly with zero extra dispatches.
    let r2 = reconcile_with_options(&app_state, &test_opts(t0 + TimeDelta::minutes(1))).await;
    assert_eq!(r2.skipped_up_to_date, vec![DELIVERY_HOST]);
    assert!(r2.installed.is_empty());
    assert_eq!(seen_orders.lock().expect("lock").len(), 1);

    // Pass 3: Publish V2 within 15m cooldown -> deferred cleanly; after 15m -> upgrades nick and
    // shifts V1 into `previous_revision`!
    let t_early = t0 + TimeDelta::minutes(5);
    publish_conn_mac_release(COMMIT_V2, "0.9.2", ARCHIVE_SHA_V2, 51_000_000, t_early).await;

    let r_early = reconcile_with_options(&app_state, &test_opts(t_early)).await;
    assert_eq!(r_early.cooldown_deferred, vec![DELIVERY_HOST]);
    assert_eq!(
        r_early.next_cooldown_wake,
        Some(Duration::from_secs(10 * 60))
    );
    assert!(r_early.installed.is_empty());
    assert_eq!(seen_orders.lock().expect("lock").len(), 1);

    let t2 = t0 + TimeDelta::minutes(15);
    let r3 = reconcile_with_options(&app_state, &test_opts(t2)).await;
    assert_eq!(r3.installed, vec![DELIVERY_HOST]);
    assert!(r3.cooldown_deferred.is_empty());
    assert!(r3.next_cooldown_wake.is_none());
    assert_eq!(seen_orders.lock().expect("lock").len(), 2);

    let ledger_v2 = tools::find_orbit_app(DELIVERY_HOST, "conn")
        .await
        .unwrap()
        .expect("tool row");
    assert_eq!(ledger_v2.status, "installed");
    assert_eq!(ledger_v2.desired_version.as_deref(), Some(COMMIT_V2));
    assert_eq!(ledger_v2.installed_version.as_deref(), Some(COMMIT_V2));
    assert_eq!(
        ledger_v2.previous_version.as_deref(),
        Some(COMMIT_V1),
        "upgrade must shift prior installed_version into previous_version"
    );
    assert_eq!(ledger_v2.delivery_attempts, 0);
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
    let app_state = hub_with_agent(&app, Arc::clone(&agent)).await;

    let t0 = Utc::now();
    configure_s3_storage().await;
    publish_conn_mac_release(COMMIT_V1, "0.9.1", ARCHIVE_SHA_V1, 50_000_000, t0).await;

    setup_macos_node(
        &app_state,
        &agent,
        DELIVERY_HOST,
        "10.44.0.12",
        true,
        Some(AGENT_COMMIT),
    )
    .await;
    setup_macos_node(
        &app_state,
        &agent,
        SIGNING_HOST,
        "10.44.0.11",
        true,
        Some(AGENT_COMMIT),
    )
    .await;

    // Hold iOS delivery lock on the delivery host and MacosSigning lock on the signing host.
    let delivery_claim = app_state
        .locks
        .try_claim([delivery_lock_key(DELIVERY_HOST)])
        .expect("claim delivery lock");
    let signing_claim = app_state
        .locks
        .try_claim([Key::new(ResourceKind::MacosSigning, SIGNING_HOST)])
        .expect("claim signing lock");

    let r1 = reconcile_with_options(&app_state, &test_opts(t0)).await;
    assert_eq!(r1.deferred_busy, vec![DELIVERY_HOST, SIGNING_HOST]);
    assert!(r1.installed.is_empty());
    assert_eq!(dispatches.load(Ordering::SeqCst), 0);

    // Repeat busy deferral must NOT burn attempts.
    let r2 = reconcile_with_options(&app_state, &test_opts(t0 + TimeDelta::seconds(30))).await;
    assert_eq!(r2.deferred_busy, vec![DELIVERY_HOST, SIGNING_HOST]);
    for node in [DELIVERY_HOST, SIGNING_HOST] {
        let row = tools::find_orbit_app(node, "conn").await.unwrap().unwrap();
        assert_eq!(row.status, "pending");
        assert_eq!(row.available_version.as_deref(), Some(COMMIT_V1));
        assert_eq!(
            row.delivery_attempts, 0,
            "busy deferrals must never burn attempts"
        );
    }

    // Release locks -> both nodes immediately converge!
    drop(delivery_claim);
    drop(signing_claim);

    let r3 = reconcile_with_options(&app_state, &test_opts(t0 + TimeDelta::minutes(1))).await;
    assert_eq!(r3.installed, vec![DELIVERY_HOST, SIGNING_HOST]);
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
    let app_state = hub_with_agent(&app, Arc::clone(&agent)).await;

    let t0 = Utc::now();
    configure_s3_storage().await;
    register_offline_signing_identity(&app_state, &agent).await;
    publish_conn_mac_release(COMMIT_V1, "0.9.1", ARCHIVE_SHA_V1, 50_000_000, t0).await;
    setup_macos_node(
        &app_state,
        &agent,
        DELIVERY_HOST,
        "10.44.0.12",
        true,
        Some(AGENT_COMMIT),
    )
    .await;

    // Fail 3 times on V1.
    for i in 1..=3u32 {
        let r = reconcile_with_options(
            &app_state,
            &test_opts(t0 + TimeDelta::seconds(i64::from(i))),
        )
        .await;
        assert_eq!(r.failed.len(), 1);
        let row = tools::find_orbit_app(DELIVERY_HOST, "conn")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.status, "failed");
        assert_eq!(row.delivery_attempts, i64::from(i));
        assert_eq!(row.failed_operation.as_deref(), Some("install"));
        assert!(row.error_code.is_some());
        let err = &r.failed[0].1;
        assert!(
            !err.contains("X-Amz-Signature"),
            "presigned signature leaked into error: {err}"
        );
        assert!(
            !err.contains("X-Amz-Credential"),
            "presigned credential leaked into error: {err}"
        );
        assert!(
            !err.contains(S3_ACCESS_KEY),
            "access key leaked into error: {err}"
        );
        assert!(
            !err.contains("supersecret_token_value"),
            "bearer token leaked into error: {err}"
        );
        assert!(
            err.contains("?<redacted>"),
            "expected redacted URL placeholder in error: {err}"
        );
    }

    // 4th attempt 5 minutes later (inside 15m backoff window) MUST be skipped!
    let r_backoff =
        reconcile_with_options(&app_state, &test_opts(t0 + TimeDelta::minutes(5))).await;
    assert_eq!(r_backoff.skipped_backoff, vec![DELIVERY_HOST]);
    assert_eq!(attempts.load(Ordering::SeqCst), 3);

    // Publishing a newer V2 revision MUST immediately bypass backoff and reset attempts!
    let t_new = t0 + TimeDelta::minutes(6);
    publish_conn_mac_release(COMMIT_V2, "0.9.2", ARCHIVE_SHA_V2, 51_000_000, t_new).await;
    let r_v2 = reconcile_with_options(&app_state, &test_opts(t_new)).await;
    assert_eq!(r_v2.installed, vec![DELIVERY_HOST]);
    assert_eq!(attempts.load(Ordering::SeqCst), 4);

    let row = tools::find_orbit_app(DELIVERY_HOST, "conn")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.status, "installed");
    assert_eq!(row.installed_version.as_deref(), Some(COMMIT_V2));
    assert_eq!(row.delivery_attempts, 0);
    assert!(row.error_code.is_none());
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
    let app_state = hub_with_agent(&app, Arc::clone(&agent)).await;

    let t0 = Utc::now();
    configure_s3_storage().await;
    register_offline_signing_identity(&app_state, &agent).await;
    publish_conn_mac_release(COMMIT_V1, "0.9.1", ARCHIVE_SHA_V1, 50_000_000, t0).await;
    setup_macos_node(
        &app_state,
        &agent,
        DELIVERY_HOST,
        "10.44.0.12",
        true,
        Some(AGENT_COMMIT),
    )
    .await;

    for i in 0..3 {
        let _ = reconcile_with_options(&app_state, &test_opts(t0 + TimeDelta::seconds(i))).await;
    }
    assert_eq!(attempts.load(Ordering::SeqCst), 3);

    // After 16 minutes (> 15m backoff), same revision retries and succeeds!
    let r_retry = reconcile_with_options(&app_state, &test_opts(t0 + TimeDelta::minutes(16))).await;
    assert_eq!(r_retry.installed, vec![DELIVERY_HOST]);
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
    let app_state = hub_with_agent(&app, Arc::clone(&agent)).await;

    let t0 = Utc::now();
    configure_s3_storage().await;
    register_offline_signing_identity(&app_state, &agent).await;
    publish_conn_mac_release(COMMIT_V1, "0.9.1", ARCHIVE_SHA_V1, 50_000_000, t0).await;
    setup_macos_node(
        &app_state,
        &agent,
        DELIVERY_HOST,
        "10.44.0.12",
        true,
        Some(AGENT_COMMIT),
    )
    .await;

    let g1 = app_state.clone();
    let g2 = app_state.clone();
    let task1 =
        laravel::task::spawn(async move { reconcile_with_options(&g1, &test_opts(t0)).await });

    // Wait until task1 has dispatched the order and the fake agent is holding its receipt.
    agent.wait_for_held_receipt().await;

    // Concurrent reconcile while task1 is in flight MUST skip cleanly without double-dispatching!
    let r2 = reconcile_with_options(&g2, &test_opts(t0)).await;
    assert_eq!(r2.skipped_in_flight, vec![DELIVERY_HOST]);
    assert!(r2.deferred_busy.is_empty());
    assert!(r2.installed.is_empty());

    // Release task1's receipt and verify exactly 1 dispatch happened total.
    app_state.bus.release_held();
    let r1 = task1.await.expect("task1");
    assert_eq!(r1.installed, vec![DELIVERY_HOST]);
    assert_eq!(dispatches.load(Ordering::SeqCst), 1);
}

#[laravel::test(app = crate::app::testing)]
async fn interrupt_release_unblocks_running_delivery_after_restart(app: Application) {
    let agent = Agent::new(|_kind, _params| Ok(json!({})));
    let app_state = hub_with_agent(&app, Arc::clone(&agent)).await;

    let t0 = Utc::now();
    setup_macos_node(
        &app_state,
        &agent,
        DELIVERY_HOST,
        "10.44.0.12",
        true,
        Some(AGENT_COMMIT),
    )
    .await;

    let op = operations::record(
        DELIVERY_HOST,
        action::MACOS_APP_INSTALL,
        json!({
            "app": "conn",
            "source_commit": COMMIT_V1,
        }),
    )
    .await
    .expect("record op");
    let tool = tools::ensure_orbit_app_enrolled(DELIVERY_HOST, "conn", Some("Conn for Mac"), t0)
        .await
        .unwrap();
    assert!(
        tools::claim_orbit_app_delivery(tool.id, COMMIT_V1, false, t0)
            .await
            .unwrap()
    );

    // Simulate Hub restart interrupting the running operation.
    operations::interrupt::release(&op).await.unwrap();

    let tool_after = tools::find_orbit_app(DELIVERY_HOST, "conn")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(tool_after.status, "pending");
    assert_eq!(tool_after.delivery_attempts, 0);
}

#[test]
fn redact_delivery_error_scrubs_presigned_urls_and_credentials() {
    let raw = "download failed for https://nl-ams1.upcloudobjects.com/orbit-releases/macos/conn/aaa/conn.zip?X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Credential=AKIASECRET/20261217/nl-ams1/s3/aws4_request&X-Amz-Signature=deadbeefcafebabe0123456789 (status 403)";
    let redacted = redact_delivery_error(raw);
    assert!(!redacted.contains("AKIASECRET"));
    assert!(!redacted.contains("deadbeefcafebabe"));
    assert!(!redacted.contains("X-Amz-Signature"));
    assert!(redacted.contains(
        "https://nl-ams1.upcloudobjects.com/orbit-releases/macos/conn/aaa/conn.zip?<redacted>"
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

#[laravel::test(app = crate::app::testing)]
async fn delivery_reads_only_the_products_own_key(app: Application) {
    let agent = Agent::new(|_, _| panic!("nothing is published for delivery"));
    let app_state = hub_with_agent(&app, Arc::clone(&agent)).await;
    let t0 = Utc::now();
    configure_s3_storage().await;
    register_offline_signing_identity(&app_state, &agent).await;
    setup_macos_node(
        &app_state,
        &agent,
        DELIVERY_HOST,
        "10.44.0.12",
        true,
        Some(AGENT_COMMIT),
    )
    .await;
    publish_conn_mac_release_under(
        &ArtifactKey::macos("other-conn").unwrap(),
        "conn-macos-arm64.zip",
        COMMIT_V1,
        "0.9.1",
        ARCHIVE_SHA_V1,
        50_000_000,
        t0,
    )
    .await;
    let report = reconcile_with_options(&app_state, &test_opts(t0)).await;
    assert!(report.installed.is_empty(), "{report:?}");
    assert_eq!(report.target_revision, None);
}

/// A release pipelines file with one pipeline, which delivers Conn for Mac from `storage`.
fn conn_pipeline_toml(id: &str, storage: &str, delivers: bool) -> String {
    format!(
        r#"
schema = 1
[[pipelines]]
id = "{id}"
kind = "macos_app"
[pipelines.source]
repository = "hardimpactdev/orbit"
workflow_path = ".github/workflows/ci.yml"
gate_jobs = ["Required checks"]
build_job = "Build"
attest_job = "Attest"
verify_job = "Verify"
verify_steps = ["Verify"]
verified_artifact_prefix = "verified"
[pipelines.signing]
target_id = "conn"
[pipelines.storage]
artifact_key = "{storage}"
archive_filename = "conn-macos-arm64.zip"
[pipelines.delivery]
enabled = {delivers}
target_id = "conn"
"#
    )
}

/// A pipeline of a built-in app that still names a retired key delivers what is under the app's own key: never the only
/// release under the retired one, and not a newer one there either.
#[laravel::test(app = crate::app::testing)]
async fn a_configured_retired_key_never_selects_a_release(app: Application) {
    let urls: Arc<Mutex<Vec<String>>> = Arc::default();
    let seen = Arc::clone(&urls);
    let agent = Agent::new(move |kind, params| {
        assert_eq!(kind, action::MACOS_APP_INSTALL);
        let order: AppInstallOrder = serde_json::from_value(params.clone()).expect("valid order");
        let receipt = ok_install_receipt(&order, None);
        seen.lock().expect("lock").push(order.download_url);
        Ok(receipt)
    });
    let app_state = hub_with_agent(&app, Arc::clone(&agent)).await;
    let t0 = Utc::now();
    configure_s3_storage().await;
    register_offline_signing_identity(&app_state, &agent).await;
    setup_macos_node(
        &app_state,
        &agent,
        DELIVERY_HOST,
        "10.44.0.12",
        true,
        Some(AGENT_COMMIT),
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("release-pipelines.toml");
    std::fs::write(&file, conn_pipeline_toml("conn", RETIRED_KEYS[0], true)).unwrap();
    // A start of the Hub, which imports the file again, then a delivery pass.
    let pass = async |at| {
        release_pipelines::import_file_from_path(&file)
            .await
            .expect("import");
        let report = reconcile_with_options(&app_state, &test_opts(at)).await;
        assert!(report.errors.is_empty(), "{report:?}");
        report
    };
    let retired = ArtifactKey::parse(RETIRED_KEYS[0]).unwrap();
    let publish = async |key: &ArtifactKey, commit, version, sha, at| {
        publish_conn_mac_release_under(
            key,
            "conn-macos-arm64.zip",
            commit,
            version,
            sha,
            50_000_000,
            at,
        )
        .await
    };

    publish(&retired, COMMIT_V1, "0.9.1", ARCHIVE_SHA_V1, t0).await;
    for _ in 0..2 {
        let report = pass(t0).await;
        assert!(report.installed.is_empty(), "{report:?}");
        assert_eq!(report.target_revision, None);
    }

    let t1 = t0 + TimeDelta::minutes(20);
    let own = ArtifactKey::macos_conn();
    publish(&own, COMMIT_V2, "0.9.2", ARCHIVE_SHA_V2, t1).await;
    let t2 = t1 + TimeDelta::minutes(1);
    publish(&retired, COMMIT_V3, "0.9.3", ARCHIVE_SHA_V3, t2).await;
    let installed = pass(t2).await;
    assert_eq!(installed.installed, vec![DELIVERY_HOST], "{installed:?}");
    let settled = pass(t2 + TimeDelta::minutes(20)).await;
    assert!(settled.installed.is_empty(), "{settled:?}");
    assert_eq!(settled.target_revision.as_deref(), Some(COMMIT_V2));
    let urls = urls.lock().expect("lock");
    assert_eq!(urls.len(), 1);
    assert!(
        urls[0].contains(&format!("/macos/conn/{COMMIT_V2}/")),
        "{urls:?}"
    );
}

/// A file owns the pipeline an operator configured under a product's former id. The upgrade and every later import of the
/// file leave that one row, which alone decides about delivery, and the product is signed once.
#[laravel::test(app = crate::app::testing)]
async fn a_file_managed_pipeline_stays_the_one_configuration_across_the_upgrade(_app: Application) {
    use crate::hub_release::automation::{FORMER_PRODUCT_IDS, stands_for_a_product};
    use orbit_hub_core::release_pipelines::{import_file_from_path, list_release_pipelines};

    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("release-pipelines.toml");
    let id = FORMER_PRODUCT_IDS[2];
    let configure = |delivers| {
        std::fs::write(&file, conn_pipeline_toml(id, RETIRED_KEYS[0], delivers)).unwrap()
    };
    let source =
        crate::github::release::Settings::new("hardimpactdev/orbit", "Required checks".into())
            .unwrap();
    // What a start of the Hub does with the file, then how often Conn for Mac is configured for delivery.
    let start = async || {
        crate::app::migrate().await.unwrap();
        import_file_from_path(&file).await.expect("import");
        let records = list_release_pipelines().await.unwrap();
        let ids: Vec<_> = records.iter().map(|r| r.pipeline.id.as_str()).collect();
        assert_eq!(ids, [id]);
        assert!(stands_for_a_product(&source, &records[0].pipeline));
        let mut errors = Vec::new();
        let apps = load_managed_apps(&mut errors).await;
        assert!(errors.is_empty(), "{errors:?}");
        apps.iter()
            .filter(|app| app.builtin == Some(ApprovedMacApp::ConnMac))
            .inspect(|app| assert_eq!(app.artifact_key, ArtifactKey::macos_conn()))
            .count()
    };

    configure(true);
    assert_eq!(start().await, 1);
    crate::app::upgrade_signing_product_names().await;
    for _ in 0..2 {
        assert_eq!(start().await, 1);
    }
    configure(false);
    for _ in 0..2 {
        assert_eq!(start().await, 0, "the operator disabled it");
    }

    // Only a macOS pipeline of the Hub's own repository stands for a product.
    let mut pipeline = list_release_pipelines().await.unwrap().remove(0).pipeline;
    for id in FORMER_PRODUCT_IDS
        .into_iter()
        .chain(["conn", "conn-server", "darwin-agent"])
    {
        pipeline.id = orbit_proto::macos_signing::TargetId::parse(id).unwrap();
        assert!(stands_for_a_product(&source, &pipeline), "{id}");
    }
    for kind in [
        release_pipelines::PipelineKind::IosDevice,
        release_pipelines::PipelineKind::MacosChromium,
    ] {
        let other = release_pipelines::ReleasePipeline {
            kind,
            ..pipeline.clone()
        };
        assert!(!stands_for_a_product(&source, &other), "{kind:?}");
    }
    pipeline.source.repository = "acme/desktop-app".into();
    assert!(!stands_for_a_product(&source, &pipeline));
}

/// A Hub whose Tool requests start no delivery of their own, so a test decides when one runs.
fn without_delivery_wake() -> Application {
    crate::app::testing_with(|state| state.orbit_app_delivery_wake = None)
}

/// A pipeline without a delivery section delivers only where its Tool is enrolled. One known by a former id installs that
/// app, under a package of its own here, so enrolling the app by its present name has to find that package: on a Mac that
/// has the Tool, and on a fresh one, which then gets the release.
#[laravel::test(app = without_delivery_wake)]
async fn enrolling_an_app_finds_the_package_its_pipeline_delivers(app: Application) {
    const FRESH_HOST: &str = "fresh-mac";
    let orders: Arc<Mutex<Vec<AppInstallOrder>>> = Arc::default();
    let seen = Arc::clone(&orders);
    let agent = Agent::new(move |kind, params| {
        assert_eq!(kind, action::MACOS_APP_INSTALL);
        let order: AppInstallOrder = serde_json::from_value(params.clone()).expect("order");
        let receipt = ok_install_receipt(&order, None);
        seen.lock().expect("lock").push(order);
        Ok(receipt)
    });
    let app_state = hub_with_agent(&app, Arc::clone(&agent)).await;
    crate::api::tests::record_serving().await;
    let hub = state(&app).await;
    let t0 = Utc::now();
    configure_s3_storage().await;
    register_offline_signing_identity(&app_state, &agent).await;
    for (host, ip) in [(DELIVERY_HOST, "10.44.0.12"), (FRESH_HOST, "10.44.0.13")] {
        setup_macos_node(&app_state, &agent, host, ip, true, Some(AGENT_COMMIT)).await;
    }
    let toml = conn_pipeline_toml("station", "macos/conn-server", true);
    let mut pipeline = toml::from_str::<release_pipelines::ReleasePipelinesFile>(&toml)
        .unwrap()
        .pipelines
        .remove(0);
    pipeline.package = Some("server-mac".into());
    pipeline.signing.as_mut().unwrap().target_id =
        orbit_proto::macos_signing::TargetId::parse("conn_server").unwrap();
    pipeline.delivery = None;
    let pipelines = [pipeline];
    let existing = tools::ensure_orbit_app_enrolled(DELIVERY_HOST, "server-mac", None, t0)
        .await
        .unwrap();
    tools::mark_orbit_app_installed(existing.id, COMMIT_V1, None, false, t0)
        .await
        .unwrap();
    tools::set_pinned(existing.id, true).await.unwrap();
    publish_conn_server_release(COMMIT_V2, "0.9.2", ARCHIVE_SHA_V2, 50_000_000, t0, true).await;

    orbit_hub_core::testing::upgrade_mac_app_names(&pipelines).await;
    for hour in 1..=2 {
        orbit_hub_core::testing::import_managed_pipelines(&pipelines).await;
        let at = t0 + TimeDelta::hours(hour);
        let report = reconcile_with_options(&app_state, &test_opts(at)).await;
        assert!(report.errors.is_empty(), "{report:?}");
        assert!(report.installed.is_empty(), "{report:?}");
        assert_eq!(report.skipped_pinned, [DELIVERY_HOST]);
    }

    let enroll = async |node: &str| {
        crate::api::tests::call(
            &hub,
            axum::http::Method::POST,
            "/api/v1/tools",
            Some(json!({"node": node, "manager": "orbit", "package": "conn_server"})),
        )
        .await
    };
    let (status, answer) = enroll(DELIVERY_HOST).await;
    assert_eq!(status, 200, "{answer}");
    assert_eq!(answer["data"]["id"], existing.id);
    let (status, answer) = enroll(FRESH_HOST).await;
    assert_eq!(status, 201, "{answer}");
    assert_eq!(answer["data"]["package"], "server-mac");
    assert_eq!(answer["data"]["display_name"], "Conn Server");
    let fresh = answer["data"]["id"].as_i64().unwrap();
    assert_eq!(enroll(FRESH_HOST).await.1["data"]["id"], fresh);

    orbit_hub_core::testing::import_managed_pipelines(&pipelines).await;
    let report = reconcile_with_options(&app_state, &test_opts(t0 + TimeDelta::hours(3))).await;
    assert!(report.errors.is_empty(), "{report:?}");
    assert_eq!(report.installed, [FRESH_HOST], "{report:?}");
    assert_eq!(report.skipped_pinned, [DELIVERY_HOST]);
    let orders = std::mem::take(&mut *orders.lock().expect("lock"));
    assert_eq!(orders.len(), 1);
    assert_eq!(orders[0].app, ApprovedMacApp::ConnServer);
    assert_eq!(orders[0].source_commit, COMMIT_V2);
    let rows: BTreeSet<_> = tools::list_orbit_apps()
        .await
        .unwrap()
        .into_iter()
        .map(|t| (t.id, t.node, t.package, t.installed_version))
        .collect();
    let row = |id: i64, node: &str, commit: &str| {
        let installed = Some(commit.to_owned());
        (id, node.to_owned(), "server-mac".to_owned(), installed)
    };
    assert_eq!(
        rows,
        BTreeSet::from([
            row(existing.id, DELIVERY_HOST, COMMIT_V1),
            row(fresh, FRESH_HOST, COMMIT_V2),
        ])
    );
}

/// A pipeline as an operator configured it before the upgrade.
#[derive(Clone, Copy)]
struct FormerPipeline {
    id: &'static str,
    enabled: bool,
    package: Option<&'static str>,
    target: &'static str,
    delivers: bool,
}

impl FormerPipeline {
    const fn new(id: &'static str, package: Option<&'static str>, target: &'static str) -> Self {
        Self {
            id,
            enabled: true,
            package,
            target,
            delivers: true,
        }
    }
}

/// Every configuration of `app` before the upgrade, and what it recorded.
struct FormerConfig {
    app: ApprovedMacApp,
    pipelines: Vec<FormerPipeline>,
    /// How many of `pipelines` an earlier start saved. The file alone holds the others.
    saved: usize,
    /// The package a pinned install was recorded under, and the one it has after the upgrade.
    row: Option<(&'static str, &'static str)>,
}

/// Takes `config` through the upgrade of a Mac that runs the app's V1, pinned, and through three starts of the Hub, which
/// import the operator's file again before a delivery pass with V2 published. Nothing installs, and the one Tool row
/// stays the one the configuration in force finds.
async fn a_former_config_stays_in_force(app: Application, config: FormerConfig) {
    let agent = Agent::new(|kind, _| panic!("dispatched {kind}"));
    let app_state = hub_with_agent(&app, Arc::clone(&agent)).await;
    let t0 = Utc::now();
    configure_s3_storage().await;
    register_offline_signing_identity(&app_state, &agent).await;
    setup_macos_node(
        &app_state,
        &agent,
        DELIVERY_HOST,
        "10.44.0.12",
        true,
        Some(AGENT_COMMIT),
    )
    .await;
    let FormerConfig {
        app,
        pipelines,
        saved,
        row,
    } = config;
    let delivers = pipelines.iter().any(|p| p.enabled && p.delivers);
    let pipelines: Vec<_> = pipelines
        .into_iter()
        .map(|former| {
            let toml = conn_pipeline_toml(
                former.id,
                &ArtifactKey::macos_app(app).as_str(),
                former.delivers,
            );
            let mut pipeline = toml::from_str::<release_pipelines::ReleasePipelinesFile>(&toml)
                .unwrap()
                .pipelines
                .remove(0);
            let target = orbit_proto::macos_signing::TargetId::parse(former.target).unwrap();
            pipeline.enabled = former.enabled;
            pipeline.package = former.package.map(str::to_owned);
            pipeline.signing.as_mut().unwrap().target_id = target.clone();
            pipeline.delivery.as_mut().unwrap().target_id = target;
            pipeline
        })
        .collect();

    let mut expected = Vec::new();
    if let Some((before, after)) = row {
        let tool = tools::ensure_orbit_app_enrolled(DELIVERY_HOST, before, None, t0)
            .await
            .unwrap();
        tools::mark_orbit_app_installed(tool.id, COMMIT_V1, None, false, t0)
            .await
            .unwrap();
        tools::set_pinned(tool.id, true).await.unwrap();
        expected.push((tool.id, after.to_owned(), Some(COMMIT_V1.to_owned()), true));
    }
    match app {
        ApprovedMacApp::ConnMac => {
            publish_conn_mac_release(COMMIT_V2, "0.9.2", ARCHIVE_SHA_V2, 50_000_000, t0).await
        }
        _ => {
            publish_conn_server_release(COMMIT_V2, "0.9.2", ARCHIVE_SHA_V2, 50_000_000, t0, true)
                .await
        }
    };
    orbit_hub_core::testing::upgrade_mac_app_names(&pipelines[..saved]).await;

    for start in 1..=3 {
        // The first pass runs on what the upgrade saved, when that is everything.
        if start > 1 || saved < pipelines.len() {
            orbit_hub_core::testing::import_managed_pipelines(&pipelines).await;
        }
        let report =
            reconcile_with_options(&app_state, &test_opts(t0 + TimeDelta::hours(start))).await;
        assert!(report.errors.is_empty(), "{report:?}");
        assert!(report.installed.is_empty(), "{report:?}");
        let held = if delivers {
            vec![DELIVERY_HOST]
        } else {
            vec![]
        };
        assert_eq!(report.skipped_pinned, held, "{report:?}");
        // A disabled app is not even considered, where every other one is.
        assert_eq!(report.apps.contains_key(&app), delivers, "{report:?}");
        assert!(report.apps.contains_key(&ApprovedMacApp::Orbit));
        let rows: Vec<_> = tools::list_orbit_apps()
            .await
            .unwrap()
            .into_iter()
            .map(|t| (t.id, t.package, t.installed_version, t.pinned))
            .collect();
        assert_eq!(rows, expected);
        let records = release_pipelines::list_release_pipelines().await.unwrap();
        let ids: BTreeSet<_> = records.iter().map(|r| r.pipeline.id.as_str()).collect();
        assert_eq!(ids, pipelines.iter().map(|p| p.id.as_str()).collect());
    }
}

/// A pipeline's id is its operator's. One that is an app's former name finds the app's present Tool, with or without a
/// package, and never the retired one.
#[laravel::test(app = crate::app::testing)]
async fn a_pin_holds_for_a_pipeline_with_a_former_id(app: Application) {
    let config = FormerConfig {
        app: ApprovedMacApp::ConnMac,
        pipelines: vec![FormerPipeline::new("commander", None, "conn")],
        saved: 1,
        row: Some(("commander", "conn")),
    };
    a_former_config_stays_in_force(app, config).await;
}

#[laravel::test(app = crate::app::testing)]
async fn a_pin_holds_for_a_pipeline_with_a_former_id_and_target(app: Application) {
    let config = FormerConfig {
        app: ApprovedMacApp::ConnServer,
        pipelines: vec![FormerPipeline::new("station", None, "station")],
        saved: 1,
        row: Some(("station", "conn_server")),
    };
    a_former_config_stays_in_force(app, config).await;
}

#[laravel::test(app = crate::app::testing)]
async fn a_pin_holds_for_a_former_package(app: Application) {
    let config = FormerConfig {
        app: ApprovedMacApp::ConnMac,
        pipelines: vec![FormerPipeline::new(
            "desk-conn",
            Some("commander"),
            "commander",
        )],
        saved: 1,
        row: Some(("commander", "conn")),
    };
    a_former_config_stays_in_force(app, config).await;
}

#[laravel::test(app = crate::app::testing)]
async fn a_pin_holds_for_a_former_package_only_the_file_holds(app: Application) {
    let config = FormerConfig {
        app: ApprovedMacApp::ConnServer,
        pipelines: vec![FormerPipeline::new(
            "server-mac",
            Some("station"),
            "station",
        )],
        saved: 0,
        row: Some(("station", "conn_server")),
    };
    a_former_config_stays_in_force(app, config).await;
}

/// An id that never named an app is its pipeline's package, and stays it.
#[laravel::test(app = crate::app::testing)]
async fn a_pin_holds_for_a_pipeline_known_by_its_own_id(app: Application) {
    let config = FormerConfig {
        app: ApprovedMacApp::ConnServer,
        pipelines: vec![FormerPipeline::new("server-mac", None, "station")],
        saved: 1,
        row: Some(("server-mac", "server-mac")),
    };
    a_former_config_stays_in_force(app, config).await;
}

/// The operator renamed a pipeline: the original is disabled, and the replacement keeps its package to keep its rows.
fn renamed_pipelines(target: &'static str) -> Vec<FormerPipeline> {
    vec![
        FormerPipeline {
            enabled: false,
            ..FormerPipeline::new("server-mac", None, target)
        },
        FormerPipeline::new("server-next", Some("server-mac"), target),
    ]
}

#[laravel::test(app = crate::app::testing)]
async fn a_pin_holds_for_a_renamed_pipeline_that_keeps_its_package(app: Application) {
    let config = FormerConfig {
        app: ApprovedMacApp::ConnServer,
        pipelines: renamed_pipelines("conn_server"),
        saved: 2,
        row: Some(("server-mac", "server-mac")),
    };
    a_former_config_stays_in_force(app, config).await;
}

/// The same, with the replacement added to the file while the Hub was upgraded.
#[laravel::test(app = crate::app::testing)]
async fn a_pin_holds_for_a_pipeline_renamed_in_the_file_during_the_upgrade(app: Application) {
    let config = FormerConfig {
        app: ApprovedMacApp::ConnServer,
        pipelines: renamed_pipelines("station"),
        saved: 1,
        row: Some(("server-mac", "server-mac")),
    };
    a_former_config_stays_in_force(app, config).await;
}

/// The same for a pipeline whose id and package are a former name.
#[laravel::test(app = crate::app::testing)]
async fn a_pin_holds_for_a_renamed_pipeline_that_keeps_a_former_package(app: Application) {
    let config = FormerConfig {
        app: ApprovedMacApp::ConnMac,
        pipelines: vec![
            FormerPipeline {
                enabled: false,
                ..FormerPipeline::new("commander", None, "conn")
            },
            FormerPipeline::new("desk-conn", Some("commander"), "conn"),
        ],
        saved: 2,
        row: Some(("commander", "conn")),
    };
    a_former_config_stays_in_force(app, config).await;
}

/// A disabled delivery of Conn Server that names it as the release before did, under a package of its own.
const DISABLED_CONN_SERVER: FormerPipeline = FormerPipeline {
    delivers: false,
    ..FormerPipeline::new(
        "conn-server-override",
        Some("conn-server-custom"),
        "station",
    )
};

#[laravel::test(app = crate::app::testing)]
async fn a_disabled_delivery_stays_disabled(app: Application) {
    let config = FormerConfig {
        app: ApprovedMacApp::ConnServer,
        pipelines: vec![DISABLED_CONN_SERVER],
        saved: 1,
        row: None,
    };
    a_former_config_stays_in_force(app, config).await;
}

/// An app that is installed already does not start to upgrade either.
#[laravel::test(app = crate::app::testing)]
async fn a_disabled_delivery_leaves_an_installed_app_alone(app: Application) {
    let config = FormerConfig {
        app: ApprovedMacApp::ConnServer,
        pipelines: vec![DISABLED_CONN_SERVER],
        saved: 1,
        row: Some(("station", "conn_server")),
    };
    a_former_config_stays_in_force(app, config).await;
}

#[laravel::test(app = crate::app::testing)]
async fn a_disabled_delivery_only_the_file_holds_stays_disabled(app: Application) {
    let config = FormerConfig {
        app: ApprovedMacApp::ConnServer,
        pipelines: vec![DISABLED_CONN_SERVER],
        saved: 0,
        row: None,
    };
    a_former_config_stays_in_force(app, config).await;
}

async fn publish_conn_server_release(
    commit: &str,
    release_version: &str,
    archive_sha256: &str,
    archive_bytes: u64,
    published_at: DateTime<Utc>,
    link_signing_op: bool,
) -> Uuid {
    orbit_hub_core::testing::ensure_node(SIGNING_HOST).await;
    let sign_op = operations::record(
        SIGNING_HOST,
        action::MACOS_APP_SIGN,
        json!({
            "bundle": ApprovedMacApp::ConnServer.bundle().wire_name(),
            "bundle_id": ApprovedMacApp::ConnServer.bundle_id(),
            "release_version": release_version,
            "source_commit": commit,
        }),
    )
    .await
    .expect("record Conn Server signing op");
    let mut finished_sign = sign_op.clone();
    finished_sign.status = Status::Succeeded;
    finished_sign.finished_at = Some(published_at);
    db::finish_operation(&finished_sign)
        .await
        .expect("finish Conn Server signing op");

    let paths = ArtifactKey::macos_conn_server()
        .object_paths(commit, "conn-server-macos-arm64.zip")
        .expect("Conn Server paths");
    let sign_op_id_str = sign_op.id.to_string();
    storage_config::record_publication(&NewPublication {
        artifact_key: &ArtifactKey::macos_conn_server().as_str(),
        revision: commit,
        s3_prefix: &paths.prefix,
        archive_filename: "conn-server-macos-arm64.zip",
        archive_sha256,
        archive_bytes,
        signing_operation_id: link_signing_op.then_some(sign_op_id_str.as_str()),
        published_at,
    })
    .await
    .expect("record Conn Server publication");

    sign_op.id
}

#[laravel::test(app = crate::app::testing)]
async fn conn_server_delivers_upgrades_tracks_previous_and_resolves_unlinked_publications(
    app: Application,
) {
    let seen_orders: Arc<Mutex<Vec<AppInstallOrder>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_c = Arc::clone(&seen_orders);
    let agent = Agent::new(move |kind, params| {
        assert_eq!(kind, action::MACOS_APP_INSTALL);
        let order: AppInstallOrder =
            serde_json::from_value(params.clone()).expect("valid Conn Server AppInstallOrder");
        order
            .validate()
            .expect("Conn Server order passes validation");
        let prev = if order.source_commit == COMMIT_V2 {
            Some(COMMIT_V1)
        } else {
            None
        };
        let receipt = ok_install_receipt(&order, prev);
        seen_c.lock().expect("lock").push(order);
        Ok(receipt)
    });
    let app_state = hub_with_agent(&app, Arc::clone(&agent)).await;

    let t0 = Utc::now();
    configure_s3_storage().await;
    // Publish V1 with signing_operation_id = None to verify fallback lookup by its bundle.
    publish_conn_server_release(COMMIT_V1, "0.8.1", ARCHIVE_SHA_V1, 20_000_000, t0, false).await;

    setup_macos_node(
        &app_state,
        &agent,
        DELIVERY_HOST,
        "10.44.0.12",
        true,
        Some(AGENT_COMMIT),
    )
    .await;
    setup_macos_node(
        &app_state,
        &agent,
        SIGNING_HOST,
        "10.44.0.11",
        true,
        Some(AGENT_COMMIT),
    )
    .await;

    // Pass 1: Conn Server V1 delivers cleanly to both Macs even though Conn has no publication.
    let r1 = reconcile_with_options(&app_state, &test_opts(t0)).await;
    assert!(r1.s3_configured);
    assert!(r1.errors.is_empty(), "errors: {:?}", r1.errors);
    assert_eq!(r1.target_revision.as_deref(), Some(COMMIT_V1));
    let sta1 = &r1.apps[&ApprovedMacApp::ConnServer];
    assert_eq!(sta1.target_revision.as_deref(), Some(COMMIT_V1));
    assert_eq!(sta1.installed, vec![DELIVERY_HOST, SIGNING_HOST]);
    assert!(r1.apps[&ApprovedMacApp::ConnMac].target_revision.is_none());

    {
        let orders = seen_orders.lock().expect("lock");
        assert_eq!(orders.len(), 2);
        for ord in orders.iter() {
            assert_eq!(ord.app, ApprovedMacApp::ConnServer);
            assert_eq!(ord.source_commit, COMMIT_V1);
            assert_eq!(ord.release_version, "0.8.1");
            assert_eq!(ord.expected_bundle_id, "dev.hardimpact.conn.server");
            assert!(ord.expected_cef_runtime.is_none());
            assert_eq!(ord.install_scope, MacAppInstallScope::Applications);
            assert!(ord.restart_if_running);
            assert!(ord.download_url.contains("macos/conn-server/"));
        }
    }

    for node in [DELIVERY_HOST, SIGNING_HOST] {
        let row = tools::find_orbit_app(node, "conn_server")
            .await
            .unwrap()
            .expect("Conn Server tool row");
        assert_eq!(row.status, "installed");
        assert_eq!(row.installed_version.as_deref(), Some(COMMIT_V1));
        assert!(row.previous_version.is_none());

        let idemp = idb::find(
            IDEMPOTENCY_CALLER,
            action::MACOS_APP_INSTALL,
            &idempotency_key(ApprovedMacApp::ConnServer, node, COMMIT_V1),
        )
        .await
        .unwrap()
        .expect("Conn Server idempotency key");
        assert_eq!(
            idemp.key,
            format!("auto:app-install:conn_server:{node}:{COMMIT_V1}")
        );
        let op = db::get_operation(idemp.operation_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            (&op.input["app"], &op.input["package"]),
            (&json!("conn_server"), &json!("conn_server"))
        );
        assert_eq!(op.result.as_ref().unwrap()["app"], op.input["app"]);
        let params_str = op.input.to_string();
        assert!(!params_str.contains("X-Amz-Signature"));
        assert!(!params_str.contains("download_url"));
        assert!(!params_str.contains(S3_SECRET_KEY));
    }

    // Pass 2: Converged nodes skip cleanly.
    let r2 = reconcile_with_options(&app_state, &test_opts(t0 + TimeDelta::minutes(1))).await;
    assert_eq!(
        r2.apps[&ApprovedMacApp::ConnServer].skipped_up_to_date,
        vec![DELIVERY_HOST, SIGNING_HOST]
    );
    assert_eq!(seen_orders.lock().expect("lock").len(), 2);

    // Pass 3: Publish Conn Server V2 inside cooldown -> deferred; after 15m -> upgrades both Macs and
    // shifts V1 into previous_revision.
    let t_early = t0 + TimeDelta::minutes(5);
    publish_conn_server_release(
        COMMIT_V2,
        "0.8.2",
        ARCHIVE_SHA_V2,
        21_000_000,
        t_early,
        true,
    )
    .await;
    let r_early = reconcile_with_options(&app_state, &test_opts(t_early)).await;
    assert_eq!(
        r_early.apps[&ApprovedMacApp::ConnServer].cooldown_deferred,
        vec![DELIVERY_HOST, SIGNING_HOST]
    );
    assert_eq!(
        r_early.next_cooldown_wake,
        Some(Duration::from_secs(10 * 60))
    );

    let t2 = t0 + TimeDelta::minutes(15);
    let r3 = reconcile_with_options(&app_state, &test_opts(t2)).await;
    assert_eq!(
        r3.apps[&ApprovedMacApp::ConnServer].installed,
        vec![DELIVERY_HOST, SIGNING_HOST]
    );
    for node in [DELIVERY_HOST, SIGNING_HOST] {
        let row = tools::find_orbit_app(node, "conn_server")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.installed_version.as_deref(), Some(COMMIT_V2));
        assert_eq!(row.previous_version.as_deref(), Some(COMMIT_V1));
    }
}

#[laravel::test(app = crate::app::testing)]
async fn reconciles_conn_mac_and_conn_server_independently_and_backs_off_legacy_agent_rejection(
    app: Application,
) {
    let conn_server_attempts = Arc::new(AtomicUsize::new(0));
    let conn_server_attempts_c = Arc::clone(&conn_server_attempts);
    let reject_conn_server = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let reject_conn_server_c = Arc::clone(&reject_conn_server);

    let agent = Agent::new(move |kind, params| {
        assert_eq!(kind, action::MACOS_APP_INSTALL);
        let order: AppInstallOrder = serde_json::from_value(params.clone()).expect("order");
        order.validate().expect("order valid");
        if order.app == ApprovedMacApp::ConnServer {
            conn_server_attempts_c.fetch_add(1, Ordering::SeqCst);
            if reject_conn_server_c.load(Ordering::SeqCst) {
                // Simulate an older macOS agent predating ApprovedMacApp::ConnServer failing
                // deserialization with validation.failed.
                return Err(ActionError::coded(
                    orbit_proto::macos_app_install::error_code::VALIDATION_FAILED,
                    "invalid macos.app_install order parameters",
                ));
            }
        }
        Ok(ok_install_receipt(&order, None))
    });
    let app_state = hub_with_agent(&app, Arc::clone(&agent)).await;

    let t0 = Utc::now();
    configure_s3_storage().await;
    register_offline_signing_identity(&app_state, &agent).await;
    publish_conn_mac_release(COMMIT_V1, "0.9.1", ARCHIVE_SHA_V1, 50_000_000, t0).await;
    publish_conn_server_release(COMMIT_V2, "0.8.2", ARCHIVE_SHA_V2, 20_000_000, t0, true).await;
    setup_macos_node(
        &app_state,
        &agent,
        DELIVERY_HOST,
        "10.44.0.12",
        true,
        Some(AGENT_COMMIT),
    )
    .await;

    // Pass 1: Conn succeeds cleanly even while older agent rejects Conn Server!
    let r1 = reconcile_with_options(&app_state, &test_opts(t0)).await;
    assert_eq!(
        r1.apps[&ApprovedMacApp::ConnMac].installed,
        vec![DELIVERY_HOST]
    );
    assert_eq!(r1.apps[&ApprovedMacApp::ConnServer].failed.len(), 1);
    assert_eq!(
        rollout_pause().await,
        None,
        "a pre-Conn Server agent rejection retries; it never pauses rollout"
    );

    let cmd_row = tools::find_orbit_app(DELIVERY_HOST, "conn")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(cmd_row.status, "installed");
    assert_eq!(cmd_row.installed_version.as_deref(), Some(COMMIT_V1));

    // Passes 2 & 3: Conn Server hits 3 attempts and enters 15-minute backoff (no endless fail-loop).
    for i in 1..=2 {
        let r = reconcile_with_options(&app_state, &test_opts(t0 + TimeDelta::seconds(i))).await;
        assert_eq!(
            r.apps[&ApprovedMacApp::ConnMac].skipped_up_to_date,
            vec![DELIVERY_HOST]
        );
        assert_eq!(r.apps[&ApprovedMacApp::ConnServer].failed.len(), 1);
    }
    assert_eq!(conn_server_attempts.load(Ordering::SeqCst), 3);

    // Inside 15m backoff window: Conn Server is skipped cleanly.
    let r_backoff =
        reconcile_with_options(&app_state, &test_opts(t0 + TimeDelta::minutes(5))).await;
    assert_eq!(
        r_backoff.apps[&ApprovedMacApp::ConnServer].skipped_backoff,
        vec![DELIVERY_HOST]
    );
    assert_eq!(conn_server_attempts.load(Ordering::SeqCst), 3);

    // Once fleet updates orbit-agent past this PR and backoff expires, Conn Server converges!
    reject_conn_server.store(false, Ordering::SeqCst);
    let r_ok = reconcile_with_options(&app_state, &test_opts(t0 + TimeDelta::minutes(16))).await;
    assert_eq!(
        r_ok.apps[&ApprovedMacApp::ConnServer].installed,
        vec![DELIVERY_HOST]
    );
    assert_eq!(conn_server_attempts.load(Ordering::SeqCst), 4);
    let sta_row = tools::find_orbit_app(DELIVERY_HOST, "conn_server")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(sta_row.status, "installed");
    assert_eq!(sta_row.installed_version.as_deref(), Some(COMMIT_V2));
    assert_eq!(sta_row.delivery_attempts, 0);
}

/// The automatic rollout pause's `(reason, node, error_code)`, if any.
async fn rollout_pause() -> Option<(String, Option<String>, Option<String>)> {
    let row = db::sql(
        "SELECT json_extract(pause, '$.reason'), json_extract(pause, '$.node'),
                json_extract(pause, '$.error_code')
         FROM hub_release_automation WHERE id = 1 AND pause IS NOT NULL",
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
async fn a_terminal_conn_server_install_failure_stops_conn_server_delivery_to_every_mac_until_resumed(
    app: Application,
) {
    // Attempts per `(node, app)`; nick's Conn Server install fails its signature check.
    let attempts: Arc<Mutex<BTreeMap<(String, ApprovedMacApp), usize>>> = Arc::default();
    let attempts_c = Arc::clone(&attempts);
    let agent = Agent::new_with_node(move |node, kind, params| {
        assert_eq!(kind, action::MACOS_APP_INSTALL);
        let order: AppInstallOrder = serde_json::from_value(params.clone()).expect("order");
        *attempts_c
            .lock()
            .unwrap()
            .entry((
                node.to_owned(),
                order.app.as_builtin().expect("builtin app"),
            ))
            .or_default() += 1;
        if node == DELIVERY_HOST && order.app == ApprovedMacApp::ConnServer {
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
    let app_state = hub_with_agent(&app, Arc::clone(&agent)).await;

    let t0 = Utc::now();
    configure_s3_storage().await;
    publish_conn_mac_release(COMMIT_V1, "0.9.1", ARCHIVE_SHA_V1, 50_000_000, t0).await;
    publish_conn_server_release(COMMIT_V2, "0.8.2", ARCHIVE_SHA_V2, 20_000_000, t0, true).await;
    for (name, ip) in [(DELIVERY_HOST, "10.44.0.12"), (SIGNING_HOST, "10.44.0.13")] {
        setup_macos_node(&app_state, &agent, name, ip, true, Some(AGENT_COMMIT)).await;
    }

    // Same pass: the canary nick fails terminally, so mini never receives the Conn Server build,
    // while Conn's independent delivery reaches both.
    let r1 = reconcile_with_options(&app_state, &test_opts(t0)).await;
    let conn_server = &r1.apps[&ApprovedMacApp::ConnServer];
    assert_eq!(conn_server.failed.len(), 1);
    assert_eq!(conn_server.skipped_paused, vec![SIGNING_HOST]);
    assert_eq!(count(DELIVERY_HOST, ApprovedMacApp::ConnServer), 1);
    assert_eq!(count(SIGNING_HOST, ApprovedMacApp::ConnServer), 0);
    assert_eq!(
        r1.apps[&ApprovedMacApp::ConnMac].installed,
        vec![DELIVERY_HOST, SIGNING_HOST]
    );
    assert_eq!(
        rollout_pause().await,
        Some((
            "mac_install_failed".to_owned(),
            Some(DELIVERY_HOST.to_owned()),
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
        let r = reconcile_with_options(&app_state, &opts).await;
        assert_eq!(
            r.apps[&ApprovedMacApp::ConnServer].skipped_paused,
            vec![DELIVERY_HOST, SIGNING_HOST],
            "{:?}",
            opts.now
        );
        assert!(r.apps[&ApprovedMacApp::ConnServer].failed.is_empty());
    }
    assert_eq!(count(DELIVERY_HOST, ApprovedMacApp::ConnServer), 1);
    assert_eq!(count(SIGNING_HOST, ApprovedMacApp::ConnServer), 0);
    assert_eq!(rollout_pause().await.unwrap().0, "mac_install_failed");

    // Only an operator resume reopens delivery; the unresolved failure pauses again first.
    db::sql("UPDATE hub_release_automation SET pause = NULL WHERE id = 1")
        .unwrap()
        .update()
        .await
        .unwrap();
    let r = reconcile_with_options(&app_state, &test_opts(t0 + TimeDelta::minutes(17))).await;
    assert_eq!(r.apps[&ApprovedMacApp::ConnServer].failed.len(), 1);
    assert_eq!(count(DELIVERY_HOST, ApprovedMacApp::ConnServer), 2);
    assert_eq!(count(SIGNING_HOST, ApprovedMacApp::ConnServer), 0);
    assert_eq!(rollout_pause().await.unwrap().0, "mac_install_failed");
}

#[laravel::test(app = crate::app::testing)]
async fn a_conn_mac_install_failure_never_pauses_rollout(app: Application) {
    let agent = Agent::new(move |kind, params| {
        assert_eq!(kind, action::MACOS_APP_INSTALL);
        let order: AppInstallOrder = serde_json::from_value(params.clone()).expect("order");
        if order.app == ApprovedMacApp::ConnMac {
            return Err(ActionError::coded(
                orbit_proto::macos_app_install::error_code::VERIFY_FAILED,
                "codesign verification failed",
            ));
        }
        Ok(ok_install_receipt(&order, None))
    });
    let app_state = hub_with_agent(&app, Arc::clone(&agent)).await;
    let t0 = Utc::now();
    configure_s3_storage().await;
    register_offline_signing_identity(&app_state, &agent).await;
    publish_conn_mac_release(COMMIT_V1, "0.9.1", ARCHIVE_SHA_V1, 50_000_000, t0).await;
    publish_conn_server_release(COMMIT_V2, "0.8.2", ARCHIVE_SHA_V2, 20_000_000, t0, true).await;
    setup_macos_node(
        &app_state,
        &agent,
        DELIVERY_HOST,
        "10.44.0.12",
        true,
        Some(AGENT_COMMIT),
    )
    .await;

    let r = reconcile_with_options(&app_state, &test_opts(t0)).await;
    assert_eq!(r.apps[&ApprovedMacApp::ConnMac].failed.len(), 1);
    assert_eq!(
        r.apps[&ApprovedMacApp::ConnServer].installed,
        vec![DELIVERY_HOST]
    );
    assert_eq!(rollout_pause().await, None);
}

#[test]
fn only_terminal_conn_server_failures_pause_rollout() {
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
            pauses_fleet_rollout(ApprovedMacApp::ConnServer, terminal),
            "{terminal}"
        );
        assert!(
            !pauses_fleet_rollout(ApprovedMacApp::ConnMac, terminal),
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
            !pauses_fleet_rollout(ApprovedMacApp::ConnServer, retried),
            "{retried}"
        );
    }
}

#[test]
fn extract_meta_from_json_rejects_cef_binding_on_conn_server() {
    let cef = SignedCefRuntimeBinding::new(
        CEF_VERSION,
        CEF_PLATFORM,
        Sha256Hex::parse(CEF_SHA).expect("cef sha"),
        MIN_CEF_SIGNED_ZIP_BYTES,
    )
    .expect("cef binding");

    let conn_server_spec = builtin_spec(ApprovedMacApp::ConnServer);
    let conn_mac_spec = builtin_spec(ApprovedMacApp::ConnMac);
    let conn_server_ok = json!({
        "bundle_id": "dev.hardimpact.conn.server",
        "release_version": "0.8.1",
    });
    let meta = extract_meta_from_json(&conn_server_spec, &conn_server_ok)
        .expect("Conn Server meta without CEF must parse");
    assert_eq!(meta.release_version, "0.8.1");
    assert_eq!(meta.bundle_id, "dev.hardimpact.conn.server");
    assert!(meta.expected_cef_runtime.is_none());
    let desktop = json!({
        "bundle_id": "dev.hardimpact.conn",
        "release_version": "0.8.1",
        "signed_cef_runtime": cef,
    });
    assert_eq!(
        extract_meta_from_json(&conn_mac_spec, &desktop)
            .unwrap()
            .bundle_id,
        "dev.hardimpact.conn"
    );
    // A manifest that does not repeat the ID is of the app's one identity.
    let mut unnamed = desktop.clone();
    unnamed.as_object_mut().unwrap().remove("bundle_id");
    assert_eq!(
        extract_meta_from_json(&conn_mac_spec, &unnamed)
            .unwrap()
            .bundle_id,
        "dev.hardimpact.conn"
    );
    // A release that names another app or an earlier identity of its own is not delivered.
    for (spec, release, id) in [
        (&conn_mac_spec, &desktop, "dev.hardimpact.conn.server"),
        (&conn_mac_spec, &desktop, "com.example.conn"),
        (
            &conn_server_spec,
            &conn_server_ok,
            "com.example.conn-server",
        ),
    ] {
        let mut release = release.clone();
        release["bundle_id"] = json!(id);
        assert!(extract_meta_from_json(spec, &release).is_none(), "{id}");
    }

    let conn_server_with_cef = json!({
        "bundle_id": "dev.hardimpact.conn.server",
        "release_version": "0.8.1",
        "signed_cef_runtime": cef,
    });
    assert!(
        extract_meta_from_json(&conn_server_spec, &conn_server_with_cef).is_none(),
        "Conn Server metadata with signed_cef_runtime must be rejected"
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
    let app_state = hub_with_agent(&app, Arc::clone(&agent)).await;

    let t0 = Utc::now();
    configure_s3_storage().await;
    register_offline_signing_identity(&app_state, &agent).await;
    setup_macos_node(
        &app_state,
        &agent,
        DELIVERY_HOST,
        "10.44.0.12",
        true,
        Some(AGENT_COMMIT),
    )
    .await;

    // First-ever install (`installed_at.is_none()`) bypasses cooldown immediately!
    publish_conn_mac_release(COMMIT_V1, "0.9.1", ARCHIVE_SHA_V1, 50_000_000, t0).await;
    let r1 = reconcile_with_options(&app_state, &test_opts(t0)).await;
    assert_eq!(r1.installed, vec![DELIVERY_HOST]);
    assert!(r1.cooldown_deferred.is_empty());
    assert!(r1.next_cooldown_wake.is_none());

    // Publish V2 at +3m, V3 at +8m, V4 at +12m inside the 15-minute cooldown window.
    let t_v2 = t0 + TimeDelta::minutes(3);
    publish_conn_mac_release(COMMIT_V2, "0.9.2", ARCHIVE_SHA_V2, 51_000_000, t_v2).await;
    let r_v2 = reconcile_with_options(&app_state, &test_opts(t_v2)).await;
    assert!(r_v2.installed.is_empty());
    assert_eq!(r_v2.cooldown_deferred, vec![DELIVERY_HOST]);
    assert_eq!(r_v2.next_cooldown_wake, Some(Duration::from_secs(12 * 60)));

    let t_v3 = t0 + TimeDelta::minutes(8);
    publish_conn_mac_release(COMMIT_V3, "0.9.3", ARCHIVE_SHA_V3, 52_000_000, t_v3).await;
    let r_v3 = reconcile_with_options(&app_state, &test_opts(t_v3)).await;
    assert!(r_v3.installed.is_empty());
    assert_eq!(r_v3.cooldown_deferred, vec![DELIVERY_HOST]);
    assert_eq!(r_v3.next_cooldown_wake, Some(Duration::from_secs(7 * 60)));

    let t_v4 = t0 + TimeDelta::minutes(12);
    publish_conn_mac_release(COMMIT_V4, "0.9.4", ARCHIVE_SHA_V4, 53_000_000, t_v4).await;
    let r_v4 = reconcile_with_options(&app_state, &test_opts(t_v4)).await;
    assert!(r_v4.installed.is_empty());
    assert_eq!(r_v4.cooldown_deferred, vec![DELIVERY_HOST]);
    assert_eq!(r_v4.next_cooldown_wake, Some(Duration::from_secs(3 * 60)));

    // Verify tool row was NOT mutated into failure/busy, records available_version, and burns zero attempts.
    let mid_row = tools::find_orbit_app(DELIVERY_HOST, "conn")
        .await
        .unwrap()
        .expect("tool row");
    assert_eq!(mid_row.status, "installed");
    assert_eq!(mid_row.installed_version.as_deref(), Some(COMMIT_V1));
    assert_eq!(mid_row.available_version.as_deref(), Some(COMMIT_V4));
    assert_eq!(mid_row.delivery_attempts, 0);
    assert!(mid_row.error_code.is_none());

    // Exactly at +15m, cooldown expires and jumps straight from V1 -> V4 (skipping V2 & V3)!
    let t_ready = t0 + TimeDelta::minutes(15);
    let r_ready = reconcile_with_options(&app_state, &test_opts(t_ready)).await;
    assert_eq!(r_ready.installed, vec![DELIVERY_HOST]);
    assert!(r_ready.cooldown_deferred.is_empty());
    assert!(r_ready.next_cooldown_wake.is_none());

    assert_eq!(
        *installed_commits.lock().expect("lock"),
        vec![COMMIT_V1.to_owned(), COMMIT_V4.to_owned()],
        "must skip intermediate V2 and V3 and jump straight to latest V4"
    );
    let final_row = tools::find_orbit_app(DELIVERY_HOST, "conn")
        .await
        .unwrap()
        .expect("tool row");
    assert_eq!(final_row.status, "installed");
    assert_eq!(final_row.installed_version.as_deref(), Some(COMMIT_V4));
    assert_eq!(final_row.previous_version.as_deref(), Some(COMMIT_V1));
    assert!(final_row.available_version.is_none());
    assert_eq!(final_row.delivery_attempts, 0);
}

#[laravel::test(app = crate::app::testing)]
async fn cooldown_is_independent_per_node_and_app_and_tracks_shortest_wake(app: Application) {
    let agent = Agent::new(move |kind, params| {
        assert_eq!(kind, action::MACOS_APP_INSTALL);
        let order: AppInstallOrder = serde_json::from_value(params.clone()).expect("valid order");
        Ok(ok_install_receipt(&order, None))
    });
    let app_state = hub_with_agent(&app, Arc::clone(&agent)).await;

    let t0 = Utc::now();
    configure_s3_storage().await;
    // Register signing host offline at t0 so expected_team_id resolves while only DELIVERY_HOST is
    // eligible for delivery; SIGNING_HOST comes online at t1 below.
    setup_macos_node(&app_state, &agent, SIGNING_HOST, "10.44.0.11", false, None).await;
    setup_macos_node(
        &app_state,
        &agent,
        DELIVERY_HOST,
        "10.44.0.12",
        true,
        Some(AGENT_COMMIT),
    )
    .await;

    // Install Conn V1 on nick at t0.
    publish_conn_mac_release(COMMIT_V1, "0.9.1", ARCHIVE_SHA_V1, 50_000_000, t0).await;
    let r0 = reconcile_with_options(&app_state, &test_opts(t0)).await;
    assert_eq!(
        r0.apps[&ApprovedMacApp::ConnMac].installed,
        vec![DELIVERY_HOST]
    );

    // At t0 + 5m: bring mini online (first-ever Conn install) AND publish Conn Server V1
    // (first-ever Conn Server install on both Macs). Neither may be delayed by nick's Conn cooldown!
    let t1 = t0 + TimeDelta::minutes(5);
    {
        let mut hb = orbit_hub_core::presence::test_beat(SIGNING_HOST);
        hb.seal_key = agent.seal_key(SIGNING_HOST);
        hb.runtime_version = Some(AGENT_COMMIT.into());
        app_state.presence.test_put(hb, Utc::now());
    }
    publish_conn_server_release(COMMIT_V1, "0.8.1", ARCHIVE_SHA_V1, 20_000_000, t1, true).await;
    let r1 = reconcile_with_options(&app_state, &test_opts(t1)).await;
    assert_eq!(
        r1.apps[&ApprovedMacApp::ConnMac].installed,
        vec![SIGNING_HOST]
    );
    assert_eq!(
        r1.apps[&ApprovedMacApp::ConnMac].skipped_up_to_date,
        vec![DELIVERY_HOST]
    );
    assert_eq!(
        r1.apps[&ApprovedMacApp::ConnServer].installed,
        vec![DELIVERY_HOST, SIGNING_HOST]
    );

    // At t0 + 10m: publish Conn V2 and Conn Server V2.
    // - nick/conn installed at t0      -> 5m remaining
    // - mini/conn installed at t0 + 5m -> 10m remaining
    // - nick/conn_server installed at t0 + 5m -> 10m remaining
    // - mini/conn_server installed at t0 + 5m -> 10m remaining
    // Shortest wake across all deferred (node, app) pairs MUST be 5m!
    let t2 = t0 + TimeDelta::minutes(10);
    publish_conn_mac_release(COMMIT_V2, "0.9.2", ARCHIVE_SHA_V2, 51_000_000, t2).await;
    publish_conn_server_release(COMMIT_V2, "0.8.2", ARCHIVE_SHA_V2, 21_000_000, t2, true).await;
    let r2 = reconcile_with_options(&app_state, &test_opts(t2)).await;
    assert!(r2.installed.is_empty());
    assert_eq!(
        r2.apps[&ApprovedMacApp::ConnMac].cooldown_deferred,
        vec![DELIVERY_HOST, SIGNING_HOST]
    );
    assert_eq!(
        r2.apps[&ApprovedMacApp::ConnMac].next_cooldown_wake,
        Some(Duration::from_secs(5 * 60))
    );
    assert_eq!(
        r2.apps[&ApprovedMacApp::ConnServer].cooldown_deferred,
        vec![DELIVERY_HOST, SIGNING_HOST]
    );
    assert_eq!(
        r2.apps[&ApprovedMacApp::ConnServer].next_cooldown_wake,
        Some(Duration::from_secs(10 * 60))
    );
    assert_eq!(r2.next_cooldown_wake, Some(Duration::from_secs(5 * 60)));

    // At t0 + 15m: nick/conn upgrades while mini/conn and both Conn Server installs remain
    // deferred for 5 more minutes!
    let third = t0 + TimeDelta::minutes(15);
    let r3 = reconcile_with_options(&app_state, &test_opts(third)).await;
    assert_eq!(
        r3.apps[&ApprovedMacApp::ConnMac].installed,
        vec![DELIVERY_HOST]
    );
    assert_eq!(
        r3.apps[&ApprovedMacApp::ConnMac].cooldown_deferred,
        vec![SIGNING_HOST]
    );
    assert_eq!(
        r3.apps[&ApprovedMacApp::ConnServer].cooldown_deferred,
        vec![DELIVERY_HOST, SIGNING_HOST]
    );
    assert_eq!(r3.next_cooldown_wake, Some(Duration::from_secs(5 * 60)));

    // At t0 + 20m: remaining (node, app) pairs converge cleanly!
    let t4 = t0 + TimeDelta::minutes(20);
    let r4 = reconcile_with_options(&app_state, &test_opts(t4)).await;
    assert_eq!(
        r4.apps[&ApprovedMacApp::ConnMac].installed,
        vec![SIGNING_HOST]
    );
    assert_eq!(
        r4.apps[&ApprovedMacApp::ConnServer].installed,
        vec![DELIVERY_HOST, SIGNING_HOST]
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
    let app_state = hub_with_agent(&app, Arc::clone(&agent)).await;

    let t0 = Utc::now();
    configure_s3_storage().await;
    register_offline_signing_identity(&app_state, &agent).await;
    setup_macos_node(
        &app_state,
        &agent,
        DELIVERY_HOST,
        "10.44.0.12",
        true,
        Some(AGENT_COMMIT),
    )
    .await;

    publish_conn_mac_release(COMMIT_V1, "0.9.1", ARCHIVE_SHA_V1, 50_000_000, t0).await;
    let r1 = reconcile_with_options(&app_state, &test_opts(t0)).await;
    assert_eq!(r1.installed, vec![DELIVERY_HOST]);

    // Publish hotfix V2 only 1 minute later.
    let t_hotfix = t0 + TimeDelta::minutes(1);
    publish_conn_mac_release(COMMIT_V2, "0.9.2", ARCHIVE_SHA_V2, 51_000_000, t_hotfix).await;

    // Normal reconcile defers with 14m remaining.
    let r_normal = reconcile_with_options(&app_state, &test_opts(t_hotfix)).await;
    assert_eq!(r_normal.cooldown_deferred, vec![DELIVERY_HOST]);
    assert_eq!(
        r_normal.next_cooldown_wake,
        Some(Duration::from_secs(14 * 60))
    );

    // Forced reconcile bypasses cooldown immediately!
    let mut forced_opts = test_opts(t_hotfix);
    forced_opts.force = true;
    let r_forced = reconcile_with_options(&app_state, &forced_opts).await;
    assert_eq!(r_forced.installed, vec![DELIVERY_HOST]);
    assert!(r_forced.cooldown_deferred.is_empty());
    assert!(r_forced.next_cooldown_wake.is_none());

    let row = tools::find_orbit_app(DELIVERY_HOST, "conn")
        .await
        .unwrap()
        .expect("row");
    assert_eq!(row.installed_version.as_deref(), Some(COMMIT_V2));
    assert_eq!(row.previous_version.as_deref(), Some(COMMIT_V1));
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
    let app_state = hub_with_agent(&app, Arc::clone(&agent)).await;

    let t0 = Utc::now();
    let skewed_future = t0 + TimeDelta::hours(2);
    configure_s3_storage().await;
    register_offline_signing_identity(&app_state, &agent).await;
    setup_macos_node(
        &app_state,
        &agent,
        DELIVERY_HOST,
        "10.44.0.12",
        true,
        Some(AGENT_COMMIT),
    )
    .await;

    // Install V1 with a future-skewed wall clock (simulating NTP/RTC stepping backward later).
    publish_conn_mac_release(COMMIT_V1, "0.9.1", ARCHIVE_SHA_V1, 50_000_000, t0).await;
    let r1 = reconcile_with_options(&app_state, &test_opts(skewed_future)).await;
    assert_eq!(r1.installed, vec![DELIVERY_HOST]);

    // Publish V2 and reconcile at `t0` (`now < installed_at`): cooldown MUST be treated as
    // expired rather than stalling for 2h + 15m!
    publish_conn_mac_release(
        COMMIT_V2,
        "0.9.2",
        ARCHIVE_SHA_V2,
        51_000_000,
        t0 + TimeDelta::seconds(10),
    )
    .await;
    let r2 = reconcile_with_options(&app_state, &test_opts(t0 + TimeDelta::seconds(10))).await;
    assert_eq!(r2.installed, vec![DELIVERY_HOST]);
    assert!(r2.cooldown_deferred.is_empty());
    assert!(r2.next_cooldown_wake.is_none());
}

async fn publish_builtin_release(
    app: ApprovedMacApp,
    filename: &str,
    commit: &str,
    release_version: &str,
    archive_sha256: &str,
    archive_bytes: u64,
    published_at: DateTime<Utc>,
) -> Uuid {
    orbit_hub_core::testing::ensure_node(SIGNING_HOST).await;
    let sign_op = operations::record(
        SIGNING_HOST,
        action::MACOS_APP_SIGN,
        json!({
            "bundle": signing_bundle_wire_for(app),
            "release_version": release_version,
            "source_commit": commit,
        }),
    )
    .await
    .expect("record app signing op");
    let mut finished_sign = sign_op.clone();
    finished_sign.status = Status::Succeeded;
    finished_sign.finished_at = Some(published_at);
    db::finish_operation(&finished_sign)
        .await
        .expect("finish app signing op");

    let paths = ArtifactKey::macos_app(app)
        .object_paths(commit, filename)
        .expect("app paths");
    let sign_op_id_str = sign_op.id.to_string();
    storage_config::record_publication(&NewPublication {
        artifact_key: &ArtifactKey::macos_app(app).as_str(),
        revision: commit,
        s3_prefix: &paths.prefix,
        archive_filename: filename,
        archive_sha256,
        archive_bytes,
        signing_operation_id: Some(sign_op_id_str.as_str()),
        published_at,
    })
    .await
    .expect("record app publication");

    sign_op.id
}

#[laravel::test(app = crate::app::testing)]
async fn remote_control_delivery_only_targets_opted_in_mac_hosts(app: Application) {
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = calls.clone();
    let agent = Agent::new(move |kind, params| {
        assert_eq!(kind, action::MACOS_APP_INSTALL);
        let order: AppInstallOrder = serde_json::from_value(params.clone()).unwrap();
        order.validate().unwrap();
        assert_eq!(order.app, ApprovedMacApp::RemoteControl);
        assert!(order.download_url.contains("macos/remote-control/"));
        assert!(
            order
                .download_url
                .contains("orbit-remote-control-macos-arm64.zip")
        );
        assert_eq!(order.expected_team_id, TRUSTED_TEAM_ID);
        assert_eq!(
            order.expected_bundle_id,
            "dev.hardimpact.orbit.remote-control"
        );
        seen.fetch_add(1, Ordering::SeqCst);
        Ok(ok_install_receipt(&order, None))
    });
    let app_state = hub_with_agent(&app, agent.clone()).await;
    configure_s3_storage().await;
    register_offline_signing_identity(&app_state, &agent).await;
    for (name, ip) in [
        ("mini", "10.44.0.9"),
        ("studio", "10.44.0.10"),
        ("linux", "10.44.0.12"),
    ] {
        setup_macos_node(&app_state, &agent, name, ip, true, Some(AGENT_COMMIT)).await;
        db::node_settings::set_settings(
            name,
            &orbit_proto::RoleSettings {
                remote_control: Some(name != "studio"),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    }
    db::node_settings::set_platform("linux", "linux")
        .await
        .unwrap();
    let vm = crate::api::tests::instance_on(
        "mini",
        "guest",
        "laravel-app",
        db::instances::status::ACTIVE,
    )
    .await;
    db::instances::set_vm_template(vm, "template")
        .await
        .unwrap();
    let now = Utc::now();
    publish_builtin_release(
        ApprovedMacApp::RemoteControl,
        "orbit-remote-control-macos-arm64.zip",
        COMMIT_V1,
        "1.0",
        ARCHIVE_SHA_V1,
        3200000,
        now,
    )
    .await;
    let report = reconcile_with_options(&app_state, &test_opts(now)).await;
    let app = &report.apps[&ApprovedMacApp::RemoteControl];
    assert_eq!(app.installed, ["mini"]);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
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
    let app_state = hub_with_agent(&app, Arc::clone(&agent)).await;

    let t0 = Utc::now();
    configure_s3_storage().await;
    publish_builtin_release(
        ApprovedMacApp::Orbit,
        "orbit-macos-arm64.zip",
        COMMIT_V1,
        "0.1.0",
        ARCHIVE_SHA_V1,
        3_200_000,
        t0,
    )
    .await;

    setup_macos_node(
        &app_state,
        &agent,
        DELIVERY_HOST,
        "10.44.0.12",
        true,
        Some(AGENT_COMMIT),
    )
    .await;
    setup_macos_node(
        &app_state,
        &agent,
        SIGNING_HOST,
        "10.44.0.13",
        true,
        Some(AGENT_COMMIT),
    )
    .await;

    let r1 = reconcile_with_options(&app_state, &test_opts(t0)).await;
    let orbit_r1 = r1.apps.get(&ApprovedMacApp::Orbit).expect("orbit report");
    assert_eq!(orbit_r1.target_revision.as_deref(), Some(COMMIT_V1));
    assert_eq!(orbit_r1.installed.len(), 2);
    assert!(orbit_r1.installed.contains(&DELIVERY_HOST.to_owned()));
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
    publish_builtin_release(
        ApprovedMacApp::Orbit,
        "orbit-macos-arm64.zip",
        COMMIT_V2,
        "0.1.1",
        ARCHIVE_SHA_V2,
        3_300_000,
        t_soon,
    )
    .await;
    let r2 = reconcile_with_options(&app_state, &test_opts(t_soon)).await;
    let orbit_r2 = r2.apps.get(&ApprovedMacApp::Orbit).expect("orbit report");
    assert_eq!(orbit_r2.cooldown_deferred.len(), 2);
    assert!(orbit_r2.installed.is_empty());

    // After 15m window expires, both nodes upgrade to V2.
    let t_later = t0 + TimeDelta::minutes(16);
    let r3 = reconcile_with_options(&app_state, &test_opts(t_later)).await;
    let orbit_r3 = r3.apps.get(&ApprovedMacApp::Orbit).expect("orbit report");
    assert_eq!(orbit_r3.installed.len(), 2);
}

#[laravel::test(app = crate::app::testing)]
async fn skips_pass_without_marking_failed_when_signing_team_id_unavailable(app: Application) {
    let dispatches = Arc::new(AtomicUsize::new(0));
    let dispatches_c = Arc::clone(&dispatches);
    let agent = Agent::new(move |kind, params| {
        assert_eq!(kind, action::MACOS_APP_INSTALL);
        dispatches_c.fetch_add(1, Ordering::SeqCst);
        let order: AppInstallOrder = serde_json::from_value(params.clone()).expect("valid order");
        Ok(ok_install_receipt(&order, None))
    });
    let app_state = hub_with_agent(&app, Arc::clone(&agent)).await;

    let t0 = Utc::now();
    configure_s3_storage().await;
    publish_conn_mac_release(COMMIT_V1, "0.9.1", ARCHIVE_SHA_V1, 50_000_000, t0).await;
    setup_macos_node(
        &app_state,
        &agent,
        DELIVERY_HOST,
        "10.44.0.12",
        true,
        Some(AGENT_COMMIT),
    )
    .await;

    // Pass 1: No signing node has reported apple_signing_team_id yet (and ORBIT_APPLE_TEAM_ID
    // is unset). Delivery must skip cleanly at pass level with zero mark_failed mutations!
    let r1 = reconcile_with_options(&app_state, &test_opts(t0)).await;
    assert!(r1.installed.is_empty());
    assert!(r1.failed.is_empty());
    assert!(
        r1.errors
            .iter()
            .any(|e| e.contains("Apple Team ID readiness")),
        "expected readiness skip error, got {:?}",
        r1.errors
    );
    assert_eq!(dispatches.load(Ordering::SeqCst), 0);
    assert!(
        tools::find_orbit_app(DELIVERY_HOST, "conn")
            .await
            .unwrap()
            .is_none(),
        "transient missing signing Team ID must never write mark_failed or increment attempts"
    );

    // Pass 2: As soon as the signing node reports NodeState, delivery proceeds immediately at the
    // same timestamp `t0` (proving zero 15-minute failure backoff was tripped).
    register_offline_signing_identity(&app_state, &agent).await;
    let r2 = reconcile_with_options(&app_state, &test_opts(t0)).await;
    assert!(r2.errors.is_empty(), "errors: {:?}", r2.errors);
    assert_eq!(r2.installed, vec![DELIVERY_HOST]);
    assert_eq!(dispatches.load(Ordering::SeqCst), 1);
}

#[laravel::test(app = crate::app::testing)]
async fn delivers_configured_external_app_strictly_to_advertising_matching_macs_without_regressing_builtins(
    app: Application,
) {
    use orbit_hub_core::release_pipelines::{
        NodeSelector, PipelineDelivery, PipelineKind, PipelineSigning, PipelineSource,
        PipelineStorage, ReleasePipeline, upsert_release_pipeline,
    };
    use orbit_proto::macos_signing::TargetId;

    let seen_orders: Arc<Mutex<Vec<(String, AppInstallOrder)>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_c = Arc::clone(&seen_orders);
    let agent = Agent::new(move |kind, params| {
        assert_eq!(kind, action::MACOS_APP_INSTALL);
        let order: AppInstallOrder = serde_json::from_value(params.clone()).expect("valid order");
        seen_c
            .lock()
            .expect("seen")
            .push((order.app.as_str().to_owned(), order.clone()));
        Ok(ok_install_receipt(&order, None))
    });
    let app_state = hub_with_agent(&app, Arc::clone(&agent)).await;

    let t0 = Utc::now();
    configure_s3_storage().await;
    register_offline_signing_identity(&app_state, &agent).await;
    app_state.node_states.record_known_roles(
        SIGNING_HOST,
        KnownRoles {
            known_roles: None,
            capabilities: vec![MACOS_APP_SIGN_CAPABILITY.into()],
            apple_signing_team_id: Some(TRUSTED_TEAM_ID.into()),
            apple_signing_targets: vec!["acme-app".into(), "conn".into()],
            app_install_targets: vec![],
            ios_delivery_targets: Default::default(),
        },
    );

    // Register a configured external `acme-app` pipeline targeting `workstation` tagged Macs.
    let pipeline = ReleasePipeline {
        id: TargetId::parse("acme-app").expect("id"),
        kind: PipelineKind::MacosApp,
        enabled: true,
        package: None,
        display_name: None,
        source: PipelineSource {
            repository: "acme/desktop-app".into(),
            branch: "main".into(),
            workflow_path: ".github/workflows/release.yml".into(),
            gate_jobs: vec!["Required checks".into()],
            build_job: "Build Acme".into(),
            attest_job: "Attest Acme".into(),
            verify_job: "Verify Acme".into(),
            verify_steps: vec!["Verify build provenance attestation".into()],
            verified_artifact_prefix: "acme-verified".into(),
            stage_artifact_prefix: None,
            unpinned_bootstrap_step: None,
            build_job_implies_signing_intent: true,
            build_after_checks_verdict: true,
            allowed_build_runner_labels: vec![],
            max_inner_payload_bytes: None,
        },
        signing: Some(PipelineSigning {
            target_id: TargetId::parse("acme-app").expect("signing target"),
            node_selector: NodeSelector::default(),
            commit_plist_key: Some("AcmeSourceCommit".into()),
            helpers: vec![],
            identifier: None,
        }),
        storage: Some(PipelineStorage {
            artifact_key: "macos/acme-app".into(),
            archive_filename: "acme-app-macos-arm64.zip".into(),
            max_releases: Some(3),
        }),
        delivery: Some(PipelineDelivery {
            enabled: true,
            target_id: TargetId::parse("acme-app").expect("delivery target"),
            scope: MacAppInstallScope::UserApplications,
            node_selector: NodeSelector {
                capability: Some("macos.app_install".into()),
                platform: Some("macos".into()),
                names: vec![],
                tags: vec!["workstation".into()],
            },
            restart_if_running: true,
        }),
        ios_delivery: None,
    };
    upsert_release_pipeline(&pipeline)
        .await
        .expect("upsert acme-app pipeline");

    // Publish signed `acme-app` release + signing operation metadata, AND a built-in Conn release.
    let acme_sign_op = operations::record(
        SIGNING_HOST,
        action::MACOS_APP_SIGN,
        json!({
            "bundle": "acme-app",
            "bundle_id": "com.example.acme",
            "release_version": "1.2.0",
            "source_commit": COMMIT_V1,
        }),
    )
    .await
    .expect("record acme sign op");
    let mut finished_acme = acme_sign_op.clone();
    finished_acme.status = Status::Succeeded;
    finished_acme.finished_at = Some(t0);
    db::finish_operation(&finished_acme)
        .await
        .expect("finish acme sign op");
    let acme_key = ArtifactKey::macos("acme-app").expect("key");
    let acme_paths = acme_key
        .object_paths(COMMIT_V1, "acme-app-macos-arm64.zip")
        .expect("paths");
    let acme_sign_op_id = acme_sign_op.id.to_string();
    storage_config::record_publication(&NewPublication {
        artifact_key: &acme_key.as_str(),
        revision: COMMIT_V1,
        s3_prefix: &acme_paths.prefix,
        archive_filename: "acme-app-macos-arm64.zip",
        archive_sha256: ARCHIVE_SHA_V1,
        archive_bytes: 12_000_000,
        signing_operation_id: Some(&acme_sign_op_id),
        published_at: t0,
    })
    .await
    .expect("record acme publication");

    publish_conn_mac_release(COMMIT_V2, "0.9.5", ARCHIVE_SHA_V2, 50_000_000, t0).await;

    // Node 1: `workstation-mac` — tagged `workstation`, advertises BOTH `acme-app` and `conn`.
    setup_macos_node(
        &app_state,
        &agent,
        "workstation-mac",
        "10.44.0.41",
        true,
        Some(AGENT_COMMIT),
    )
    .await;
    db::node_settings::set_tags("workstation-mac", &["workstation".into()])
        .await
        .expect("tag workstation-mac");
    app_state.node_states.record_known_roles(
        "workstation-mac",
        KnownRoles {
            known_roles: None,
            capabilities: vec!["macos.app_install".into()],
            apple_signing_team_id: None,
            apple_signing_targets: vec![],
            app_install_targets: vec!["acme-app".into(), "conn".into()],
            ios_delivery_targets: Default::default(),
        },
    );

    // Node 2: `other-mac` — tagged `workstation` but does NOT advertise `acme-app` (only `conn`).
    setup_macos_node(
        &app_state,
        &agent,
        "other-mac",
        "10.44.0.42",
        true,
        Some(AGENT_COMMIT),
    )
    .await;
    db::node_settings::set_tags("other-mac", &["workstation".into()])
        .await
        .expect("tag other-mac");
    app_state.node_states.record_known_roles(
        "other-mac",
        KnownRoles {
            known_roles: None,
            capabilities: vec!["macos.app_install".into()],
            apple_signing_team_id: None,
            apple_signing_targets: vec![],
            app_install_targets: vec!["conn".into()],
            ios_delivery_targets: Default::default(),
        },
    );

    // Node 3: `untagged-mac` — advertises `acme-app` but does NOT carry the `workstation` tag.
    setup_macos_node(
        &app_state,
        &agent,
        "untagged-mac",
        "10.44.0.43",
        true,
        Some(AGENT_COMMIT),
    )
    .await;
    app_state.node_states.record_known_roles(
        "untagged-mac",
        KnownRoles {
            known_roles: None,
            capabilities: vec!["macos.app_install".into()],
            apple_signing_team_id: None,
            apple_signing_targets: vec![],
            app_install_targets: vec!["acme-app".into()],
            ios_delivery_targets: Default::default(),
        },
    );

    let report = reconcile_with_options(&app_state, &test_opts(t0)).await;
    assert!(report.errors.is_empty(), "errors: {:?}", report.errors);
    assert!(report.failed.is_empty(), "failed: {:?}", report.failed);

    // `acme-app` must be delivered STRICTLY to `workstation-mac` (and NOT `other-mac` or `untagged-mac`).
    let acme_report = report.pipelines.get("acme-app").expect("acme-app report");
    assert_eq!(acme_report.installed, vec!["workstation-mac"]);
    assert!(
        tools::find_orbit_app("workstation-mac", "acme-app")
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        tools::find_orbit_app("other-mac", "acme-app")
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        tools::find_orbit_app("untagged-mac", "acme-app")
            .await
            .unwrap()
            .is_none()
    );

    // Built-in `conn` continues delivering cleanly to both nodes advertising `conn`.
    let cmd_report = report
        .apps
        .get(&ApprovedMacApp::ConnMac)
        .expect("Conn report");
    let mut cmd_installed = cmd_report.installed.clone();
    cmd_installed.sort();
    assert_eq!(cmd_installed, vec!["other-mac", "workstation-mac"]);

    // Verify wire AppInstallOrder for `acme-app` carries zero local paths or launchd labels.
    let orders = seen_orders.lock().expect("orders");
    let acme_order = orders
        .iter()
        .find(|(id, _)| id == "acme-app")
        .map(|(_, o)| o)
        .expect("acme-app wire order");
    assert_eq!(acme_order.expected_bundle_id, "com.example.acme");
    assert_eq!(acme_order.expected_team_id, TRUSTED_TEAM_ID);
    assert_eq!(
        acme_order.install_scope,
        MacAppInstallScope::UserApplications
    );
    assert!(acme_order.restart_if_running);
}

#[laravel::test(app = crate::app::testing)]
async fn resolves_distinct_team_ids_per_pipeline_across_multiple_signing_nodes(app: Application) {
    use orbit_hub_core::release_pipelines::{
        NodeSelector, PipelineDelivery, PipelineKind, PipelineSigning, PipelineSource,
        PipelineStorage, ReleasePipeline, upsert_release_pipeline,
    };
    use orbit_proto::macos_signing::TargetId;

    const TEAM_A: &str = "TEAMA11111";
    const TEAM_B: &str = "TEAMB22222";

    let seen_orders: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_c = Arc::clone(&seen_orders);
    let agent = Agent::new(move |kind, params| {
        assert_eq!(kind, action::MACOS_APP_INSTALL);
        let order: AppInstallOrder = serde_json::from_value(params.clone()).expect("valid order");
        seen_c.lock().expect("seen").push((
            order.app.as_str().to_owned(),
            order.expected_team_id.clone(),
        ));
        Ok(ok_install_receipt(&order, None))
    });
    let app_state = hub_with_agent(&app, Arc::clone(&agent)).await;

    let t0 = Utc::now();
    configure_s3_storage().await;

    // Two distinct signing nodes advertising distinct targets and distinct Apple Team IDs.
    setup_macos_node(&app_state, &agent, "signer-a", "10.44.0.61", false, None).await;
    app_state.node_states.record_known_roles(
        "signer-a",
        KnownRoles {
            known_roles: None,
            capabilities: vec![MACOS_APP_SIGN_CAPABILITY.into()],
            apple_signing_team_id: Some(TEAM_A.into()),
            apple_signing_targets: vec!["acme-app".into()],
            app_install_targets: vec![],
            ios_delivery_targets: Default::default(),
        },
    );
    setup_macos_node(&app_state, &agent, "signer-b", "10.44.0.62", false, None).await;
    app_state.node_states.record_known_roles(
        "signer-b",
        KnownRoles {
            known_roles: None,
            capabilities: vec![MACOS_APP_SIGN_CAPABILITY.into()],
            apple_signing_team_id: Some(TEAM_B.into()),
            apple_signing_targets: vec!["beta-app".into()],
            app_install_targets: vec![],
            ios_delivery_targets: Default::default(),
        },
    );

    // One workstation advertising both `acme-app` and `beta-app` as install targets.
    setup_macos_node(
        &app_state,
        &agent,
        "workstation-mac",
        "10.44.0.63",
        true,
        Some(AGENT_COMMIT),
    )
    .await;
    app_state.node_states.record_known_roles(
        "workstation-mac",
        KnownRoles {
            known_roles: None,
            capabilities: vec!["macos.app_install".into()],
            apple_signing_team_id: None,
            apple_signing_targets: vec![],
            app_install_targets: vec!["acme-app".into(), "beta-app".into()],
            ios_delivery_targets: Default::default(),
        },
    );

    for (id, repo, bundle_id, commit, sha, signer_name) in [
        (
            "acme-app",
            "acme/desktop-app",
            "com.example.acme",
            COMMIT_V1,
            ARCHIVE_SHA_V1,
            "signer-a",
        ),
        (
            "beta-app",
            "acme/beta-app",
            "com.example.beta",
            COMMIT_V2,
            ARCHIVE_SHA_V2,
            "signer-b",
        ),
    ] {
        let pipeline = ReleasePipeline {
            id: TargetId::parse(id).expect("id"),
            kind: PipelineKind::MacosApp,
            enabled: true,
            package: None,
            display_name: None,
            source: PipelineSource {
                repository: repo.into(),
                branch: "main".into(),
                workflow_path: ".github/workflows/release.yml".into(),
                gate_jobs: vec!["Required checks".into()],
                build_job: "Build".into(),
                attest_job: "Attest".into(),
                verify_job: "Verify".into(),
                verify_steps: vec!["Verify build provenance attestation".into()],
                verified_artifact_prefix: format!("{id}-verified"),
                stage_artifact_prefix: None,
                unpinned_bootstrap_step: None,
                build_job_implies_signing_intent: true,
                build_after_checks_verdict: true,
                allowed_build_runner_labels: vec![],
                max_inner_payload_bytes: None,
            },
            signing: Some(PipelineSigning {
                target_id: TargetId::parse(id).expect("target"),
                node_selector: NodeSelector::default(),
                commit_plist_key: None,
                helpers: vec![],
                identifier: None,
            }),
            storage: Some(PipelineStorage {
                artifact_key: format!("macos/{id}"),
                archive_filename: format!("{id}-macos-arm64.zip"),
                max_releases: Some(3),
            }),
            delivery: Some(PipelineDelivery {
                enabled: true,
                target_id: TargetId::parse(id).expect("delivery target"),
                scope: MacAppInstallScope::UserApplications,
                node_selector: NodeSelector::default(),
                restart_if_running: false,
            }),
            ios_delivery: None,
        };
        upsert_release_pipeline(&pipeline)
            .await
            .expect("upsert pipeline");

        let sign_op = operations::record(
            signer_name,
            action::MACOS_APP_SIGN,
            json!({
                "bundle": id,
                "bundle_id": bundle_id,
                "release_version": "1.0.0",
                "source_commit": commit,
            }),
        )
        .await
        .expect("record sign op");
        let mut finished = sign_op.clone();
        finished.status = Status::Succeeded;
        finished.finished_at = Some(t0);
        db::finish_operation(&finished)
            .await
            .expect("finish sign op");

        let key = ArtifactKey::macos(id).expect("key");
        let paths = key
            .object_paths(commit, &format!("{id}-macos-arm64.zip"))
            .expect("paths");
        let op_id = sign_op.id.to_string();
        storage_config::record_publication(&NewPublication {
            artifact_key: &key.as_str(),
            revision: commit,
            s3_prefix: &paths.prefix,
            archive_filename: &format!("{id}-macos-arm64.zip"),
            archive_sha256: sha,
            archive_bytes: 10_000_000,
            signing_operation_id: Some(&op_id),
            published_at: t0,
        })
        .await
        .expect("record pub");
    }

    let report = reconcile_with_options(&app_state, &test_opts(t0)).await;
    assert!(report.errors.is_empty(), "errors: {:?}", report.errors);
    assert!(report.failed.is_empty(), "failed: {:?}", report.failed);
    assert_eq!(
        report.pipelines.get("acme-app").unwrap().installed,
        vec!["workstation-mac"]
    );
    assert_eq!(
        report.pipelines.get("beta-app").unwrap().installed,
        vec!["workstation-mac"]
    );

    let mut seen = seen_orders.lock().expect("seen").clone();
    seen.sort();
    assert_eq!(
        seen,
        vec![
            ("acme-app".to_owned(), TEAM_A.to_owned()),
            ("beta-app".to_owned(), TEAM_B.to_owned()),
        ]
    );
}

#[laravel::test(app = crate::app::testing)]
async fn enrolls_external_app_via_tools_with_team_anchor_and_honors_pin_and_drift_scan(
    app: Application,
) {
    use orbit_hub_core::release_pipelines::{
        NodeSelector, PipelineKind, PipelineSigning, PipelineSource, PipelineStorage,
        ReleasePipeline, upsert_release_pipeline,
    };
    use orbit_proto::macos_signing::TargetId;

    let dispatches = Arc::new(AtomicUsize::new(0));
    let dispatches_c = Arc::clone(&dispatches);
    let agent = Agent::new(move |kind, params| {
        assert_eq!(kind, action::MACOS_APP_INSTALL);
        dispatches_c.fetch_add(1, Ordering::SeqCst);
        let order: AppInstallOrder = serde_json::from_value(params.clone()).expect("valid order");
        Ok(ok_install_receipt(&order, None))
    });
    let app_state = hub_with_agent(&app, Arc::clone(&agent)).await;

    let t0 = Utc::now();
    configure_s3_storage().await;
    register_offline_signing_identity(&app_state, &agent).await;
    app_state.node_states.record_known_roles(
        SIGNING_HOST,
        KnownRoles {
            known_roles: None,
            capabilities: vec![MACOS_APP_SIGN_CAPABILITY.into()],
            apple_signing_team_id: Some(TRUSTED_TEAM_ID.into()),
            apple_signing_targets: vec!["sample-app".into()],
            app_install_targets: vec![],
            ios_delivery_targets: Default::default(),
        },
    );

    // External pipeline with NO `delivery.node_selector` — only explicitly enrolled `tools` rows
    // should receive it, and Team-ID trust-anchor nodes do NOT need per-app `app_install_targets`.
    let pipeline = ReleasePipeline {
        id: TargetId::parse("sample-app").expect("id"),
        kind: PipelineKind::MacosApp,
        enabled: true,
        package: Some("sample-app".into()),
        display_name: Some("Sample App".into()),
        source: PipelineSource {
            repository: "example/sample-app".into(),
            branch: "main".into(),
            workflow_path: ".github/workflows/release.yml".into(),
            gate_jobs: vec![],
            build_job: "build".into(),
            attest_job: "attest".into(),
            verify_job: "verify".into(),
            verify_steps: vec!["verify".into()],
            verified_artifact_prefix: "sample-".into(),
            stage_artifact_prefix: None,
            unpinned_bootstrap_step: None,
            build_job_implies_signing_intent: true,
            build_after_checks_verdict: true,
            allowed_build_runner_labels: vec![],
            max_inner_payload_bytes: None,
        },
        signing: Some(PipelineSigning {
            target_id: TargetId::parse("sample-app").expect("signing target"),
            node_selector: NodeSelector::default(),
            commit_plist_key: None,
            helpers: vec![],
            identifier: None,
        }),
        storage: Some(PipelineStorage {
            artifact_key: "macos/sample-app".into(),
            archive_filename: "sample-app-macos-arm64.zip".into(),
            max_releases: Some(3),
        }),
        delivery: None,
        ios_delivery: None,
    };
    upsert_release_pipeline(&pipeline)
        .await
        .expect("upsert sample-app pipeline");

    let publish_sample = |commit: &'static str,
                          sha: &'static str,
                          ver: &'static str,
                          at: DateTime<Utc>| async move {
        let sign_op = operations::record(
            SIGNING_HOST,
            action::MACOS_APP_SIGN,
            json!({
                "bundle": "sample-app",
                "bundle_id": "com.example.sample",
                "release_version": ver,
                "source_commit": commit,
            }),
        )
        .await
        .expect("record sample sign op");
        let mut finished = sign_op.clone();
        finished.status = Status::Succeeded;
        finished.finished_at = Some(at);
        db::finish_operation(&finished)
            .await
            .expect("finish sample sign op");
        let key = ArtifactKey::macos("sample-app").expect("key");
        let paths = key
            .object_paths(commit, "sample-app-macos-arm64.zip")
            .expect("paths");
        let op_id = sign_op.id.to_string();
        storage_config::record_publication(&NewPublication {
            artifact_key: &key.as_str(),
            revision: commit,
            s3_prefix: &paths.prefix,
            archive_filename: "sample-app-macos-arm64.zip",
            archive_sha256: sha,
            archive_bytes: 8_000_000,
            signing_operation_id: Some(&op_id),
            published_at: at,
        })
        .await
        .expect("record sample pub");
    };
    publish_sample(COMMIT_V1, ARCHIVE_SHA_V1, "1.0.0", t0).await;

    // Node advertises `macos.app_install` + `macos.app_install.team_anchor` (NO `sample-app` in `app_install_targets`).
    setup_macos_node(
        &app_state,
        &agent,
        DELIVERY_HOST,
        "10.44.0.51",
        true,
        Some(AGENT_COMMIT),
    )
    .await;
    app_state.node_states.record_known_roles(
        DELIVERY_HOST,
        KnownRoles {
            known_roles: None,
            capabilities: vec![
                MACOS_APP_INSTALL_CAPABILITY.into(),
                MACOS_APP_INSTALL_TEAM_ANCHOR_CAPABILITY.into(),
            ],
            apple_signing_team_id: None,
            apple_signing_targets: vec![],
            app_install_targets: vec!["conn".into()],
            ios_delivery_targets: Default::default(),
        },
    );

    // Without an explicit `tools` row, `sample-app` is NOT delivered.
    let r0 = reconcile_with_options(&app_state, &test_opts(t0)).await;
    assert!(r0.pipelines["sample-app"].installed.is_empty());
    assert_eq!(dispatches.load(Ordering::SeqCst), 0);

    // Explicitly enroll `sample-app` in `tools` -> Team-ID trust-anchor node receives V1!
    let enrolled =
        tools::ensure_orbit_app_enrolled(DELIVERY_HOST, "sample-app", Some("Sample App"), t0)
            .await
            .unwrap();
    let r1 = reconcile_with_options(&app_state, &test_opts(t0)).await;
    assert!(
        r1.pipelines["sample-app"].errors.is_empty(),
        "errors: {:?}",
        r1.pipelines["sample-app"].errors
    );
    assert_eq!(r1.pipelines["sample-app"].installed, vec![DELIVERY_HOST]);
    assert_eq!(dispatches.load(Ordering::SeqCst), 1);

    // Older agent without [`MACOS_APP_INSTALL_DRIFT_SCAN_CAPABILITY`] reporting only `orbit-agent` in
    // `NodeState.tools["orbit"]` MUST NOT trigger false on-disk drift reinstall!
    let old_state: NodeState = serde_json::from_value(json!({
        "node": DELIVERY_HOST,
        "observed_at": t0 + TimeDelta::seconds(30),
        "roles": {},
        "tools": {"orbit": {"orbit-agent": AGENT_COMMIT}},
        "settings": "",
    }))
    .unwrap();
    app_state
        .node_states
        .record(old_state, t0 + TimeDelta::seconds(30));
    let r_no_drift =
        reconcile_with_options(&app_state, &test_opts(t0 + TimeDelta::minutes(1))).await;
    assert_eq!(
        r_no_drift.pipelines["sample-app"].skipped_up_to_date,
        vec![DELIVERY_HOST]
    );
    assert_eq!(dispatches.load(Ordering::SeqCst), 1);

    // Upgraded agent WITH [`MACOS_APP_INSTALL_DRIFT_SCAN_CAPABILITY`] omitting `sample-app` proves deletion on
    // disk -> triggers immediate reinstall (bypassing 15m cooldown)!
    app_state.node_states.record_known_roles(
        DELIVERY_HOST,
        KnownRoles {
            known_roles: None,
            capabilities: vec![
                MACOS_APP_INSTALL_CAPABILITY.into(),
                MACOS_APP_INSTALL_TEAM_ANCHOR_CAPABILITY.into(),
                MACOS_APP_INSTALL_DRIFT_SCAN_CAPABILITY.into(),
            ],
            apple_signing_team_id: None,
            apple_signing_targets: vec![],
            app_install_targets: vec!["conn".into()],
            ios_delivery_targets: Default::default(),
        },
    );
    let drifted_state: NodeState = serde_json::from_value(json!({
        "node": DELIVERY_HOST,
        "observed_at": t0 + TimeDelta::minutes(2),
        "roles": {},
        "tools": {"orbit": {"orbit-agent": AGENT_COMMIT}},
        "settings": "",
    }))
    .unwrap();
    app_state
        .node_states
        .record(drifted_state, t0 + TimeDelta::minutes(2));
    let r_drift = reconcile_with_options(&app_state, &test_opts(t0 + TimeDelta::minutes(2))).await;
    assert_eq!(
        r_drift.pipelines["sample-app"].installed,
        vec![DELIVERY_HOST]
    );
    assert_eq!(dispatches.load(Ordering::SeqCst), 2);

    // Report `sample-app` back on disk, pin it, and publish V2 -> pinned holds V1 and records
    // `available_version = COMMIT_V2`!
    let present_state: NodeState = serde_json::from_value(json!({
        "node": DELIVERY_HOST,
        "observed_at": t0 + TimeDelta::minutes(3),
        "roles": {},
        "tools": {"orbit": {"orbit-agent": AGENT_COMMIT, "sample-app": COMMIT_V1}},
        "settings": "",
    }))
    .unwrap();
    app_state
        .node_states
        .record(present_state, t0 + TimeDelta::minutes(3));
    tools::set_pinned(enrolled.id, true).await.unwrap();
    let t_v2 = t0 + TimeDelta::minutes(20);
    publish_sample(COMMIT_V2, ARCHIVE_SHA_V2, "1.1.0", t_v2).await;

    let r_pinned = reconcile_with_options(&app_state, &test_opts(t_v2)).await;
    assert_eq!(
        r_pinned.pipelines["sample-app"].skipped_pinned,
        vec![DELIVERY_HOST]
    );
    assert_eq!(dispatches.load(Ordering::SeqCst), 2);
    let pinned_row = tools::get(enrolled.id).await.unwrap().unwrap();
    assert_eq!(pinned_row.installed_version.as_deref(), Some(COMMIT_V1));
    assert_eq!(pinned_row.available_version.as_deref(), Some(COMMIT_V2));

    // Explicit `force = true` upgrades even a pinned app and clears `available_version`.
    let mut forced_opts = test_opts(t_v2 + TimeDelta::minutes(1));
    forced_opts.force = true;
    let r_forced = reconcile_with_options(&app_state, &forced_opts).await;
    assert_eq!(
        r_forced.pipelines["sample-app"].installed,
        vec![DELIVERY_HOST]
    );
    assert_eq!(dispatches.load(Ordering::SeqCst), 3);
    let upgraded = tools::get(enrolled.id).await.unwrap().unwrap();
    assert_eq!(upgraded.installed_version.as_deref(), Some(COMMIT_V2));
    assert_eq!(upgraded.previous_version.as_deref(), Some(COMMIT_V1));
    assert!(upgraded.available_version.is_none());
}

#[laravel::test(app = crate::app::testing)]
async fn stale_node_state_does_not_reset_installed_at_and_succeeded_repair_key_settles_without_presign(
    app: Application,
) {
    let dispatches = Arc::new(AtomicUsize::new(0));
    let dispatches_c = Arc::clone(&dispatches);
    let agent = Agent::new(move |kind, params| {
        assert_eq!(kind, action::MACOS_APP_INSTALL);
        dispatches_c.fetch_add(1, Ordering::SeqCst);
        let order: AppInstallOrder = serde_json::from_value(params.clone()).expect("valid order");
        Ok(ok_install_receipt(&order, None))
    });
    let app_state = hub_with_agent(&app, Arc::clone(&agent)).await;

    let t0 = Utc::now();
    configure_s3_storage().await;
    register_offline_signing_identity(&app_state, &agent).await;
    publish_conn_mac_release(COMMIT_V1, "0.9.1", ARCHIVE_SHA_V1, 50_000_000, t0).await;

    setup_macos_node(
        &app_state,
        &agent,
        DELIVERY_HOST,
        "10.44.0.52",
        true,
        Some(AGENT_COMMIT),
    )
    .await;
    app_state.node_states.record_known_roles(
        DELIVERY_HOST,
        KnownRoles {
            known_roles: None,
            capabilities: vec![
                MACOS_APP_INSTALL_CAPABILITY.into(),
                MACOS_APP_INSTALL_DRIFT_SCAN_CAPABILITY.into(),
            ],
            apple_signing_team_id: None,
            apple_signing_targets: vec![],
            app_install_targets: vec!["conn".into()],
            ios_delivery_targets: Default::default(),
        },
    );

    // 1. Fresh install at t0 succeeds.
    let r1 = reconcile_with_options(&app_state, &test_opts(t0)).await;
    assert_eq!(r1.installed, vec![DELIVERY_HOST]);
    assert_eq!(dispatches.load(Ordering::SeqCst), 1);
    let tool_v1 = tools::find_orbit_app(DELIVERY_HOST, "conn")
        .await
        .unwrap()
        .expect("Conn tool row");
    let original_installed_at = tool_v1.installed_at.expect("installed_at recorded");

    // 2. Stale pre-install NodeState (observed_at <= installed_at) omitting `conn` MUST NOT
    //    trigger drift repair and MUST NOT overwrite `installed_at`.
    for stale_obs in [
        original_installed_at - TimeDelta::seconds(5),
        original_installed_at,
    ] {
        let stale_state: NodeState = serde_json::from_value(json!({
            "node": DELIVERY_HOST,
            "observed_at": stale_obs,
            "roles": {},
            "tools": {"orbit": {"orbit-agent": AGENT_COMMIT}},
            "settings": "",
        }))
        .unwrap();
        app_state
            .node_states
            .record(stale_state, t0 + TimeDelta::minutes(1));

        let r_stale =
            reconcile_with_options(&app_state, &test_opts(t0 + TimeDelta::minutes(2))).await;
        assert_eq!(r_stale.skipped_up_to_date, vec![DELIVERY_HOST]);
        assert!(r_stale.installed.is_empty());
        assert_eq!(dispatches.load(Ordering::SeqCst), 1);
        let after_stale = tools::get(tool_v1.id).await.unwrap().unwrap();
        assert_eq!(
            after_stale.installed_at,
            Some(original_installed_at),
            "stale NodeState must never reset installed_at cooldown timestamp"
        );
    }

    // 3. A newer post-install drift observation (`obs > installed_at`) whose repair key already
    //    points to a Succeeded operation settles cleanly without locking or minting a presigned URL.
    let drift_obs = original_installed_at + TimeDelta::minutes(3);
    let drifted_state: NodeState = serde_json::from_value(json!({
        "node": DELIVERY_HOST,
        "observed_at": drift_obs,
        "roles": {},
        "tools": {"orbit": {"orbit-agent": AGENT_COMMIT}},
        "settings": "",
    }))
    .unwrap();
    app_state.node_states.record(drifted_state, drift_obs);

    let repair_key = format!(
        "{}:repair:{}",
        idempotency_key(ApprovedMacApp::ConnMac, DELIVERY_HOST, COMMIT_V1),
        drift_obs.timestamp()
    );
    let repair_op = idb::unkeyed(operations::record(
        DELIVERY_HOST,
        action::MACOS_APP_INSTALL,
        json!({
            "app": "conn",
            "package": "conn",
            "source_commit": COMMIT_V1,
        }),
    ))
    .await
    .unwrap();
    let mut finished_repair = repair_op.clone();
    finished_repair.status = Status::Succeeded;
    finished_repair.finished_at = Some(drift_obs + TimeDelta::seconds(10));
    finished_repair.result = Some(json!({
        "previous_commit": null,
        "running_relaunch_needed": false,
    }));
    db::finish_operation(&finished_repair).await.unwrap();
    idb::store(
        &orbit_hub_core::db::idempotency::NewRecord {
            caller: IDEMPOTENCY_CALLER,
            scope: action::MACOS_APP_INSTALL,
            key: &repair_key,
            fingerprint: "repair-fp",
            secret_verifier: None,
            operation_id: repair_op.id,
        },
        drift_obs + TimeDelta::seconds(5),
    )
    .await
    .unwrap();

    // Hold the node lock to prove the repair settlement short-circuits BEFORE lock acquisition & presigning.
    let _node_hold = app_state
        .locks
        .try_claim([orbit_hub_core::testing::node_lock(DELIVERY_HOST).await])
        .expect("hold node lock");
    let settle_at = drift_obs + TimeDelta::seconds(30);
    let r_repair = reconcile_with_options(&app_state, &test_opts(settle_at)).await;
    assert_eq!(r_repair.installed, vec![DELIVERY_HOST]);
    assert!(r_repair.deferred_busy.is_empty());
    assert!(r_repair.errors.is_empty(), "errors: {:?}", r_repair.errors);
    assert_eq!(dispatches.load(Ordering::SeqCst), 1);
    let settled = tools::get(tool_v1.id).await.unwrap().unwrap();
    assert_eq!(settled.status, "installed");
    assert_eq!(settled.installed_at, Some(settle_at));
}
