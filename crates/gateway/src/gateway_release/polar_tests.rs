use std::io::Write as _;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use std::time::Duration;

use chrono::{TimeDelta, Utc};
use data_encoding::HEXLOWER;
use laravel::Application;
use orbit_gateway_core::db::{self, Status, idempotency as idb, tools};
use orbit_gateway_core::macos_signing::hub_caller;
use orbit_gateway_core::operations;
use orbit_proto::action;
use orbit_proto::macos_signing::Sha256Hex;
use orbit_proto::polar_release::{
    APPROVED_REPOSITORY, ApprovedPolarApp, DeliveryStatus, OPERATOR_REPOSITORY,
    POLAR_CI_ARTIFACT_CAPABILITY, POLAR_HOST, POLAR_MULTI_APP_CAPABILITY, PolarOrder, PolarReceipt,
    VAULT_REPOSITORY, error_code,
};
use orbit_proto::state::KnownRoles;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::*;
use crate::api::tests::{record_serving, state};
use crate::bus::{Bus, fake::Agent};
use crate::gateway_release::automation::{self, Change, change};
use crate::github::release::signing::{
    ArtifactDownloadError, DownloadedArtifactZip, PolarRevalidation, ProductDiscovery,
    SIGNING_WORKFLOW_PATH, SigningInspection, SigningProduct, VerifiedCiSigningInput,
};

const COMMIT_OLD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const COMMIT_NEW: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const AGENT_OLD: &str = "1111111111111111111111111111111111111111";
const AGENT_FRESH: &str = "2222222222222222222222222222222222222222";
const UNSIGNED_SHA: &str = "3333333333333333333333333333333333333333333333333333333333333333";
const EVIDENCE_SHA: &str = "4444444444444444444444444444444444444444444444444444444444444444";
const SIGNED_SHA: &str = "5555555555555555555555555555555555555555555555555555555555555555";

fn sha(hex: &str) -> Sha256Hex {
    Sha256Hex::parse(hex).expect("valid sha256")
}

fn fast_backoff() -> PolarBackoff {
    PolarBackoff {
        initial: Duration::from_millis(10),
        max: Duration::from_millis(40),
        max_transient_attempts: 8,
        max_uncertain_replays: 4,
    }
}

fn sha256_of(bytes: &[u8]) -> Sha256Hex {
    Sha256Hex::parse(&HEXLOWER.encode(&Sha256::digest(bytes))).expect("valid sha256")
}

fn make_inner_ios_zip() -> Vec<u8> {
    let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let opts = zip::write::SimpleFileOptions::default();
    writer
        .start_file("Conn.app/Info.plist", opts)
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
    make_outer_ios_zip("conn-0.1.0-ios-arm64-unsigned.zip", &make_inner_ios_zip())
}

fn verified_candidate(commit: &str, run_id: u64, run_attempt: u32) -> VerifiedCiSigningInput {
    let outer = default_outer_ios_zip();
    let now = Utc::now();
    VerifiedCiSigningInput {
        product: SigningProduct::CommanderIos,
        repository: APPROVED_REPOSITORY.into(),
        repository_id: 42,
        source_commit: commit.into(),
        workflow_path: SIGNING_WORKFLOW_PATH.into(),
        run_id: run_id as i64,
        run_number: (run_id / 10) as i64,
        run_attempt,
        producer_job_id: 1001,
        producer_job_name: "Apple signing inputs / Build iOS unsigned (ios-arm64)".into(),
        attest_job_id: 1002,
        attest_job_name: "Apple signing inputs / Attest iOS unsigned provenance".into(),
        verify_job_id: 1003,
        verify_job_name: "Apple signing inputs / Verify iOS unsigned provenance".into(),
        checks_verdict_job_id: 2001,
        required_checks_job_id: 2002,
        artifact_id: 4000 + run_id as i64,
        artifact_name: format!("apple-signing-verified-commander-ios-arm64-{run_id}-{run_attempt}"),
        artifact_size_bytes: outer.len() as u64,
        artifact_digest_sha256: sha256_of(&outer),
        artifact_created_at: now - TimeDelta::seconds(30),
        artifact_updated_at: now - TimeDelta::seconds(29),
    }
}

// Cooldown tests keep several full product snapshots alive across await points.
fn inspection_for(commits: &[&str], candidate: VerifiedCiSigningInput) -> Box<SigningInspection> {
    Box::new(SigningInspection {
        branch_head: commits[0].into(),
        main_commits: commits.iter().map(|s| (*s).to_owned()).collect(),
        agent_station: ProductDiscovery::None,
        darwin_technician: ProductDiscovery::None,
        commander: ProductDiscovery::None,
        orbit_app: ProductDiscovery::None,
        remote_control: ProductDiscovery::None,
        commander_ios: ProductDiscovery::Candidate(candidate),
        annotator: ProductDiscovery::None,
        operator: ProductDiscovery::None,
        operator_ios: ProductDiscovery::None,
        vault: ProductDiscovery::None,
        vault_ios: ProductDiscovery::None,
    })
}

fn eligible_revalidation(
    inspection: &SigningInspection,
    candidate: &VerifiedCiSigningInput,
) -> PolarRevalidation {
    PolarRevalidation::Eligible {
        inspection: Box::new(inspection.clone()),
        candidate: Box::new(candidate.clone()),
    }
}

fn set_nick_capabilities(gateway: &AppState, capabilities: Vec<String>) {
    gateway.node_states.record_known_roles(
        POLAR_HOST,
        KnownRoles {
            known_roles: None,
            capabilities,
        },
    );
}

async fn setup_nick(
    gateway: &AppState,
    agent: &Arc<Agent>,
    online: bool,
    installed_sha: Option<&str>,
    desired_sha: Option<&str>,
    running_sha: Option<&str>,
) {
    let now = Utc::now();
    let seal_key = agent.seal_key(POLAR_HOST);
    db::insert_node(POLAR_HOST, "10.44.0.12", &[], now)
        .await
        .expect("insert nick");
    db::sql("UPDATE nodes SET platform = 'macos', agent = 1, seal_key = ?1 WHERE name = ?2")
        .expect("sql")
        .bind(&seal_key)
        .bind(POLAR_HOST)
        .update()
        .await
        .expect("update nick");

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
             WHERE node = ?4 AND manager = ?5 AND package = ?6",
        )
        .expect("sql")
        .bind(desired)
        .bind(installed)
        .bind(&release_json)
        .bind(POLAR_HOST)
        .bind(tools::AGENT_MANAGER)
        .bind(tools::AGENT_PACKAGE)
        .update()
        .await
        .expect("update nick agent tool");
    }

    if online {
        let mut hb = orbit_gateway_core::presence::test_beat(POLAR_HOST);
        hb.seal_key = seal_key;
        hb.runtime_version = running_sha.map(str::to_owned);
        gateway.presence.test_put(hb, now);
        set_nick_capabilities(gateway, vec![POLAR_CI_ARTIFACT_CAPABILITY.into()]);
    }
}

fn ok_prepare_receipt(order: &PolarOrder, build: &str) -> Value {
    serde_json::to_value(PolarReceipt::Prepared {
        app: order.app(),
        release_id: order.release_id().into(),
        source_commit: order.source_commit().into(),
        marketing_version: "0.1.0".into(),
        build_number: build.into(),
        unsigned_sha256: sha(UNSIGNED_SHA),
        evidence_sha256: sha(EVIDENCE_SHA),
        unsigned_bytes: 12_345_678,
    })
    .expect("prepared receipt json")
}

fn ok_deliver_receipt(order: &PolarOrder, build: &str, status: DeliveryStatus) -> Value {
    let signed_sha256 = match status {
        DeliveryStatus::Installed | DeliveryStatus::AlreadyInstalled => Some(sha(SIGNED_SHA)),
        DeliveryStatus::SkippedEqual => None,
    };
    serde_json::to_value(PolarReceipt::Delivered {
        app: order.app(),
        release_id: order.release_id().into(),
        source_commit: order.source_commit().into(),
        marketing_version: "0.1.0".into(),
        build_number: build.into(),
        unsigned_sha256: sha(UNSIGNED_SHA),
        status,
        signed_sha256,
        app_launched: false,
    })
    .expect("delivered receipt json")
}

async fn gateway_with_agent(app: &Application, agent: Arc<Agent>) -> AppState {
    let mut gateway = (*state(app).await).clone();
    gateway.bus =
        Arc::new(Bus::new(gateway.nats.clone(), &gateway.subject_prefix).with_agent(agent));
    gateway
}

#[laravel::test(app = crate::app::testing)]
async fn happy_path_prepare_and_deliver_binds_idempotency_and_replays_without_redispatch(
    app: Application,
) {
    record_serving().await;
    change(Change::Enable).await.expect("enable");

    let seen_orders: Arc<Mutex<Vec<PolarOrder>>> = Arc::default();
    let seen_clone = Arc::clone(&seen_orders);
    let agent = Agent::new(move |kind, params| {
        assert_eq!(kind, action::MACOS_POLAR_RELEASE);
        let order: PolarOrder = serde_json::from_value(params.clone()).expect("valid PolarOrder");
        order.validate().expect("order invariants");
        seen_clone.lock().expect("lock").push(order.clone());
        match &order {
            PolarOrder::Prepare { .. } => Ok(ok_prepare_receipt(&order, "145")),
            PolarOrder::Deliver { build_number, .. } => {
                assert_eq!(build_number, "145");
                Ok(ok_deliver_receipt(&order, "145", DeliveryStatus::Installed))
            }
        }
    });
    let gateway = gateway_with_agent(&app, Arc::clone(&agent)).await;
    setup_nick(
        &gateway,
        &agent,
        true,
        Some(AGENT_FRESH),
        Some(AGENT_FRESH),
        Some(AGENT_FRESH),
    )
    .await;

    let candidate = verified_candidate(COMMIT_NEW, 900, 1);
    let inspection = inspection_for(&[COMMIT_NEW, COMMIT_OLD], candidate.clone());
    let input =
        PolarOperationInput::from_candidate(&candidate, Some(AGENT_FRESH.into())).expect("input");
    let op = operations::record(
        POLAR_HOST,
        kinds::MACOS_POLAR_RELEASE,
        serde_json::to_value(&input).expect("json"),
    )
    .await
    .expect("record op");
    let hub = hub_caller(&gateway).await.expect("hub");
    idb::store(
        &NewRecord {
            caller: &hub.idempotency_scope,
            scope: action::MACOS_POLAR_RELEASE,
            key: &idempotency_key(COMMIT_NEW),
            fingerprint: &format!("polar:{COMMIT_NEW}"),
            secret_verifier: None,
            operation_id: op.id,
        },
        Utc::now(),
    )
    .await
    .expect("store key");

    let insp = inspection.clone();
    let cand = candidate.clone();
    let outer = default_outer_ios_zip();
    let finished = operations::run_and_wait(&gateway, op.clone(), move |state| {
        run_polar_operation(
            state,
            op.id,
            input,
            fast_backoff(),
            || async { Ok(true) },
            move |_, _, _, _| {
                let insp = insp.clone();
                let cand = cand.clone();
                async move { Ok(eligible_revalidation(&insp, &cand)) }
            },
            move |_| {
                let outer = outer.clone();
                async move { Ok(write_downloaded_outer_zip(&outer)) }
            },
        )
    })
    .await
    .expect("join");

    assert_eq!(finished.status, Status::Succeeded, "{finished:?}");
    let delivered: DeliveredStepRecord =
        serde_json::from_value(finished.result.expect("result")).expect("delivered record");
    assert_eq!(delivered.build_number, "145");
    assert_eq!(delivered.status, DeliveryStatus::Installed);
    assert!(!delivered.app_launched);
    assert!(!gateway.locks.held(&polar_lock_key()));

    // Verify exact order IDs and wire sealing.
    let wire = agent.wire_orders();
    assert_eq!(wire.len(), 2);
    assert_eq!(
        wire[0].order.id,
        format!("{}.macos.polar-release.prepare-0", op.id)
    );
    assert_eq!(
        wire[1].order.id,
        format!("{}.macos.polar-release.deliver-0", op.id)
    );

    // Reconciling the exact same commit or an older commit does not admit another Operation.
    let again = reconcile(&gateway, Some(AGENT_FRESH), &inspection, false, || async {
        Ok(true)
    })
    .await
    .expect("reconcile same");
    assert_eq!(again, PolarReconcileOutcome::Idle);

    let older_inspection = inspection_for(
        &[COMMIT_NEW, COMMIT_OLD],
        verified_candidate(COMMIT_OLD, 899, 1),
    );
    let older = reconcile(
        &gateway,
        Some(AGENT_FRESH),
        &older_inspection,
        false,
        || async { Ok(true) },
    )
    .await
    .expect("reconcile older");
    assert_eq!(older, PolarReconcileOutcome::Idle);
    assert_eq!(agent.runs().len(), 2, "must never re-dispatch or downgrade");
}

#[laravel::test(app = crate::app::testing)]
async fn controls_block_disabled_automation_and_outdated_nick_agent(app: Application) {
    record_serving().await;
    let agent = Agent::new(|_, _| panic!("must not dispatch when gated or outdated"));
    let gateway = gateway_with_agent(&app, Arc::clone(&agent)).await;
    setup_nick(
        &gateway,
        &agent,
        true,
        Some(AGENT_OLD),
        Some(AGENT_OLD),
        Some(AGENT_OLD),
    )
    .await;

    // 1. Outdated nick agent build is rejected before dispatch.
    let readiness = check_polar_host_ready(&gateway, Some(AGENT_FRESH))
        .await
        .expect("readiness");
    assert!(
        matches!(readiness, PolarHostReadiness::AgentOutdated(_)),
        "got {readiness:?}"
    );

    // 2. Closed automation gate refuses admission in reconcile.
    let inspection = inspection_for(&[COMMIT_NEW], verified_candidate(COMMIT_NEW, 901, 1));
    let out = reconcile(&gateway, Some(AGENT_FRESH), &inspection, false, || async {
        Ok(false)
    })
    .await
    .expect("reconcile");
    assert_eq!(out, PolarReconcileOutcome::Idle);
    assert!(
        open_polar_operation(ApprovedPolarApp::Commander)
            .await
            .expect("open")
            .is_none()
    );
}

#[laravel::test(app = crate::app::testing)]
async fn revalidation_before_deliver_aborts_superseded_commit_without_installing(app: Application) {
    record_serving().await;
    change(Change::Enable).await.expect("enable");

    let deliver_called = Arc::new(AtomicBool::new(false));
    let deliver_flag = Arc::clone(&deliver_called);
    let agent = Agent::new(move |_kind, params| {
        let order: PolarOrder = serde_json::from_value(params.clone()).expect("order");
        match &order {
            PolarOrder::Prepare { .. } => Ok(ok_prepare_receipt(&order, "146")),
            PolarOrder::Deliver { .. } => {
                deliver_flag.store(true, Ordering::SeqCst);
                Ok(ok_deliver_receipt(&order, "146", DeliveryStatus::Installed))
            }
        }
    });
    let gateway = gateway_with_agent(&app, Arc::clone(&agent)).await;
    setup_nick(
        &gateway,
        &agent,
        true,
        Some(AGENT_FRESH),
        Some(AGENT_FRESH),
        Some(AGENT_FRESH),
    )
    .await;

    let candidate_old = verified_candidate(COMMIT_OLD, 900, 1);
    let insp_old = inspection_for(&[COMMIT_OLD], candidate_old.clone());
    let insp_new = inspection_for(
        &[COMMIT_NEW, COMMIT_OLD],
        verified_candidate(COMMIT_NEW, 901, 1),
    );
    let input = PolarOperationInput::from_candidate(&candidate_old, Some(AGENT_FRESH.into()))
        .expect("input");
    let op = operations::record(
        POLAR_HOST,
        kinds::MACOS_POLAR_RELEASE,
        serde_json::to_value(&input).expect("json"),
    )
    .await
    .expect("record");

    let reval_calls = Arc::new(AtomicUsize::new(0));
    let calls = Arc::clone(&reval_calls);
    let cand_old = candidate_old.clone();
    let outer = default_outer_ios_zip();
    let finished = operations::run_and_wait(&gateway, op.clone(), move |state| {
        run_polar_operation(
            state,
            op.id,
            input,
            fast_backoff(),
            || async { Ok(true) },
            move |_, _, _, _| {
                let n = calls.fetch_add(1, Ordering::SeqCst);
                let insp_old = insp_old.clone();
                let cand_old = cand_old.clone();
                let insp_new = insp_new.clone();
                async move {
                    if n == 0 {
                        // Eligible before prepare.
                        Ok(eligible_revalidation(&insp_old, &cand_old))
                    } else {
                        // Newer verified Polar commit landed before deliver!
                        Ok(PolarRevalidation::Superseded {
                            newer_commit: COMMIT_NEW.into(),
                            inspection: insp_new,
                        })
                    }
                }
            },
            move |_| {
                let outer = outer.clone();
                async move { Ok(write_downloaded_outer_zip(&outer)) }
            },
        )
    })
    .await
    .expect("join");

    assert_eq!(finished.status, Status::Failed);
    assert_eq!(finished.error_code.as_deref(), Some(ERROR_SUPERSEDED));
    assert!(
        !deliver_called.load(Ordering::SeqCst),
        "deliver must not run for superseded commit"
    );
    // Automation must NOT be paused.
    let release_service = app.resolve::<crate::gateway_release::Service>().await;
    let status = json!(
        automation::state()
            .await
            .expect("state")
            .status(&release_service)
    );
    assert_eq!(status["enabled"], true);
    assert_eq!(status["paused"], false);
}

#[laravel::test(app = crate::app::testing)]
async fn transient_errors_advance_fresh_steps_release_locks_and_catch_up_when_nick_returns(
    app: Application,
) {
    record_serving().await;
    change(Change::Enable).await.expect("enable");

    let prep_calls = Arc::new(AtomicUsize::new(0));
    let deliv_calls = Arc::new(AtomicUsize::new(0));
    let pc = Arc::clone(&prep_calls);
    let dc = Arc::clone(&deliv_calls);

    let agent = Agent::new(move |_kind, params| {
        let order: PolarOrder = serde_json::from_value(params.clone()).expect("order");
        match &order {
            PolarOrder::Prepare { .. } => {
                let n = pc.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    Err(JobError::coded(error_code::BUSY, "nick-vm busy"))
                } else {
                    Ok(ok_prepare_receipt(&order, "147"))
                }
            }
            PolarOrder::Deliver { .. } => {
                let n = dc.fetch_add(1, Ordering::SeqCst);
                match n {
                    0 => Err(JobError::coded(
                        error_code::UNAVAILABLE,
                        "Polar disconnected",
                    )),
                    1 => Err(JobError::coded(
                        error_code::SESSION_UNAVAILABLE,
                        "Aqua session locked",
                    )),
                    _ => Ok(ok_deliver_receipt(
                        &order,
                        "147",
                        DeliveryStatus::AlreadyInstalled,
                    )),
                }
            }
        }
    });
    let gateway = gateway_with_agent(&app, Arc::clone(&agent)).await;
    // Start nick OFFLINE so the operation waits with locks released and catches up on return.
    setup_nick(
        &gateway,
        &agent,
        false,
        Some(AGENT_FRESH),
        Some(AGENT_FRESH),
        None,
    )
    .await;

    let candidate = verified_candidate(COMMIT_NEW, 902, 1);
    let inspection = inspection_for(&[COMMIT_NEW], candidate.clone());
    let input =
        PolarOperationInput::from_candidate(&candidate, Some(AGENT_FRESH.into())).expect("input");
    let op = operations::record(
        POLAR_HOST,
        kinds::MACOS_POLAR_RELEASE,
        serde_json::to_value(&input).expect("json"),
    )
    .await
    .expect("record");

    let op_id = op.id;
    let gw_wake = gateway.clone();
    let seal_key = agent.seal_key(POLAR_HOST);
    let bring_online = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(25)).await;
        // Lock MUST be released while nick is offline.
        assert!(!gw_wake.locks.held(&polar_lock_key()));
        set_nick_capabilities(&gw_wake, vec![POLAR_CI_ARTIFACT_CAPABILITY.into()]);
        let mut hb = orbit_gateway_core::presence::test_beat(POLAR_HOST);
        hb.seal_key = seal_key;
        hb.runtime_version = Some(AGENT_FRESH.into());
        gw_wake.presence.test_put(hb, Utc::now());
    });

    let saw_transient_steps = Arc::new(AtomicBool::new(false));
    let saw_steps_flag = Arc::clone(&saw_transient_steps);
    let cand = candidate.clone();
    let outer = default_outer_ios_zip();
    let finished = operations::run_and_wait(&gateway, op, move |state| {
        run_polar_operation(
            state,
            op_id,
            input,
            fast_backoff(),
            || async { Ok(true) },
            move |_, _, _, _| {
                let insp = inspection.clone();
                let cand = cand.clone();
                let saw_steps = Arc::clone(&saw_steps_flag);
                async move {
                    if db::operation_step(op_id, "prepare-settled-transient-0")
                        .await
                        .expect("step")
                        .is_some()
                        && db::operation_step(op_id, "deliver-settled-transient-1")
                            .await
                            .expect("step")
                            .is_some()
                    {
                        saw_steps.store(true, Ordering::SeqCst);
                    }
                    Ok(eligible_revalidation(&insp, &cand))
                }
            },
            move |_| {
                let outer = outer.clone();
                async move { Ok(write_downloaded_outer_zip(&outer)) }
            },
        )
    })
    .await
    .expect("join");
    bring_online.await.expect("wake task");

    assert_eq!(finished.status, Status::Succeeded, "{finished:?}");
    let wire_ids: Vec<String> = agent
        .wire_orders()
        .into_iter()
        .map(|w| w.order.id)
        .collect();
    assert_eq!(
        wire_ids,
        vec![
            format!("{op_id}.macos.polar-release.prepare-0"),
            format!("{op_id}.macos.polar-release.prepare-1"),
            format!("{op_id}.macos.polar-release.deliver-0"),
            format!("{op_id}.macos.polar-release.deliver-1"),
            format!("{op_id}.macos.polar-release.deliver-2"),
        ]
    );
    // Settled transient markers were durably recorded in SQLite before finish pruned steps.
    assert!(saw_transient_steps.load(Ordering::SeqCst));
    assert!(!gateway.locks.held(&polar_lock_key()));
}

#[laravel::test(app = crate::app::testing)]
async fn restart_recovery_reuses_prepared_step_and_uncertain_replay_keeps_stable_order_id(
    app: Application,
) {
    record_serving().await;
    change(Change::Enable).await.expect("enable");

    let agent = Agent::new(move |_kind, params| {
        let order: PolarOrder = serde_json::from_value(params.clone()).expect("order");
        match &order {
            PolarOrder::Prepare { .. } => panic!("prepare must be skipped when already recorded"),
            PolarOrder::Deliver { .. } => {
                Ok(ok_deliver_receipt(&order, "148", DeliveryStatus::Installed))
            }
        }
    });
    let gateway = gateway_with_agent(&app, Arc::clone(&agent)).await;
    setup_nick(
        &gateway,
        &agent,
        true,
        Some(AGENT_FRESH),
        Some(AGENT_FRESH),
        Some(AGENT_FRESH),
    )
    .await;

    let candidate = verified_candidate(COMMIT_NEW, 903, 1);
    let inspection = inspection_for(&[COMMIT_NEW], candidate.clone());
    let input =
        PolarOperationInput::from_candidate(&candidate, Some(AGENT_FRESH.into())).expect("input");
    let op = operations::record(
        POLAR_HOST,
        kinds::MACOS_POLAR_RELEASE,
        serde_json::to_value(&input).expect("json"),
    )
    .await
    .expect("record");

    // Pre-seed durable `prepared` step as if Gateway restarted after prepare succeeded.
    let prepared = PreparedStepRecord {
        app: input.app,
        release_id: input.release_id.clone(),
        source_commit: input.source_commit.clone(),
        marketing_version: "0.1.0".into(),
        build_number: "148".into(),
        unsigned_sha256: sha(UNSIGNED_SHA),
        evidence_sha256: sha(EVIDENCE_SHA),
        unsigned_bytes: 12_345_678,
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

    // Pre-seed nick's journal with a completed receipt for `deliver-0`, simulating a Gateway
    // crash/restart after nick finished `deliver-0` before the Gateway persisted its receipt.
    let stable_order_id = format!("{}.macos.polar-release.deliver-0", op.id);
    let dummy_deliver = PolarOrder::Deliver {
        app: input.app,
        release_id: input.release_id.clone(),
        source_commit: input.source_commit.clone(),
        ci_run_id: input.ci_run_id,
        ci_run_attempt: input.ci_run_attempt,
        build_number: "148".into(),
        unsigned_sha256: sha(UNSIGNED_SHA),
        evidence_sha256: sha(EVIDENCE_SHA),
    };
    agent.restore_receipt(
        orbit_proto::Receipt {
            order: stable_order_id.clone(),
            result: orbit_proto::ActionResult::success(
                op.id,
                ok_deliver_receipt(&dummy_deliver, "148", DeliveryStatus::Installed),
            ),
        },
        action::MACOS_POLAR_RELEASE,
    );

    let op_id = op.id;
    let cand = candidate.clone();
    let finished = operations::run_and_wait(&gateway, op, move |state| {
        run_polar_operation(
            state,
            op_id,
            input,
            fast_backoff(),
            || async { Ok(true) },
            move |_, _, _, _| {
                let insp = inspection.clone();
                let cand = cand.clone();
                async move { Ok(eligible_revalidation(&insp, &cand)) }
            },
            |_| async { panic!("download must not run when prepared step already exists") },
        )
    })
    .await
    .expect("join");

    assert_eq!(finished.status, Status::Succeeded, "{finished:?}");
    // Resumed job sent the EXACT same stable order ID and got nick's journaled receipt with
    // zero fresh executions (never re-signed!).
    assert_eq!(agent.resent(), vec![stable_order_id]);
    assert!(
        agent.runs().is_empty(),
        "journaled deliver-0 must replay without re-executing"
    );
}

#[laravel::test(app = crate::app::testing)]
async fn permanent_failure_never_retries_and_never_pauses_automation(app: Application) {
    record_serving().await;
    change(Change::Enable).await.expect("enable");

    let agent = Agent::new(move |_kind, params| {
        let order: PolarOrder = serde_json::from_value(params.clone()).expect("order");
        match &order {
            PolarOrder::Prepare { .. } => Ok(ok_prepare_receipt(&order, "149")),
            PolarOrder::Deliver { .. } => Err(JobError::coded(
                error_code::DELIVER_FAILED,
                "ambiguous prior delivery; refusing re-sign",
            )),
        }
    });
    let gateway = gateway_with_agent(&app, Arc::clone(&agent)).await;
    setup_nick(
        &gateway,
        &agent,
        true,
        Some(AGENT_FRESH),
        Some(AGENT_FRESH),
        Some(AGENT_FRESH),
    )
    .await;

    let candidate = verified_candidate(COMMIT_NEW, 904, 1);
    let inspection = inspection_for(&[COMMIT_NEW], candidate.clone());
    let input =
        PolarOperationInput::from_candidate(&candidate, Some(AGENT_FRESH.into())).expect("input");
    let op = operations::record(
        POLAR_HOST,
        kinds::MACOS_POLAR_RELEASE,
        serde_json::to_value(&input).expect("json"),
    )
    .await
    .expect("record");
    let hub = hub_caller(&gateway).await.expect("hub");
    idb::store(
        &NewRecord {
            caller: &hub.idempotency_scope,
            scope: action::MACOS_POLAR_RELEASE,
            key: &idempotency_key(COMMIT_NEW),
            fingerprint: &format!("polar:{COMMIT_NEW}"),
            secret_verifier: None,
            operation_id: op.id,
        },
        Utc::now(),
    )
    .await
    .expect("store key");

    let op_id = op.id;
    let insp = inspection.clone();
    let cand = candidate.clone();
    let outer = default_outer_ios_zip();
    let finished = operations::run_and_wait(&gateway, op, move |state| {
        run_polar_operation(
            state,
            op_id,
            input,
            fast_backoff(),
            || async { Ok(true) },
            move |_, _, _, _| {
                let insp = insp.clone();
                let cand = cand.clone();
                async move { Ok(eligible_revalidation(&insp, &cand)) }
            },
            move |_| {
                let outer = outer.clone();
                async move { Ok(write_downloaded_outer_zip(&outer)) }
            },
        )
    })
    .await
    .expect("join");

    assert_eq!(finished.status, Status::Failed);
    assert_eq!(
        finished.error_code.as_deref(),
        Some(error_code::DELIVER_FAILED)
    );
    // Exactly 1 prepare + 1 deliver: permanent failure NEVER retries or advances step.
    assert_eq!(agent.wire_orders().len(), 2);
    assert!(
        db::operation_step(op_id, "deliver-settled-transient-0")
            .await
            .expect("step")
            .is_none()
    );
    // Subsequent reconcile never retries a permanently failed commit.
    let retry = reconcile(&gateway, Some(AGENT_FRESH), &inspection, false, || async {
        Ok(true)
    })
    .await
    .expect("reconcile");
    assert_eq!(retry, PolarReconcileOutcome::Idle);
    // Automation stays unpaused.
    assert!(!automation::is_paused().await.expect("is_paused"));
}

#[laravel::test(app = crate::app::testing)]
async fn uncertain_timeout_replays_exact_same_stable_order_id_without_advancing_step(
    app: Application,
) {
    record_serving().await;
    change(Change::Enable).await.expect("enable");

    let agent = Agent::new(move |_kind, params| {
        let order: PolarOrder = serde_json::from_value(params.clone()).expect("order");
        match &order {
            PolarOrder::Prepare { .. } => panic!("prepare already recorded"),
            PolarOrder::Deliver { .. } => {
                Ok(ok_deliver_receipt(&order, "150", DeliveryStatus::Installed))
            }
        }
    });
    // Hold the 1st deliver receipt so the Gateway observes `operation.timed_out` (uncertain).
    agent.hold_nth_kind(action::MACOS_POLAR_RELEASE, 1);
    let gateway = gateway_with_agent(&app, Arc::clone(&agent)).await;
    setup_nick(
        &gateway,
        &agent,
        true,
        Some(AGENT_FRESH),
        Some(AGENT_FRESH),
        Some(AGENT_FRESH),
    )
    .await;

    let candidate = verified_candidate(COMMIT_NEW, 905, 1);
    let inspection = inspection_for(&[COMMIT_NEW], candidate.clone());
    let input =
        PolarOperationInput::from_candidate(&candidate, Some(AGENT_FRESH.into())).expect("input");
    let op = operations::record(
        POLAR_HOST,
        kinds::MACOS_POLAR_RELEASE,
        serde_json::to_value(&input).expect("json"),
    )
    .await
    .expect("record");

    let prepared = PreparedStepRecord {
        app: input.app,
        release_id: input.release_id.clone(),
        source_commit: input.source_commit.clone(),
        marketing_version: "0.1.0".into(),
        build_number: "150".into(),
        unsigned_sha256: sha(UNSIGNED_SHA),
        evidence_sha256: sha(EVIDENCE_SHA),
        unsigned_bytes: 12_345_678,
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
    let cand = candidate.clone();
    let finished = operations::run_and_wait(&gateway, op, move |state| {
        run_polar_operation(
            state,
            op_id,
            input,
            fast_backoff(),
            || async { Ok(true) },
            move |_, _, _, _| {
                let n = reval_counter.fetch_add(1, Ordering::SeqCst);
                if n >= 1 {
                    // After the 1st uncertain timeout, release hold so the replay receives the
                    // journaled receipt from nick without re-executing.
                    agent_release.hold(false);
                }
                let insp = inspection.clone();
                let cand = cand.clone();
                async move { Ok(eligible_revalidation(&insp, &cand)) }
            },
            |_| async { panic!("download must not run when prepared step already exists") },
        )
    })
    .await
    .expect("join");

    assert_eq!(finished.status, Status::Succeeded, "{finished:?}");
    let expected_id = format!("{op_id}.macos.polar-release.deliver-0");
    let wire_ids: Vec<String> = agent
        .wire_orders()
        .into_iter()
        .map(|w| w.order.id)
        .collect();
    assert_eq!(wire_ids, vec![expected_id.clone(), expected_id.clone()]);
    assert_eq!(
        agent.runs().len(),
        1,
        "uncertain replay must execute once and never re-sign"
    );
    assert_eq!(agent.resent(), vec![expected_id]);
    assert!(
        db::operation_step(op_id, "deliver-settled-transient-0")
            .await
            .expect("step")
            .is_none(),
        "uncertain replay must not record a settled-transient marker"
    );
}

#[laravel::test(app = crate::app::testing)]
async fn malformed_receipt_with_app_launched_true_fails_permanently(app: Application) {
    record_serving().await;
    change(Change::Enable).await.expect("enable");

    let agent = Agent::new(move |_kind, params| {
        let order: PolarOrder = serde_json::from_value(params.clone()).expect("order");
        match &order {
            PolarOrder::Prepare { .. } => Ok(ok_prepare_receipt(&order, "151")),
            PolarOrder::Deliver { .. } => Ok(serde_json::to_value(PolarReceipt::Delivered {
                app: order.app(),
                release_id: order.release_id().into(),
                source_commit: order.source_commit().into(),
                marketing_version: "0.1.0".into(),
                build_number: "151".into(),
                unsigned_sha256: sha(UNSIGNED_SHA),
                status: DeliveryStatus::Installed,
                signed_sha256: Some(sha(SIGNED_SHA)),
                app_launched: true,
            })
            .expect("json")),
        }
    });
    let gateway = gateway_with_agent(&app, Arc::clone(&agent)).await;
    setup_nick(
        &gateway,
        &agent,
        true,
        Some(AGENT_FRESH),
        Some(AGENT_FRESH),
        Some(AGENT_FRESH),
    )
    .await;

    let candidate = verified_candidate(COMMIT_NEW, 906, 1);
    let inspection = inspection_for(&[COMMIT_NEW], candidate.clone());
    let input =
        PolarOperationInput::from_candidate(&candidate, Some(AGENT_FRESH.into())).expect("input");
    let op = operations::record(
        POLAR_HOST,
        kinds::MACOS_POLAR_RELEASE,
        serde_json::to_value(&input).expect("json"),
    )
    .await
    .expect("record");

    let op_id = op.id;
    let cand = candidate.clone();
    let outer = default_outer_ios_zip();
    let finished = operations::run_and_wait(&gateway, op, move |state| {
        run_polar_operation(
            state,
            op_id,
            input,
            fast_backoff(),
            || async { Ok(true) },
            move |_, _, _, _| {
                let insp = inspection.clone();
                let cand = cand.clone();
                async move { Ok(eligible_revalidation(&insp, &cand)) }
            },
            move |_| {
                let outer = outer.clone();
                async move { Ok(write_downloaded_outer_zip(&outer)) }
            },
        )
    })
    .await
    .expect("join");

    assert_eq!(finished.status, Status::Failed);
    assert_eq!(finished.error_code.as_deref(), Some(ERROR_BAD_RECEIPT));
    assert_eq!(agent.wire_orders().len(), 2);
}

#[laravel::test(app = crate::app::testing)]
async fn active_phase_blocks_nick_fleet_overlap_allows_unrelated_work_and_releases_between_attempts(
    app: Application,
) {
    use orbit_gateway_core::locks::{Key, ResourceKind};
    use orbit_proto::macos_signing::SIGNING_HOST;

    record_serving().await;
    change(Change::Enable).await.expect("enable");

    let base_gateway = (*state(&app).await).clone();
    let locks_for_agent = base_gateway.locks.clone();
    let prep_calls = Arc::new(AtomicUsize::new(0));
    let pc = Arc::clone(&prep_calls);
    let saw_locks_during_prepare = Arc::new(AtomicBool::new(false));
    let saw_locks_during_deliver = Arc::new(AtomicBool::new(false));
    let saw_prep = Arc::clone(&saw_locks_during_prepare);
    let saw_deliv = Arc::clone(&saw_locks_during_deliver);

    let agent = Agent::new(move |_kind, params| {
        let order: PolarOrder = serde_json::from_value(params.clone()).expect("order");

        // During ANY active phase dispatch, BOTH polar_lock_key and Node:nick must be held,
        // blocking fleet `tool.update` on nick while unrelated nodes and mini signing proceed.
        assert!(locks_for_agent.held(&polar_lock_key()));
        assert!(locks_for_agent.held(&polar_node_lock_key()));
        assert!(
            locks_for_agent
                .try_claim_all(ResourceKind::Node, &[POLAR_HOST.to_owned()])
                .is_err(),
            "fleet update on nick must be refused while Polar phase is active"
        );
        let mini_node = locks_for_agent
            .try_claim_all(ResourceKind::Node, &[SIGNING_HOST.to_owned()])
            .expect("unrelated mini node work must proceed");
        let mini_sign = locks_for_agent
            .try_claim([Key::new(ResourceKind::MacosSigning, SIGNING_HOST)])
            .expect("unrelated mini signing must proceed");
        let linux_node = locks_for_agent
            .try_claim_all(ResourceKind::Node, &["web-1".to_owned()])
            .expect("unrelated Linux fleet rollout must proceed");
        drop((mini_node, mini_sign, linux_node));

        match &order {
            PolarOrder::Prepare { .. } => {
                saw_prep.store(true, Ordering::SeqCst);
                if pc.fetch_add(1, Ordering::SeqCst) == 0 {
                    Err(JobError::coded(error_code::BUSY, "nick-vm busy"))
                } else {
                    Ok(ok_prepare_receipt(&order, "152"))
                }
            }
            PolarOrder::Deliver { .. } => {
                saw_deliv.store(true, Ordering::SeqCst);
                Ok(ok_deliver_receipt(&order, "152", DeliveryStatus::Installed))
            }
        }
    });

    let mut gateway = base_gateway;
    gateway.bus = Arc::new(
        Bus::new(gateway.nats.clone(), &gateway.subject_prefix).with_agent(Arc::clone(&agent)),
    );
    setup_nick(
        &gateway,
        &agent,
        true,
        Some(AGENT_FRESH),
        Some(AGENT_FRESH),
        Some(AGENT_FRESH),
    )
    .await;

    let candidate = verified_candidate(COMMIT_NEW, 907, 1);
    let inspection = inspection_for(&[COMMIT_NEW], candidate.clone());
    let input =
        PolarOperationInput::from_candidate(&candidate, Some(AGENT_FRESH.into())).expect("input");
    let op = operations::record(
        POLAR_HOST,
        kinds::MACOS_POLAR_RELEASE,
        serde_json::to_value(&input).expect("json"),
    )
    .await
    .expect("record");

    let op_id = op.id;
    let locks_between = gateway.locks.clone();
    let reval_calls = Arc::new(AtomicUsize::new(0));
    let rc = Arc::clone(&reval_calls);
    let saw_released_between_attempts = Arc::new(AtomicBool::new(false));
    let saw_released = Arc::clone(&saw_released_between_attempts);

    let cand = candidate.clone();
    let outer = default_outer_ios_zip();
    let finished = operations::run_and_wait(&gateway, op, move |state| {
        run_polar_operation(
            state,
            op_id,
            input,
            fast_backoff(),
            || async { Ok(true) },
            move |_, _, _, _| {
                let n = rc.fetch_add(1, Ordering::SeqCst);
                if n >= 1 {
                    // Between retry attempts and between prepare -> deliver, BOTH locks must be
                    // released so fleet updates on nick can run and readiness never self-deadlocks.
                    let claim = locks_between
                        .try_claim([polar_lock_key(), polar_node_lock_key()])
                        .expect("locks must be released between attempts and phases");
                    drop(claim);
                    saw_released.store(true, Ordering::SeqCst);
                }
                let insp = inspection.clone();
                let cand = cand.clone();
                async move { Ok(eligible_revalidation(&insp, &cand)) }
            },
            move |_| {
                let outer = outer.clone();
                async move { Ok(write_downloaded_outer_zip(&outer)) }
            },
        )
    })
    .await
    .expect("join");

    assert_eq!(finished.status, Status::Succeeded, "{finished:?}");
    assert!(saw_locks_during_prepare.load(Ordering::SeqCst));
    assert!(saw_locks_during_deliver.load(Ordering::SeqCst));
    assert!(saw_released_between_attempts.load(Ordering::SeqCst));
    assert!(!gateway.locks.held(&polar_lock_key()));
    assert!(!gateway.locks.held(&polar_node_lock_key()));
}

#[laravel::test(app = crate::app::testing)]
async fn agent_interrupted_prepare_advances_to_next_settled_step_and_succeeds(app: Application) {
    record_serving().await;
    change(Change::Enable).await.expect("enable");

    let prep_calls = Arc::new(AtomicUsize::new(0));
    let pc = Arc::clone(&prep_calls);
    let agent = Agent::new(move |_kind, params| {
        let order: PolarOrder = serde_json::from_value(params.clone()).expect("order");
        match &order {
            PolarOrder::Prepare { .. } => {
                if pc.fetch_add(1, Ordering::SeqCst) == 0 {
                    Err(JobError::coded(
                        AGENT_INTERRUPTED_CODE,
                        "macos.polar_release was interrupted before completion; inspect state or send a fresh order with a new id",
                    ))
                } else {
                    Ok(ok_prepare_receipt(&order, "153"))
                }
            }
            PolarOrder::Deliver { .. } => {
                Ok(ok_deliver_receipt(&order, "153", DeliveryStatus::Installed))
            }
        }
    });
    let gateway = gateway_with_agent(&app, Arc::clone(&agent)).await;
    setup_nick(
        &gateway,
        &agent,
        true,
        Some(AGENT_FRESH),
        Some(AGENT_FRESH),
        Some(AGENT_FRESH),
    )
    .await;

    let candidate = verified_candidate(COMMIT_NEW, 908, 1);
    let inspection = inspection_for(&[COMMIT_NEW], candidate.clone());
    let input =
        PolarOperationInput::from_candidate(&candidate, Some(AGENT_FRESH.into())).expect("input");
    let op = operations::record(
        POLAR_HOST,
        kinds::MACOS_POLAR_RELEASE,
        serde_json::to_value(&input).expect("json"),
    )
    .await
    .expect("record");

    let op_id = op.id;
    let cand = candidate.clone();
    let outer = default_outer_ios_zip();
    let finished = operations::run_and_wait(&gateway, op, move |state| {
        run_polar_operation(
            state,
            op_id,
            input,
            fast_backoff(),
            || async { Ok(true) },
            move |_, _, _, _| {
                let insp = inspection.clone();
                let cand = cand.clone();
                async move { Ok(eligible_revalidation(&insp, &cand)) }
            },
            move |_| {
                let outer = outer.clone();
                async move { Ok(write_downloaded_outer_zip(&outer)) }
            },
        )
    })
    .await
    .expect("join");

    assert_eq!(finished.status, Status::Succeeded, "{finished:?}");
    let wire_ids: Vec<String> = agent
        .wire_orders()
        .into_iter()
        .map(|w| w.order.id)
        .collect();
    assert_eq!(
        wire_ids,
        vec![
            format!("{op_id}.macos.polar-release.prepare-0"),
            format!("{op_id}.macos.polar-release.prepare-1"),
            format!("{op_id}.macos.polar-release.deliver-0"),
        ]
    );
    assert!(!gateway.locks.held(&polar_lock_key()));
    assert!(!gateway.locks.held(&polar_node_lock_key()));
}

#[laravel::test(app = crate::app::testing)]
async fn agent_interrupted_deliver_recovers_via_worker_ledger_and_refuses_ambiguous_or_repeated_interrupt(
    app: Application,
) {
    record_serving().await;
    change(Change::Enable).await.expect("enable");

    #[derive(Clone, Copy)]
    enum SecondDeliverBehavior {
        LedgerAlreadyInstalled,
        LedgerAmbiguousRefusal,
        InterruptedAgain,
    }

    for (idx, (commit, behavior)) in [
        (
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            SecondDeliverBehavior::LedgerAlreadyInstalled,
        ),
        (
            "cccccccccccccccccccccccccccccccccccccccc",
            SecondDeliverBehavior::LedgerAmbiguousRefusal,
        ),
        (
            "dddddddddddddddddddddddddddddddddddddddd",
            SecondDeliverBehavior::InterruptedAgain,
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let deliv_calls = Arc::new(AtomicUsize::new(0));
        let dc = Arc::clone(&deliv_calls);
        let build = format!("{}", 154 + idx);
        let build_clone = build.clone();
        let agent = Agent::new(move |_kind, params| {
            let order: PolarOrder = serde_json::from_value(params.clone()).expect("order");
            match &order {
                PolarOrder::Prepare { .. } => panic!("prepare already recorded"),
                PolarOrder::Deliver { .. } => {
                    let n = dc.fetch_add(1, Ordering::SeqCst);
                    if n == 0 {
                        Err(JobError::coded(
                            AGENT_INTERRUPTED_CODE,
                            "macos.polar_release was interrupted before completion; inspect state or send a fresh order with a new id",
                        ))
                    } else {
                        match behavior {
                            SecondDeliverBehavior::LedgerAlreadyInstalled => {
                                Ok(ok_deliver_receipt(
                                    &order,
                                    &build_clone,
                                    DeliveryStatus::AlreadyInstalled,
                                ))
                            }
                            SecondDeliverBehavior::LedgerAmbiguousRefusal => Err(JobError::coded(
                                error_code::DELIVER_FAILED,
                                "prior Polar delivery ended ambiguously without confirmed install; refusing fresh signing",
                            )),
                            SecondDeliverBehavior::InterruptedAgain => Err(JobError::coded(
                                AGENT_INTERRUPTED_CODE,
                                "macos.polar_release was interrupted before completion; inspect state or send a fresh order with a new id",
                            )),
                        }
                    }
                }
            }
        });

        let gateway = gateway_with_agent(&app, Arc::clone(&agent)).await;
        // Re-setup nick seal key & presence for this subcase's fresh fake agent.
        let now = Utc::now();
        let seal_key = agent.seal_key(POLAR_HOST);
        if db::get_node(POLAR_HOST).await.expect("get").is_none() {
            setup_nick(
                &gateway,
                &agent,
                true,
                Some(AGENT_FRESH),
                Some(AGENT_FRESH),
                Some(AGENT_FRESH),
            )
            .await;
        } else {
            db::sql("UPDATE nodes SET seal_key = ?1 WHERE name = ?2")
                .expect("sql")
                .bind(&seal_key)
                .bind(POLAR_HOST)
                .update()
                .await
                .expect("update seal key");
            let mut hb = orbit_gateway_core::presence::test_beat(POLAR_HOST);
            hb.seal_key = seal_key;
            hb.runtime_version = Some(AGENT_FRESH.into());
            gateway.presence.test_put(hb, now);
        }

        let candidate = verified_candidate(commit, 910 + idx as u64, 1);
        let inspection = inspection_for(&[commit], candidate.clone());
        let input = PolarOperationInput::from_candidate(&candidate, Some(AGENT_FRESH.into()))
            .expect("input");
        let op = operations::record(
            POLAR_HOST,
            kinds::MACOS_POLAR_RELEASE,
            serde_json::to_value(&input).expect("json"),
        )
        .await
        .expect("record");
        let prepared = PreparedStepRecord {
            app: input.app,
            release_id: input.release_id.clone(),
            source_commit: input.source_commit.clone(),
            marketing_version: "0.1.0".into(),
            build_number: build,
            unsigned_sha256: sha(UNSIGNED_SHA),
            evidence_sha256: sha(EVIDENCE_SHA),
            unsigned_bytes: 12_345_678,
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

        let op_id = op.id;
        let cand = candidate.clone();
        let finished = operations::run_and_wait(&gateway, op, move |state| {
            run_polar_operation(
                state,
                op_id,
                input,
                fast_backoff(),
                || async { Ok(true) },
                move |_, _, _, _| {
                    let insp = inspection.clone();
                    let cand = cand.clone();
                    async move { Ok(eligible_revalidation(&insp, &cand)) }
                },
                |_| async { panic!("download must not run when prepared step already exists") },
            )
        })
        .await
        .expect("join");

        // All three cases send at most deliver-0 and ONE worker-ledger recovery step deliver-1.
        let wire_ids: Vec<String> = agent
            .wire_orders()
            .into_iter()
            .map(|w| w.order.id)
            .collect();
        assert_eq!(
            wire_ids,
            vec![
                format!("{op_id}.macos.polar-release.deliver-0"),
                format!("{op_id}.macos.polar-release.deliver-1"),
            ]
        );
        assert!(!gateway.locks.held(&polar_lock_key()));
        assert!(!gateway.locks.held(&polar_node_lock_key()));
        assert!(!automation::is_paused().await.expect("is_paused"));

        match behavior {
            SecondDeliverBehavior::LedgerAlreadyInstalled => {
                assert_eq!(finished.status, Status::Succeeded, "{finished:?}");
                let rec: DeliveredStepRecord =
                    serde_json::from_value(finished.result.expect("result")).expect("rec");
                assert_eq!(rec.status, DeliveryStatus::AlreadyInstalled);
            }
            SecondDeliverBehavior::LedgerAmbiguousRefusal
            | SecondDeliverBehavior::InterruptedAgain => {
                assert_eq!(finished.status, Status::Failed, "{finished:?}");
                assert_eq!(
                    finished.error_code.as_deref(),
                    Some(error_code::DELIVER_FAILED)
                );
            }
        }
    }
}

#[test]
fn backoff_doubles_and_caps_at_max() {
    let b = PolarBackoff::default();
    assert_eq!(b.delay_for(0), Duration::from_secs(30));
    assert_eq!(b.delay_for(1), Duration::from_secs(60));
    assert_eq!(b.delay_for(2), Duration::from_secs(120));
    assert_eq!(b.delay_for(3), Duration::from_secs(240));
    assert_eq!(b.delay_for(4), Duration::from_secs(480));
    assert_eq!(b.delay_for(5), Duration::from_secs(900));
    assert_eq!(b.delay_for(20), Duration::from_secs(900));
}

async fn seed_succeeded_polar_delivery(
    gateway: &AppState,
    commit: &str,
    run_id: u64,
    delivered_at: chrono::DateTime<Utc>,
) {
    let candidate = verified_candidate(commit, run_id, 1);
    let input =
        PolarOperationInput::from_candidate(&candidate, Some(AGENT_FRESH.into())).expect("input");
    let op = operations::record(
        POLAR_HOST,
        kinds::MACOS_POLAR_RELEASE,
        serde_json::to_value(&input).expect("json"),
    )
    .await
    .expect("record op");
    let hub = hub_caller(gateway).await.expect("hub");
    idb::store(
        &NewRecord {
            caller: &hub.idempotency_scope,
            scope: action::MACOS_POLAR_RELEASE,
            key: &idempotency_key(commit),
            fingerprint: &format!("polar:{commit}"),
            secret_verifier: None,
            operation_id: op.id,
        },
        delivered_at,
    )
    .await
    .expect("store key");
    let mut finished = op;
    finished.status = Status::Succeeded;
    finished.finished_at = Some(delivered_at);
    db::finish_operation(&finished)
        .await
        .expect("finish succeeded polar op");
}

#[laravel::test(app = crate::app::testing)]
async fn burst_debounce_coalesces_commits_caps_max_wait_and_skips_15m_cooldown_on_first_install(
    app: Application,
) {
    record_serving().await;
    // Leave automation disabled in DB so any spawned background job parks without hitting GitHub;
    // `reconcile_with_options` uses the injected `gate_open` closure directly.
    let agent = Agent::new(|_, _| panic!("reconcile admission test must not dispatch to agent"));
    let gateway = gateway_with_agent(&app, Arc::clone(&agent)).await;
    setup_nick(
        &gateway,
        &agent,
        true,
        Some(AGENT_FRESH),
        Some(AGENT_FRESH),
        Some(AGENT_FRESH),
    )
    .await;

    const C1: &str = "111111111111111111111111111111111111111a";
    const C2: &str = "222222222222222222222222222222222222222b";
    const C3: &str = "333333333333333333333333333333333333333c";
    const C4: &str = "444444444444444444444444444444444444444d";
    const C5: &str = "555555555555555555555555555555555555555e";

    let debounce = Mutex::new(PolarDebounceState::default());
    let t0_utc = Utc::now();
    let t0 = tokio::time::Instant::now();

    let opts_at = |elapsed_secs: u64| PolarReconcileOptions {
        timing: PolarDeliveryTiming::default(), // 15m cooldown + 2m burst debounce + 6m max cap
        force: false,
        now_utc: Some(t0_utc + chrono::TimeDelta::seconds(elapsed_secs as i64)),
        now_instant: Some(t0 + Duration::from_secs(elapsed_secs)),
        debounce_state: Some(&debounce),
    };

    // t = 0s: First-ever verified commit C1 -> waits 2m debounce (NOT 15m cooldown!).
    let insp1 = inspection_for(&[C1], verified_candidate(C1, 1001, 1));
    let out1 = reconcile_with_options(&gateway, Some(AGENT_FRESH), &insp1, &opts_at(0), || async {
        Ok(true)
    })
    .await
    .expect("reconcile C1");
    assert_eq!(
        out1,
        PolarReconcileOutcome::RetryAfter(t0 + Duration::from_secs(2 * 60))
    );

    // t = 60s: Re-observing same C1 keeps original 2m deadline (no extension).
    let out1_again = reconcile_with_options(
        &gateway,
        Some(AGENT_FRESH),
        &insp1,
        &opts_at(60),
        || async { Ok(true) },
    )
    .await
    .expect("reconcile C1 again");
    assert_eq!(
        out1_again,
        PolarReconcileOutcome::RetryAfter(t0 + Duration::from_secs(2 * 60))
    );

    // t = 90s: Newer C2 lands during debounce -> resets 2m debounce to t + 210s (3m30s).
    let insp2 = inspection_for(&[C2, C1], verified_candidate(C2, 1002, 1));
    let out2 = reconcile_with_options(
        &gateway,
        Some(AGENT_FRESH),
        &insp2,
        &opts_at(90),
        || async { Ok(true) },
    )
    .await
    .expect("reconcile C2");
    assert_eq!(
        out2,
        PolarReconcileOutcome::RetryAfter(t0 + Duration::from_secs(210))
    );

    // t = 180s (3m): Newer C3 lands -> resets 2m debounce to t + 300s (5m).
    let insp3 = inspection_for(&[C3, C2, C1], verified_candidate(C3, 1003, 1));
    let out3 = reconcile_with_options(
        &gateway,
        Some(AGENT_FRESH),
        &insp3,
        &opts_at(180),
        || async { Ok(true) },
    )
    .await
    .expect("reconcile C3");
    assert_eq!(
        out3,
        PolarReconcileOutcome::RetryAfter(t0 + Duration::from_secs(300))
    );

    // t = 270s (4m30s): Newer C4 lands -> 4m30s + 2m = 6m30s exceeds 6m max cap -> capped at 360s!
    let insp4 = inspection_for(&[C4, C3, C2, C1], verified_candidate(C4, 1004, 1));
    let out4 = reconcile_with_options(
        &gateway,
        Some(AGENT_FRESH),
        &insp4,
        &opts_at(270),
        || async { Ok(true) },
    )
    .await
    .expect("reconcile C4");
    assert_eq!(
        out4,
        PolarReconcileOutcome::RetryAfter(t0 + Duration::from_secs(6 * 60))
    );

    // t = 330s (5m30s): Newer C5 lands -> still capped at 6m (360s), never starving forever!
    let insp5 = inspection_for(&[C5, C4, C3, C2, C1], verified_candidate(C5, 1005, 1));
    let out5 = reconcile_with_options(
        &gateway,
        Some(AGENT_FRESH),
        &insp5,
        &opts_at(330),
        || async { Ok(true) },
    )
    .await
    .expect("reconcile C5");
    assert_eq!(
        out5,
        PolarReconcileOutcome::RetryAfter(t0 + Duration::from_secs(6 * 60))
    );
    assert!(
        open_polar_operation(ApprovedPolarApp::Commander)
            .await
            .expect("open")
            .is_none(),
        "no Polar build may start during burst debounce"
    );

    // t = 360s (6m): Max-wait cap reached -> admits ONLY C5 immediately!
    let out_admit = reconcile_with_options(
        &gateway,
        Some(AGENT_FRESH),
        &insp5,
        &opts_at(360),
        || async { Ok(true) },
    )
    .await
    .expect("admit C5");
    let PolarReconcileOutcome::Started(op_id) = out_admit else {
        panic!("expected Started(op_id) at max-wait cap, got {out_admit:?}");
    };

    let op = db::get_operation(op_id)
        .await
        .expect("get op")
        .expect("op exists");
    assert_eq!(op.input["source_commit"], C5);
    // Cancel the spawned op cleanly so test teardown has no lingering background task.
    gateway.operation_runs.request(op_id);
}

#[laravel::test(app = crate::app::testing)]
async fn post_delivery_15m_cooldown_defers_and_delivers_latest_commit_after_expiry(
    app: Application,
) {
    record_serving().await;
    let agent = Agent::new(|_, _| panic!("reconcile admission test must not dispatch to agent"));
    let gateway = gateway_with_agent(&app, Arc::clone(&agent)).await;
    setup_nick(
        &gateway,
        &agent,
        true,
        Some(AGENT_FRESH),
        Some(AGENT_FRESH),
        Some(AGENT_FRESH),
    )
    .await;

    const C0: &str = "000000000000000000000000000000000000000a";
    const C1: &str = "111111111111111111111111111111111111111b";
    const C2: &str = "222222222222222222222222222222222222222c";
    const C3: &str = "333333333333333333333333333333333333333d";

    let t0_utc = Utc::now();
    let t0 = tokio::time::Instant::now();
    seed_succeeded_polar_delivery(&gateway, C0, 2000, t0_utc).await;

    let debounce = Mutex::new(PolarDebounceState::default());
    let opts_at = |elapsed_secs: u64| PolarReconcileOptions {
        timing: PolarDeliveryTiming::default(), // 15m cooldown + 2m burst debounce + 6m max cap
        force: false,
        now_utc: Some(t0_utc + chrono::TimeDelta::seconds(elapsed_secs as i64)),
        now_instant: Some(t0 + Duration::from_secs(elapsed_secs)),
        debounce_state: Some(&debounce),
    };

    // t = 4m: C1 lands inside 15m cooldown -> RetryAfter(t0 + 15m) (11m remaining).
    let insp1 = inspection_for(&[C1, C0], verified_candidate(C1, 2001, 1));
    let out1 = reconcile_with_options(
        &gateway,
        Some(AGENT_FRESH),
        &insp1,
        &opts_at(4 * 60),
        || async { Ok(true) },
    )
    .await
    .expect("reconcile C1");
    assert_eq!(
        out1,
        PolarReconcileOutcome::RetryAfter(t0 + Duration::from_secs(15 * 60))
    );

    // t = 10m: C2 lands inside 15m cooldown -> RetryAfter(t0 + 15m) (5m remaining).
    let insp2 = inspection_for(&[C2, C1, C0], verified_candidate(C2, 2002, 1));
    let out2 = reconcile_with_options(
        &gateway,
        Some(AGENT_FRESH),
        &insp2,
        &opts_at(10 * 60),
        || async { Ok(true) },
    )
    .await
    .expect("reconcile C2");
    assert_eq!(
        out2,
        PolarReconcileOutcome::RetryAfter(t0 + Duration::from_secs(15 * 60))
    );

    // t = 14m59s: C3 lands -> burst started at 4m so 6m max cap (10m) already elapsed, leaving
    // exactly 1s on the 15m cooldown!
    let insp3 = inspection_for(&[C3, C2, C1, C0], verified_candidate(C3, 2003, 1));
    let out3 = reconcile_with_options(
        &gateway,
        Some(AGENT_FRESH),
        &insp3,
        &opts_at(15 * 60 - 1),
        || async { Ok(true) },
    )
    .await
    .expect("reconcile C3");
    assert_eq!(
        out3,
        PolarReconcileOutcome::RetryAfter(t0 + Duration::from_secs(15 * 60))
    );
    assert!(
        open_polar_operation(ApprovedPolarApp::Commander)
            .await
            .expect("open")
            .is_none()
    );

    // t = 15m: Cooldown expires -> admits ONLY latest green commit C3 immediately!
    let out_admit = reconcile_with_options(
        &gateway,
        Some(AGENT_FRESH),
        &insp3,
        &opts_at(15 * 60),
        || async { Ok(true) },
    )
    .await
    .expect("admit C3");
    let PolarReconcileOutcome::Started(op_id) = out_admit else {
        panic!("expected Started(op_id) when 15m cooldown expires, got {out_admit:?}");
    };
    let op = db::get_operation(op_id)
        .await
        .expect("get op")
        .expect("op exists");
    assert_eq!(op.input["source_commit"], C3);

    // Intermediate commits C1 and C2 were never admitted.
    let hub = hub_caller(&gateway).await.expect("hub");
    assert!(
        idb::find(
            &hub.idempotency_scope,
            action::MACOS_POLAR_RELEASE,
            &idempotency_key(C1)
        )
        .await
        .expect("idb")
        .is_none()
    );
    assert!(
        idb::find(
            &hub.idempotency_scope,
            action::MACOS_POLAR_RELEASE,
            &idempotency_key(C2)
        )
        .await
        .expect("idb")
        .is_none()
    );
    gateway.operation_runs.request(op_id);
}

#[laravel::test(app = crate::app::testing)]
async fn force_override_bypasses_both_burst_debounce_and_post_delivery_cooldown(app: Application) {
    record_serving().await;
    let agent = Agent::new(|_, _| panic!("reconcile admission test must not dispatch to agent"));
    let gateway = gateway_with_agent(&app, Arc::clone(&agent)).await;
    setup_nick(
        &gateway,
        &agent,
        true,
        Some(AGENT_FRESH),
        Some(AGENT_FRESH),
        Some(AGENT_FRESH),
    )
    .await;

    const C1: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa01";
    const C2: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb02";

    let debounce = Mutex::new(PolarDebounceState::default());
    let t0_utc = Utc::now();
    let t0 = tokio::time::Instant::now();

    // 1. First-ever commit C1 defers under burst debounce when `force: false`, then admits
    //    immediately when `force: true`.
    let insp1 = inspection_for(&[C1], verified_candidate(C1, 3001, 1));
    let out_debounced = reconcile_with_options(
        &gateway,
        Some(AGENT_FRESH),
        &insp1,
        &PolarReconcileOptions {
            timing: PolarDeliveryTiming::default(),
            force: false,
            now_utc: Some(t0_utc),
            now_instant: Some(t0),
            debounce_state: Some(&debounce),
        },
        || async { Ok(true) },
    )
    .await
    .expect("debounced C1");
    assert_eq!(
        out_debounced,
        PolarReconcileOutcome::RetryAfter(t0 + Duration::from_secs(2 * 60))
    );

    let out_forced1 = reconcile_with_options(
        &gateway,
        Some(AGENT_FRESH),
        &insp1,
        &PolarReconcileOptions {
            timing: PolarDeliveryTiming::default(),
            force: true,
            now_utc: Some(t0_utc),
            now_instant: Some(t0),
            debounce_state: Some(&debounce),
        },
        || async { Ok(true) },
    )
    .await
    .expect("forced C1");
    let PolarReconcileOutcome::Started(op1_id) = out_forced1 else {
        panic!("expected Started for forced C1, got {out_forced1:?}");
    };
    // Mark C1 as succeeded at t0 first (before cancelling the parked background task) so it
    // atomically settles as succeeded and activates the 15-minute post-delivery cooldown.
    let mut op1 = db::get_operation(op1_id)
        .await
        .expect("get op1")
        .expect("op1");
    op1.status = Status::Succeeded;
    op1.finished_at = Some(t0_utc);
    db::finish_operation(&op1).await.expect("finish op1");
    gateway.operation_runs.request(op1_id);

    // 2. Hotfix C2 lands 1 minute after C1 succeeded: `force: false` waits 14m cooldown,
    //    while `force: true` bypasses BOTH 15m cooldown AND 2m burst debounce immediately!
    let t1_utc = t0_utc + chrono::TimeDelta::minutes(1);
    let t1 = t0 + Duration::from_secs(60);
    let insp2 = inspection_for(&[C2, C1], verified_candidate(C2, 3002, 1));
    let out_cooled = reconcile_with_options(
        &gateway,
        Some(AGENT_FRESH),
        &insp2,
        &PolarReconcileOptions {
            timing: PolarDeliveryTiming::default(),
            force: false,
            now_utc: Some(t1_utc),
            now_instant: Some(t1),
            debounce_state: Some(&debounce),
        },
        || async { Ok(true) },
    )
    .await
    .expect("cooled C2");
    assert_eq!(
        out_cooled,
        PolarReconcileOutcome::RetryAfter(t0 + Duration::from_secs(15 * 60))
    );

    let out_forced2 = reconcile_with_options(
        &gateway,
        Some(AGENT_FRESH),
        &insp2,
        &PolarReconcileOptions {
            timing: PolarDeliveryTiming::default(),
            force: true,
            now_utc: Some(t1_utc),
            now_instant: Some(t1),
            debounce_state: Some(&debounce),
        },
        || async { Ok(true) },
    )
    .await
    .expect("forced C2");
    let PolarReconcileOutcome::Started(op2_id) = out_forced2 else {
        panic!("expected Started for forced C2, got {out_forced2:?}");
    };
    let op2 = db::get_operation(op2_id)
        .await
        .expect("get op2")
        .expect("op2");
    assert_eq!(op2.input["source_commit"], C2);
    gateway.operation_runs.request(op2_id);
}

#[laravel::test(app = crate::app::testing)]
async fn future_skewed_delivered_at_treats_cooldown_as_expired(app: Application) {
    record_serving().await;
    let agent = Agent::new(|_, _| panic!("reconcile admission test must not dispatch to agent"));
    let gateway = gateway_with_agent(&app, Arc::clone(&agent)).await;
    setup_nick(
        &gateway,
        &agent,
        true,
        Some(AGENT_FRESH),
        Some(AGENT_FRESH),
        Some(AGENT_FRESH),
    )
    .await;

    const C0: &str = "00000000000000000000000000000000000000aa";
    const C1: &str = "11111111111111111111111111111111111111bb";

    let t0_utc = Utc::now();
    let skewed_future = t0_utc + chrono::TimeDelta::hours(2);
    let t0 = tokio::time::Instant::now();
    // Seed prior succeeded Polar delivery with a future-skewed `finished_at` (`delivered_at > now_utc`).
    seed_succeeded_polar_delivery(&gateway, C0, 4000, skewed_future).await;

    let debounce = Mutex::new(PolarDebounceState::default());
    let insp1 = inspection_for(&[C1, C0], verified_candidate(C1, 4001, 1));
    let out = reconcile_with_options(
        &gateway,
        Some(AGENT_FRESH),
        &insp1,
        &PolarReconcileOptions {
            timing: PolarDeliveryTiming {
                cooldown: POLAR_DELIVERY_COOLDOWN,
                burst_debounce: Duration::ZERO,
                burst_debounce_max_wait: Duration::ZERO,
            },
            force: false,
            now_utc: Some(t0_utc),
            now_instant: Some(t0),
            debounce_state: Some(&debounce),
        },
        || async { Ok(true) },
    )
    .await
    .expect("reconcile skewed");

    let PolarReconcileOutcome::Started(op_id) = out else {
        panic!("future-skewed delivered_at must not stall cooldown, got {out:?}");
    };
    let op = db::get_operation(op_id)
        .await
        .expect("get op")
        .expect("op exists");
    assert_eq!(op.input["source_commit"], C1);
    gateway.operation_runs.request(op_id);

    // Also verify `PolarDebounceState::observe` never panics on extreme `Duration::MAX`.
    let mut state = PolarDebounceState::default();
    let extreme = PolarDeliveryTiming {
        cooldown: Duration::MAX,
        burst_debounce: Duration::MAX,
        burst_debounce_max_wait: Duration::MAX,
    };
    assert!(state.observe(C1, t0, extreme).is_none());
}

async fn rebind_nick_agent(gateway: &AppState, agent: &Agent, running_sha: Option<&str>) {
    let seal_key = agent.seal_key(POLAR_HOST);
    db::sql("UPDATE nodes SET seal_key = ?1 WHERE name = ?2")
        .expect("sql")
        .bind(&seal_key)
        .bind(POLAR_HOST)
        .update()
        .await
        .expect("update seal key");
    let mut hb = orbit_gateway_core::presence::test_beat(POLAR_HOST);
    hb.seal_key = seal_key;
    hb.runtime_version = running_sha.map(str::to_owned);
    gateway.presence.test_put(hb, Utc::now());
    set_nick_capabilities(gateway, vec![POLAR_CI_ARTIFACT_CAPABILITY.into()]);
}

#[laravel::test(app = crate::app::testing)]
async fn polar_wake_during_unavailable_backoff_does_not_dispatch_early(app: Application) {
    record_serving().await;
    change(Change::Enable).await.expect("enable");

    // A. Repeated unrelated wakes during a 60s backoff must revalidate without bypassing the
    // backoff timer to dispatch `prepare-1` early.
    {
        let prep_calls = Arc::new(AtomicUsize::new(0));
        let pc = Arc::clone(&prep_calls);
        let first_prepare_seen = Arc::new(Notify::new());
        let first_seen = Arc::clone(&first_prepare_seen);

        let agent = Agent::new(move |_kind, params| {
            let order: PolarOrder = serde_json::from_value(params.clone()).expect("order");
            match &order {
                PolarOrder::Prepare { .. } => {
                    let n = pc.fetch_add(1, Ordering::SeqCst);
                    if n == 0 {
                        first_seen.notify_one();
                        Err(JobError::coded(
                            error_code::UNAVAILABLE,
                            "Polar iPhone unreachable",
                        ))
                    } else {
                        Ok(ok_prepare_receipt(&order, "160"))
                    }
                }
                PolarOrder::Deliver { .. } => {
                    Ok(ok_deliver_receipt(&order, "160", DeliveryStatus::Installed))
                }
            }
        });
        let gateway = gateway_with_agent(&app, Arc::clone(&agent)).await;
        setup_nick(
            &gateway,
            &agent,
            true,
            Some(AGENT_FRESH),
            Some(AGENT_FRESH),
            Some(AGENT_FRESH),
        )
        .await;

        let candidate = verified_candidate(COMMIT_NEW, 920, 1);
        let inspection = inspection_for(&[COMMIT_NEW], candidate.clone());
        let input = PolarOperationInput::from_candidate(&candidate, Some(AGENT_FRESH.into()))
            .expect("input");
        let op = operations::record(
            POLAR_HOST,
            kinds::MACOS_POLAR_RELEASE,
            serde_json::to_value(&input).expect("json"),
        )
        .await
        .expect("record");

        let op_id = op.id;
        let wake = Arc::new(Notify::new());
        let wake_job = Arc::clone(&wake);
        let reval_after_prepare = Arc::new(Notify::new());
        let reval_notify = Arc::clone(&reval_after_prepare);
        let prep_for_reval = Arc::clone(&prep_calls);

        let backoff = PolarBackoff {
            initial: Duration::from_secs(60),
            max: Duration::from_secs(900),
            max_transient_attempts: 8,
            max_uncertain_replays: 4,
        };

        let gw = gateway.clone();
        let cand = candidate.clone();
        let outer = default_outer_ios_zip();
        let handle = laravel::task::spawn(async move {
            operations::run_and_wait(&gw, op, move |state| async move {
                run_polar_operation_with_wake(
                    state,
                    op_id,
                    input,
                    backoff,
                    &wake_job,
                    || async { Ok(true) },
                    move |_, _, _, _| {
                        if prep_for_reval.load(Ordering::SeqCst) >= 1 {
                            reval_notify.notify_one();
                        }
                        let insp = inspection.clone();
                        let cand = cand.clone();
                        async move { Ok(eligible_revalidation(&insp, &cand)) }
                    },
                    move |_| {
                        let outer = outer.clone();
                        async move { Ok(write_downloaded_outer_zip(&outer)) }
                    },
                )
                .await
            })
            .await
        });

        // Wait for `prepare-0` to return `polar.unavailable`, then send repeated unrelated wakes
        // while the 60s timer is armed and verify none of them dispatch `prepare-1` early.
        first_prepare_seen.notified().await;
        for wake_idx in 1..=3 {
            if wake_idx > 1 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            wake.notify_one();
            reval_after_prepare.notified().await;
            assert_eq!(
                prep_calls.load(Ordering::SeqCst),
                1,
                "wake #{wake_idx} during 60s polar.unavailable backoff must not dispatch prepare-1 early"
            );
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert_eq!(
            prep_calls.load(Ordering::SeqCst),
            1,
            "wakes during 60s polar.unavailable backoff must not dispatch prepare-1 early"
        );

        assert!(
            gateway.operation_runs.request(op_id),
            "cancel request must find active polar run"
        );
        let finished = handle.await.expect("task join").expect("op join");
        assert_eq!(finished.status, Status::Cancelled, "{finished:?}");
        assert_eq!(prep_calls.load(Ordering::SeqCst), 1);
    }

    // B. Once the real backoff deadline elapses (even with a wake during the window), `prepare-1`
    // dispatches after the backoff interval and completes delivery.
    {
        let prep_calls = Arc::new(AtomicUsize::new(0));
        let pc = Arc::clone(&prep_calls);
        let first_prepare_seen = Arc::new(Notify::new());
        let first_seen = Arc::clone(&first_prepare_seen);
        let dispatch_times: Arc<Mutex<Vec<std::time::Instant>>> = Arc::default();
        let dt = Arc::clone(&dispatch_times);

        let agent = Agent::new(move |_kind, params| {
            let order: PolarOrder = serde_json::from_value(params.clone()).expect("order");
            match &order {
                PolarOrder::Prepare { .. } => {
                    dt.lock().expect("lock").push(std::time::Instant::now());
                    let n = pc.fetch_add(1, Ordering::SeqCst);
                    if n == 0 {
                        first_seen.notify_one();
                        Err(JobError::coded(
                            error_code::UNAVAILABLE,
                            "Polar iPhone unreachable",
                        ))
                    } else {
                        Ok(ok_prepare_receipt(&order, "160"))
                    }
                }
                PolarOrder::Deliver { .. } => {
                    Ok(ok_deliver_receipt(&order, "160", DeliveryStatus::Installed))
                }
            }
        });
        let gateway = gateway_with_agent(&app, Arc::clone(&agent)).await;
        rebind_nick_agent(&gateway, &agent, Some(AGENT_FRESH)).await;

        let candidate = verified_candidate(COMMIT_NEW, 924, 1);
        let inspection = inspection_for(&[COMMIT_NEW], candidate.clone());
        let input = PolarOperationInput::from_candidate(&candidate, Some(AGENT_FRESH.into()))
            .expect("input");
        let op = operations::record(
            POLAR_HOST,
            kinds::MACOS_POLAR_RELEASE,
            serde_json::to_value(&input).expect("json"),
        )
        .await
        .expect("record");

        let op_id = op.id;
        let wake = Arc::new(Notify::new());
        let wake_job = Arc::clone(&wake);

        let backoff = PolarBackoff {
            initial: Duration::from_millis(120),
            max: Duration::from_secs(900),
            max_transient_attempts: 8,
            max_uncertain_replays: 4,
        };

        let gw = gateway.clone();
        let cand = candidate.clone();
        let outer = default_outer_ios_zip();
        let handle = laravel::task::spawn(async move {
            operations::run_and_wait(&gw, op, move |state| async move {
                run_polar_operation_with_wake(
                    state,
                    op_id,
                    input,
                    backoff,
                    &wake_job,
                    || async { Ok(true) },
                    move |_, _, _, _| {
                        let insp = inspection.clone();
                        let cand = cand.clone();
                        async move { Ok(eligible_revalidation(&insp, &cand)) }
                    },
                    move |_| {
                        let outer = outer.clone();
                        async move { Ok(write_downloaded_outer_zip(&outer)) }
                    },
                )
                .await
            })
            .await
        });

        first_prepare_seen.notified().await;
        wake.notify_one();

        let finished = handle.await.expect("task join").expect("op join");
        assert_eq!(finished.status, Status::Succeeded, "{finished:?}");
        assert_eq!(prep_calls.load(Ordering::SeqCst), 2);
        let times = dispatch_times.lock().expect("lock");
        assert_eq!(times.len(), 2);
        let elapsed = times[1].saturating_duration_since(times[0]);
        assert!(
            elapsed >= Duration::from_millis(100),
            "prepare-1 must wait for the backoff deadline before dispatching; elapsed={elapsed:?}"
        );
    }
}

#[laravel::test(app = crate::app::testing)]
async fn supersession_and_cancellation_still_exit_promptly_during_backoff(app: Application) {
    record_serving().await;
    change(Change::Enable).await.expect("enable");

    let backoff = PolarBackoff {
        initial: Duration::from_secs(60),
        max: Duration::from_secs(900),
        max_transient_attempts: 8,
        max_uncertain_replays: 4,
    };

    // 1. Supersession via `polar_wake()` during 60s backoff exits immediately without retrying.
    {
        let prep_calls = Arc::new(AtomicUsize::new(0));
        let pc = Arc::clone(&prep_calls);
        let first_prepare_seen = Arc::new(Notify::new());
        let first_seen = Arc::clone(&first_prepare_seen);

        let agent = Agent::new(move |_kind, params| {
            let order: PolarOrder = serde_json::from_value(params.clone()).expect("order");
            match &order {
                PolarOrder::Prepare { .. } => {
                    pc.fetch_add(1, Ordering::SeqCst);
                    first_seen.notify_one();
                    Err(JobError::coded(
                        error_code::UNAVAILABLE,
                        "Polar iPhone unreachable",
                    ))
                }
                PolarOrder::Deliver { .. } => panic!("deliver must not run"),
            }
        });
        let gateway = gateway_with_agent(&app, Arc::clone(&agent)).await;
        setup_nick(
            &gateway,
            &agent,
            true,
            Some(AGENT_FRESH),
            Some(AGENT_FRESH),
            Some(AGENT_FRESH),
        )
        .await;

        let candidate_old = verified_candidate(COMMIT_OLD, 921, 1);
        let insp_old = inspection_for(&[COMMIT_OLD], candidate_old.clone());
        let insp_new = inspection_for(
            &[COMMIT_NEW, COMMIT_OLD],
            verified_candidate(COMMIT_NEW, 922, 1),
        );
        let input = PolarOperationInput::from_candidate(&candidate_old, Some(AGENT_FRESH.into()))
            .expect("input");
        let op = operations::record(
            POLAR_HOST,
            kinds::MACOS_POLAR_RELEASE,
            serde_json::to_value(&input).expect("json"),
        )
        .await
        .expect("record");

        let op_id = op.id;
        let wake = Arc::new(Notify::new());
        let wake_job = Arc::clone(&wake);
        let superseded = Arc::new(AtomicBool::new(false));
        let superseded_flag = Arc::clone(&superseded);
        let reval_after_prepare = Arc::new(Notify::new());
        let reval_notify = Arc::clone(&reval_after_prepare);
        let prep_for_reval = Arc::clone(&prep_calls);

        let gw = gateway.clone();
        let cand_old = candidate_old.clone();
        let outer = default_outer_ios_zip();
        let handle = laravel::task::spawn(async move {
            operations::run_and_wait(&gw, op, move |state| async move {
                run_polar_operation_with_wake(
                    state,
                    op_id,
                    input,
                    backoff,
                    &wake_job,
                    || async { Ok(true) },
                    move |_, _, _, _| {
                        let is_superseded = superseded_flag.load(Ordering::SeqCst);
                        if prep_for_reval.load(Ordering::SeqCst) >= 1 && !is_superseded {
                            reval_notify.notify_one();
                        }
                        let insp_old = insp_old.clone();
                        let cand_old = cand_old.clone();
                        let insp_new = insp_new.clone();
                        async move {
                            if is_superseded {
                                Ok(PolarRevalidation::Superseded {
                                    newer_commit: COMMIT_NEW.into(),
                                    inspection: insp_new,
                                })
                            } else {
                                Ok(eligible_revalidation(&insp_old, &cand_old))
                            }
                        }
                    },
                    move |_| {
                        let outer = outer.clone();
                        async move { Ok(write_downloaded_outer_zip(&outer)) }
                    },
                )
                .await
            })
            .await
        });

        first_prepare_seen.notified().await;
        let t_backoff_start = std::time::Instant::now();
        wake.notify_one();
        reval_after_prepare.notified().await;

        superseded.store(true, Ordering::SeqCst);
        wake.notify_one();

        let finished = handle.await.expect("task join").expect("op join");
        let elapsed = t_backoff_start.elapsed();
        assert_eq!(finished.status, Status::Failed, "{finished:?}");
        assert_eq!(finished.error_code.as_deref(), Some(ERROR_SUPERSEDED));
        assert_eq!(prep_calls.load(Ordering::SeqCst), 1);
        assert!(
            elapsed < Duration::from_secs(10),
            "supersession must settle promptly during backoff; elapsed={elapsed:?}"
        );
    }

    // 2. Cancellation during 60s backoff exits immediately without waiting for the deadline.
    {
        let prep_calls = Arc::new(AtomicUsize::new(0));
        let pc = Arc::clone(&prep_calls);
        let first_prepare_seen = Arc::new(Notify::new());
        let first_seen = Arc::clone(&first_prepare_seen);

        let agent = Agent::new(move |_kind, params| {
            let order: PolarOrder = serde_json::from_value(params.clone()).expect("order");
            match &order {
                PolarOrder::Prepare { .. } => {
                    pc.fetch_add(1, Ordering::SeqCst);
                    first_seen.notify_one();
                    Err(JobError::coded(
                        error_code::UNAVAILABLE,
                        "Polar iPhone unreachable",
                    ))
                }
                PolarOrder::Deliver { .. } => panic!("deliver must not run"),
            }
        });
        let gateway = gateway_with_agent(&app, Arc::clone(&agent)).await;
        rebind_nick_agent(&gateway, &agent, Some(AGENT_FRESH)).await;

        let candidate = verified_candidate(COMMIT_NEW, 923, 1);
        let inspection = inspection_for(&[COMMIT_NEW], candidate.clone());
        let input = PolarOperationInput::from_candidate(&candidate, Some(AGENT_FRESH.into()))
            .expect("input");
        let op = operations::record(
            POLAR_HOST,
            kinds::MACOS_POLAR_RELEASE,
            serde_json::to_value(&input).expect("json"),
        )
        .await
        .expect("record");

        let op_id = op.id;
        let wake = Arc::new(Notify::new());
        let wake_job = Arc::clone(&wake);
        let reval_after_prepare = Arc::new(Notify::new());
        let reval_notify = Arc::clone(&reval_after_prepare);
        let prep_for_reval = Arc::clone(&prep_calls);

        let gw = gateway.clone();
        let cand = candidate.clone();
        let outer = default_outer_ios_zip();
        let handle = laravel::task::spawn(async move {
            operations::run_and_wait(&gw, op, move |state| async move {
                run_polar_operation_with_wake(
                    state,
                    op_id,
                    input,
                    backoff,
                    &wake_job,
                    || async { Ok(true) },
                    move |_, _, _, _| {
                        if prep_for_reval.load(Ordering::SeqCst) >= 1 {
                            reval_notify.notify_one();
                        }
                        let insp = inspection.clone();
                        let cand = cand.clone();
                        async move { Ok(eligible_revalidation(&insp, &cand)) }
                    },
                    move |_| {
                        let outer = outer.clone();
                        async move { Ok(write_downloaded_outer_zip(&outer)) }
                    },
                )
                .await
            })
            .await
        });

        first_prepare_seen.notified().await;
        let t_backoff_start = std::time::Instant::now();
        wake.notify_one();
        reval_after_prepare.notified().await;

        assert!(
            gateway.operation_runs.request(op_id),
            "cancel request must find active polar run"
        );

        let finished = handle.await.expect("task join").expect("op join");
        let elapsed = t_backoff_start.elapsed();
        assert_eq!(finished.status, Status::Cancelled, "{finished:?}");
        assert_eq!(prep_calls.load(Ordering::SeqCst), 1);
        assert!(
            elapsed < Duration::from_secs(10),
            "cancellation must exit promptly during backoff; elapsed={elapsed:?}"
        );
    }
}

#[laravel::test(app = crate::app::testing)]
async fn missing_ci_artifact_capability_blocks_dispatch_until_nick_advertises_it(app: Application) {
    record_serving().await;
    let agent = Agent::new(|_, _| panic!("must not dispatch when capability is absent"));
    let gateway = gateway_with_agent(&app, Arc::clone(&agent)).await;
    setup_nick(
        &gateway,
        &agent,
        true,
        Some(AGENT_FRESH),
        Some(AGENT_FRESH),
        Some(AGENT_FRESH),
    )
    .await;

    set_nick_capabilities(&gateway, Vec::new());
    let readiness = check_polar_host_ready(&gateway, Some(AGENT_FRESH))
        .await
        .expect("readiness");
    match readiness {
        PolarHostReadiness::AgentOutdated(msg) => {
            assert!(
                msg.contains(POLAR_CI_ARTIFACT_CAPABILITY),
                "expected capability name in readiness message, got {msg:?}"
            );
        }
        other => panic!("expected AgentOutdated when capability missing, got {other:?}"),
    }

    set_nick_capabilities(&gateway, vec![POLAR_CI_ARTIFACT_CAPABILITY.into()]);
    let ready = check_polar_host_ready(&gateway, Some(AGENT_FRESH))
        .await
        .expect("readiness");
    assert_eq!(ready, PolarHostReadiness::Ready);
}

#[laravel::test(app = crate::app::testing)]
async fn prepare_stages_extracted_ios_zip_in_nick_bucket_and_cleans_up_on_success_and_failure(
    app: Application,
) {
    record_serving().await;
    change(Change::Enable).await.expect("enable");

    let inner_bytes = make_inner_ios_zip();
    let inner_sha = sha256_of(&inner_bytes);
    let outer_bytes = make_outer_ios_zip("conn-0.1.0-ios-arm64-unsigned.zip", &inner_bytes);

    // 1. Success path: object is present in <prefix>-in-nick during prepare and deleted afterward.
    {
        let base_gateway = (*state(&app).await).clone();
        let in_bucket = orbit_proto::object::in_bucket(&base_gateway.subject_prefix, POLAR_HOST);
        let expected_inner = inner_bytes.clone();
        let expected_sha = inner_sha.clone();
        let saw_staged = Arc::new(AtomicBool::new(false));
        let saw_staged_clone = Arc::clone(&saw_staged);
        let agent_slot: Arc<Mutex<Option<Arc<Agent>>>> = Arc::default();
        let agent_slot_cb = Arc::clone(&agent_slot);

        let agent = Agent::new(move |_kind, params| {
            let order: PolarOrder = serde_json::from_value(params.clone()).expect("order");
            match &order {
                PolarOrder::Prepare {
                    ci_artifact_id,
                    input,
                    ..
                } => {
                    assert_eq!(*ci_artifact_id, 4950);
                    assert_eq!(input.sha256, expected_sha);
                    assert_eq!(input.bytes, expected_inner.len() as u64);
                    let guard = agent_slot_cb.lock().expect("lock");
                    let a = guard.as_ref().expect("agent stored");
                    let staged = a
                        .get_object(&in_bucket, input.object.as_str())
                        .expect("staged inner zip must exist in nick in-bucket during prepare");
                    assert_eq!(staged, expected_inner);
                    saw_staged_clone.store(true, Ordering::SeqCst);
                    Ok(ok_prepare_receipt(&order, "170"))
                }
                PolarOrder::Deliver { .. } => {
                    Ok(ok_deliver_receipt(&order, "170", DeliveryStatus::Installed))
                }
            }
        });
        *agent_slot.lock().expect("lock") = Some(Arc::clone(&agent));

        let mut gateway = base_gateway;
        gateway.bus = Arc::new(
            Bus::new(gateway.nats.clone(), &gateway.subject_prefix).with_agent(Arc::clone(&agent)),
        );
        setup_nick(
            &gateway,
            &agent,
            true,
            Some(AGENT_FRESH),
            Some(AGENT_FRESH),
            Some(AGENT_FRESH),
        )
        .await;

        let candidate = verified_candidate(COMMIT_NEW, 950, 1);
        let inspection = inspection_for(&[COMMIT_NEW], candidate.clone());
        let input = PolarOperationInput::from_candidate(&candidate, Some(AGENT_FRESH.into()))
            .expect("input");
        let op = operations::record(
            POLAR_HOST,
            kinds::MACOS_POLAR_RELEASE,
            serde_json::to_value(&input).expect("json"),
        )
        .await
        .expect("record");

        let op_id = op.id;
        let outer = outer_bytes.clone();
        let finished = operations::run_and_wait(&gateway, op, move |state| {
            run_polar_operation(
                state,
                op_id,
                input,
                fast_backoff(),
                || async { Ok(true) },
                move |_, _, _, _| {
                    let insp = inspection.clone();
                    let cand = candidate.clone();
                    async move { Ok(eligible_revalidation(&insp, &cand)) }
                },
                move |_| {
                    let outer = outer.clone();
                    async move { Ok(write_downloaded_outer_zip(&outer)) }
                },
            )
        })
        .await
        .expect("join");

        assert_eq!(finished.status, Status::Succeeded, "{finished:?}");
        assert!(saw_staged.load(Ordering::SeqCst));
        assert_eq!(
            agent.stored_object_count(),
            0,
            "staged object must be deleted from nick in-bucket after prepare succeeds"
        );
    }

    // 2. Failure path: object is still deleted from <prefix>-in-nick when prepare fails.
    {
        let agent = Agent::new(move |_kind, params| {
            let order: PolarOrder = serde_json::from_value(params.clone()).expect("order");
            match &order {
                PolarOrder::Prepare { .. } => Err(JobError::coded(
                    error_code::POLICY_VIOLATION,
                    "simulated prepare failure",
                )),
                PolarOrder::Deliver { .. } => panic!("deliver must not run"),
            }
        });
        let gateway = gateway_with_agent(&app, Arc::clone(&agent)).await;
        rebind_nick_agent(&gateway, &agent, Some(AGENT_FRESH)).await;

        let candidate = verified_candidate(COMMIT_OLD, 951, 1);
        let inspection = inspection_for(&[COMMIT_OLD], candidate.clone());
        let input = PolarOperationInput::from_candidate(&candidate, Some(AGENT_FRESH.into()))
            .expect("input");
        let op = operations::record(
            POLAR_HOST,
            kinds::MACOS_POLAR_RELEASE,
            serde_json::to_value(&input).expect("json"),
        )
        .await
        .expect("record");

        let op_id = op.id;
        let outer = outer_bytes.clone();
        let finished = operations::run_and_wait(&gateway, op, move |state| {
            run_polar_operation(
                state,
                op_id,
                input,
                fast_backoff(),
                || async { Ok(true) },
                move |_, _, _, _| {
                    let insp = inspection.clone();
                    let cand = candidate.clone();
                    async move { Ok(eligible_revalidation(&insp, &cand)) }
                },
                move |_| {
                    let outer = outer.clone();
                    async move { Ok(write_downloaded_outer_zip(&outer)) }
                },
            )
        })
        .await
        .expect("join");

        assert_eq!(finished.status, Status::Failed);
        assert_eq!(
            finished.error_code.as_deref(),
            Some(error_code::POLICY_VIOLATION)
        );
        assert_eq!(
            agent.stored_object_count(),
            0,
            "staged object must be deleted from nick in-bucket even when prepare fails"
        );
    }
}

#[laravel::test(app = crate::app::testing)]
async fn artifact_download_integrity_and_bad_outer_zip_fail_closed_while_unavailable_retries(
    app: Application,
) {
    record_serving().await;
    change(Change::Enable).await.expect("enable");

    // 1. ArtifactDownloadError::Integrity fails closed with zero orders dispatched.
    {
        let agent = Agent::new(|_, _| panic!("must not dispatch on download integrity failure"));
        let gateway = gateway_with_agent(&app, Arc::clone(&agent)).await;
        setup_nick(
            &gateway,
            &agent,
            true,
            Some(AGENT_FRESH),
            Some(AGENT_FRESH),
            Some(AGENT_FRESH),
        )
        .await;

        let candidate = verified_candidate(COMMIT_OLD, 960, 1);
        let inspection = inspection_for(&[COMMIT_OLD], candidate.clone());
        let input = PolarOperationInput::from_candidate(&candidate, Some(AGENT_FRESH.into()))
            .expect("input");
        let op = operations::record(
            POLAR_HOST,
            kinds::MACOS_POLAR_RELEASE,
            serde_json::to_value(&input).expect("json"),
        )
        .await
        .expect("record");

        let op_id = op.id;
        let finished = operations::run_and_wait(&gateway, op, move |state| {
            run_polar_operation(
                state,
                op_id,
                input,
                fast_backoff(),
                || async { Ok(true) },
                move |_, _, _, _| {
                    let insp = inspection.clone();
                    let cand = candidate.clone();
                    async move { Ok(eligible_revalidation(&insp, &cand)) }
                },
                |_| async {
                    Err(ArtifactDownloadError::Integrity {
                        code: "signing.artifact_digest_mismatch",
                        message: "outer ZIP sha256 mismatch".into(),
                    })
                },
            )
        })
        .await
        .expect("join");

        assert_eq!(finished.status, Status::Failed);
        assert_eq!(
            finished.error_code.as_deref(),
            Some(error_code::EVIDENCE_INVALID)
        );
        assert!(agent.wire_orders().is_empty());
    }

    // 2. Outer ZIP with unexpected inner filename fails closed with zero orders dispatched.
    {
        let agent = Agent::new(|_, _| panic!("must not dispatch on invalid outer ZIP"));
        let gateway = gateway_with_agent(&app, Arc::clone(&agent)).await;
        rebind_nick_agent(&gateway, &agent, Some(AGENT_FRESH)).await;

        let candidate = verified_candidate(COMMIT_OLD, 961, 1);
        let inspection = inspection_for(&[COMMIT_OLD], candidate.clone());
        let input = PolarOperationInput::from_candidate(&candidate, Some(AGENT_FRESH.into()))
            .expect("input");
        let op = operations::record(
            POLAR_HOST,
            kinds::MACOS_POLAR_RELEASE,
            serde_json::to_value(&input).expect("json"),
        )
        .await
        .expect("record");

        let bad_outer = make_outer_ios_zip("wrong-name.zip", &make_inner_ios_zip());
        let op_id = op.id;
        let finished = operations::run_and_wait(&gateway, op, move |state| {
            run_polar_operation(
                state,
                op_id,
                input,
                fast_backoff(),
                || async { Ok(true) },
                move |_, _, _, _| {
                    let insp = inspection.clone();
                    let cand = candidate.clone();
                    async move { Ok(eligible_revalidation(&insp, &cand)) }
                },
                move |_| {
                    let bad_outer = bad_outer.clone();
                    async move { Ok(write_downloaded_outer_zip(&bad_outer)) }
                },
            )
        })
        .await
        .expect("join");

        assert_eq!(finished.status, Status::Failed);
        assert_eq!(
            finished.error_code.as_deref(),
            Some(error_code::EVIDENCE_INVALID)
        );
        assert!(agent.wire_orders().is_empty());
    }

    // 3. ArtifactDownloadError::Unavailable retries after backoff and completes delivery.
    {
        let agent = Agent::new(move |_kind, params| {
            let order: PolarOrder = serde_json::from_value(params.clone()).expect("order");
            match &order {
                PolarOrder::Prepare { .. } => Ok(ok_prepare_receipt(&order, "171")),
                PolarOrder::Deliver { .. } => {
                    Ok(ok_deliver_receipt(&order, "171", DeliveryStatus::Installed))
                }
            }
        });
        let gateway = gateway_with_agent(&app, Arc::clone(&agent)).await;
        rebind_nick_agent(&gateway, &agent, Some(AGENT_FRESH)).await;

        let candidate = verified_candidate(COMMIT_NEW, 962, 1);
        let inspection = inspection_for(&[COMMIT_NEW], candidate.clone());
        let input = PolarOperationInput::from_candidate(&candidate, Some(AGENT_FRESH.into()))
            .expect("input");
        let op = operations::record(
            POLAR_HOST,
            kinds::MACOS_POLAR_RELEASE,
            serde_json::to_value(&input).expect("json"),
        )
        .await
        .expect("record");

        let dl_calls = Arc::new(AtomicUsize::new(0));
        let dl_calls_cb = Arc::clone(&dl_calls);
        let valid_outer = default_outer_ios_zip();
        let op_id = op.id;
        let finished = operations::run_and_wait(&gateway, op, move |state| {
            run_polar_operation(
                state,
                op_id,
                input,
                fast_backoff(),
                || async { Ok(true) },
                move |_, _, _, _| {
                    let insp = inspection.clone();
                    let cand = candidate.clone();
                    async move { Ok(eligible_revalidation(&insp, &cand)) }
                },
                move |_| {
                    let n = dl_calls_cb.fetch_add(1, Ordering::SeqCst);
                    let valid_outer = valid_outer.clone();
                    async move {
                        if n == 0 {
                            Err(ArtifactDownloadError::Unavailable(
                                "GitHub Actions artifact redirect 503".into(),
                            ))
                        } else {
                            Ok(write_downloaded_outer_zip(&valid_outer))
                        }
                    }
                },
            )
        })
        .await
        .expect("join");

        assert_eq!(finished.status, Status::Succeeded, "{finished:?}");
        assert_eq!(dl_calls.load(Ordering::SeqCst), 2);
        assert_eq!(agent.wire_orders().len(), 2);
        assert_eq!(agent.stored_object_count(), 0);
    }
}

fn make_inner_operator_ios_zip() -> Vec<u8> {
    let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let opts = zip::write::SimpleFileOptions::default();
    writer
        .start_file("Operator.app/Info.plist", opts)
        .expect("start outer plist");
    writer.write_all(b"<plist/>").expect("write outer plist");
    writer
        .start_file(
            "Operator.app/PlugIns/OperatorKeyboard.appex/Info.plist",
            opts,
        )
        .expect("start keyboard plist");
    writer.write_all(b"<plist/>").expect("write keyboard plist");
    writer
        .start_file(
            "Operator.app/PlugIns/OperatorRecording.appex/Info.plist",
            opts,
        )
        .expect("start recording plist");
    writer
        .write_all(b"<plist/>")
        .expect("write recording plist");
    writer
        .finish()
        .expect("finish inner operator zip")
        .into_inner()
}

fn make_outer_operator_ios_zip(
    inner_name: &str,
    inner_bytes: &[u8],
    sidecar_override: Option<(&str, String)>,
) -> Vec<u8> {
    let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let opts = zip::write::SimpleFileOptions::default().unix_permissions(0o100_644);
    writer.start_file(inner_name, opts).expect("start inner");
    writer.write_all(inner_bytes).expect("write inner");
    let (sidecar_name, sidecar_body) = match sidecar_override {
        Some((name, body)) => (name.to_owned(), body),
        None => {
            let digest = sha256_of(inner_bytes);
            (
                format!("{inner_name}.sha256"),
                format!("{}  {inner_name}\n", digest.as_str()),
            )
        }
    };
    writer
        .start_file(&sidecar_name, opts)
        .expect("start sidecar");
    writer
        .write_all(sidecar_body.as_bytes())
        .expect("write sidecar");
    writer
        .finish()
        .expect("finish outer operator zip")
        .into_inner()
}

fn default_outer_operator_ios_zip() -> Vec<u8> {
    make_outer_operator_ios_zip(
        "operator-0.1.0-ios-arm64-unsigned.zip",
        &make_inner_operator_ios_zip(),
        None,
    )
}

fn verified_operator_candidate(
    commit: &str,
    run_id: u64,
    run_attempt: u32,
) -> VerifiedCiSigningInput {
    let outer = default_outer_operator_ios_zip();
    let now = Utc::now();
    VerifiedCiSigningInput {
        product: SigningProduct::OperatorIos,
        repository: OPERATOR_REPOSITORY.into(),
        repository_id: 99,
        source_commit: commit.into(),
        workflow_path: SIGNING_WORKFLOW_PATH.into(),
        run_id: run_id as i64,
        run_number: (run_id / 10) as i64,
        run_attempt,
        producer_job_id: 3001,
        producer_job_name: "Apple signing inputs / Build Operator iOS unsigned (ios-arm64)".into(),
        attest_job_id: 3002,
        attest_job_name: "Apple signing inputs / Attest Operator iOS unsigned provenance".into(),
        verify_job_id: 3003,
        verify_job_name: "Apple signing inputs / Verify Operator iOS unsigned provenance".into(),
        checks_verdict_job_id: 4001,
        required_checks_job_id: 4002,
        artifact_id: 6000 + run_id as i64,
        artifact_name: format!("apple-signing-verified-operator-ios-arm64-{run_id}-{run_attempt}"),
        artifact_size_bytes: outer.len() as u64,
        artifact_digest_sha256: sha256_of(&outer),
        artifact_created_at: now - TimeDelta::seconds(30),
        artifact_updated_at: now - TimeDelta::seconds(29),
    }
}

fn operator_inspection_for(
    commits: &[&str],
    candidate: VerifiedCiSigningInput,
) -> Box<SigningInspection> {
    Box::new(SigningInspection {
        branch_head: commits[0].into(),
        main_commits: commits.iter().map(|s| (*s).to_owned()).collect(),
        agent_station: ProductDiscovery::None,
        darwin_technician: ProductDiscovery::None,
        commander: ProductDiscovery::None,
        orbit_app: ProductDiscovery::None,
        remote_control: ProductDiscovery::None,
        commander_ios: ProductDiscovery::None,
        annotator: ProductDiscovery::None,
        operator: ProductDiscovery::None,
        operator_ios: ProductDiscovery::Candidate(candidate),
        vault: ProductDiscovery::None,
        vault_ios: ProductDiscovery::None,
    })
}

#[laravel::test(app = crate::app::testing)]
async fn operator_ios_prepare_and_deliver_verifies_two_entry_outer_zip_and_rejects_bad_sidecar(
    app: Application,
) {
    record_serving().await;
    change(Change::Enable).await.expect("enable");

    let inner_zip = make_inner_operator_ios_zip();
    let expected_inner_sha = sha256_of(&inner_zip);
    let outer_zip =
        make_outer_operator_ios_zip("operator-0.1.0-ios-arm64-unsigned.zip", &inner_zip, None);

    // 1. Happy path: exact 2-entry outer ZIP (.zip + .sha256) prepares, stages, delivers, and cleans up.
    {
        let raw_params_seen: Arc<Mutex<Vec<Value>>> = Arc::default();
        let raw_params_cb = Arc::clone(&raw_params_seen);
        let agent = Agent::new(move |kind, params| {
            assert_eq!(kind, action::MACOS_POLAR_RELEASE);
            raw_params_cb.lock().expect("lock").push(params.clone());
            let order: PolarOrder =
                serde_json::from_value(params.clone()).expect("valid PolarOrder");
            order.validate().expect("order invariants");
            assert_eq!(order.app(), ApprovedPolarApp::Operator);
            match &order {
                PolarOrder::Prepare {
                    release_id, input, ..
                } => {
                    assert_eq!(release_id, &format!("polar-operator-{COMMIT_NEW}"));
                    assert_eq!(input.sha256, expected_inner_sha);
                    Ok(ok_prepare_receipt(&order, "46"))
                }
                PolarOrder::Deliver { build_number, .. } => {
                    assert_eq!(build_number, "46");
                    Ok(ok_deliver_receipt(&order, "46", DeliveryStatus::Installed))
                }
            }
        });
        let gateway = gateway_with_agent(&app, Arc::clone(&agent)).await;
        setup_nick(
            &gateway,
            &agent,
            true,
            Some(AGENT_FRESH),
            Some(AGENT_FRESH),
            Some(AGENT_FRESH),
        )
        .await;
        set_nick_capabilities(
            &gateway,
            vec![
                POLAR_CI_ARTIFACT_CAPABILITY.into(),
                POLAR_MULTI_APP_CAPABILITY.into(),
            ],
        );

        let candidate = verified_operator_candidate(COMMIT_NEW, 970, 1);
        let inspection = operator_inspection_for(&[COMMIT_NEW, COMMIT_OLD], candidate.clone());
        let input = PolarOperationInput::from_candidate(&candidate, Some(AGENT_FRESH.into()))
            .expect("operator input");
        assert_eq!(input.app, ApprovedPolarApp::Operator);
        assert_eq!(input.release_id, format!("polar-operator-{COMMIT_NEW}"));

        let op = operations::record(
            POLAR_HOST,
            kinds::MACOS_POLAR_RELEASE,
            serde_json::to_value(&input).expect("json"),
        )
        .await
        .expect("record op");
        let hub = hub_caller(&gateway).await.expect("hub");
        idb::store(
            &NewRecord {
                caller: &hub.idempotency_scope,
                scope: action::MACOS_POLAR_RELEASE,
                key: &idempotency_key_for(ApprovedPolarApp::Operator, COMMIT_NEW),
                fingerprint: &format!("polar:operator:{COMMIT_NEW}"),
                secret_verifier: None,
                operation_id: op.id,
            },
            Utc::now(),
        )
        .await
        .expect("store key");

        let insp = inspection.clone();
        let cand = candidate.clone();
        let outer = outer_zip.clone();
        let finished = operations::run_and_wait(&gateway, op.clone(), move |state| {
            run_polar_operation(
                state,
                op.id,
                input,
                fast_backoff(),
                || async { Ok(true) },
                move |_, _, _, _| {
                    let insp = insp.clone();
                    let cand = cand.clone();
                    async move { Ok(eligible_revalidation(&insp, &cand)) }
                },
                move |_| {
                    let outer = outer.clone();
                    async move { Ok(write_downloaded_outer_zip(&outer)) }
                },
            )
        })
        .await
        .expect("join");

        assert_eq!(finished.status, Status::Succeeded, "{finished:?}");
        let delivered: DeliveredStepRecord =
            serde_json::from_value(finished.result.expect("result")).expect("delivered record");
        assert_eq!(delivered.app, ApprovedPolarApp::Operator);
        assert_eq!(delivered.build_number, "46");
        assert_eq!(delivered.status, DeliveryStatus::Installed);
        assert!(!delivered.app_launched);
        assert_eq!(agent.stored_object_count(), 0);
        assert!(!gateway.locks.held(&polar_lock_key()));

        {
            let seen = raw_params_seen.lock().expect("lock");
            assert_eq!(seen.len(), 2);
            assert_eq!(seen[0]["app"], "operator");
            assert_eq!(seen[1]["app"], "operator");
        }

        // Reconciling the same or older Operator commit returns Idle.
        let again = reconcile_app(
            &gateway,
            ApprovedPolarApp::Operator,
            Some(AGENT_FRESH),
            &inspection,
            false,
            || async { Ok(true) },
        )
        .await
        .expect("reconcile same");
        assert_eq!(again, PolarReconcileOutcome::Idle);
    }

    // 2. Negative path: mismatched `.sha256` sidecar digest fails closed with zero orders dispatched.
    {
        let agent = Agent::new(|_, _| panic!("must not dispatch on bad operator sidecar"));
        let gateway = gateway_with_agent(&app, Arc::clone(&agent)).await;
        rebind_nick_agent(&gateway, &agent, Some(AGENT_FRESH)).await;
        set_nick_capabilities(
            &gateway,
            vec![
                POLAR_CI_ARTIFACT_CAPABILITY.into(),
                POLAR_MULTI_APP_CAPABILITY.into(),
            ],
        );

        let bad_outer = make_outer_operator_ios_zip(
            "operator-0.1.0-ios-arm64-unsigned.zip",
            &inner_zip,
            Some((
                "operator-0.1.0-ios-arm64-unsigned.zip.sha256",
                format!(
                    "{}  operator-0.1.0-ios-arm64-unsigned.zip\n",
                    "0".repeat(64)
                ),
            )),
        );
        let candidate = verified_operator_candidate(COMMIT_OLD, 971, 1);
        let inspection = operator_inspection_for(&[COMMIT_OLD], candidate.clone());
        let input = PolarOperationInput::from_candidate(&candidate, Some(AGENT_FRESH.into()))
            .expect("input");
        let op = operations::record(
            POLAR_HOST,
            kinds::MACOS_POLAR_RELEASE,
            serde_json::to_value(&input).expect("json"),
        )
        .await
        .expect("record");

        let op_id = op.id;
        let finished = operations::run_and_wait(&gateway, op, move |state| {
            run_polar_operation(
                state,
                op_id,
                input,
                fast_backoff(),
                || async { Ok(true) },
                move |_, _, _, _| {
                    let insp = inspection.clone();
                    let cand = candidate.clone();
                    async move { Ok(eligible_revalidation(&insp, &cand)) }
                },
                move |_| {
                    let bad_outer = bad_outer.clone();
                    async move { Ok(write_downloaded_outer_zip(&bad_outer)) }
                },
            )
        })
        .await
        .expect("join");

        assert_eq!(finished.status, Status::Failed);
        assert_eq!(
            finished.error_code.as_deref(),
            Some(error_code::EVIDENCE_INVALID)
        );
        assert!(agent.wire_orders().is_empty());
    }
}

#[laravel::test(app = crate::app::testing)]
async fn operator_and_commander_have_independent_cooldown_debounce_watermarks_and_legacy_rows(
    app: Application,
) {
    record_serving().await;
    let agent = Agent::new(|_, _| panic!("admission test must not dispatch to agent"));
    let gateway = gateway_with_agent(&app, Arc::clone(&agent)).await;
    setup_nick(
        &gateway,
        &agent,
        true,
        Some(AGENT_FRESH),
        Some(AGENT_FRESH),
        Some(AGENT_FRESH),
    )
    .await;
    set_nick_capabilities(
        &gateway,
        vec![
            POLAR_CI_ARTIFACT_CAPABILITY.into(),
            POLAR_MULTI_APP_CAPABILITY.into(),
        ],
    );

    let t0_utc = Utc::now();
    let t0 = tokio::time::Instant::now();

    // Seed a legacy Commander DB row whose `params` JSON has NO `app` key (pre-PR-2 schema).
    let legacy_params = json!({
        "release_id": format!("polar-{COMMIT_OLD}"),
        "source_commit": COMMIT_OLD,
        "ci_run_id": 800,
        "ci_run_attempt": 1,
        "artifact_id": 4800,
        "artifact_name": "apple-signing-verified-commander-ios-arm64-800-1",
        "artifact_size_bytes": 1234,
        "artifact_digest_sha256": UNSIGNED_SHA,
        "target_agent_sha": AGENT_FRESH,
    });
    let mut legacy_op = operations::record(POLAR_HOST, kinds::MACOS_POLAR_RELEASE, legacy_params)
        .await
        .expect("record legacy op");
    legacy_op.status = Status::Succeeded;
    legacy_op.finished_at = Some(t0_utc);
    db::finish_operation(&legacy_op)
        .await
        .expect("finish legacy op");

    // Legacy row counts as Commander's watermark, NOT Operator's.
    assert_eq!(
        settled_watermark_for(ApprovedPolarApp::Commander)
            .await
            .expect("commander watermark")
            .map(|w| w.source_commit),
        Some(COMMIT_OLD.to_owned())
    );
    assert_eq!(
        settled_watermark_for(ApprovedPolarApp::Operator)
            .await
            .expect("operator watermark"),
        None
    );

    let debounce = Mutex::new(PolarDebounceState::default());
    let opts_at = |elapsed_secs: u64| PolarReconcileOptions {
        timing: PolarDeliveryTiming::default(), // 15m cooldown + 2m burst debounce
        force: false,
        now_utc: Some(t0_utc + TimeDelta::seconds(elapsed_secs as i64)),
        now_instant: Some(t0 + Duration::from_secs(elapsed_secs)),
        debounce_state: Some(&debounce),
    };

    // At t=0: Commander has a new commit -> blocked by its 15m post-delivery cooldown.
    let cmd_insp = inspection_for(
        &[COMMIT_NEW, COMMIT_OLD],
        verified_candidate(COMMIT_NEW, 980, 1),
    );
    let cmd_out = reconcile_app_with_options(
        &gateway,
        ApprovedPolarApp::Commander,
        Some(AGENT_FRESH),
        &cmd_insp,
        &opts_at(0),
        || async { Ok(true) },
    )
    .await
    .expect("commander reconcile");
    assert_eq!(
        cmd_out,
        PolarReconcileOutcome::RetryAfter(t0 + Duration::from_secs(15 * 60)),
        "Commander must respect its 15m post-delivery cooldown"
    );

    // At t=0: Operator has its first-ever commit -> NOT blocked by Commander's 15m cooldown,
    // only waits its own 2m burst debounce!
    let op_insp = operator_inspection_for(
        &[COMMIT_NEW],
        verified_operator_candidate(COMMIT_NEW, 981, 1),
    );
    let op_out_0 = reconcile_app_with_options(
        &gateway,
        ApprovedPolarApp::Operator,
        Some(AGENT_FRESH),
        &op_insp,
        &opts_at(0),
        || async { Ok(true) },
    )
    .await
    .expect("operator reconcile t=0");
    assert_eq!(
        op_out_0,
        PolarReconcileOutcome::RetryAfter(t0 + Duration::from_secs(2 * 60)),
        "Operator first install must skip Commander's 15m cooldown and only wait 2m debounce"
    );

    // At t=120s: Operator admits while Commander is still deep inside its 15m cooldown.
    let op_out_120 = reconcile_app_with_options(
        &gateway,
        ApprovedPolarApp::Operator,
        Some(AGENT_FRESH),
        &op_insp,
        &opts_at(120),
        || async { Ok(true) },
    )
    .await
    .expect("operator reconcile t=120");
    let operator_op_id = match op_out_120 {
        PolarReconcileOutcome::Started(id) => id,
        other => panic!("expected Operator Started at t=120s, got {other:?}"),
    };
    assert!(
        open_polar_operation(ApprovedPolarApp::Operator)
            .await
            .expect("open operator")
            .is_some_and(|id| id == operator_op_id)
    );
    assert!(
        open_polar_operation(ApprovedPolarApp::Commander)
            .await
            .expect("open commander")
            .is_none(),
        "open Operator operation must not mask Commander's per-app open-operation lookup"
    );
}

#[laravel::test(app = crate::app::testing)]
async fn operator_requires_multi_app_capability_while_commander_stays_compatible_with_ci_artifact_only(
    app: Application,
) {
    record_serving().await;
    let agent = Agent::new(|_, _| panic!("capability gate test must not dispatch"));
    let gateway = gateway_with_agent(&app, Arc::clone(&agent)).await;
    setup_nick(
        &gateway,
        &agent,
        true,
        Some(AGENT_FRESH),
        Some(AGENT_FRESH),
        Some(AGENT_FRESH),
    )
    .await;

    // Older nick agent advertising only `macos.polar_release.ci_artifact`:
    set_nick_capabilities(&gateway, vec![POLAR_CI_ARTIFACT_CAPABILITY.into()]);
    assert_eq!(
        check_polar_host_ready_for(&gateway, ApprovedPolarApp::Commander, Some(AGENT_FRESH))
            .await
            .expect("commander readiness"),
        PolarHostReadiness::Ready
    );
    match check_polar_host_ready_for(&gateway, ApprovedPolarApp::Operator, Some(AGENT_FRESH))
        .await
        .expect("operator readiness")
    {
        PolarHostReadiness::AgentOutdated(msg) => {
            assert!(
                msg.contains(POLAR_MULTI_APP_CAPABILITY),
                "expected {POLAR_MULTI_APP_CAPABILITY} in message, got {msg:?}"
            );
        }
        other => panic!("expected AgentOutdated for Operator, got {other:?}"),
    }

    // Reconcile for Operator returns Idle without recording an operation while nick lacks multi_app,
    // whereas Commander admits cleanly with only `ci_artifact`.
    let op_insp = operator_inspection_for(
        &[COMMIT_NEW],
        verified_operator_candidate(COMMIT_NEW, 985, 1),
    );
    let out = reconcile_app(
        &gateway,
        ApprovedPolarApp::Operator,
        Some(AGENT_FRESH),
        &op_insp,
        true,
        || async { Ok(true) },
    )
    .await
    .expect("reconcile operator gated");
    assert_eq!(out, PolarReconcileOutcome::Idle);
    assert!(
        open_polar_operation(ApprovedPolarApp::Operator)
            .await
            .expect("open")
            .is_none()
    );

    let cmd_insp = inspection_for(&[COMMIT_NEW], verified_candidate(COMMIT_NEW, 984, 1));
    let cmd_out = reconcile_app(
        &gateway,
        ApprovedPolarApp::Commander,
        Some(AGENT_FRESH),
        &cmd_insp,
        true,
        || async { Ok(true) },
    )
    .await
    .expect("reconcile commander compatible");
    assert!(
        matches!(cmd_out, PolarReconcileOutcome::Started(_)),
        "Commander must admit with ci_artifact capability only, got {cmd_out:?}"
    );

    // Upgraded nick agent advertising both capabilities becomes Ready and admits Operator.
    set_nick_capabilities(
        &gateway,
        vec![
            POLAR_CI_ARTIFACT_CAPABILITY.into(),
            POLAR_MULTI_APP_CAPABILITY.into(),
        ],
    );
    assert_eq!(
        check_polar_host_ready_for(&gateway, ApprovedPolarApp::Operator, Some(AGENT_FRESH))
            .await
            .expect("operator readiness upgraded"),
        PolarHostReadiness::Ready
    );
    let op_upgraded_out = reconcile_app(
        &gateway,
        ApprovedPolarApp::Operator,
        Some(AGENT_FRESH),
        &op_insp,
        true,
        || async { Ok(true) },
    )
    .await
    .expect("reconcile operator upgraded");
    assert!(
        matches!(op_upgraded_out, PolarReconcileOutcome::Started(_)),
        "Operator must admit once nick advertises multi_app capability, got {op_upgraded_out:?}"
    );

    // Commander wire order omits `app` for rolling-upgrade compatibility with older nick agents;
    // Operator wire order always includes `"app": "operator"`.
    let cmd_order = PolarOrder::Deliver {
        app: ApprovedPolarApp::Commander,
        release_id: format!("polar-{COMMIT_NEW}"),
        source_commit: COMMIT_NEW.into(),
        ci_run_id: 1,
        ci_run_attempt: 1,
        build_number: "145".into(),
        unsigned_sha256: sha(UNSIGNED_SHA),
        evidence_sha256: sha(EVIDENCE_SHA),
    };
    let cmd_json = serde_json::to_value(&cmd_order).expect("cmd json");
    assert!(
        cmd_json.get("app").is_none(),
        "Commander wire order must omit `app` for backwards compatibility: {cmd_json}"
    );
    let op_order = PolarOrder::Deliver {
        app: ApprovedPolarApp::Operator,
        release_id: format!("polar-operator-{COMMIT_NEW}"),
        source_commit: COMMIT_NEW.into(),
        ci_run_id: 2,
        ci_run_attempt: 1,
        build_number: "46".into(),
        unsigned_sha256: sha(UNSIGNED_SHA),
        evidence_sha256: sha(EVIDENCE_SHA),
    };
    let op_json = serde_json::to_value(&op_order).expect("op json");
    assert_eq!(op_json["app"], "operator");
}

#[laravel::test(app = crate::app::testing)]
async fn polar_reconcile_futures_stay_stack_compact(app: Application) {
    let gateway = (*state(&app).await).clone();
    let op_insp = operator_inspection_for(
        &[COMMIT_NEW],
        verified_operator_candidate(COMMIT_NEW, 990, 1),
    );
    let opts = PolarReconcileOptions::default();
    let fut = reconcile_app_with_options(
        &gateway,
        ApprovedPolarApp::Operator,
        Some(AGENT_FRESH),
        &op_insp,
        &opts,
        || async { Ok(false) },
    );
    let size = std::mem::size_of_val(&fut);
    assert!(
        size < 1024,
        "reconcile_app_with_options(Operator) future grew too large for small worker stacks: {size} bytes"
    );
    drop(fut);

    let vault_insp =
        vault_inspection_for(&[COMMIT_NEW], verified_vault_candidate(COMMIT_NEW, 991, 1));
    let vault_fut = reconcile_app_with_options(
        &gateway,
        ApprovedPolarApp::Vault,
        Some(AGENT_FRESH),
        &vault_insp,
        &opts,
        || async { Ok(false) },
    );
    let vault_size = std::mem::size_of_val(&vault_fut);
    assert!(
        vault_size < 1024,
        "reconcile_app_with_options(Vault) future grew too large for small worker stacks: {vault_size} bytes"
    );
    drop(vault_fut);
}

fn make_inner_vault_ios_zip() -> Vec<u8> {
    let mut cursor = std::io::Cursor::new(Vec::new());
    {
        let mut writer = zip::ZipWriter::new(&mut cursor);
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored)
            .unix_permissions(0o644);
        writer
            .start_file("Vault.app/Info.plist", opts)
            .expect("start file");
        writer
            .write_all(b"<plist>vault-ios-inner</plist>")
            .expect("write");
        writer.finish().expect("finish");
    }
    cursor.into_inner()
}

fn default_outer_vault_ios_zip() -> Vec<u8> {
    make_outer_operator_ios_zip(
        "vault-0.36.6-ios-arm64-unsigned.zip",
        &make_inner_vault_ios_zip(),
        None,
    )
}

fn verified_vault_candidate(commit: &str, run_id: u64, run_attempt: u32) -> VerifiedCiSigningInput {
    let outer = default_outer_vault_ios_zip();
    let now = Utc::now();
    VerifiedCiSigningInput {
        product: SigningProduct::VaultIos,
        repository: VAULT_REPOSITORY.into(),
        repository_id: 109,
        source_commit: commit.into(),
        workflow_path: SIGNING_WORKFLOW_PATH.into(),
        run_id: run_id as i64,
        run_number: (run_id / 10) as i64,
        run_attempt,
        producer_job_id: 5001,
        producer_job_name: "Apple signing inputs / Build Vault iOS unsigned (ios-arm64)".into(),
        attest_job_id: 5002,
        attest_job_name: "Apple signing inputs / Attest Vault iOS unsigned provenance".into(),
        verify_job_id: 5003,
        verify_job_name: "Apple signing inputs / Verify Vault iOS unsigned provenance".into(),
        checks_verdict_job_id: 6001,
        required_checks_job_id: 6002,
        artifact_id: 8000 + run_id as i64,
        artifact_name: format!("apple-signing-verified-vault-ios-arm64-{run_id}-{run_attempt}"),
        artifact_size_bytes: outer.len() as u64,
        artifact_digest_sha256: sha256_of(&outer),
        artifact_created_at: now - TimeDelta::seconds(30),
        artifact_updated_at: now - TimeDelta::seconds(29),
    }
}

fn vault_inspection_for(
    commits: &[&str],
    candidate: VerifiedCiSigningInput,
) -> Box<SigningInspection> {
    Box::new(SigningInspection {
        branch_head: commits[0].into(),
        main_commits: commits.iter().map(|s| (*s).to_owned()).collect(),
        agent_station: ProductDiscovery::None,
        darwin_technician: ProductDiscovery::None,
        commander: ProductDiscovery::None,
        orbit_app: ProductDiscovery::None,
        remote_control: ProductDiscovery::None,
        commander_ios: ProductDiscovery::None,
        annotator: ProductDiscovery::None,
        operator: ProductDiscovery::None,
        operator_ios: ProductDiscovery::None,
        vault: ProductDiscovery::None,
        vault_ios: ProductDiscovery::Candidate(candidate),
    })
}

#[laravel::test(app = crate::app::testing)]
async fn vault_ios_prepare_and_deliver_verifies_two_entry_outer_zip_and_gates_multi_app(
    app: Application,
) {
    record_serving().await;
    change(Change::Enable).await.expect("enable");

    let inner_zip = make_inner_vault_ios_zip();
    let expected_inner_sha = sha256_of(&inner_zip);
    let outer_zip =
        make_outer_operator_ios_zip("vault-0.36.6-ios-arm64-unsigned.zip", &inner_zip, None);

    // 1. Happy path: exact 2-entry outer ZIP (vault-<ver>-ios-arm64-unsigned.zip + .sha256)
    //    prepares, stages, delivers, and settles watermark under `auto:vault-ios-arm64:<commit>`.
    {
        let raw_params_seen: Arc<Mutex<Vec<Value>>> = Arc::default();
        let raw_params_cb = Arc::clone(&raw_params_seen);
        let agent = Agent::new(move |kind, params| {
            assert_eq!(kind, action::MACOS_POLAR_RELEASE);
            raw_params_cb.lock().expect("lock").push(params.clone());
            let order: PolarOrder =
                serde_json::from_value(params.clone()).expect("valid PolarOrder");
            order.validate().expect("order invariants");
            assert_eq!(order.app(), ApprovedPolarApp::Vault);
            match &order {
                PolarOrder::Prepare {
                    release_id, input, ..
                } => {
                    assert_eq!(release_id, &format!("polar-vault-{COMMIT_NEW}"));
                    assert_eq!(input.sha256, expected_inner_sha);
                    Ok(ok_prepare_receipt(&order, "140"))
                }
                PolarOrder::Deliver { build_number, .. } => {
                    assert_eq!(build_number, "140");
                    Ok(ok_deliver_receipt(&order, "140", DeliveryStatus::Installed))
                }
            }
        });
        let gateway = gateway_with_agent(&app, Arc::clone(&agent)).await;
        setup_nick(
            &gateway,
            &agent,
            true,
            Some(AGENT_FRESH),
            Some(AGENT_FRESH),
            Some(AGENT_FRESH),
        )
        .await;
        set_nick_capabilities(
            &gateway,
            vec![
                POLAR_CI_ARTIFACT_CAPABILITY.into(),
                POLAR_MULTI_APP_CAPABILITY.into(),
            ],
        );

        let candidate = verified_vault_candidate(COMMIT_NEW, 890, 1);
        let inspection = vault_inspection_for(&[COMMIT_NEW, COMMIT_OLD], candidate.clone());
        let input = PolarOperationInput::from_candidate(&candidate, Some(AGENT_FRESH.into()))
            .expect("vault input");
        assert_eq!(input.app, ApprovedPolarApp::Vault);
        assert_eq!(
            input.idempotency_key,
            format!("auto:vault-ios-arm64:{COMMIT_NEW}")
        );
        let hub = hub_caller(&gateway).await.expect("hub");
        let op = operations::record(
            POLAR_HOST,
            kinds::MACOS_POLAR_RELEASE,
            serde_json::to_value(&input).expect("json"),
        )
        .await
        .expect("record");
        idb::store(
            &NewRecord {
                caller: &hub.idempotency_scope,
                scope: action::MACOS_POLAR_RELEASE,
                key: &idempotency_key_for(ApprovedPolarApp::Vault, COMMIT_NEW),
                fingerprint: &format!("polar-vault:{COMMIT_NEW}"),
                secret_verifier: None,
                operation_id: op.id,
            },
            Utc::now(),
        )
        .await
        .expect("store idb");

        let insp_for_reval = inspection.clone();
        let cand_for_reval = candidate.clone();
        let outer_for_dl = outer_zip.clone();
        let finished = operations::run_and_wait(&gateway, op.clone(), move |state| {
            run_polar_operation(
                state,
                op.id,
                input,
                fast_backoff(),
                || async { Ok(true) },
                move |_commit, _run_id, _attempt, _artifact_id| {
                    let insp = insp_for_reval.clone();
                    let cand = cand_for_reval.clone();
                    async move { Ok(eligible_revalidation(&insp, &cand)) }
                },
                move |_cand| {
                    let bytes = outer_for_dl.clone();
                    async move { Ok(write_downloaded_outer_zip(&bytes)) }
                },
            )
        })
        .await
        .expect("vault polar operation join");

        assert_eq!(finished.status, Status::Succeeded, "{finished:?}");
        let delivered: DeliveredStepRecord =
            serde_json::from_value(finished.result.expect("result")).expect("delivered record");
        assert_eq!(delivered.app, ApprovedPolarApp::Vault);
        assert_eq!(delivered.build_number, "140");
        assert_eq!(delivered.status, DeliveryStatus::Installed);
        assert!(!delivered.app_launched);

        let wm = settled_watermark_for(ApprovedPolarApp::Vault)
            .await
            .expect("vault watermark")
            .expect("vault watermark present");
        assert_eq!(wm.source_commit, COMMIT_NEW);
        assert_eq!(wm.run_id, 890);
        assert_eq!(wm.run_attempt, 1);

        let seen = raw_params_seen.lock().expect("lock");
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0]["app"], "vault");
        assert_eq!(seen[1]["app"], "vault");

        let bad_sidecar = make_outer_operator_ios_zip(
            "vault-0.36.6-ios-arm64-unsigned.zip",
            &inner_zip,
            Some((
                "vault-0.36.6-ios-arm64-unsigned.zip.sha256",
                format!("{}  vault-0.36.6-ios-arm64-unsigned.zip\n", "0".repeat(64)),
            )),
        );
        let bad_file = write_downloaded_outer_zip(&bad_sidecar);
        assert!(
            extract_ios_unsigned_zip(ApprovedPolarApp::Vault, bad_file.file.path()).is_err(),
            "corrupt Vault .sha256 sidecar must be rejected"
        );
        let wrong_prefix =
            make_outer_operator_ios_zip("operator-0.36.6-ios-arm64-unsigned.zip", &inner_zip, None);
        let wrong_prefix_file = write_downloaded_outer_zip(&wrong_prefix);
        assert!(
            extract_ios_unsigned_zip(ApprovedPolarApp::Vault, wrong_prefix_file.file.path())
                .is_err(),
            "operator-prefixed ZIP must be rejected for Vault"
        );
    }

    // 2. Rolling-upgrade capability gate: Vault requires `macos.polar_release.multi_app`.
    let agent = Agent::new(move |_kind, _params| unreachable!());
    let gateway = gateway_with_agent(&app, Arc::clone(&agent)).await;
    rebind_nick_agent(&gateway, &agent, Some(AGENT_FRESH)).await;
    set_nick_capabilities(&gateway, vec![POLAR_CI_ARTIFACT_CAPABILITY.into()]);
    assert!(matches!(
        check_polar_host_ready_for(&gateway, ApprovedPolarApp::Vault, Some(AGENT_FRESH))
            .await
            .expect("vault readiness"),
        PolarHostReadiness::AgentOutdated(msg) if msg.contains(POLAR_MULTI_APP_CAPABILITY)
    ));
    set_nick_capabilities(
        &gateway,
        vec![
            POLAR_CI_ARTIFACT_CAPABILITY.into(),
            POLAR_MULTI_APP_CAPABILITY.into(),
        ],
    );
    assert_eq!(
        check_polar_host_ready_for(&gateway, ApprovedPolarApp::Vault, Some(AGENT_FRESH))
            .await
            .expect("vault readiness upgraded"),
        PolarHostReadiness::Ready
    );
}
