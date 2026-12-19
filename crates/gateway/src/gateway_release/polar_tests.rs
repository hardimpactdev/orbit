use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use std::time::Duration;

use chrono::Utc;
use laravel::Application;
use orbit_gateway_core::db::{self, Status, idempotency as idb, tools};
use orbit_gateway_core::macos_signing::hub_caller;
use orbit_gateway_core::operations;
use orbit_proto::action;
use orbit_proto::macos_signing::Sha256Hex;
use orbit_proto::polar_release::{
    APPROVED_REPOSITORY, DeliveryStatus, POLAR_HOST, PolarOrder, PolarReceipt, error_code,
};
use serde_json::{Value, json};

use super::*;
use crate::api::tests::{record_serving, state};
use crate::bus::{Bus, fake::Agent};
use crate::gateway_release::automation::{self, Change, change};
use crate::github::release::polar::{
    POLAR_WORKFLOW_PATH, PolarDiscovery, PolarInspection, PolarRevalidation, VerifiedPolarRelease,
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

fn verified_candidate(commit: &str, run_id: u64, run_attempt: u32) -> VerifiedPolarRelease {
    VerifiedPolarRelease {
        repository: APPROVED_REPOSITORY.into(),
        repository_id: 42,
        source_commit: commit.into(),
        workflow_path: POLAR_WORKFLOW_PATH.into(),
        run_id,
        run_number: run_id / 10,
        run_attempt,
        checks_verdict_job_id: 2001,
        required_checks_job_id: 2002,
    }
}

fn inspection_for(commits: &[&str], candidate: VerifiedPolarRelease) -> PolarInspection {
    PolarInspection {
        branch_head: commits[0].into(),
        main_commits: commits.iter().map(|s| (*s).to_owned()).collect(),
        discovery: PolarDiscovery::Candidate(candidate),
    }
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
    }
}

fn ok_prepare_receipt(order: &PolarOrder, build: &str) -> Value {
    serde_json::to_value(PolarReceipt::Prepared {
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
    let finished = operations::run_and_wait(&gateway, op.clone(), move |state| {
        run_polar_operation(
            state,
            op.id,
            input,
            fast_backoff(),
            || async { Ok(true) },
            move |_, _, _| {
                let insp = insp.clone();
                async move { Ok(PolarRevalidation::Eligible(insp)) }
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
    assert!(open_polar_operation().await.expect("open").is_none());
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
    let finished = operations::run_and_wait(&gateway, op.clone(), move |state| {
        run_polar_operation(
            state,
            op.id,
            input,
            fast_backoff(),
            || async { Ok(true) },
            move |_, _, _| {
                let n = calls.fetch_add(1, Ordering::SeqCst);
                let insp_old = insp_old.clone();
                let insp_new = insp_new.clone();
                async move {
                    if n == 0 {
                        // Eligible before prepare.
                        Ok(PolarRevalidation::Eligible(insp_old))
                    } else {
                        // Newer verified Polar commit landed before deliver!
                        Ok(PolarRevalidation::Superseded {
                            newer_commit: COMMIT_NEW.into(),
                            inspection: insp_new,
                        })
                    }
                }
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
        let mut hb = orbit_gateway_core::presence::test_beat(POLAR_HOST);
        hb.seal_key = seal_key;
        hb.runtime_version = Some(AGENT_FRESH.into());
        gw_wake.presence.test_put(hb, Utc::now());
    });

    let saw_transient_steps = Arc::new(AtomicBool::new(false));
    let saw_steps_flag = Arc::clone(&saw_transient_steps);
    let finished = operations::run_and_wait(&gateway, op, move |state| {
        run_polar_operation(
            state,
            op_id,
            input,
            fast_backoff(),
            || async { Ok(true) },
            move |_, _, _| {
                let insp = inspection.clone();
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
                    Ok(PolarRevalidation::Eligible(insp))
                }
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
    let finished = operations::run_and_wait(&gateway, op, move |state| {
        run_polar_operation(
            state,
            op_id,
            input,
            fast_backoff(),
            || async { Ok(true) },
            move |_, _, _| {
                let insp = inspection.clone();
                async move { Ok(PolarRevalidation::Eligible(insp)) }
            },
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
    let finished = operations::run_and_wait(&gateway, op, move |state| {
        run_polar_operation(
            state,
            op_id,
            input,
            fast_backoff(),
            || async { Ok(true) },
            move |_, _, _| {
                let insp = insp.clone();
                async move { Ok(PolarRevalidation::Eligible(insp)) }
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
    let finished = operations::run_and_wait(&gateway, op, move |state| {
        run_polar_operation(
            state,
            op_id,
            input,
            fast_backoff(),
            || async { Ok(true) },
            move |_, _, _| {
                let n = reval_counter.fetch_add(1, Ordering::SeqCst);
                if n >= 1 {
                    // After the 1st uncertain timeout, release hold so the replay receives the
                    // journaled receipt from nick without re-executing.
                    agent_release.hold(false);
                }
                let insp = inspection.clone();
                async move { Ok(PolarRevalidation::Eligible(insp)) }
            },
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
    let finished = operations::run_and_wait(&gateway, op, move |state| {
        run_polar_operation(
            state,
            op_id,
            input,
            fast_backoff(),
            || async { Ok(true) },
            move |_, _, _| {
                let insp = inspection.clone();
                async move { Ok(PolarRevalidation::Eligible(insp)) }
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

    let finished = operations::run_and_wait(&gateway, op, move |state| {
        run_polar_operation(
            state,
            op_id,
            input,
            fast_backoff(),
            || async { Ok(true) },
            move |_, _, _| {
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
                async move { Ok(PolarRevalidation::Eligible(insp)) }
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
    let finished = operations::run_and_wait(&gateway, op, move |state| {
        run_polar_operation(
            state,
            op_id,
            input,
            fast_backoff(),
            || async { Ok(true) },
            move |_, _, _| {
                let insp = inspection.clone();
                async move { Ok(PolarRevalidation::Eligible(insp)) }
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
        let finished = operations::run_and_wait(&gateway, op, move |state| {
            run_polar_operation(
                state,
                op_id,
                input,
                fast_backoff(),
                || async { Ok(true) },
                move |_, _, _| {
                    let insp = inspection.clone();
                    async move { Ok(PolarRevalidation::Eligible(insp)) }
                },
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
        open_polar_operation().await.expect("open").is_none(),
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
    assert!(open_polar_operation().await.expect("open").is_none());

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
        let handle = laravel::task::spawn(async move {
            operations::run_and_wait(&gw, op, move |state| async move {
                run_polar_operation_with_wake(
                    state,
                    op_id,
                    input,
                    backoff,
                    &wake_job,
                    || async { Ok(true) },
                    move |_, _, _| {
                        if prep_for_reval.load(Ordering::SeqCst) >= 1 {
                            reval_notify.notify_one();
                        }
                        let insp = inspection.clone();
                        async move { Ok(PolarRevalidation::Eligible(insp)) }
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
        let handle = laravel::task::spawn(async move {
            operations::run_and_wait(&gw, op, move |state| async move {
                run_polar_operation_with_wake(
                    state,
                    op_id,
                    input,
                    backoff,
                    &wake_job,
                    || async { Ok(true) },
                    move |_, _, _| {
                        let insp = inspection.clone();
                        async move { Ok(PolarRevalidation::Eligible(insp)) }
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
        let handle = laravel::task::spawn(async move {
            operations::run_and_wait(&gw, op, move |state| async move {
                run_polar_operation_with_wake(
                    state,
                    op_id,
                    input,
                    backoff,
                    &wake_job,
                    || async { Ok(true) },
                    move |_, _, _| {
                        let is_superseded = superseded_flag.load(Ordering::SeqCst);
                        if prep_for_reval.load(Ordering::SeqCst) >= 1 && !is_superseded {
                            reval_notify.notify_one();
                        }
                        let insp_old = insp_old.clone();
                        let insp_new = insp_new.clone();
                        async move {
                            if is_superseded {
                                Ok(PolarRevalidation::Superseded {
                                    newer_commit: COMMIT_NEW.into(),
                                    inspection: insp_new,
                                })
                            } else {
                                Ok(PolarRevalidation::Eligible(insp_old))
                            }
                        }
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
        let handle = laravel::task::spawn(async move {
            operations::run_and_wait(&gw, op, move |state| async move {
                run_polar_operation_with_wake(
                    state,
                    op_id,
                    input,
                    backoff,
                    &wake_job,
                    || async { Ok(true) },
                    move |_, _, _| {
                        if prep_for_reval.load(Ordering::SeqCst) >= 1 {
                            reval_notify.notify_one();
                        }
                        let insp = inspection.clone();
                        async move { Ok(PolarRevalidation::Eligible(insp)) }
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
