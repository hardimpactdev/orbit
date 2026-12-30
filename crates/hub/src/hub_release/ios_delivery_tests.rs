use std::collections::{BTreeMap, BTreeSet};
use std::io::Write as _;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;

use chrono::{TimeDelta, Utc};
use data_encoding::HEXLOWER;
use laravel::Application;
use orbit_hub_core::db::{self, Status, idempotency as idb, tools};
use orbit_hub_core::macos_signing::hub_caller;
use orbit_hub_core::operations;
use orbit_hub_core::release_pipelines::{
    NodeSelector, PipelineIosDelivery, PipelineKind, PipelineSource, ReleasePipeline,
    upsert_release_pipeline,
};
use orbit_proto::action;
use orbit_proto::ios_delivery::{
    IosDeliveryOrder, IosDeliveryReceipt, IosDeliveryStatus, MACOS_IOS_DELIVERY_CAPABILITY,
    error_code,
};
use orbit_proto::macos_signing::{Sha256Hex, TargetId};
use orbit_proto::state::KnownRoles;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::*;
use crate::api::tests::{record_serving, state};
use crate::bus::{Bus, fake::Agent};
use crate::github::release::signing::{
    DownloadedArtifactZip, PipelineRevalidation, ProductDiscovery, SigningInspection,
    SigningVerificationError, VerifiedCiSigningInput,
};
use crate::hub_release::automation::{self, Change, change};

#[path = "ios_delivery_carrier_tests.rs"]
mod carrier;

const DELIVERY_MAC: &str = "delivery-mac";
const DELIVERY_MAC_B: &str = "delivery-mac-b";
const ACME_REPO: &str = "acme/mobile-app";
const ACME_WORKFLOW: &str = ".github/workflows/ios-release.yml";
const COMMIT_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const COMMIT_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const COMMIT_C: &str = "cccccccccccccccccccccccccccccccccccccccc";
const AGENT_FRESH: &str = "2222222222222222222222222222222222222222";
const UNSIGNED_SHA: &str = "3333333333333333333333333333333333333333333333333333333333333333";
const EVIDENCE_SHA: &str = "4444444444444444444444444444444444444444444444444444444444444444";
const SIGNED_SHA: &str = "5555555555555555555555555555555555555555555555555555555555555555";

fn sha(hex: &str) -> Sha256Hex {
    Sha256Hex::parse(hex).expect("valid sha256")
}

fn sha256_of(bytes: &[u8]) -> Sha256Hex {
    Sha256Hex::parse(&HEXLOWER.encode(&Sha256::digest(bytes))).expect("valid sha256")
}

fn fast_backoff() -> IosDeliveryBackoff {
    IosDeliveryBackoff {
        initial: Duration::from_millis(10),
        max: Duration::from_millis(40),
        max_transient_attempts: 8,
        max_uncertain_replays: 4,
    }
}

fn make_inner_ios_zip() -> Vec<u8> {
    let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let opts = zip::write::SimpleFileOptions::default();
    writer
        .start_file("Acme.app/Info.plist", opts)
        .expect("start plist");
    writer.write_all(b"<plist/>").expect("write plist");
    writer.finish().expect("finish inner zip").into_inner()
}

fn make_outer_ios_zip(inner_name: &str, inner_bytes: &[u8]) -> Vec<u8> {
    let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let opts = zip::write::SimpleFileOptions::default().unix_permissions(0o100_644);
    writer.start_file(inner_name, opts).expect("start inner");
    writer.write_all(inner_bytes).expect("write inner");
    writer.finish().expect("finish outer zip").into_inner()
}

fn write_downloaded_outer_zip(outer_bytes: &[u8]) -> DownloadedArtifactZip {
    let mut file = tempfile::NamedTempFile::new().expect("temp outer zip");
    file.write_all(outer_bytes).expect("write outer zip");
    file.flush().expect("flush outer zip");
    DownloadedArtifactZip {
        file,
        bytes: outer_bytes.len() as u64,
        sha256: sha256_of(outer_bytes),
    }
}

fn default_outer_ios_zip() -> Vec<u8> {
    make_outer_ios_zip("acme-1.0.0-ios-arm64-unsigned.zip", &make_inner_ios_zip())
}

fn make_ios_pipeline(
    id: &str,
    target_id: &str,
    device_alias: &str,
    selector: NodeSelector,
    cooldown_secs: u64,
    debounce_secs: u64,
    debounce_max_wait_secs: u64,
) -> ReleasePipeline {
    ReleasePipeline {
        id: TargetId::parse(id).expect("valid pipeline id"),
        kind: PipelineKind::IosDevice,
        enabled: true,
        package: None,
        display_name: None,
        source: PipelineSource {
            repository: ACME_REPO.into(),
            branch: "main".into(),
            workflow_path: ACME_WORKFLOW.into(),
            gate_jobs: vec!["Checks verdict".into(), "Required checks".into()],
            build_job: format!("Build {id} unsigned (ios-arm64)"),
            attest_job: format!("Attest {id} provenance"),
            verify_job: format!("Verify {id} provenance"),
            verify_steps: vec!["Verify build provenance attestation".into()],
            verified_artifact_prefix: format!("ios-verified-{id}"),
            stage_artifact_prefix: Some(format!("ios-stage-{id}")),
            unpinned_bootstrap_step: None,
            build_job_implies_signing_intent: true,
            build_after_checks_verdict: true,
            allowed_build_runner_labels: vec![],
            max_inner_payload_bytes: None,
        },
        signing: None,
        storage: None,
        delivery: None,
        ios_delivery: Some(PipelineIosDelivery {
            target_id: TargetId::parse(target_id).expect("valid target id"),
            device_alias: device_alias.into(),
            node_selector: selector,
            cooldown_secs,
            debounce_secs,
            debounce_max_wait_secs,
        }),
    }
}

fn verified_candidate(
    pipeline_id: &str,
    commit: &str,
    run_id: u64,
    run_attempt: u32,
) -> VerifiedCiSigningInput {
    let outer = default_outer_ios_zip();
    let now = Utc::now();
    VerifiedCiSigningInput {
        pipeline_id: pipeline_id.into(),
        product: None,
        repository: ACME_REPO.into(),
        repository_id: 7001,
        source_commit: commit.into(),
        workflow_path: ACME_WORKFLOW.into(),
        run_id: run_id as i64,
        run_number: (run_id / 10) as i64,
        run_attempt,
        producer_job_id: 1001,
        producer_job_name: format!("Build {pipeline_id} unsigned (ios-arm64)"),
        attest_job_id: 1002,
        attest_job_name: format!("Attest {pipeline_id} provenance"),
        verify_job_id: 1003,
        verify_job_name: format!("Verify {pipeline_id} provenance"),
        checks_verdict_job_id: 2001,
        required_checks_job_id: 2002,
        artifact_id: 4000 + run_id as i64,
        artifact_name: format!("ios-verified-{pipeline_id}-{run_id}-{run_attempt}"),
        artifact_size_bytes: outer.len() as u64,
        artifact_digest_sha256: sha256_of(&outer),
        artifact_created_at: now - TimeDelta::seconds(30),
        artifact_updated_at: now - TimeDelta::seconds(29),
    }
}

fn inspection_for(
    commits: &[&str],
    entries: Vec<(&str, ProductDiscovery)>,
) -> Box<SigningInspection> {
    let mut insp = SigningInspection::new(
        commits[0].into(),
        commits.iter().map(|s| (*s).to_owned()).collect(),
    );
    for (id, disc) in entries {
        insp = insp.with_discovery(id, disc);
    }
    Box::new(insp)
}

fn eligible_revalidation(
    inspection: &SigningInspection,
    candidate: &VerifiedCiSigningInput,
) -> PipelineRevalidation {
    PipelineRevalidation::Eligible {
        inspection: Box::new(inspection.clone()),
        candidate: Box::new(candidate.clone()),
    }
}

fn set_delivery_capabilities(
    app_state: &AppState,
    node: &str,
    targets: BTreeMap<String, Vec<String>>,
) {
    let caps = if targets.is_empty() {
        Vec::new()
    } else {
        vec![MACOS_IOS_DELIVERY_CAPABILITY.into()]
    };
    app_state.node_states.record_known_roles(
        node,
        KnownRoles {
            known_roles: None,
            capabilities: caps,
            apple_signing_team_id: None,
            apple_signing_targets: Vec::new(),
            app_install_targets: Vec::new(),
            ios_delivery_targets: targets,
        },
    );
}

#[expect(
    clippy::too_many_arguments,
    reason = "test fixture helper for delivery Mac setup"
)]
async fn setup_delivery_mac(
    app_state: &AppState,
    agent: &Arc<Agent>,
    node_name: &str,
    ip: &str,
    tags: &[&str],
    online: bool,
    installed_sha: Option<&str>,
    desired_sha: Option<&str>,
    running_sha: Option<&str>,
    targets: BTreeMap<String, Vec<String>>,
) {
    let now = Utc::now();
    let seal_key = agent.seal_key(node_name);
    db::insert_node(node_name, ip, &[], now)
        .await
        .expect("insert delivery mac");
    let tags_json = serde_json::to_string(tags).expect("tags json");
    db::sql(
        "UPDATE nodes SET platform = 'macos', agent = 1, seal_key = ?1, tags = ?2 WHERE name = ?3",
    )
    .expect("sql")
    .bind(&seal_key)
    .bind(&tags_json)
    .bind(node_name)
    .update()
    .await
    .expect("update delivery mac");

    if let (Some(installed), Some(desired)) = (installed_sha, desired_sha) {
        let release = tools::Release {
            url: format!(
                "https://github.com/hardimpactdev/orbit/releases/download/builds-main/orbit-agent-{desired}-darwin-arm64.tar.gz"
            ),
            sha256: UNSIGNED_SHA.into(),
            source: "builds-main".into(),
            unit: None,
            manifest: None,
        };
        let release_json = serde_json::to_string(&release).expect("release json");
        db::sql(
            "UPDATE tools
             SET desired_version = ?1, installed_version = ?2, release = ?3, status = 'installed'
             WHERE node = (SELECT id FROM nodes WHERE name = ?4) AND manager = ?5 AND package = ?6",
        )
        .expect("sql")
        .bind(desired)
        .bind(installed)
        .bind(&release_json)
        .bind(node_name)
        .bind(tools::ORBIT_MANAGER)
        .bind(tools::AGENT_PACKAGE)
        .update()
        .await
        .expect("update delivery mac agent tool");
    }

    if online {
        let mut hb = orbit_hub_core::presence::test_beat(node_name);
        hb.seal_key = seal_key;
        hb.runtime_version = running_sha.map(str::to_owned);
        app_state.presence.test_put(hb, now);
        set_delivery_capabilities(app_state, node_name, targets);
    }
}

fn ok_prepare_receipt(order: &IosDeliveryOrder, build: &str) -> Value {
    serde_json::to_value(IosDeliveryReceipt::Prepared {
        target_id: order.target_id().clone(),
        device_alias: order.device_alias().into(),
        release_id: order.release_id().into(),
        source_commit: order.source_commit().into(),
        marketing_version: "1.0.0".into(),
        build_number: build.into(),
        unsigned_sha256: sha(UNSIGNED_SHA),
        evidence_sha256: sha(EVIDENCE_SHA),
        status: IosDeliveryStatus::Prepared,
        app_launched: false,
        unsigned_bytes: Some(12_345),
    })
    .expect("prepared receipt json")
}

fn ok_deliver_receipt(
    order: &IosDeliveryOrder,
    build: &str,
    status: IosDeliveryStatus,
    app_launched: bool,
) -> Value {
    let signed_sha256 = match status {
        IosDeliveryStatus::Installed | IosDeliveryStatus::AlreadyInstalled => Some(sha(SIGNED_SHA)),
        IosDeliveryStatus::SkippedEqual | IosDeliveryStatus::Prepared => None,
    };
    serde_json::to_value(IosDeliveryReceipt::Delivered {
        target_id: order.target_id().clone(),
        device_alias: order.device_alias().into(),
        release_id: order.release_id().into(),
        source_commit: order.source_commit().into(),
        marketing_version: "1.0.0".into(),
        build_number: build.into(),
        unsigned_sha256: sha(UNSIGNED_SHA),
        evidence_sha256: sha(EVIDENCE_SHA),
        status,
        app_launched,
        signed_sha256,
    })
    .expect("delivered receipt json")
}

async fn with_fake_agent(app: &Application, agent: Arc<Agent>) -> AppState {
    let mut gw = (*state(app).await).clone();
    gw.bus = Arc::new(Bus::new(gw.nats.clone(), &gw.subject_prefix).with_agent(agent));
    gw
}

fn default_targets(target_id: &str, device_alias: &str) -> BTreeMap<String, Vec<String>> {
    let mut map = BTreeMap::new();
    map.insert(target_id.into(), vec![device_alias.into()]);
    map
}

async fn mark_operation_succeeded(op_id: Uuid, finished_at: chrono::DateTime<Utc>) {
    let updated = db::sql(
        "UPDATE operations
         SET status = 'succeeded', finished_at = ?2, error = NULL, error_code = NULL
         WHERE id = ?1",
    )
    .expect("sql")
    .bind(op_id.to_string())
    .bind(db::ts(finished_at))
    .update()
    .await
    .expect("mark operation succeeded");
    assert_eq!(updated, 1, "expected operation row {op_id} to exist");
}

#[laravel::test(app = crate::app::testing)]
async fn end_to_end_prepare_and_deliver_happy_path_and_watermark(app: Application) {
    record_serving().await;
    change(Change::Enable).await.unwrap();

    let phases_seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let phases_seen_agent = Arc::clone(&phases_seen);
    let agent = Agent::new(move |kind, params| {
        assert_eq!(kind, action::MACOS_IOS_DELIVERY);
        let order: IosDeliveryOrder = serde_json::from_value(params.clone()).expect("valid order");
        order.validate().expect("order passes static validation");
        assert_eq!(order.target_id().as_str(), "acme-ios");
        assert_eq!(order.device_alias(), "primary-phone");
        match &order {
            IosDeliveryOrder::Prepare { repository, .. } => {
                assert_eq!(repository, ACME_REPO);
                phases_seen_agent.lock().unwrap().push("prepare".into());
                Ok(ok_prepare_receipt(&order, "101"))
            }
            IosDeliveryOrder::Deliver { build_number, .. } => {
                assert_eq!(build_number, "101");
                phases_seen_agent.lock().unwrap().push("deliver".into());
                Ok(ok_deliver_receipt(
                    &order,
                    "101",
                    IosDeliveryStatus::Installed,
                    false,
                ))
            }
        }
    });
    let app_state = with_fake_agent(&app, Arc::clone(&agent)).await;
    setup_delivery_mac(
        &app_state,
        &agent,
        DELIVERY_MAC,
        "10.44.0.21",
        &["ios-lab"],
        true,
        Some(AGENT_FRESH),
        Some(AGENT_FRESH),
        Some(AGENT_FRESH),
        default_targets("acme-ios", "primary-phone"),
    )
    .await;

    let pipeline = make_ios_pipeline(
        "acme-ios",
        "acme-ios",
        "primary-phone",
        NodeSelector::default(),
        900,
        120,
        360,
    );
    let cand = verified_candidate("acme-ios", COMMIT_A, 900, 1);
    let insp = inspection_for(
        &[COMMIT_A],
        vec![("acme-ios", ProductDiscovery::Candidate(cand.clone()))],
    );

    let mut input = IosOperationInput::from_candidate(
        &pipeline,
        pipeline.ios_delivery.as_ref().unwrap(),
        &cand,
        Some(AGENT_FRESH.into()),
    )
    .expect("input");
    input.target_node = Some(DELIVERY_MAC.into());
    let op = operations::record(
        DELIVERY_MAC,
        kinds::MACOS_IOS_DELIVERY,
        serde_json::to_value(&input).unwrap(),
    )
    .await
    .unwrap();
    let op_id = op.id;

    let insp_clone = (*insp).clone();
    let cand_clone = cand.clone();
    let settled = operations::run_and_wait(&app_state, op, move |gw| async move {
        run_ios_delivery_operation(
            gw,
            op_id,
            input,
            fast_backoff(),
            || async { Ok(true) },
            move |_, _, _, _| {
                let r = eligible_revalidation(&insp_clone, &cand_clone);
                async move { Ok(r) }
            },
            |_| async { Ok(write_downloaded_outer_zip(&default_outer_ios_zip())) },
        )
        .await
    })
    .await
    .expect("join happy path");
    assert_eq!(settled.status, Status::Succeeded, "err={:?}", settled.error);

    let delivered: DeliveredStepRecord =
        serde_json::from_value(settled.result.clone().expect("result")).expect("decode");
    assert_eq!(delivered.pipeline_id, "acme-ios");
    assert_eq!(delivered.target_id.as_str(), "acme-ios");
    assert_eq!(delivered.device_alias, "primary-phone");
    assert_eq!(delivered.build_number, "101");
    assert_eq!(delivered.status, IosDeliveryStatus::Installed);
    assert!(!delivered.app_launched);
    assert_eq!(
        *phases_seen.lock().unwrap(),
        vec!["prepare".to_owned(), "deliver".to_owned()]
    );
    // Locks released after completion.
    assert!(!app_state.locks.held(&delivery_lock_key(DELIVERY_MAC)));
    assert!(
        !app_state
            .locks
            .held(&delivery_node_lock_key(DELIVERY_MAC).await.unwrap())
    );

    let wm = settled_watermark("acme-ios")
        .await
        .unwrap()
        .expect("watermark for acme-ios");
    assert_eq!(wm.source_commit, COMMIT_A);
    assert_eq!(wm.run_id, 900);
    assert_eq!(wm.run_attempt, 1);
    assert!(
        settled_watermark("beta-ios").await.unwrap().is_none(),
        "watermark must be strictly isolated per pipeline_id"
    );
}

#[laravel::test(app = crate::app::testing)]
async fn malformed_receipt_with_app_launched_true_fails_permanently(app: Application) {
    record_serving().await;
    change(Change::Enable).await.unwrap();

    let deliver_calls = Arc::new(AtomicUsize::new(0));
    let deliver_calls_agent = Arc::clone(&deliver_calls);
    let agent = Agent::new(move |kind, params| {
        assert_eq!(kind, action::MACOS_IOS_DELIVERY);
        let order: IosDeliveryOrder = serde_json::from_value(params.clone()).expect("valid order");
        match &order {
            IosDeliveryOrder::Prepare { .. } => Ok(ok_prepare_receipt(&order, "102")),
            IosDeliveryOrder::Deliver { .. } => {
                deliver_calls_agent.fetch_add(1, Ordering::SeqCst);
                Ok(ok_deliver_receipt(
                    &order,
                    "102",
                    IosDeliveryStatus::Installed,
                    true, // FORBIDDEN: app_launched == true
                ))
            }
        }
    });
    let app_state = with_fake_agent(&app, Arc::clone(&agent)).await;
    setup_delivery_mac(
        &app_state,
        &agent,
        DELIVERY_MAC,
        "10.44.0.21",
        &[],
        true,
        Some(AGENT_FRESH),
        Some(AGENT_FRESH),
        Some(AGENT_FRESH),
        default_targets("acme-ios", "primary-phone"),
    )
    .await;

    let pipeline = make_ios_pipeline(
        "acme-ios",
        "acme-ios",
        "primary-phone",
        NodeSelector::default(),
        0,
        0,
        0,
    );
    let cand = verified_candidate("acme-ios", COMMIT_A, 901, 1);
    let insp = inspection_for(
        &[COMMIT_A],
        vec![("acme-ios", ProductDiscovery::Candidate(cand.clone()))],
    );
    let mut input = IosOperationInput::from_candidate(
        &pipeline,
        pipeline.ios_delivery.as_ref().unwrap(),
        &cand,
        Some(AGENT_FRESH.into()),
    )
    .unwrap();
    input.target_node = Some(DELIVERY_MAC.into());
    let op = operations::record(
        DELIVERY_MAC,
        kinds::MACOS_IOS_DELIVERY,
        serde_json::to_value(&input).unwrap(),
    )
    .await
    .unwrap();

    let op_id = op.id;
    let insp_c = (*insp).clone();
    let cand_c = cand.clone();
    let settled = operations::run_and_wait(&app_state, op, move |gw| async move {
        run_ios_delivery_operation(
            gw,
            op_id,
            input,
            fast_backoff(),
            || async { Ok(true) },
            move |_, _, _, _| {
                let r = eligible_revalidation(&insp_c, &cand_c);
                async move { Ok(r) }
            },
            |_| async { Ok(write_downloaded_outer_zip(&default_outer_ios_zip())) },
        )
        .await
    })
    .await
    .expect("join malformed receipt");

    assert_eq!(settled.status, Status::Failed);
    assert_eq!(settled.error_code.as_deref(), Some(ERROR_BAD_RECEIPT));
    assert_eq!(
        deliver_calls.load(Ordering::SeqCst),
        1,
        "must fail immediately without retrying"
    );
    assert!(
        !automation::is_paused().await.unwrap(),
        "iOS delivery failure must never pause Hub release automation"
    );
}

#[laravel::test(app = crate::app::testing)]
async fn offline_recovery_backfills_node_releases_locks_and_catches_up_on_reconnect(
    app: Application,
) {
    record_serving().await;
    change(Change::Enable).await.unwrap();

    let agent = Agent::new(move |kind, params| {
        assert_eq!(kind, action::MACOS_IOS_DELIVERY);
        let order: IosDeliveryOrder = serde_json::from_value(params.clone()).expect("valid order");
        match &order {
            IosDeliveryOrder::Prepare { .. } => Ok(ok_prepare_receipt(&order, "105")),
            IosDeliveryOrder::Deliver { .. } => Ok(ok_deliver_receipt(
                &order,
                "105",
                IosDeliveryStatus::Installed,
                false,
            )),
        }
    });
    let app_state = with_fake_agent(&app, Arc::clone(&agent)).await;
    // Start delivery Mac OFFLINE (no presence, no known_roles yet).
    setup_delivery_mac(
        &app_state,
        &agent,
        DELIVERY_MAC,
        "10.44.0.21",
        &[],
        false,
        Some(AGENT_FRESH),
        Some(AGENT_FRESH),
        None,
        BTreeMap::new(),
    )
    .await;

    let pipeline = make_ios_pipeline(
        "acme-ios",
        "acme-ios",
        "primary-phone",
        NodeSelector::default(),
        0,
        0,
        0,
    );
    let cand = verified_candidate("acme-ios", COMMIT_A, 902, 1);
    let insp = inspection_for(
        &[COMMIT_A],
        vec![("acme-ios", ProductDiscovery::Candidate(cand.clone()))],
    );
    // Simulate a persisted operation whose `input.target_node` was None (backfilled from `op.node`).
    let input = IosOperationInput::from_candidate(
        &pipeline,
        pipeline.ios_delivery.as_ref().unwrap(),
        &cand,
        Some(AGENT_FRESH.into()),
    )
    .unwrap();
    assert!(input.target_node.is_none());
    let op = operations::record(
        DELIVERY_MAC,
        kinds::MACOS_IOS_DELIVERY,
        serde_json::to_value(&input).unwrap(),
    )
    .await
    .unwrap();

    // Bring delivery Mac back online after a brief delay while verifying locks are NOT held during wait.
    let gw_wake = app_state.clone();
    let seal_key = agent.seal_key(DELIVERY_MAC);
    let node_lock = delivery_node_lock_key(DELIVERY_MAC).await.unwrap();
    let reconnect = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(
            !gw_wake.locks.held(&delivery_lock_key(DELIVERY_MAC)),
            "delivery lock must not be held while waiting for offline host"
        );
        assert!(
            !gw_wake.locks.held(&node_lock),
            "node lock must not be held while waiting for offline host"
        );
        set_delivery_capabilities(
            &gw_wake,
            DELIVERY_MAC,
            default_targets("acme-ios", "primary-phone"),
        );
        let mut hb = orbit_hub_core::presence::test_beat(DELIVERY_MAC);
        hb.seal_key = seal_key;
        hb.runtime_version = Some(AGENT_FRESH.into());
        gw_wake.presence.test_put(hb, Utc::now());
    });

    let op_id = op.id;
    let insp_c = (*insp).clone();
    let cand_c = cand.clone();
    let settled = operations::run_and_wait(&app_state, op, move |gw| async move {
        run_ios_delivery_operation(
            gw,
            op_id,
            input,
            fast_backoff(),
            || async { Ok(true) },
            move |_, _, _, _| {
                let r = eligible_revalidation(&insp_c, &cand_c);
                async move { Ok(r) }
            },
            |_| async { Ok(write_downloaded_outer_zip(&default_outer_ios_zip())) },
        )
        .await
    })
    .await
    .expect("join offline recovery");
    reconnect.await.unwrap();
    assert_eq!(settled.status, Status::Succeeded, "err={:?}", settled.error);

    let delivered: DeliveredStepRecord =
        serde_json::from_value(settled.result.expect("result")).unwrap();
    assert_eq!(delivered.build_number, "105");
    assert_eq!(delivered.status, IosDeliveryStatus::Installed);
}

#[laravel::test(app = crate::app::testing)]
async fn uncertain_timeout_replays_exact_same_step_while_settled_transient_advances(
    app: Application,
) {
    record_serving().await;
    change(Change::Enable).await.unwrap();

    let deliver_attempts = Arc::new(AtomicUsize::new(0));
    let deliver_attempts_agent = Arc::clone(&deliver_attempts);
    let agent = Agent::new(move |kind, params| {
        assert_eq!(kind, action::MACOS_IOS_DELIVERY);
        let order: IosDeliveryOrder = serde_json::from_value(params.clone()).expect("valid order");
        match &order {
            IosDeliveryOrder::Prepare { .. } => Ok(ok_prepare_receipt(&order, "110")),
            IosDeliveryOrder::Deliver { .. } => {
                let n = deliver_attempts_agent.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    // Simulate settled transient error -> must advance to deliver-1.
                    Err(orbit_proto::ActionError::coded(
                        error_code::UNAVAILABLE,
                        "device temporarily unplugged",
                    ))
                } else {
                    Ok(ok_deliver_receipt(
                        &order,
                        "110",
                        IosDeliveryStatus::Installed,
                        false,
                    ))
                }
            }
        }
    });
    let app_state = with_fake_agent(&app, Arc::clone(&agent)).await;
    setup_delivery_mac(
        &app_state,
        &agent,
        DELIVERY_MAC,
        "10.44.0.21",
        &[],
        true,
        Some(AGENT_FRESH),
        Some(AGENT_FRESH),
        Some(AGENT_FRESH),
        default_targets("acme-ios", "primary-phone"),
    )
    .await;

    let pipeline = make_ios_pipeline(
        "acme-ios",
        "acme-ios",
        "primary-phone",
        NodeSelector::default(),
        0,
        0,
        0,
    );
    let cand = verified_candidate("acme-ios", COMMIT_A, 903, 1);
    let insp = inspection_for(
        &[COMMIT_A],
        vec![("acme-ios", ProductDiscovery::Candidate(cand.clone()))],
    );
    let mut input = IosOperationInput::from_candidate(
        &pipeline,
        pipeline.ios_delivery.as_ref().unwrap(),
        &cand,
        Some(AGENT_FRESH.into()),
    )
    .unwrap();
    input.target_node = Some(DELIVERY_MAC.into());
    let op = operations::record(
        DELIVERY_MAC,
        kinds::MACOS_IOS_DELIVERY,
        serde_json::to_value(&input).unwrap(),
    )
    .await
    .unwrap();

    // First verify uncertain transport failure does NOT write a settled-transient marker (keeps step 0).
    // Use a distinct test operation kind so this helper never seeds a succeeded `macos.ios_delivery`
    // row for `("acme-ios", COMMIT_A)` before the real operation runs below.
    let op_uncertain = operations::record(DELIVERY_MAC, "test.ios_step_check", json!({}))
        .await
        .unwrap();
    let settled_step_check = operations::run_and_wait(&app_state, op_uncertain, |_| async move {
        assert_eq!(next_phase_attempt("deliver").await.unwrap(), 0);
        let id_first = operations::step_order_id(action::MACOS_IOS_DELIVERY, "deliver-0");
        let id_replay = operations::step_order_id(action::MACOS_IOS_DELIVERY, "deliver-0");
        assert_eq!(id_first, id_replay);
        // After recording a settled transient failure on attempt 0, next_phase_attempt advances to 1.
        record_settled_transient("deliver", 0, error_code::UNAVAILABLE)
            .await
            .unwrap();
        assert_eq!(next_phase_attempt("deliver").await.unwrap(), 1);
        Ok(json!({}))
    })
    .await
    .expect("join step check");
    assert_eq!(settled_step_check.status, Status::Succeeded);

    // Now run full deliver retry where attempt 0 returns `ios_delivery.unavailable` and attempt 1 succeeds.
    let op_id = op.id;
    let insp_c = (*insp).clone();
    let cand_c = cand.clone();
    let settled = operations::run_and_wait(&app_state, op, move |gw| async move {
        run_ios_delivery_operation(
            gw,
            op_id,
            input,
            fast_backoff(),
            || async { Ok(true) },
            move |_, _, _, _| {
                let r = eligible_revalidation(&insp_c, &cand_c);
                async move { Ok(r) }
            },
            |_| async { Ok(write_downloaded_outer_zip(&default_outer_ios_zip())) },
        )
        .await
    })
    .await
    .expect("join transient retry");
    assert_eq!(settled.status, Status::Succeeded, "err={:?}", settled.error);

    let delivered: DeliveredStepRecord =
        serde_json::from_value(settled.result.expect("result")).unwrap();
    assert_eq!(
        delivered.attempt, 1,
        "settled transient must advance to deliver-1"
    );
    assert_eq!(deliver_attempts.load(Ordering::SeqCst), 2);
}

#[laravel::test(app = crate::app::testing)]
async fn cooldown_burst_debounce_and_multi_pipeline_independence(app: Application) {
    record_serving().await;
    change(Change::Enable).await.unwrap();

    let agent = Agent::new(move |_, _| unreachable!("test only checks admission/coalescing"));
    let app_state = with_fake_agent(&app, Arc::clone(&agent)).await;
    let mut targets = BTreeMap::new();
    targets.insert("acme-ios".into(), vec!["primary-phone".into()]);
    targets.insert("beta-ios".into(), vec!["backup-phone".into()]);
    setup_delivery_mac(
        &app_state,
        &agent,
        DELIVERY_MAC,
        "10.44.0.21",
        &[],
        true,
        Some(AGENT_FRESH),
        Some(AGENT_FRESH),
        Some(AGENT_FRESH),
        targets,
    )
    .await;

    // Pipeline A: 15m cooldown, 2m debounce, 6m max wait.
    // Pipeline B: 0s cooldown, 0s debounce (immediate).
    let pipe_a = make_ios_pipeline(
        "acme-ios",
        "acme-ios",
        "primary-phone",
        NodeSelector::default(),
        900,
        120,
        360,
    );
    let pipe_b = make_ios_pipeline(
        "beta-ios",
        "beta-ios",
        "backup-phone",
        NodeSelector::default(),
        0,
        0,
        0,
    );
    upsert_release_pipeline(&pipe_a).await.unwrap();
    upsert_release_pipeline(&pipe_b).await.unwrap();

    let t0_utc = Utc::now();
    let t0 = tokio::time::Instant::now();
    let debounce_states = Mutex::new(BTreeMap::new());

    // 1. Burst debounce on pipeline A coalesces rapid commits and caps at max_wait (6m),
    //    while pipeline B admits immediately without being delayed by pipeline A!
    let cand_a1 = verified_candidate("acme-ios", COMMIT_A, 1001, 1);
    let cand_b1 = verified_candidate("beta-ios", COMMIT_A, 1002, 1);
    let insp1 = inspection_for(
        &[COMMIT_A],
        vec![
            ("acme-ios", ProductDiscovery::Candidate(cand_a1.clone())),
            ("beta-ios", ProductDiscovery::Candidate(cand_b1.clone())),
        ],
    );

    let out1 = reconcile_pipelines(
        &app_state,
        Some(AGENT_FRESH),
        &[&pipe_a, &pipe_b],
        &insp1,
        &IosDeliveryReconcileOptions {
            now_utc: Some(t0_utc),
            now_instant: Some(t0),
            debounce_states: Some(&debounce_states),
            ..Default::default()
        },
        || async { Ok(true) },
    )
    .await
    .unwrap();
    // Pipeline B started immediately, while Pipeline A returned a 2-minute debounce deadline!
    assert_eq!(out1.started.len(), 1);
    assert_eq!(out1.retry_after, Some(t0 + Duration::from_secs(120)));

    // Mark pipeline B's op succeeded so we only track pipeline A next.
    mark_operation_succeeded(out1.started[0], t0_utc).await;

    // 2. At t0 + 90s a newer commit COMMIT_B arrives for pipeline A -> debounce resets to t0 + 210s.
    let cand_a2 = verified_candidate("acme-ios", COMMIT_B, 1003, 1);
    let insp2 = inspection_for(
        &[COMMIT_B, COMMIT_A],
        vec![("acme-ios", ProductDiscovery::Candidate(cand_a2.clone()))],
    );
    let out2 = reconcile_pipelines(
        &app_state,
        Some(AGENT_FRESH),
        &[&pipe_a],
        &insp2,
        &IosDeliveryReconcileOptions {
            now_utc: Some(t0_utc + TimeDelta::seconds(90)),
            now_instant: Some(t0 + Duration::from_secs(90)),
            debounce_states: Some(&debounce_states),
            ..Default::default()
        },
        || async { Ok(true) },
    )
    .await
    .unwrap();
    assert!(out2.started.is_empty());
    assert_eq!(out2.retry_after, Some(t0 + Duration::from_secs(210)));

    // 3. At t0 + 300s another newer commit COMMIT_C arrives -> capped at burst_start + 360s (max_wait).
    let cand_a3 = verified_candidate("acme-ios", COMMIT_C, 1004, 1);
    let insp3 = inspection_for(
        &[COMMIT_C, COMMIT_B, COMMIT_A],
        vec![("acme-ios", ProductDiscovery::Candidate(cand_a3.clone()))],
    );
    let out3 = reconcile_pipelines(
        &app_state,
        Some(AGENT_FRESH),
        &[&pipe_a],
        &insp3,
        &IosDeliveryReconcileOptions {
            now_utc: Some(t0_utc + TimeDelta::seconds(300)),
            now_instant: Some(t0 + Duration::from_secs(300)),
            debounce_states: Some(&debounce_states),
            ..Default::default()
        },
        || async { Ok(true) },
    )
    .await
    .unwrap();
    assert!(out3.started.is_empty());
    assert_eq!(out3.retry_after, Some(t0 + Duration::from_secs(360)));

    // 4. At t0 + 360s max_wait expires -> newest commit COMMIT_C is admitted (skipping A and B)!
    let out4 = reconcile_pipelines(
        &app_state,
        Some(AGENT_FRESH),
        &[&pipe_a],
        &insp3,
        &IosDeliveryReconcileOptions {
            now_utc: Some(t0_utc + TimeDelta::seconds(360)),
            now_instant: Some(t0 + Duration::from_secs(360)),
            debounce_states: Some(&debounce_states),
            ..Default::default()
        },
        || async { Ok(true) },
    )
    .await
    .unwrap();
    assert_eq!(out4.started.len(), 1);
    assert!(out4.retry_after.is_none());

    // Mark COMMIT_C succeeded at t_done = t0 + 400s to test post-delivery 15-minute cooldown!
    let t_done_utc = t0_utc + TimeDelta::seconds(400);
    let t_done = t0 + Duration::from_secs(400);
    mark_operation_succeeded(out4.started[0], t_done_utc).await;

    // 5. New commit COMMIT_D arrives 100s after delivery -> deferred until t_done + 900s!
    let commit_d = "dddddddddddddddddddddddddddddddddddddddd";
    let cand_a4 = verified_candidate("acme-ios", commit_d, 1005, 1);
    let insp4 = inspection_for(
        &[commit_d, COMMIT_C],
        vec![("acme-ios", ProductDiscovery::Candidate(cand_a4.clone()))],
    );
    let out_cool = reconcile_pipelines(
        &app_state,
        Some(AGENT_FRESH),
        &[&pipe_a],
        &insp4,
        &IosDeliveryReconcileOptions {
            now_utc: Some(t_done_utc + TimeDelta::seconds(100)),
            now_instant: Some(t_done + Duration::from_secs(100)),
            debounce_states: Some(&debounce_states),
            ..Default::default()
        },
        || async { Ok(true) },
    )
    .await
    .unwrap();
    assert!(out_cool.started.is_empty());
    assert_eq!(
        out_cool.retry_after,
        Some(t_done + Duration::from_secs(900))
    );

    // 6. Once cooldown expires (t_done + 900s) and debounce has elapsed, COMMIT_D is admitted!
    let out_after = reconcile_pipelines(
        &app_state,
        Some(AGENT_FRESH),
        &[&pipe_a],
        &insp4,
        &IosDeliveryReconcileOptions {
            now_utc: Some(t_done_utc + TimeDelta::seconds(900)),
            now_instant: Some(t_done + Duration::from_secs(900)),
            debounce_states: Some(&debounce_states),
            ..Default::default()
        },
        || async { Ok(true) },
    )
    .await
    .unwrap();
    assert_eq!(out_after.started.len(), 1);
}

#[laravel::test(app = crate::app::testing)]
async fn ambiguous_nodes_fail_closed_zero_nodes_skip_cleanly_and_selector_narrows(
    app: Application,
) {
    record_serving().await;
    change(Change::Enable).await.unwrap();

    let agent = Agent::new(move |_, _| Ok(json!({})));
    let app_state = with_fake_agent(&app, Arc::clone(&agent)).await;

    let pipe_unscoped = make_ios_pipeline(
        "acme-ios",
        "acme-ios",
        "primary-phone",
        NodeSelector::default(),
        0,
        0,
        0,
    );
    let cand = verified_candidate("acme-ios", COMMIT_A, 1100, 1);
    let insp = inspection_for(
        &[COMMIT_A],
        vec![("acme-ios", ProductDiscovery::Candidate(cand.clone()))],
    );

    // 1. Zero matching delivery nodes -> skips cleanly with NO failure audit and NO pause.
    let out_zero = reconcile_pipelines(
        &app_state,
        Some(AGENT_FRESH),
        &[&pipe_unscoped],
        &insp,
        &IosDeliveryReconcileOptions {
            force: true,
            ..Default::default()
        },
        || async { Ok(true) },
    )
    .await
    .unwrap();
    assert!(out_zero.started.is_empty());
    assert!(out_zero.retry_after.is_none());
    let zero_audits = db::activities::list(
        &db::activities::Filter {
            command: Some(AUDIT_COMMAND),
            ..Default::default()
        },
        10,
    )
    .await
    .unwrap();
    assert!(
        zero_audits.is_empty(),
        "0 matching delivery nodes must skip cleanly without recording a failure"
    );

    // 2. Two registered managed macOS nodes advertising the same (target_id, device_alias)
    //    -> fails closed with HOST_REFUSED and does NOT admit an operation.
    setup_delivery_mac(
        &app_state,
        &agent,
        DELIVERY_MAC,
        "10.44.0.21",
        &["lab-a"],
        true,
        Some(AGENT_FRESH),
        Some(AGENT_FRESH),
        Some(AGENT_FRESH),
        default_targets("acme-ios", "primary-phone"),
    )
    .await;
    setup_delivery_mac(
        &app_state,
        &agent,
        DELIVERY_MAC_B,
        "10.44.0.22",
        &["lab-b"],
        true,
        Some(AGENT_FRESH),
        Some(AGENT_FRESH),
        Some(AGENT_FRESH),
        default_targets("acme-ios", "primary-phone"),
    )
    .await;

    let out_ambig = reconcile_pipelines(
        &app_state,
        Some(AGENT_FRESH),
        &[&pipe_unscoped],
        &insp,
        &IosDeliveryReconcileOptions {
            force: true,
            ..Default::default()
        },
        || async { Ok(true) },
    )
    .await
    .unwrap();
    assert!(out_ambig.started.is_empty());
    let hub = hub_caller(&app_state).await.unwrap();
    assert!(
        idb::find(
            &hub.idempotency_scope,
            action::MACOS_IOS_DELIVERY,
            &idempotency_key("acme-ios", COMMIT_A)
        )
        .await
        .unwrap()
        .is_none(),
        "ambiguous nodes must not admit any operation"
    );
    let ambig_audits = db::activities::list(
        &db::activities::Filter {
            command: Some(AUDIT_COMMAND),
            ..Default::default()
        },
        10,
    )
    .await
    .unwrap();
    assert_eq!(ambig_audits.len(), 1);
    assert_eq!(
        ambig_audits[0].error_code.as_deref(),
        Some(error_code::HOST_REFUSED)
    );

    // 3. Narrowing node_selector.tags to ["lab-b"] resolves uniquely to DELIVERY_MAC_B!
    let pipe_scoped = make_ios_pipeline(
        "acme-ios",
        "acme-ios",
        "primary-phone",
        NodeSelector {
            tags: vec!["lab-b".into()],
            ..Default::default()
        },
        0,
        0,
        0,
    );
    upsert_release_pipeline(&pipe_scoped).await.unwrap();
    let out_narrowed = reconcile_pipelines(
        &app_state,
        Some(AGENT_FRESH),
        &[&pipe_scoped],
        &insp,
        &IosDeliveryReconcileOptions {
            force: true,
            ..Default::default()
        },
        || async { Ok(true) },
    )
    .await
    .unwrap();
    assert_eq!(out_narrowed.started.len(), 1);
    let op = db::get_operation(out_narrowed.started[0])
        .await
        .unwrap()
        .unwrap();
    assert_eq!(op.node, DELIVERY_MAC_B);
    assert!(!automation::is_paused().await.unwrap());
}

#[laravel::test(app = crate::app::testing)]
async fn external_pipeline_failure_isolated_from_other_pipelines_and_orbit_releases(
    app: Application,
) {
    record_serving().await;
    change(Change::Enable).await.unwrap();

    let agent = Agent::new(move |_, _| Ok(json!({})));
    let app_state = with_fake_agent(&app, Arc::clone(&agent)).await;
    let mut targets = BTreeMap::new();
    targets.insert("broken-ios".into(), vec!["primary-phone".into()]);
    targets.insert("healthy-ios".into(), vec!["backup-phone".into()]);
    setup_delivery_mac(
        &app_state,
        &agent,
        DELIVERY_MAC,
        "10.44.0.21",
        &[],
        true,
        Some(AGENT_FRESH),
        Some(AGENT_FRESH),
        Some(AGENT_FRESH),
        targets,
    )
    .await;

    let pipe_broken = make_ios_pipeline(
        "broken-ios",
        "broken-ios",
        "primary-phone",
        NodeSelector::default(),
        0,
        0,
        0,
    );
    let pipe_healthy = make_ios_pipeline(
        "healthy-ios",
        "healthy-ios",
        "backup-phone",
        NodeSelector::default(),
        0,
        0,
        0,
    );
    upsert_release_pipeline(&pipe_broken).await.unwrap();
    upsert_release_pipeline(&pipe_healthy).await.unwrap();

    let healthy_cand = verified_candidate("healthy-ios", COMMIT_A, 1200, 1);
    let insp = inspection_for(
        &[COMMIT_A],
        vec![
            (
                "broken-ios",
                ProductDiscovery::Rejected(SigningVerificationError {
                    code: "macos_signing.ci_provenance_failed",
                    source_commit: Some(COMMIT_A.into()),
                    run_id: Some(1199),
                    run_attempt: Some(1),
                    artifact_id: Some(5001),
                    message: "simulated provenance verification rejection".into(),
                }),
            ),
            (
                "healthy-ios",
                ProductDiscovery::Candidate(healthy_cand.clone()),
            ),
        ],
    );

    let outcome = reconcile_pipelines(
        &app_state,
        Some(AGENT_FRESH),
        &[&pipe_broken, &pipe_healthy],
        &insp,
        &IosDeliveryReconcileOptions {
            force: true,
            ..Default::default()
        },
        || async { Ok(true) },
    )
    .await
    .unwrap();

    assert_eq!(
        outcome.started.len(),
        1,
        "healthy pipeline must admit even when broken pipeline is rejected"
    );
    let op = db::get_operation(outcome.started[0])
        .await
        .unwrap()
        .unwrap();
    let input: IosOperationInput = serde_json::from_value(op.input).unwrap();
    assert_eq!(input.pipeline_id, "healthy-ios");
    assert!(
        !automation::is_paused().await.unwrap(),
        "rejected external iOS pipeline must never pause Orbit releases"
    );
}

#[laravel::test(app = crate::app::testing)]
async fn supersession_between_prepare_and_deliver_settles_without_delivering(app: Application) {
    record_serving().await;
    change(Change::Enable).await.unwrap();

    let deliver_called = Arc::new(AtomicUsize::new(0));
    let deliver_called_agent = Arc::clone(&deliver_called);
    let agent = Agent::new(move |kind, params| {
        assert_eq!(kind, action::MACOS_IOS_DELIVERY);
        let order: IosDeliveryOrder = serde_json::from_value(params.clone()).expect("valid order");
        match &order {
            IosDeliveryOrder::Prepare { .. } => Ok(ok_prepare_receipt(&order, "120")),
            IosDeliveryOrder::Deliver { .. } => {
                deliver_called_agent.fetch_add(1, Ordering::SeqCst);
                Ok(ok_deliver_receipt(
                    &order,
                    "120",
                    IosDeliveryStatus::Installed,
                    false,
                ))
            }
        }
    });
    let app_state = with_fake_agent(&app, Arc::clone(&agent)).await;
    setup_delivery_mac(
        &app_state,
        &agent,
        DELIVERY_MAC,
        "10.44.0.21",
        &[],
        true,
        Some(AGENT_FRESH),
        Some(AGENT_FRESH),
        Some(AGENT_FRESH),
        default_targets("acme-ios", "primary-phone"),
    )
    .await;

    let pipeline = make_ios_pipeline(
        "acme-ios",
        "acme-ios",
        "primary-phone",
        NodeSelector::default(),
        0,
        0,
        0,
    );
    let cand_a = verified_candidate("acme-ios", COMMIT_A, 1300, 1);
    let insp_a = inspection_for(
        &[COMMIT_A],
        vec![("acme-ios", ProductDiscovery::Candidate(cand_a.clone()))],
    );
    let insp_b = inspection_for(&[COMMIT_B, COMMIT_A], vec![]);

    let mut input = IosOperationInput::from_candidate(
        &pipeline,
        pipeline.ios_delivery.as_ref().unwrap(),
        &cand_a,
        Some(AGENT_FRESH.into()),
    )
    .unwrap();
    input.target_node = Some(DELIVERY_MAC.into());
    let op = operations::record(
        DELIVERY_MAC,
        kinds::MACOS_IOS_DELIVERY,
        serde_json::to_value(&input).unwrap(),
    )
    .await
    .unwrap();

    let op_id = op.id;
    let reval_calls = Arc::new(AtomicUsize::new(0));
    let reval_calls_c = Arc::clone(&reval_calls);
    let insp_a_c = (*insp_a).clone();
    let cand_a_c = cand_a.clone();
    let insp_b_c = (*insp_b).clone();

    let settled = operations::run_and_wait(&app_state, op, move |gw| async move {
        run_ios_delivery_operation(
            gw,
            op_id,
            input,
            fast_backoff(),
            || async { Ok(true) },
            move |_, _, _, _| {
                let n = reval_calls_c.fetch_add(1, Ordering::SeqCst);
                let out = if n == 0 {
                    eligible_revalidation(&insp_a_c, &cand_a_c)
                } else {
                    PipelineRevalidation::Superseded {
                        newer_commit: COMMIT_B.into(),
                        inspection: Box::new(insp_b_c.clone()),
                    }
                };
                async move { Ok(out) }
            },
            |_| async { Ok(write_downloaded_outer_zip(&default_outer_ios_zip())) },
        )
        .await
    })
    .await
    .expect("join supersession");

    assert_eq!(settled.status, Status::Failed);
    assert_eq!(settled.error_code.as_deref(), Some(ERROR_SUPERSEDED));
    assert_eq!(
        deliver_called.load(Ordering::SeqCst),
        0,
        "deliver must never be dispatched after supersession"
    );
}

#[laravel::test(app = crate::app::testing)]
async fn uncertain_timeout_replays_exact_same_wire_order_id_without_advancing_step(
    app: Application,
) {
    record_serving().await;
    change(Change::Enable).await.unwrap();

    let agent = Agent::new(move |kind, params| {
        assert_eq!(kind, action::MACOS_IOS_DELIVERY);
        let order: IosDeliveryOrder = serde_json::from_value(params.clone()).expect("valid order");
        match &order {
            IosDeliveryOrder::Prepare { .. } => panic!("prepare already recorded"),
            IosDeliveryOrder::Deliver { .. } => Ok(ok_deliver_receipt(
                &order,
                "150",
                IosDeliveryStatus::Installed,
                false,
            )),
        }
    });
    // Hold the 1st deliver receipt so the Hub observes `operation.timed_out` (uncertain).
    agent.hold_nth_kind(action::MACOS_IOS_DELIVERY, 1);
    let app_state = with_fake_agent(&app, Arc::clone(&agent)).await;
    setup_delivery_mac(
        &app_state,
        &agent,
        DELIVERY_MAC,
        "10.44.0.21",
        &[],
        true,
        Some(AGENT_FRESH),
        Some(AGENT_FRESH),
        Some(AGENT_FRESH),
        default_targets("acme-ios", "primary-phone"),
    )
    .await;

    let pipeline = make_ios_pipeline(
        "acme-ios",
        "acme-ios",
        "primary-phone",
        NodeSelector::default(),
        0,
        0,
        0,
    );
    let cand = verified_candidate("acme-ios", COMMIT_A, 1400, 1);
    let insp = inspection_for(
        &[COMMIT_A],
        vec![("acme-ios", ProductDiscovery::Candidate(cand.clone()))],
    );
    let mut input = IosOperationInput::from_candidate(
        &pipeline,
        pipeline.ios_delivery.as_ref().unwrap(),
        &cand,
        Some(AGENT_FRESH.into()),
    )
    .unwrap();
    input.target_node = Some(DELIVERY_MAC.into());
    let op = operations::record(
        DELIVERY_MAC,
        kinds::MACOS_IOS_DELIVERY,
        serde_json::to_value(&input).unwrap(),
    )
    .await
    .unwrap();

    let prepared = PreparedStepRecord {
        target_id: input.target_id.clone(),
        device_alias: input.device_alias.clone(),
        release_id: input.release_id.clone(),
        source_commit: input.source_commit.clone(),
        marketing_version: "1.0.0".into(),
        build_number: "150".into(),
        unsigned_sha256: sha(UNSIGNED_SHA),
        evidence_sha256: sha(EVIDENCE_SHA),
        unsigned_bytes: 12_345,
        attempt: 0,
    };
    db::put_operation_step(
        op.id,
        STEP_PREPARED,
        &serde_json::to_value(&prepared).expect("json"),
        Utc::now(),
    )
    .await
    .expect("put prepared");

    tokio::time::pause();

    let op_id = op.id;
    let agent_release = Arc::clone(&agent);
    let reval_count = Arc::new(AtomicUsize::new(0));
    let reval_counter = Arc::clone(&reval_count);
    let insp_c = (*insp).clone();
    let cand_c = cand.clone();
    let finished = operations::run_and_wait(&app_state, op, move |gw| {
        run_ios_delivery_operation(
            gw,
            op_id,
            input,
            fast_backoff(),
            || async { Ok(true) },
            move |_, _, _, _| {
                let n = reval_counter.fetch_add(1, Ordering::SeqCst);
                if n >= 1 {
                    agent_release.hold(false);
                }
                let insp = insp_c.clone();
                let cand = cand_c.clone();
                async move { Ok(eligible_revalidation(&insp, &cand)) }
            },
            |_| async { panic!("download must not run when prepared step already exists") },
        )
    })
    .await
    .expect("join uncertain replay");

    assert_eq!(finished.status, Status::Succeeded, "{finished:?}");
    let expected_id = format!("{op_id}.macos.ios-delivery.deliver-0");
    let wire_ids: Vec<String> = agent
        .wire_orders()
        .into_iter()
        .map(|w| w.order.id)
        .collect();
    assert_eq!(wire_ids, vec![expected_id.clone(), expected_id]);
}

fn make_zip_entries(entries: &[(&str, u32, &[u8])]) -> Vec<u8> {
    let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    for (name, mode, data) in entries {
        if (*mode & 0o170_000) == 0o120_000 {
            let target = std::str::from_utf8(data).expect("utf8 symlink target");
            writer
                .add_symlink(*name, target, zip::write::SimpleFileOptions::default())
                .expect("add symlink");
        } else {
            let opts = zip::write::SimpleFileOptions::default().unix_permissions(*mode);
            if name.ends_with('/') {
                writer.add_directory(*name, opts).expect("add dir");
            } else {
                writer.start_file(*name, opts).expect("start file");
                writer.write_all(data).expect("write data");
            }
        }
    }
    writer.finish().expect("finish zip").into_inner()
}

#[test]
fn extract_ios_unsigned_zip_validates_inner_app_bundle_and_refuses_unsafe_archives() {
    let write_outer = |inner_bytes: &[u8]| -> tempfile::NamedTempFile {
        let outer = make_outer_ios_zip("acme-1.0.0-ios-arm64-unsigned.zip", inner_bytes);
        let mut f = tempfile::NamedTempFile::new().expect("temp outer");
        f.write_all(&outer).expect("write outer");
        f.flush().expect("flush outer");
        f
    };

    // 1. Valid iOS .app ZIP with Info.plist, executable, and extension succeeds.
    let valid_inner = make_zip_entries(&[
        ("Acme.app/", 0o040_755, b""),
        ("Acme.app/Info.plist", 0o100_644, b"<plist/>"),
        ("Acme.app/Acme", 0o100_755, b"macho"),
        (
            "Acme.app/PlugIns/Ext.appex/Info.plist",
            0o100_644,
            b"<plist/>",
        ),
        ("Acme.app/PlugIns/Ext.appex/Ext", 0o100_755, b"macho"),
    ]);
    let valid_outer = write_outer(&valid_inner);
    let extracted = extract_ios_unsigned_zip(valid_outer.path(), MAX_UNSIGNED_ARCHIVE_BYTES)
        .expect("valid iOS .app ZIP must pass");
    assert_eq!(extracted.bytes, valid_inner.len() as u64);

    // 2. Rejects symlinks, path traversal / empty segments, _CodeSignature (any case),
    //    .mobileprovision / .provisionprofile, AppleDouble, implicit APFS ancestor case
    //    collisions, multiple roots, and missing Info.plist.
    type ZipEntry<'a> = (&'a str, u32, &'a [u8]);
    let rejected_cases: &[(&str, Vec<ZipEntry<'_>>, &str)] = &[
        (
            "symlink entry",
            vec![
                ("Acme.app/Info.plist", 0o100_644, b"<plist/>"),
                ("Acme.app/link", 0o120_755, b"/etc/passwd"),
            ],
            "symlink",
        ),
        (
            "path traversal",
            vec![
                ("Acme.app/Info.plist", 0o100_644, b"<plist/>"),
                ("Acme.app/../escape.txt", 0o100_644, b"x"),
            ],
            "unsafe path segment",
        ),
        (
            "empty path segment",
            vec![
                ("Acme.app/Info.plist", 0o100_644, b"<plist/>"),
                ("Acme.app//nested", 0o100_644, b"x"),
            ],
            "unsafe path segment",
        ),
        (
            "CodeSignature uppercase",
            vec![
                ("Acme.app/Info.plist", 0o100_644, b"<plist/>"),
                ("Acme.app/_CodeSignature/CodeResources", 0o100_644, b"sig"),
            ],
            "code signature",
        ),
        (
            "CodeSignature lowercase",
            vec![
                ("Acme.app/Info.plist", 0o100_644, b"<plist/>"),
                ("Acme.app/_codesignature/CodeResources", 0o100_644, b"sig"),
            ],
            "code signature",
        ),
        (
            "embedded mobileprovision",
            vec![
                ("Acme.app/Info.plist", 0o100_644, b"<plist/>"),
                ("Acme.app/embedded.mobileprovision", 0o100_644, b"prof"),
            ],
            "provisioning profile",
        ),
        (
            "embedded provisionprofile uppercase",
            vec![
                ("Acme.app/Info.plist", 0o100_644, b"<plist/>"),
                ("Acme.app/Embedded.PROVISIONPROFILE", 0o100_644, b"prof"),
            ],
            "provisioning profile",
        ),
        (
            "AppleDouble metadata",
            vec![
                ("Acme.app/Info.plist", 0o100_644, b"<plist/>"),
                ("Acme.app/._Info.plist", 0o100_644, b"appledouble"),
            ],
            "AppleDouble",
        ),
        (
            "implicit APFS ancestor case collision",
            vec![
                ("Acme.app/Info.plist", 0o100_644, b"<plist/>"),
                (
                    "Acme.app/PlugIns/Ext.appex/Info.plist",
                    0o100_644,
                    b"<plist/>",
                ),
                ("Acme.app/plugins/Ext.appex/Ext", 0o100_755, b"macho"),
            ],
            "APFS case-colliding directory",
        ),
        (
            "missing Info.plist",
            vec![("Acme.app/Acme", 0o100_755, b"macho")],
            "Info.plist",
        ),
        (
            "multiple app roots",
            vec![
                ("Acme.app/Info.plist", 0o100_644, b"<plist/>"),
                ("Other.app/Info.plist", 0o100_644, b"<plist/>"),
            ],
            "single .app root",
        ),
    ];

    for (label, entries, expected_substr) in rejected_cases {
        let inner = make_zip_entries(entries);
        let outer = write_outer(&inner);
        let Err(err) = extract_ios_unsigned_zip(outer.path(), MAX_UNSIGNED_ARCHIVE_BYTES) else {
            panic!("{label} must be rejected");
        };
        assert!(
            err.contains(expected_substr),
            "{label}: expected error containing {expected_substr:?}, got {err:?}"
        );
    }

    // 3. Optional matching `.sha256` sidecar in outer iOS artifact ZIP passes when valid,
    //    and fails closed on mismatched digest, wrong sidecar name, oversized sidecar,
    //    symlink sidecar, or extra unrelated files.
    let inner_sha = HEXLOWER.encode(&Sha256::digest(&valid_inner));
    let write_outer_entries = |entries: &[(&str, u32, &[u8])]| -> tempfile::NamedTempFile {
        let outer = make_zip_entries(entries);
        let mut f = tempfile::NamedTempFile::new().expect("temp outer");
        f.write_all(&outer).expect("write outer");
        f.flush().expect("flush outer");
        f
    };

    let sidecar_std = format!("{inner_sha}  acme-1.0.0-ios-arm64-unsigned.zip\n");
    let outer_with_sidecar = write_outer_entries(&[
        ("acme-1.0.0-ios-arm64-unsigned.zip", 0o100_644, &valid_inner),
        (
            "acme-1.0.0-ios-arm64-unsigned.zip.sha256",
            0o100_644,
            sidecar_std.as_bytes(),
        ),
    ]);
    let extracted_sidecar =
        extract_ios_unsigned_zip(outer_with_sidecar.path(), MAX_UNSIGNED_ARCHIVE_BYTES)
            .expect("2-entry outer iOS ZIP with matching sha256 sidecar must pass");
    assert_eq!(extracted_sidecar.sha256.as_str(), inner_sha);

    let sidecar_binary_upper = format!(
        "{} *acme-1.0.0-ios-arm64-unsigned.zip\r\n",
        inner_sha.to_ascii_uppercase()
    );
    let outer_sidecar_first = write_outer_entries(&[
        (
            "acme-1.0.0-ios-arm64-unsigned.zip.sha256",
            0o100_644,
            sidecar_binary_upper.as_bytes(),
        ),
        ("acme-1.0.0-ios-arm64-unsigned.zip", 0o100_644, &valid_inner),
    ]);
    let extracted_first =
        extract_ios_unsigned_zip(outer_sidecar_first.path(), MAX_UNSIGNED_ARCHIVE_BYTES)
            .expect("sidecar-first 2-entry outer iOS ZIP must pass");
    assert_eq!(extracted_first.sha256.as_str(), inner_sha);

    let bad_digest = format!("{}  acme-1.0.0-ios-arm64-unsigned.zip\n", "0".repeat(64));
    let wrong_declared = format!("{inner_sha}  other-ios.zip\n");
    let oversized = vec![b'a'; 513];
    let outer_fail_cases: &[(&str, Vec<ZipEntry<'_>>)] = &[
        (
            "mismatched sha256 digest",
            vec![
                ("acme-1.0.0-ios-arm64-unsigned.zip", 0o100_644, &valid_inner),
                (
                    "acme-1.0.0-ios-arm64-unsigned.zip.sha256",
                    0o100_644,
                    bad_digest.as_bytes(),
                ),
            ],
        ),
        (
            "wrong sidecar filename",
            vec![
                ("acme-1.0.0-ios-arm64-unsigned.zip", 0o100_644, &valid_inner),
                ("wrong-name.zip.sha256", 0o100_644, sidecar_std.as_bytes()),
            ],
        ),
        (
            "wrong declared filename inside sidecar",
            vec![
                ("acme-1.0.0-ios-arm64-unsigned.zip", 0o100_644, &valid_inner),
                (
                    "acme-1.0.0-ios-arm64-unsigned.zip.sha256",
                    0o100_644,
                    wrong_declared.as_bytes(),
                ),
            ],
        ),
        (
            "oversized sidecar",
            vec![
                ("acme-1.0.0-ios-arm64-unsigned.zip", 0o100_644, &valid_inner),
                (
                    "acme-1.0.0-ios-arm64-unsigned.zip.sha256",
                    0o100_644,
                    oversized.as_slice(),
                ),
            ],
        ),
        (
            "symlink sidecar",
            vec![
                ("acme-1.0.0-ios-arm64-unsigned.zip", 0o100_644, &valid_inner),
                (
                    "acme-1.0.0-ios-arm64-unsigned.zip.sha256",
                    0o120_777,
                    b"../secret.sha256",
                ),
            ],
        ),
        (
            "extra unrelated file",
            vec![
                ("acme-1.0.0-ios-arm64-unsigned.zip", 0o100_644, &valid_inner),
                ("README.txt", 0o100_644, b"extra"),
            ],
        ),
        (
            "three outer entries",
            vec![
                ("acme-1.0.0-ios-arm64-unsigned.zip", 0o100_644, &valid_inner),
                (
                    "acme-1.0.0-ios-arm64-unsigned.zip.sha256",
                    0o100_644,
                    sidecar_std.as_bytes(),
                ),
                ("extra.txt", 0o100_644, b"extra"),
            ],
        ),
    ];
    for (label, entries) in outer_fail_cases {
        let outer = write_outer_entries(entries);
        assert!(
            extract_ios_unsigned_zip(outer.path(), MAX_UNSIGNED_ARCHIVE_BYTES).is_err(),
            "{label} must fail closed"
        );
    }
}

#[tokio::test]
async fn async_entry_point_futures_stay_compact_for_debug_stack_safety() {
    let app_state = AppState::offline().await;
    let pipeline = make_ios_pipeline(
        "acme-ios",
        "acme-ios",
        "primary-phone",
        NodeSelector::default(),
        900,
        120,
        360,
    );
    let cand = verified_candidate("acme-ios", COMMIT_A, 1500, 1);
    let insp = inspection_for(
        &[COMMIT_A],
        vec![("acme-ios", ProductDiscovery::Candidate(cand.clone()))],
    );
    let pipelines = [&pipeline];
    let opts = IosDeliveryReconcileOptions::default();

    let reconcile_fut = reconcile_pipelines(
        &app_state,
        Some(AGENT_FRESH),
        &pipelines,
        &insp,
        &opts,
        || async { Ok(true) },
    );
    let reconcile_size = std::mem::size_of_val(&reconcile_fut);
    assert!(
        reconcile_size < 2048,
        "reconcile_pipelines future grew to {reconcile_size} bytes (must stay < 2048 to avoid debug-mode stack overflow)"
    );

    let input = IosOperationInput::from_candidate(
        &pipeline,
        pipeline.ios_delivery.as_ref().unwrap(),
        &cand,
        Some(AGENT_FRESH.into()),
    )
    .expect("input");
    let insp_c = (*insp).clone();
    let cand_c = cand.clone();
    let run_fut = run_ios_delivery_operation(
        app_state.clone(),
        Uuid::new_v4(),
        input,
        fast_backoff(),
        || async { Ok(true) },
        move |_, _, _, _| {
            let r = eligible_revalidation(&insp_c, &cand_c);
            async move { Ok(r) }
        },
        |_| async { Ok(write_downloaded_outer_zip(&default_outer_ios_zip())) },
    );
    let run_size = std::mem::size_of_val(&run_fut);
    assert!(
        run_size < 2048,
        "run_ios_delivery_operation future grew to {run_size} bytes (must stay < 2048 to avoid debug-mode stack overflow)"
    );
}

#[laravel::test(app = crate::app::testing)]
async fn tools_enrolled_multi_device_reconcile_pin_cooldown_force_and_writeback(app: Application) {
    record_serving().await;
    change(Change::Enable).await.unwrap();

    let agent = Agent::new(move |kind, params| {
        assert_eq!(kind, action::MACOS_IOS_DELIVERY);
        let order: IosDeliveryOrder = serde_json::from_value(params.clone()).expect("valid order");
        match &order {
            IosDeliveryOrder::Prepare { .. } => Ok(ok_prepare_receipt(&order, "201")),
            IosDeliveryOrder::Deliver { .. } => Ok(ok_deliver_receipt(
                &order,
                "201",
                IosDeliveryStatus::Installed,
                false,
            )),
        }
    });
    let app_state = with_fake_agent(&app, Arc::clone(&agent)).await;

    let now = Utc::now();
    // Register two agentless operator devices (`phone-1` on `ios`, `tablet-1` on `ipados`).
    db::access::insert_operator_node("phone-1", "10.44.0.51", "ios", now)
        .await
        .unwrap();
    db::access::insert_operator_node("tablet-1", "10.44.0.52", "ipados", now)
        .await
        .unwrap();

    // Relay Mac initially advertises ONLY `phone-1` (tablet-1 has no relay Mac yet).
    let mut targets = BTreeMap::new();
    targets.insert("acme-ios".into(), vec!["phone-1".into()]);
    setup_delivery_mac(
        &app_state,
        &agent,
        "relay-mac",
        "10.44.0.21",
        &[],
        true,
        Some(AGENT_FRESH),
        Some(AGENT_FRESH),
        Some(AGENT_FRESH),
        targets,
    )
    .await;

    let pipeline = make_ios_pipeline(
        "acme-ios",
        "acme-ios",
        "legacy-phone",
        NodeSelector::default(),
        900,
        120,
        360,
    );
    upsert_release_pipeline(&pipeline).await.unwrap();

    // Enroll both devices declaratively in `tools` (`manager = "orbit"`).
    let phone_tool = tools::ensure_orbit_app_enrolled("phone-1", "acme-ios", Some("Acme iOS"), now)
        .await
        .unwrap();
    let tablet_tool =
        tools::ensure_orbit_app_enrolled("tablet-1", "acme-ios", Some("Acme iOS"), now)
            .await
            .unwrap();

    let cand_a = verified_candidate("acme-ios", COMMIT_A, 2001, 1);
    let insp_a = inspection_for(
        &[COMMIT_A],
        vec![("acme-ios", ProductDiscovery::Candidate(cand_a.clone()))],
    );
    let t0_utc = now;
    let t0 = tokio::time::Instant::now();
    let debounce_states = Mutex::new(BTreeMap::new());

    // 1. First-ever install bypasses cooldown & burst debounce for `phone-1` and skips `tablet-1`
    //    cleanly (no relay Mac advertising `tablet-1` yet) without marking `tablet-1` failed!
    let out1 = reconcile_pipelines(
        &app_state,
        Some(AGENT_FRESH),
        &[&pipeline],
        &insp_a,
        &IosDeliveryReconcileOptions {
            now_utc: Some(t0_utc),
            now_instant: Some(t0),
            debounce_states: Some(&debounce_states),
            ..Default::default()
        },
        || async { Ok(true) },
    )
    .await
    .unwrap();
    assert_eq!(out1.started.len(), 1);
    assert!(out1.retry_after.is_none());

    let phone_op = db::get_operation(out1.started[0]).await.unwrap().unwrap();
    assert_eq!(phone_op.node, "relay-mac");
    let phone_input: IosOperationInput = serde_json::from_value(phone_op.input.clone()).unwrap();
    assert_eq!(phone_input.device_alias, "phone-1");
    assert_eq!(phone_input.device_node.as_deref(), Some("phone-1"));
    assert_eq!(phone_input.package.as_deref(), Some("acme-ios"));
    assert_eq!(phone_input.tool_id, Some(phone_tool.id));
    assert_eq!(
        phone_input.idempotency_key,
        device_idempotency_key("acme-ios", "phone-1", COMMIT_A)
    );

    // `phone-1` tool row was claimed (`installing`), while `tablet-1` stays `pending` (not failed!).
    let phone_after_claim = tools::get(phone_tool.id).await.unwrap().unwrap();
    assert_eq!(phone_after_claim.status, "installing");
    assert_eq!(phone_after_claim.desired_version.as_deref(), Some(COMMIT_A));
    let tablet_still_pending = tools::get(tablet_tool.id).await.unwrap().unwrap();
    assert_eq!(tablet_still_pending.status, "pending");
    assert!(tablet_still_pending.error_code.is_none());

    // Settle `phone-1`'s op at COMMIT_A and verify `settled_watermarks_for_pipelines` still omits
    // the watermark because `tablet-1` has NOT received COMMIT_A yet!
    mark_operation_succeeded(phone_op.id, t0_utc).await;
    tools::mark_orbit_app_installed(phone_tool.id, COMMIT_A, None, false, t0_utc)
        .await
        .unwrap();
    let wms_while_tablet_pending =
        settled_watermarks_for_pipelines(std::slice::from_ref(&pipeline), &BTreeSet::new(), false)
            .await
            .unwrap();
    assert!(
        !wms_while_tablet_pending.watermarks.contains_key("acme-ios"),
        "watermark must not short-circuit discovery while another enrolled device still needs COMMIT_A"
    );

    // 2. Now advertise `tablet-1` on `relay-mac` -> `tablet-1` immediately admits COMMIT_A while
    //    `phone-1` skips cleanly as up-to-date!
    let mut both_targets = BTreeMap::new();
    both_targets.insert("acme-ios".into(), vec!["phone-1".into(), "tablet-1".into()]);
    set_delivery_capabilities(&app_state, "relay-mac", both_targets);

    let out2 = reconcile_pipelines(
        &app_state,
        Some(AGENT_FRESH),
        &[&pipeline],
        &insp_a,
        &IosDeliveryReconcileOptions {
            now_utc: Some(t0_utc + TimeDelta::seconds(10)),
            now_instant: Some(t0 + Duration::from_secs(10)),
            debounce_states: Some(&debounce_states),
            ..Default::default()
        },
        || async { Ok(true) },
    )
    .await
    .unwrap();
    assert_eq!(out2.started.len(), 1);
    let tablet_op = db::get_operation(out2.started[0]).await.unwrap().unwrap();
    let tablet_input: IosOperationInput = serde_json::from_value(tablet_op.input.clone()).unwrap();
    assert_eq!(tablet_input.device_alias, "tablet-1");
    assert_eq!(
        tablet_input.idempotency_key,
        device_idempotency_key("acme-ios", "tablet-1", COMMIT_A)
    );
    mark_operation_succeeded(tablet_op.id, t0_utc + TimeDelta::seconds(20)).await;
    tools::mark_orbit_app_installed(
        tablet_tool.id,
        COMMIT_A,
        None,
        false,
        t0_utc + TimeDelta::seconds(20),
    )
    .await
    .unwrap();

    // Once BOTH enrolled devices converged onto COMMIT_A, watermark is populated (unless forced).
    let wms_converged =
        settled_watermarks_for_pipelines(std::slice::from_ref(&pipeline), &BTreeSet::new(), false)
            .await
            .unwrap();
    assert_eq!(
        wms_converged
            .get("acme-ios")
            .map(|w| w.source_commit.as_str()),
        Some(COMMIT_A)
    );
    assert!(
        settled_watermarks_for_pipelines(
            std::slice::from_ref(&pipeline),
            &BTreeSet::from([tablet_tool.id]),
            false
        )
        .await
        .unwrap()
        .watermarks
        .is_empty(),
        "scoped force_tool_ids must omit watermarks for pipelines owning that tool"
    );
    assert!(
        settled_watermarks_for_pipelines(std::slice::from_ref(&pipeline), &BTreeSet::new(), true)
            .await
            .unwrap()
            .watermarks
            .is_empty(),
        "force=true must omit watermarks so GitHub inspection always returns the latest commit"
    );

    // 3. Pin `phone-1` and publish COMMIT_B -> `phone-1` holds at COMMIT_A while surfacing
    //    `available_version = COMMIT_B`, and `tablet-1` defers inside its per-device cooldown
    //    while also surfacing `available_version = COMMIT_B`!
    tools::set_pinned(phone_tool.id, true).await.unwrap();
    let cand_b = verified_candidate("acme-ios", COMMIT_B, 2002, 1);
    let insp_b = inspection_for(
        &[COMMIT_B, COMMIT_A],
        vec![("acme-ios", ProductDiscovery::Candidate(cand_b.clone()))],
    );
    let out_pin_cool = reconcile_pipelines(
        &app_state,
        Some(AGENT_FRESH),
        &[&pipeline],
        &insp_b,
        &IosDeliveryReconcileOptions {
            now_utc: Some(t0_utc + TimeDelta::seconds(60)),
            now_instant: Some(t0 + Duration::from_secs(60)),
            debounce_states: Some(&debounce_states),
            ..Default::default()
        },
        || async { Ok(true) },
    )
    .await
    .unwrap();
    assert!(out_pin_cool.started.is_empty());
    assert_eq!(
        out_pin_cool.retry_after,
        Some(t0 + Duration::from_secs(20 + 900)),
        "tablet-1 cooldown deadline should reflect tablet-1's installed_at + 900s"
    );
    assert_eq!(
        tools::get(phone_tool.id)
            .await
            .unwrap()
            .unwrap()
            .available_version
            .as_deref(),
        Some(COMMIT_B)
    );
    assert_eq!(
        tools::get(tablet_tool.id)
            .await
            .unwrap()
            .unwrap()
            .available_version
            .as_deref(),
        Some(COMMIT_B)
    );

    // 4. Explicit `force = true` bypasses BOTH `pinned` on `phone-1` AND cooldown/debounce on
    //    `tablet-1`, admitting operations for BOTH devices simultaneously!
    let out_force = reconcile_pipelines(
        &app_state,
        Some(AGENT_FRESH),
        &[&pipeline],
        &insp_b,
        &IosDeliveryReconcileOptions {
            force: true,
            now_utc: Some(t0_utc + TimeDelta::seconds(65)),
            now_instant: Some(t0 + Duration::from_secs(65)),
            debounce_states: Some(&debounce_states),
            ..Default::default()
        },
        || async { Ok(true) },
    )
    .await
    .unwrap();
    assert_eq!(out_force.started.len(), 2);
    let mut aliases: Vec<String> = Vec::new();
    for op_id in out_force.started {
        let op = db::get_operation(op_id).await.unwrap().unwrap();
        let inp: IosOperationInput = serde_json::from_value(op.input).unwrap();
        assert!(inp.force);
        aliases.push(inp.device_alias);
    }
    assert_eq!(aliases, vec!["phone-1".to_owned(), "tablet-1".to_owned()]);
    assert_eq!(
        tools::get(phone_tool.id).await.unwrap().unwrap().status,
        "updating"
    );
    assert_eq!(
        tools::get(tablet_tool.id).await.unwrap().unwrap().status,
        "updating"
    );
}

#[laravel::test(app = crate::app::testing)]
async fn enrolled_tool_writeback_on_transient_recovery_upgrade_and_permanent_failure(
    app: Application,
) {
    record_serving().await;
    change(Change::Enable).await.unwrap();

    // Attempt 0 of deliver returns transient `ios_delivery.unavailable` (phone temporarily off
    // LAN); attempt 1 succeeds -> tool must stay retryable and settle `installed` with `attempts=0`.
    let deliver_calls = Arc::new(AtomicUsize::new(0));
    let deliver_calls_agent = Arc::clone(&deliver_calls);
    let agent = Agent::new(move |kind, params| {
        assert_eq!(kind, action::MACOS_IOS_DELIVERY);
        let order: IosDeliveryOrder = serde_json::from_value(params.clone()).expect("valid order");
        match &order {
            IosDeliveryOrder::Prepare { source_commit, .. } => {
                let build = match source_commit.as_str() {
                    COMMIT_A => "301",
                    COMMIT_B => "302",
                    _ => "303",
                };
                Ok(ok_prepare_receipt(&order, build))
            }
            IosDeliveryOrder::Deliver { source_commit, .. } => {
                if source_commit == COMMIT_A {
                    let n = deliver_calls_agent.fetch_add(1, Ordering::SeqCst);
                    if n == 0 {
                        return Err(orbit_proto::ActionError::coded(
                            error_code::UNAVAILABLE,
                            "device temporarily off LAN",
                        ));
                    }
                    Ok(ok_deliver_receipt(
                        &order,
                        "301",
                        IosDeliveryStatus::Installed,
                        false,
                    ))
                } else if source_commit == COMMIT_B {
                    Ok(ok_deliver_receipt(
                        &order,
                        "302",
                        IosDeliveryStatus::Installed,
                        false,
                    ))
                } else {
                    Err(orbit_proto::ActionError::coded(
                        error_code::DELIVER_FAILED,
                        "provisioning profile expired",
                    ))
                }
            }
        }
    });
    let app_state = with_fake_agent(&app, Arc::clone(&agent)).await;
    let now = Utc::now();
    db::access::insert_operator_node("phone-1", "10.44.0.51", "ios", now)
        .await
        .unwrap();
    setup_delivery_mac(
        &app_state,
        &agent,
        "relay-mac",
        "10.44.0.21",
        &[],
        true,
        Some(AGENT_FRESH),
        Some(AGENT_FRESH),
        Some(AGENT_FRESH),
        default_targets("acme-ios", "phone-1"),
    )
    .await;

    let pipeline = make_ios_pipeline(
        "acme-ios",
        "acme-ios",
        "legacy-phone",
        NodeSelector::default(),
        0,
        0,
        0,
    );
    upsert_release_pipeline(&pipeline).await.unwrap();
    let tool = tools::ensure_orbit_app_enrolled("phone-1", "acme-ios", Some("Acme iOS"), now)
        .await
        .unwrap();

    // 1. First install of COMMIT_A with one transient `unavailable` retry -> settles `installed`.
    let cand_a = verified_candidate("acme-ios", COMMIT_A, 3001, 1);
    let insp_a = inspection_for(
        &[COMMIT_A],
        vec![("acme-ios", ProductDiscovery::Candidate(cand_a.clone()))],
    );
    assert!(
        tools::claim_orbit_app_delivery(tool.id, COMMIT_A, false, now)
            .await
            .unwrap()
    );
    let mut input_a = IosOperationInput::from_enrolled_tool(
        &pipeline,
        pipeline.ios_delivery.as_ref().unwrap(),
        &cand_a,
        &tool,
        Some(AGENT_FRESH.into()),
        false,
    )
    .unwrap();
    input_a.target_node = Some("relay-mac".into());
    let op_a = operations::record(
        "relay-mac",
        kinds::MACOS_IOS_DELIVERY,
        serde_json::to_value(&input_a).unwrap(),
    )
    .await
    .unwrap();
    let op_a_id = op_a.id;
    let insp_a_c = (*insp_a).clone();
    let cand_a_c = cand_a.clone();
    let settled_a = operations::run_and_wait(&app_state, op_a, move |gw| async move {
        run_ios_delivery_operation(
            gw,
            op_a_id,
            input_a,
            fast_backoff(),
            || async { Ok(true) },
            move |_, _, _, _| {
                let r = eligible_revalidation(&insp_a_c, &cand_a_c);
                async move { Ok(r) }
            },
            |_| async { Ok(write_downloaded_outer_zip(&default_outer_ios_zip())) },
        )
        .await
    })
    .await
    .unwrap();
    assert_eq!(settled_a.status, Status::Succeeded);
    assert_eq!(deliver_calls.load(Ordering::SeqCst), 2);
    let after_a = tools::get(tool.id).await.unwrap().unwrap();
    assert_eq!(after_a.status, "installed");
    assert_eq!(after_a.installed_version.as_deref(), Some(COMMIT_A));
    assert!(after_a.previous_version.is_none());
    assert!(after_a.installed_at.is_some());
    assert_eq!(after_a.delivery_attempts, 0);

    // 2. Upgrade to COMMIT_B -> shifts COMMIT_A into `previous_version`.
    let cand_b = verified_candidate("acme-ios", COMMIT_B, 3002, 1);
    let insp_b = inspection_for(
        &[COMMIT_B, COMMIT_A],
        vec![("acme-ios", ProductDiscovery::Candidate(cand_b.clone()))],
    );
    assert!(
        tools::claim_orbit_app_delivery(tool.id, COMMIT_B, false, now)
            .await
            .unwrap()
    );
    let mut input_b = IosOperationInput::from_enrolled_tool(
        &pipeline,
        pipeline.ios_delivery.as_ref().unwrap(),
        &cand_b,
        &after_a,
        Some(AGENT_FRESH.into()),
        false,
    )
    .unwrap();
    input_b.target_node = Some("relay-mac".into());
    let op_b = operations::record(
        "relay-mac",
        kinds::MACOS_IOS_DELIVERY,
        serde_json::to_value(&input_b).unwrap(),
    )
    .await
    .unwrap();
    let op_b_id = op_b.id;
    let insp_b_c = (*insp_b).clone();
    let cand_b_c = cand_b.clone();
    let settled_b = operations::run_and_wait(&app_state, op_b, move |gw| async move {
        run_ios_delivery_operation(
            gw,
            op_b_id,
            input_b,
            fast_backoff(),
            || async { Ok(true) },
            move |_, _, _, _| {
                let r = eligible_revalidation(&insp_b_c, &cand_b_c);
                async move { Ok(r) }
            },
            |_| async { Ok(write_downloaded_outer_zip(&default_outer_ios_zip())) },
        )
        .await
    })
    .await
    .unwrap();
    assert_eq!(settled_b.status, Status::Succeeded);
    let after_b = tools::get(tool.id).await.unwrap().unwrap();
    assert_eq!(after_b.status, "installed");
    assert_eq!(after_b.installed_version.as_deref(), Some(COMMIT_B));
    assert_eq!(after_b.previous_version.as_deref(), Some(COMMIT_A));

    // 3. Permanent failure on COMMIT_C -> marks `status = "failed"`, `failed_operation = "update"`,
    //    `error_code = "ios_delivery.deliver_failed"`, `delivery_attempts = 1` (preserving COMMIT_B).
    let cand_c = verified_candidate("acme-ios", COMMIT_C, 3003, 1);
    let insp_c = inspection_for(
        &[COMMIT_C, COMMIT_B, COMMIT_A],
        vec![("acme-ios", ProductDiscovery::Candidate(cand_c.clone()))],
    );
    assert!(
        tools::claim_orbit_app_delivery(tool.id, COMMIT_C, false, now)
            .await
            .unwrap()
    );
    let mut input_c = IosOperationInput::from_enrolled_tool(
        &pipeline,
        pipeline.ios_delivery.as_ref().unwrap(),
        &cand_c,
        &after_b,
        Some(AGENT_FRESH.into()),
        false,
    )
    .unwrap();
    input_c.target_node = Some("relay-mac".into());
    let op_c = operations::record(
        "relay-mac",
        kinds::MACOS_IOS_DELIVERY,
        serde_json::to_value(&input_c).unwrap(),
    )
    .await
    .unwrap();
    let op_c_id = op_c.id;
    let insp_c_c = (*insp_c).clone();
    let cand_c_c = cand_c.clone();
    let settled_c = operations::run_and_wait(&app_state, op_c, move |gw| async move {
        run_ios_delivery_operation(
            gw,
            op_c_id,
            input_c,
            fast_backoff(),
            || async { Ok(true) },
            move |_, _, _, _| {
                let r = eligible_revalidation(&insp_c_c, &cand_c_c);
                async move { Ok(r) }
            },
            |_| async { Ok(write_downloaded_outer_zip(&default_outer_ios_zip())) },
        )
        .await
    })
    .await
    .unwrap();
    assert_eq!(settled_c.status, Status::Failed);
    let after_c = tools::get(tool.id).await.unwrap().unwrap();
    assert_eq!(after_c.status, "failed");
    assert_eq!(after_c.failed_operation.as_deref(), Some("update"));
    assert_eq!(
        after_c.error_code.as_deref(),
        Some(error_code::DELIVER_FAILED)
    );
    assert_eq!(after_c.installed_version.as_deref(), Some(COMMIT_B));
    assert_eq!(after_c.desired_version.as_deref(), Some(COMMIT_C));
    assert_eq!(after_c.delivery_attempts, 1);

    // 4. Exhausted `delivery_attempts >= MAX_TOOL_DELIVERY_ATTEMPTS` blocks normal auto-retries
    //    for COMMIT_C until `force = true`!
    for _ in 0..MAX_TOOL_DELIVERY_ATTEMPTS {
        tools::mark_orbit_app_failed(tool.id, COMMIT_C, "update", error_code::DELIVER_FAILED, now)
            .await
            .unwrap();
    }
    let out_capped = reconcile_pipelines(
        &app_state,
        Some(AGENT_FRESH),
        &[&pipeline],
        &insp_c,
        &IosDeliveryReconcileOptions::default(),
        || async { Ok(true) },
    )
    .await
    .unwrap();
    assert!(
        out_capped.started.is_empty(),
        "capped delivery_attempts must skip on normal reconcile"
    );

    let out_forced = reconcile_pipelines(
        &app_state,
        Some(AGENT_FRESH),
        &[&pipeline],
        &insp_c,
        &IosDeliveryReconcileOptions {
            force: true,
            ..Default::default()
        },
        || async { Ok(true) },
    )
    .await
    .unwrap();
    assert_eq!(
        out_forced.started.len(),
        1,
        "force=true must bypass delivery_attempts cap"
    );
}

#[laravel::test(app = crate::app::testing)]
async fn legacy_fallback_used_when_zero_ios_tools_enrolled(app: Application) {
    record_serving().await;
    change(Change::Enable).await.unwrap();

    let agent = Agent::new(move |_, _| Ok(json!({})));
    let app_state = with_fake_agent(&app, Arc::clone(&agent)).await;
    setup_delivery_mac(
        &app_state,
        &agent,
        "relay-mac",
        "10.44.0.21",
        &[],
        true,
        Some(AGENT_FRESH),
        Some(AGENT_FRESH),
        Some(AGENT_FRESH),
        default_targets("acme-ios", "legacy-phone"),
    )
    .await;

    let pipeline = make_ios_pipeline(
        "acme-ios",
        "acme-ios",
        "legacy-phone",
        NodeSelector::default(),
        0,
        0,
        0,
    );
    upsert_release_pipeline(&pipeline).await.unwrap();

    let cand = verified_candidate("acme-ios", COMMIT_A, 4001, 1);
    let insp = inspection_for(
        &[COMMIT_A],
        vec![("acme-ios", ProductDiscovery::Candidate(cand.clone()))],
    );
    let out = reconcile_pipelines(
        &app_state,
        Some(AGENT_FRESH),
        &[&pipeline],
        &insp,
        &IosDeliveryReconcileOptions::default(),
        || async { Ok(true) },
    )
    .await
    .unwrap();
    assert_eq!(out.started.len(), 1);
    let op = db::get_operation(out.started[0]).await.unwrap().unwrap();
    let input: IosOperationInput = serde_json::from_value(op.input).unwrap();
    assert_eq!(input.device_alias, "legacy-phone");
    assert!(input.device_node.is_none());
    assert!(input.package.is_none());
    assert!(input.tool_id.is_none());
    assert_eq!(input.idempotency_key, idempotency_key("acme-ios", COMMIT_A));
}

#[laravel::test(app = crate::app::testing)]
async fn scoped_force_tool_id_never_overwrites_pinned_or_up_to_date_devices(app: Application) {
    record_serving().await;
    change(Change::Enable).await.unwrap();

    let agent = Agent::new(move |_, _| Ok(json!({})));
    let app_state = with_fake_agent(&app, Arc::clone(&agent)).await;
    let now = Utc::now();

    db::access::insert_operator_node("phone-1", "10.44.0.61", "ios", now)
        .await
        .unwrap();
    db::access::insert_operator_node("phone-2", "10.44.0.62", "ios", now)
        .await
        .unwrap();
    db::access::insert_operator_node("tablet-1", "10.44.0.63", "ipados", now)
        .await
        .unwrap();

    let mut targets = BTreeMap::new();
    targets.insert(
        "acme-ios".into(),
        vec!["phone-1".into(), "phone-2".into(), "tablet-1".into()],
    );
    targets.insert("beta-ios".into(), vec!["phone-1".into()]);
    setup_delivery_mac(
        &app_state,
        &agent,
        "relay-mac",
        "10.44.0.21",
        &[],
        true,
        Some(AGENT_FRESH),
        Some(AGENT_FRESH),
        Some(AGENT_FRESH),
        targets,
    )
    .await;

    let pipe_a = make_ios_pipeline(
        "acme-ios",
        "acme-ios",
        "legacy-phone",
        NodeSelector::default(),
        900,
        120,
        360,
    );
    let pipe_b = make_ios_pipeline(
        "beta-ios",
        "beta-ios",
        "legacy-phone",
        NodeSelector::default(),
        900,
        120,
        360,
    );
    upsert_release_pipeline(&pipe_a).await.unwrap();
    upsert_release_pipeline(&pipe_b).await.unwrap();

    // `phone-1`: pinned on `acme-ios` at COMMIT_A (and converged on `beta-ios` at COMMIT_A).
    let phone1_acme =
        tools::ensure_orbit_app_enrolled("phone-1", "acme-ios", Some("Acme iOS"), now)
            .await
            .unwrap();
    tools::mark_orbit_app_installed(phone1_acme.id, COMMIT_A, None, false, now)
        .await
        .unwrap();
    tools::set_pinned(phone1_acme.id, true).await.unwrap();

    let phone1_beta =
        tools::ensure_orbit_app_enrolled("phone-1", "beta-ios", Some("Beta iOS"), now)
            .await
            .unwrap();
    tools::mark_orbit_app_installed(phone1_beta.id, COMMIT_A, None, false, now)
        .await
        .unwrap();
    tools::set_pinned(phone1_beta.id, true).await.unwrap();

    // `phone-2`: already up-to-date on `acme-ios` at COMMIT_B.
    let phone2_acme =
        tools::ensure_orbit_app_enrolled("phone-2", "acme-ios", Some("Acme iOS"), now)
            .await
            .unwrap();
    tools::mark_orbit_app_installed(phone2_acme.id, COMMIT_B, None, false, now)
        .await
        .unwrap();

    // `tablet-1`: installed at COMMIT_A inside cooldown window — the ONLY tool being force-updated!
    let tablet_acme =
        tools::ensure_orbit_app_enrolled("tablet-1", "acme-ios", Some("Acme iOS"), now)
            .await
            .unwrap();
    tools::mark_orbit_app_installed(tablet_acme.id, COMMIT_A, None, false, now)
        .await
        .unwrap();

    // Seed succeeded operations for both pipelines so watermark scoping is verified too.
    let cand_a_beta = verified_candidate("beta-ios", COMMIT_A, 5001, 1);
    let beta_inp = IosOperationInput::from_enrolled_tool(
        &pipe_b,
        pipe_b.ios_delivery.as_ref().unwrap(),
        &cand_a_beta,
        &phone1_beta,
        Some(AGENT_FRESH.into()),
        false,
    )
    .unwrap();
    let beta_op = operations::record(
        "relay-mac",
        kinds::MACOS_IOS_DELIVERY,
        serde_json::to_value(&beta_inp).unwrap(),
    )
    .await
    .unwrap();
    mark_operation_succeeded(beta_op.id, now).await;

    let cand_b_acme = verified_candidate("acme-ios", COMMIT_B, 5002, 1);
    let acme_inp = IosOperationInput::from_enrolled_tool(
        &pipe_a,
        pipe_a.ios_delivery.as_ref().unwrap(),
        &cand_b_acme,
        &phone2_acme,
        Some(AGENT_FRESH.into()),
        false,
    )
    .unwrap();
    let acme_op = operations::record(
        "relay-mac",
        kinds::MACOS_IOS_DELIVERY,
        serde_json::to_value(&acme_inp).unwrap(),
    )
    .await
    .unwrap();
    mark_operation_succeeded(acme_op.id, now).await;

    let force_ids = BTreeSet::from([tablet_acme.id]);
    let wms =
        settled_watermarks_for_pipelines(&[pipe_a.clone(), pipe_b.clone()], &force_ids, false)
            .await
            .unwrap();
    assert!(
        !wms.watermarks.contains_key("acme-ios"),
        "acme-ios watermark omitted because tablet-1 is in force_tool_ids"
    );
    assert_eq!(
        wms.get("beta-ios").map(|w| w.source_commit.as_str()),
        Some(COMMIT_A),
        "unrelated beta-ios watermark must stay intact"
    );

    let cand_b_beta = verified_candidate("beta-ios", COMMIT_B, 5003, 1);
    let insp = inspection_for(
        &[COMMIT_B, COMMIT_A],
        vec![
            ("acme-ios", ProductDiscovery::Candidate(cand_b_acme.clone())),
            ("beta-ios", ProductDiscovery::Candidate(cand_b_beta.clone())),
        ],
    );
    let debounce_states = Mutex::new(BTreeMap::new());
    let out = reconcile_pipelines(
        &app_state,
        Some(AGENT_FRESH),
        &[&pipe_a, &pipe_b],
        &insp,
        &IosDeliveryReconcileOptions {
            force: false,
            force_tool_ids: force_ids,
            now_utc: Some(now + TimeDelta::seconds(30)),
            now_instant: Some(tokio::time::Instant::now()),
            debounce_states: Some(&debounce_states),
            ..Default::default()
        },
        || async { Ok(true) },
    )
    .await
    .unwrap();

    // ONLY `tablet-1` starts a delivery operation!
    assert_eq!(
        out.started.len(),
        1,
        "scoped force must only admit tablet-1, not pinned phone-1 or up-to-date phone-2"
    );
    let op = db::get_operation(out.started[0]).await.unwrap().unwrap();
    let started_inp: IosOperationInput = serde_json::from_value(op.input).unwrap();
    assert_eq!(started_inp.pipeline_id, "acme-ios");
    assert_eq!(started_inp.device_alias, "tablet-1");
    assert!(started_inp.force);

    // Pinned `phone-1` on `acme-ios` & `beta-ios` remained untouched (with available_version surfaced).
    let p1_acme_after = tools::get(phone1_acme.id).await.unwrap().unwrap();
    assert_eq!(p1_acme_after.status, "installed");
    assert_eq!(p1_acme_after.installed_version.as_deref(), Some(COMMIT_A));
    assert_eq!(p1_acme_after.available_version.as_deref(), Some(COMMIT_B));

    let p1_beta_after = tools::get(phone1_beta.id).await.unwrap().unwrap();
    assert_eq!(p1_beta_after.status, "installed");
    assert_eq!(p1_beta_after.installed_version.as_deref(), Some(COMMIT_A));
    assert_eq!(p1_beta_after.available_version.as_deref(), Some(COMMIT_B));

    // Up-to-date `phone-2` was NOT re-flashed.
    let p2_after = tools::get(phone2_acme.id).await.unwrap().unwrap();
    assert_eq!(p2_after.status, "installed");
    assert_eq!(p2_after.installed_version.as_deref(), Some(COMMIT_B));
}

#[laravel::test(app = crate::app::testing)]
async fn non_forced_reconcile_readmits_after_cancelled_interrupted_or_superseded_op(
    app: Application,
) {
    record_serving().await;
    change(Change::Enable).await.unwrap();

    let agent = Agent::new(move |_, _| Ok(json!({})));
    let app_state = with_fake_agent(&app, Arc::clone(&agent)).await;
    let now = Utc::now();

    db::access::insert_operator_node("phone-1", "10.44.0.71", "ios", now)
        .await
        .unwrap();
    setup_delivery_mac(
        &app_state,
        &agent,
        "relay-mac",
        "10.44.0.21",
        &[],
        true,
        Some(AGENT_FRESH),
        Some(AGENT_FRESH),
        Some(AGENT_FRESH),
        default_targets("acme-ios", "phone-1"),
    )
    .await;

    let pipeline = make_ios_pipeline(
        "acme-ios",
        "acme-ios",
        "legacy-phone",
        NodeSelector::default(),
        0,
        0,
        0,
    );
    upsert_release_pipeline(&pipeline).await.unwrap();
    let tool = tools::ensure_orbit_app_enrolled("phone-1", "acme-ios", Some("Acme iOS"), now)
        .await
        .unwrap();

    let cand = verified_candidate("acme-ios", COMMIT_A, 6001, 1);
    let insp = inspection_for(
        &[COMMIT_A],
        vec![("acme-ios", ProductDiscovery::Candidate(cand.clone()))],
    );
    let hub = hub_caller(&app_state).await.unwrap();
    let key = device_idempotency_key("acme-ios", "phone-1", COMMIT_A);

    // Seed each non-terminal ended status on the existing idempotency record (`Cancelled`,
    // `operation.interrupted`, and `ERROR_SUPERSEDED`) and verify non-forced reconcile cleanly
    // re-admits a fresh Operation without wedging the device!
    for (label, sql_status, err_code) in [
        ("cancelled", "cancelled", None),
        (
            "interrupted",
            "failed",
            Some(orbit_hub_core::operations::interrupt::CODE),
        ),
        ("superseded", "failed", Some(ERROR_SUPERSEDED)),
    ] {
        // Ensure tool row is released to `pending` (as interrupt/cancel/superseded handlers leave it).
        let _ = tools::release_interrupted_orbit_app("phone-1", "acme-ios", now)
            .await
            .unwrap();
        let prior_input = IosOperationInput::from_enrolled_tool(
            &pipeline,
            pipeline.ios_delivery.as_ref().unwrap(),
            &cand,
            &tool,
            Some(AGENT_FRESH.into()),
            false,
        )
        .unwrap();
        let prior_op = operations::record(
            "relay-mac",
            kinds::MACOS_IOS_DELIVERY,
            serde_json::to_value(&prior_input).unwrap(),
        )
        .await
        .unwrap();
        db::sql(
            "UPDATE operations SET status = ?2, error_code = ?3, finished_at = ?4 WHERE id = ?1",
        )
        .unwrap()
        .bind(prior_op.id.to_string())
        .bind(sql_status)
        .bind(err_code)
        .bind(db::ts(now))
        .update()
        .await
        .unwrap();
        idb::store(
            &idb::NewRecord {
                caller: &hub.idempotency_scope,
                scope: action::MACOS_IOS_DELIVERY,
                key: &key,
                fingerprint: "prior",
                secret_verifier: None,
                operation_id: prior_op.id,
            },
            now,
        )
        .await
        .unwrap();

        let out = reconcile_pipelines(
            &app_state,
            Some(AGENT_FRESH),
            &[&pipeline],
            &insp,
            &IosDeliveryReconcileOptions::default(),
            || async { Ok(true) },
        )
        .await
        .unwrap();
        assert_eq!(
            out.started.len(),
            1,
            "non-forced reconcile must re-admit after {label} op"
        );
        assert_ne!(
            out.started[0], prior_op.id,
            "re-admitted op after {label} must be a fresh Operation"
        );

        // Terminate the newly spawned op before the next loop iteration.
        db::sql("UPDATE operations SET status = 'cancelled', finished_at = ?2 WHERE id = ?1")
            .unwrap()
            .bind(out.started[0].to_string())
            .bind(db::ts(now))
            .update()
            .await
            .unwrap();
    }

    // Contrast: a genuine permanent failure with `tool.status == "failed"` stays terminal on a
    // non-forced reconcile until a newer commit or scoped `force_tool_ids` arrives!
    let perm_op = operations::record(
        "relay-mac",
        kinds::MACOS_IOS_DELIVERY,
        serde_json::to_value(
            IosOperationInput::from_enrolled_tool(
                &pipeline,
                pipeline.ios_delivery.as_ref().unwrap(),
                &cand,
                &tool,
                Some(AGENT_FRESH.into()),
                false,
            )
            .unwrap(),
        )
        .unwrap(),
    )
    .await
    .unwrap();
    db::sql(
        "UPDATE operations SET status = 'failed', error_code = ?2, finished_at = ?3 WHERE id = ?1",
    )
    .unwrap()
    .bind(perm_op.id.to_string())
    .bind(error_code::DELIVER_FAILED)
    .bind(db::ts(now))
    .update()
    .await
    .unwrap();
    idb::store(
        &idb::NewRecord {
            caller: &hub.idempotency_scope,
            scope: action::MACOS_IOS_DELIVERY,
            key: &key,
            fingerprint: "perm",
            secret_verifier: None,
            operation_id: perm_op.id,
        },
        now,
    )
    .await
    .unwrap();
    tools::mark_orbit_app_failed(
        tool.id,
        COMMIT_A,
        "install",
        error_code::DELIVER_FAILED,
        now,
    )
    .await
    .unwrap();

    let out_blocked = reconcile_pipelines(
        &app_state,
        Some(AGENT_FRESH),
        &[&pipeline],
        &insp,
        &IosDeliveryReconcileOptions::default(),
        || async { Ok(true) },
    )
    .await
    .unwrap();
    assert!(
        out_blocked.started.is_empty(),
        "permanent failure with tool.status == 'failed' must stay blocked on non-forced reconcile"
    );
}

/// An iOS pipeline of Orbit's own repository may have a macOS product's former id. What it delivered before the products
/// were renamed is still delivered.
#[laravel::test(app = crate::app::testing)]
async fn the_signing_upgrade_keeps_an_ios_pipeline_and_what_it_delivered(app: Application) {
    record_serving().await;
    change(Change::Enable).await.unwrap();
    let agent = Agent::new(move |_, _| unreachable!("test only checks admission"));
    let app_state = with_fake_agent(&app, Arc::clone(&agent)).await;
    let id = automation::FORMER_PRODUCT_IDS[2];
    setup_delivery_mac(
        &app_state,
        &agent,
        DELIVERY_MAC,
        "10.44.0.21",
        &[],
        true,
        Some(AGENT_FRESH),
        Some(AGENT_FRESH),
        Some(AGENT_FRESH),
        default_targets(id, "primary-phone"),
    )
    .await;
    let mut pipeline = make_ios_pipeline(id, id, "primary-phone", NodeSelector::default(), 0, 0, 0);
    pipeline.source.repository = "hardimpactdev/orbit".into();
    pipeline.source.workflow_path = ".github/workflows/ci.yml".into();
    upsert_release_pipeline(&pipeline).await.unwrap();

    let reconcile = async |commit: &str, run_id: u64| {
        let candidate = VerifiedCiSigningInput {
            repository: pipeline.source.repository.clone(),
            workflow_path: pipeline.source.workflow_path.clone(),
            ..verified_candidate(id, commit, run_id, 1)
        };
        let inspection = inspection_for(
            &[COMMIT_B, COMMIT_A],
            vec![(id, ProductDiscovery::Candidate(candidate))],
        );
        let stored = get_release_pipeline(id).await.unwrap().expect("pipeline");
        assert_eq!(stored.pipeline, pipeline);
        reconcile_pipelines(
            &app_state,
            Some(AGENT_FRESH),
            &[&stored.pipeline],
            &inspection,
            &IosDeliveryReconcileOptions::default(),
            || async { Ok(true) },
        )
        .await
        .unwrap()
        .started
    };
    let delivered = reconcile(COMMIT_A, 900).await;
    assert_eq!(delivered.len(), 1);
    mark_operation_succeeded(delivered[0], Utc::now()).await;

    crate::app::upgrade_signing_product_names().await;

    let settled = settled_watermark(id).await.unwrap().expect("watermark");
    assert_eq!(
        (settled.source_commit.as_str(), settled.run_id),
        (COMMIT_A, 900)
    );
    // Another run of the commit finds the delivery by its key, and the next commit is delivered as usual.
    assert!(reconcile(COMMIT_A, 901).await.is_empty());
    let next = reconcile(COMMIT_B, 902).await;
    assert_eq!(next.len(), 1);
    let operation = db::get_operation(next[0]).await.unwrap().unwrap();
    assert_eq!(
        operation.input["idempotency_key"],
        json!(idempotency_key(id, COMMIT_B))
    );
}
