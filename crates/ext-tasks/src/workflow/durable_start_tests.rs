//! The first turn of a start is durable: binding the task's Instance and saving the implementer's first turn commit
//! together, a restart after that commit resends the turn, a task left without a workflow is flagged, and every
//! `tasks.*` Operation records the task it runs for.

use std::{sync::Arc, time::Duration};

use chrono::Utc;
use laravel::Application;
use serde_json::json;

use super::{
    wake_tests::{INSTANCE, NAME, app, edit, fake, interactive_idle},
    *,
};

/// A top-level `status` task of Project 1 with its reserved Instance name, and no workflow.
pub(super) async fn task(status: &str, name: &str) -> i64 {
    tasks_store::sql(
        "INSERT OR IGNORE INTO projects (id, name, slug, code, source_access)
         VALUES (1, 'p', 'p', 'PPP', 'github_app')",
    )
    .unwrap()
    .statement()
    .await
    .unwrap();
    let id = tasks_store::insert(
        &tasks_store::New {
            parent: None,
            objectives: Some(&[crate::objective::review("look","Check totals.")]),
            project_id: 1,
            title: "Work",
            brief: "## Problem\n- Fix checkout\n## Expected outcome\n- Works\n## Guardrails\n- Keep cart\n## Proof\n- Check totals",
            status,
            issue: None,
            runner: None,
            mode: None,
            owner: None,
            ready_at: None,
        },
        Utc::now(),
    )
    .await
    .unwrap();
    tasks_store::reserve_instance(id, name).await.unwrap();
    crate::brief_review::record(id, Utc::now()).await.unwrap();
    id
}

/// The saved request ID of the task's pending first turn, with its prompt.
async fn pending(task: i64) -> (Uuid, String) {
    let workflow = store::workflow(task)
        .await
        .unwrap()
        .expect("a saved workflow");
    match workflow.step {
        Step::Agent(ActiveAgent {
            turn:
                Turn::Pending {
                    request_id,
                    prompt: Some(prompt),
                    ..
                },
            ..
        }) => (request_id, prompt),
        _ => panic!("expected a pending first turn"),
    }
}

#[laravel::test(app = app)]
async fn queued_task_edit_restart_after_binding_resends_the_edited_first_turn(_app: Application) {
    let fake = fake("awake").await;
    let host = fake.host();
    let id = task("todo", NAME).await;

    tasks_store::release_reservation(id).await.unwrap();
    crate::lifecycle::record_start_request(id).await.unwrap();
    let edited = tasks::update(id, &json!({"title":"Corrected checkout"}))
        .await
        .unwrap();
    assert_eq!(edited["brief_review"]["state"], "pending");
    tasks_store::reserve_queued(id).await.unwrap();

    // The copy is ready and bound; the Hub stops before it hands the first turn to Conn.
    crate::lifecycle::bind_claimed(id, INSTANCE).await.unwrap();
    let group = tasks::find(id).await.unwrap();
    assert_eq!(group.status, "running");
    assert!(group.attention.is_none());
    let (request_id, prompt) = pending(id).await;
    assert!(prompt.contains("Implement the requested work."), "{prompt}");
    assert!(prompt.contains("Corrected checkout"));
    assert!(!fake.calls().contains(&"task_turn"));

    // The Hub's start reconciles: the saved turn goes out once, under its saved request ID.
    reconcile(&host).await.unwrap();
    crate::lifecycle::flag_stranded(&*host).await.unwrap();
    assert_eq!(*fake.request_ids.lock().unwrap(), [request_id]);
    // Dispatch adds only the receipt handoff to the saved prompt.
    let sent = fake.prompts.lock().unwrap().clone();
    assert_eq!(sent.len(), 1);
    assert!(sent[0].starts_with(&prompt), "{}", sent[0]);
    let workflow = store::workflow(id).await.unwrap().unwrap();
    assert!(matches!(
        workflow.step,
        Step::Agent(ActiveAgent {
            turn: Turn::Accepted { .. },
            ..
        })
    ));
    assert!(tasks::find(id).await.unwrap().attention.is_none());
}

#[laravel::test(app = app)]
async fn a_running_task_with_an_instance_and_no_workflow_is_flagged_and_task_start_queues_its_turn(
    _app: Application,
) {
    let fake = fake("awake").await;
    let host = fake.host();
    // Stranded before binding and saving shared one transaction: running, bound, no workflow.
    let stranded = task("todo", NAME).await;
    tasks_store::provisioned(stranded, INSTANCE, Utc::now())
        .await
        .unwrap();
    // A normal running task with its workflow.
    let normal = task("todo", "task-2-copy").await;
    crate::lifecycle::bind_claimed(normal, INSTANCE + 1)
        .await
        .unwrap();
    store::save(normal, &{
        let mut workflow = store::workflow(normal).await.unwrap().unwrap();
        if let Step::Agent(active) = &mut workflow.step {
            active.turn = Turn::Accepted {
                run_id: "run-1".into(),
                requests: Vec::new(),
                terminal: false,
                ended: false,
                later: Vec::new(),
                accepted_at: None,
                last_progress_at: None,
                baseline_progress: None,
                progress: None,
                checkpoint: None,
                ended_at: None,
                unreachable: false,
            };
        }
        workflow
    })
    .await
    .unwrap();
    // A bound task past its first turn that holds no workflow is never one a cut-off start left: binding sets `running`.
    let waiting = task("todo", "task-3-copy").await;
    tasks_store::provisioned(waiting, INSTANCE + 2, Utc::now())
        .await
        .unwrap();
    tasks_store::sql("UPDATE tasks SET status = 'waiting_for_review' WHERE id = ?1")
        .unwrap()
        .bind(waiting)
        .statement()
        .await
        .unwrap();
    assert_eq!(tasks_store::stranded().await.unwrap(), [stranded]);

    crate::lifecycle::flag_stranded(&*host).await.unwrap();
    let flagged = tasks::find(stranded).await.unwrap().attention.unwrap();
    assert_eq!(flagged.reason, AttentionReason::TurnFailed);
    assert_eq!(flagged.message.as_deref(), Some(crate::lifecycle::STRANDED));
    turn_failures::assert_causes(stranded, &[("dispatch_failed", None)]).await;
    assert!(tasks::find(normal).await.unwrap().attention.is_none());
    assert!(tasks::find(waiting).await.unwrap().attention.is_none());
    // Flagged once: it is no longer listed.
    assert_eq!(tasks_store::stranded().await.unwrap(), Vec::<i64>::new());

    // `task:start` queues and sends the first turn; its acceptance clears the flag.
    start_claimed(&host, stranded).await.unwrap();
    let (prompts, request_ids) = (
        fake.prompts.lock().unwrap().clone(),
        fake.request_ids.lock().unwrap().len(),
    );
    assert_eq!(request_ids, 1);
    assert!(prompts[0].contains("Implement the requested work."));
    assert!(tasks::find(stranded).await.unwrap().attention.is_none());
}

#[laravel::test(app = app)]
async fn task_start_records_the_task_id_as_its_operation_input(_app: Application) {
    let fake = fake("awake").await;
    let host: Arc<dyn Host> = fake.host();
    let id = task("todo", NAME).await;

    crate::lifecycle::start(Arc::clone(&host), id, crate::lifecycle::Start::default())
        .await
        .unwrap();
    let [(operation, kind, input)] = &fake.operation_inputs()[..] else {
        panic!("expected one Operation");
    };
    assert_eq!(kind, "tasks.provision");
    assert_eq!(*input, json!({ "task_id": id }));
    // Core refuses the clone here; the Operation fails with that refusal.
    let settled = fake.settle(*operation).await.unwrap();
    assert_eq!(settled.status, OperationStatus::Failed);
}

/// The AI Router is set up, so a task Instance on a Linux app-dev node needs its own Hub-issued credential.
async fn ai_router_configured() {
    tasks_store::sql("INSERT INTO ai_router_setups (id, client_key) VALUES (1, 'sealed')")
        .unwrap()
        .statement()
        .await
        .unwrap();
}

/// Issues Instance `id` its credential as its node's first fetch does.
async fn issue(host: &dyn Host, id: i64) {
    let decision = orbit_ext_ai_router::InstanceCredentials::fetch(host, "dev", id)
        .await
        .unwrap();
    let decision = format!("{decision:?}");
    assert!(decision.starts_with("Issued"), "{decision}");
    assert!(decision.contains("guarded: false"), "{decision}");
}

async fn credentials_sql(statement: &'static str) {
    tasks_store::sql(statement)
        .unwrap()
        .statement()
        .await
        .unwrap();
}

/// A bound task whose pending first turn waits for its Instance's credential, and the turn's saved request ID.
async fn bound() -> (i64, Uuid) {
    let id = task("todo", NAME).await;
    crate::lifecycle::bind_claimed(id, INSTANCE).await.unwrap();
    (id, pending(id).await.0)
}

/// The turn was refused before it reached Conn: it stays pending under its request ID, flagged with `reason`.
async fn held(fake: &wake_tests::Fake, id: i64, request_id: Uuid, reason: &str) {
    assert!(!fake.calls().contains(&"task_turn"), "{:?}", fake.calls());
    assert_eq!(pending(id).await.0, request_id);
    let attention = tasks::find(id).await.unwrap().attention.expect("flagged");
    assert_eq!(attention.reason, AttentionReason::TurnFailed);
    let message = attention.message.unwrap();
    assert!(message.starts_with(reason), "{message}");
    assert!(
        message.contains(&format!("Instance {INSTANCE}")),
        "{message}"
    );
}

#[laravel::test(app = app)]
async fn a_first_turn_waits_for_the_instance_credential_and_its_retry_sends_it(_app: Application) {
    let fake = fake("awake").await;
    let host = fake.host();
    ai_router_configured().await;
    let (id, request_id) = bound().await;
    // An earlier Hub left a guarded record before the node fetched a credential.
    credentials_sql(
        "INSERT INTO ai_router_instance_credentials (instance_id, guarded, updated_at) VALUES (41, 1, 'now')",
    )
    .await;

    // A restart recovers the saved first turn, which is refused before it reaches Conn:
    // automated dispatch waits for `TurnDispatch` retries without flagging `turn_failed` or
    // recording a `stopped` failure row.
    reconcile(&host).await.unwrap();
    assert!(!fake.calls().contains(&"task_turn"), "{:?}", fake.calls());
    assert_eq!(pending(id).await.0, request_id);
    assert!(tasks::find(id).await.unwrap().attention.is_none());
    turn_failures::assert_causes(id, &[]).await;
    // A node that fetches the credential later fixes it: the automatic retry is due.
    assert!(
        crate::retries::get(id, crate::retries::RetryKind::TurnDispatch)
            .await
            .unwrap()
            .is_some()
    );

    issue(&*host, INSTANCE).await;
    crate::retries::tick_at(&host, Utc::now() + chrono::TimeDelta::days(1))
        .await
        .unwrap();
    assert_eq!(*fake.request_ids.lock().unwrap(), [request_id]);
    assert!(tasks::find(id).await.unwrap().attention.is_none());
    turn_failures::assert_causes(id, &[]).await;
}

#[laravel::test(app = app)]
async fn a_missing_instance_credential_flags_turn_failed_once_dispatch_retries_exhaust(
    _app: Application,
) {
    let fake = fake("awake").await;
    let host = fake.host();
    ai_router_configured().await;
    let (id, request_id) = bound().await;
    credentials_sql(
        "INSERT INTO ai_router_instance_credentials (instance_id, guarded, updated_at) VALUES (41, 1, 'now')",
    )
    .await;

    reconcile(&host).await.unwrap();
    assert!(tasks::find(id).await.unwrap().attention.is_none());
    turn_failures::assert_causes(id, &[]).await;

    let max = crate::retries::RetryKind::TurnDispatch
        .policy()
        .max_attempts;
    for step in 1..=max {
        crate::retries::tick_at(&host, Utc::now() + chrono::TimeDelta::days(i64::from(step)))
            .await
            .unwrap();
    }
    held(&fake, id, request_id, "credential_missing ").await;
    turn_failures::assert_causes(id, &[("dispatch_failed", Some("credential_missing"))]).await;
    let message = turn_failed(id).await;
    assert!(
        message.ends_with(&format!(
            "Use task:start to retry the agent prompt. {}",
            crate::retries::EXHAUSTED
        )),
        "{message}"
    );
    assert!(
        crate::retries::get(id, crate::retries::RetryKind::TurnDispatch)
            .await
            .unwrap()
            .is_none()
    );
}

#[laravel::test(app = app)]
async fn a_revoked_credential_holds_the_first_turn_until_an_operator_reissues_it(
    _app: Application,
) {
    let fake = fake("awake").await;
    let host = fake.host();
    ai_router_configured().await;
    let (id, request_id) = bound().await;
    issue(&*host, INSTANCE).await;
    orbit_ext_ai_router::InstanceCredentials::revoke(&*host, INSTANCE)
        .await
        .unwrap();

    let refused = dispatch_inner(&*host, Some(&host), id, None)
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(refused.code, "ai_router.credential_revoked");
    held(&fake, id, request_id, "credential_revoked ").await;
    turn_failures::assert_causes(id, &[("auth_failed", Some("credential_revoked"))]).await;
    assert!(
        turn_failed(id)
            .await
            .ends_with("Use task:start to retry the agent prompt.")
    );
    // No wait restores a revoked credential, and the dispatch never reissued it.
    assert!(
        crate::retries::get(id, crate::retries::RetryKind::TurnDispatch)
            .await
            .unwrap()
            .is_none()
    );
    let revoked: Option<String> = tasks_store::sql(
        "SELECT credential FROM ai_router_instance_credentials WHERE instance_id = 41 AND revoked_at IS NOT NULL",
    )
    .unwrap()
    .scalar()
    .await
    .unwrap()
    .flatten();
    assert!(revoked.is_none());

    // Once an operator reissues it, task:start sends the saved turn.
    orbit_ext_ai_router::InstanceCredentials::reissue(&*host, INSTANCE)
        .await
        .unwrap();
    start_claimed(&host, id).await.unwrap();
    assert_eq!(*fake.request_ids.lock().unwrap(), [request_id]);
    assert!(tasks::find(id).await.unwrap().attention.is_none());
}

#[laravel::test(app = app)]
async fn an_instance_holding_another_instances_credential_cannot_dispatch(_app: Application) {
    let fake = fake("awake").await;
    let host = fake.host();
    ai_router_configured().await;
    let (id, request_id) = bound().await;
    // The task Instance's record holds its source's credential, as a copy that kept it would.
    issue(&*host, INSTANCE + 1).await;
    credentials_sql(
        "UPDATE ai_router_instance_credentials SET instance_id = 41 WHERE instance_id = 42",
    )
    .await;

    let refused = dispatch_inner(&*host, Some(&host), id, None)
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(refused.code, "ai_router.credential_mismatch");
    held(&fake, id, request_id, "credential_mismatch ").await;
    assert!(
        crate::retries::get(id, crate::retries::RetryKind::TurnDispatch)
            .await
            .unwrap()
            .is_none()
    );
}

#[laravel::test(app = app)]
async fn a_task_instance_with_its_own_credential_dispatches_its_first_turn(_app: Application) {
    let fake = fake("awake").await;
    let host = fake.host();
    ai_router_configured().await;
    let (id, request_id) = bound().await;
    issue(&*host, INSTANCE).await;

    dispatch_with_host(&host, id).await.unwrap();
    assert_eq!(*fake.request_ids.lock().unwrap(), [request_id]);
    assert!(tasks::find(id).await.unwrap().attention.is_none());
}

/// An earlier Hub tagged every task Instance as guarded. The Instance holds its own credential, so its turn goes out.
#[laravel::test(app = app)]
async fn a_credential_an_earlier_hub_tagged_as_guarded_dispatches(_app: Application) {
    let fake = fake("awake").await;
    let host = fake.host();
    ai_router_configured().await;
    let (id, request_id) = bound().await;
    issue(&*host, INSTANCE).await;
    credentials_sql("UPDATE ai_router_instance_credentials SET guarded = 1 WHERE instance_id = 41")
        .await;
    issue(&*host, INSTANCE).await;

    dispatch_with_host(&host, id).await.unwrap();
    assert_eq!(*fake.request_ids.lock().unwrap(), [request_id]);
    assert!(tasks::find(id).await.unwrap().attention.is_none());
}

/// The task's `turn_failed` message.
async fn turn_failed(id: i64) -> String {
    let attention = tasks::find(id).await.unwrap().attention.expect("flagged");
    assert_eq!(attention.reason, AttentionReason::TurnFailed);
    attention.message.unwrap()
}

#[laravel::test(app = app)]
async fn a_follow_up_turn_refused_for_its_credential_is_sent_by_replaying_task_turn(
    _app: Application,
) {
    let fake = fake("awake").await;
    let host = fake.host();
    ai_router_configured().await;
    let group = interactive_idle().await;
    let request = Uuid::new_v4();

    // No credential yet: the follow-up's prompt is not saved, so no automatic retry or task:start sends it.
    let refused = interactive_turn(&host, group.id, edit(request))
        .await
        .unwrap_err();
    assert_eq!(refused.code, "ai_router.credential_missing");
    let message = turn_failed(group.id).await;
    assert!(message.starts_with("credential_missing "), "{message}");
    assert!(
        message.ends_with("Replay task:turn with the same request_id and prompt to send the turn."),
        "{message}"
    );
    assert!(!message.contains("task:start"), "{message}");
    assert!(!message.contains("automatically"), "{message}");
    assert!(
        crate::retries::get(group.id, crate::retries::RetryKind::TurnDispatch)
            .await
            .unwrap()
            .is_none()
    );

    // Revoked: still the replay, never task:start.
    issue(&*host, INSTANCE).await;
    orbit_ext_ai_router::InstanceCredentials::revoke(&*host, INSTANCE)
        .await
        .unwrap();
    let refused = interactive_turn(&host, group.id, edit(request))
        .await
        .unwrap_err();
    assert_eq!(refused.code, "ai_router.credential_revoked");
    let message = turn_failed(group.id).await;
    assert!(message.starts_with("credential_revoked "), "{message}");
    assert!(
        message.ends_with("Replay task:turn with the same request_id and prompt to send the turn."),
        "{message}"
    );
    assert!(!fake.calls().contains(&"task_turn"), "{:?}", fake.calls());

    // Once an operator reissues it, the replay sends the same turn.
    orbit_ext_ai_router::InstanceCredentials::reissue(&*host, INSTANCE)
        .await
        .unwrap();
    let outcome = interactive_turn(&host, group.id, edit(request))
        .await
        .unwrap();
    assert_eq!(outcome.request_id, request);
    assert_eq!(*fake.request_ids.lock().unwrap(), [request]);
    assert!(fake.prompts.lock().unwrap()[0].starts_with("PROOF-EDIT-B"));
}

async fn queued_task() -> i64 {
    let id = task("todo", NAME).await;
    tasks_store::request_start(id, Utc::now()).await.unwrap();
    id
}

#[laravel::test(app = app)]
async fn queued_task_edit_final_fence_rechecks_lint_before_first_turn(_app: Application) {
    let _fake = fake("awake").await;
    let id = queued_task().await;
    // Admission passes without a verdict.
    let group = tasks::find(id).await.unwrap();
    crate::lifecycle::check_start(&group, None).await.unwrap();
    let read = crate::brief_review::state(id)
        .await
        .unwrap()
        .version
        .unwrap();

    // Simulate a changed snapshot between admission and binding.
    let mut changed = group.clone();
    changed.title = "Renamed".into();
    tasks_store::save(&changed, Utc::now()).await.unwrap();
    crate::brief_review::record(id, Utc::now()).await.unwrap();
    let review = crate::brief_review::state(id).await.unwrap();
    assert_eq!((review.version, review.approved()), (Some(read + 1), false));

    // A malformed saved task cannot bind or retry.
    let original = tasks::find(id).await.unwrap();
    tasks_store::sql("UPDATE tasks SET brief='invalid' WHERE id=?1")
        .unwrap()
        .bind(id)
        .statement()
        .await
        .unwrap();
    let refused = crate::lifecycle::bind_claimed(id, INSTANCE)
        .await
        .unwrap_err();
    assert_eq!((refused.status, refused.code), (422, "tasks.brief_invalid"));
    let group = tasks::find(id).await.unwrap();
    assert_eq!(group.status, "todo");
    assert!(group.started_at.is_none());
    assert_eq!(
        tasks_store::task_instance(id)
            .await
            .unwrap()
            .unwrap()
            .instance_id,
        None
    );
    assert!(store::workflow(id).await.unwrap().is_none());
    assert_eq!(
        crate::lifecycle::check_start(&group, None)
            .await
            .unwrap_err()
            .code,
        "tasks.brief_invalid"
    );
    tasks_store::save(&original, Utc::now()).await.unwrap();
    let stale = crate::brief_review::submit(
        id,
        crate::brief_review::VerdictSubmission {
            version: read,
            verdict: crate::brief_review::BriefVerdict::Approved,
            reviewer: "brief-reviewer".into(),
            findings: None,
        },
    )
    .await
    .unwrap_err();
    assert_eq!(stale.code, "tasks.brief_review_stale");
    crate::lifecycle::bind_claimed(id, INSTANCE).await.unwrap();
    assert_eq!(tasks::find(id).await.unwrap().status, "running");
    let (_, prompt) = pending(id).await;
    assert!(prompt.contains("Implement the requested work."), "{prompt}");
}

#[laravel::test(app = app)]
async fn brief_review_running_task_recovery_needs_no_fresh_approval(_app: Application) {
    let fake = fake("awake").await;
    let host = fake.host();
    let id = queued_task().await;
    crate::lifecycle::bind_claimed(id, INSTANCE).await.unwrap();
    assert_eq!(
        tasks::update(id, &json!({"title":"Late"}))
            .await
            .unwrap_err()
            .code,
        "tasks.not_in_backlog"
    );
    assert!(!crate::brief_review::state(id).await.unwrap().approved());

    // Recovery of the running task goes on: its start is admitted and the saved first turn is resent after a restart.
    let group = tasks::find(id).await.unwrap();
    crate::lifecycle::check_start(&group, Some(INSTANCE))
        .await
        .unwrap();
    let (request_id, _) = pending(id).await;
    reconcile(&host).await.unwrap();
    assert_eq!(*fake.request_ids.lock().unwrap(), [request_id]);
}

#[laravel::test(app = app)]
async fn queued_task_edit_restart_sweep_checks_lint_without_approval(_app: Application) {
    let fake = fake("awake").await;
    let host = fake.host();
    let invalid = task("todo", NAME).await;
    let pending = task("todo", "task-2-copy").await;
    for id in [invalid, pending] {
        tasks_store::sql("DELETE FROM task_instances WHERE task_id = ?1")
            .unwrap()
            .bind(id)
            .statement()
            .await
            .unwrap();
    }
    tasks_store::sql("UPDATE tasks SET brief = 'Draft' WHERE id = ?1")
        .unwrap()
        .bind(invalid)
        .statement()
        .await
        .unwrap();

    crate::lifecycle::queue_unqueued(&*host).await.unwrap();
    let requested = |id| async move {
        tasks_store::start_record(id)
            .await
            .unwrap()
            .is_some_and(|binding| binding.requested)
    };
    assert!(!requested(invalid).await);
    assert!(tasks::find(invalid).await.unwrap().attention.is_some());
    assert_eq!(
        crate::lifecycle::retry_start(&host, invalid)
            .await
            .unwrap_err()
            .code,
        "tasks.brief_invalid"
    );
    assert!(!requested(invalid).await);
    assert!(requested(pending).await);
    assert!(tasks_store::task_instance(pending).await.unwrap().is_none());
    assert!(tasks::find(pending).await.unwrap().attention.is_none());
}

#[laravel::test(app = app)]
async fn queued_task_edit_save_and_start_recovered_once(_app: Application) {
    let fake = fake("awake").await;
    let host = fake.host();
    tasks_store::sql(
        "INSERT OR IGNORE INTO projects (id, name, slug, code, source_access)
         VALUES (1, 'p', 'p', 'PPP', 'github_app')",
    )
    .unwrap()
    .statement()
    .await
    .unwrap();
    let caller = orbit_extension::testing::caller("operator");
    let created = tasks::create(
        Some(tasks::Reader {
            host: &*host,
            caller: &caller,
        }),
        &json!({
            "project_id": 1,
            "title": "Work",
            "brief": "## Problem\n- Broken checkout.\n## Expected outcome\n- Works.\n## Guardrails\n- Preserve cart.\n## Proof\n- Inspect cart.",
 "objectives":[crate::objective::review("look","Reads well.")],
            "submission_id": "0193f6d2-7a41-7c3e-9a55-3f1c2b7d8e91",
            "start": true,
        }),
    )
    .await
    .unwrap();
    let id = created["id"].as_i64().unwrap();
    assert_eq!(created["status"], "backlog");
    assert_eq!(created["ready_at"], serde_json::Value::Null);
    assert!(created["start_requested_at"].is_string(), "{created}");
    assert_eq!(created["brief_review"]["state"], "pending");
    crate::lifecycle::starts_settled().await;
    let binding = tasks_store::start_record(id).await.unwrap().unwrap();
    for _ in 0..2 {
        crate::tasks::recover_requested().await.unwrap();
        crate::lifecycle::resume_waiting(&host, None, crate::lifecycle::Claim::Try)
            .await
            .unwrap();
        crate::lifecycle::starts_settled().await;
    }
    assert_eq!(
        tasks_store::task_instance(id).await.unwrap().unwrap().name,
        binding.name
    );
    assert_eq!(tasks::find(id).await.unwrap().status, "todo");
    assert_eq!(
        fake.operation_inputs()
            .iter()
            .filter(|(_, name, _)| name == "tasks.provision")
            .count(),
        1
    );
}

/// Whether the task holds a retry of its start.
async fn start_retry(task: i64) -> bool {
    crate::retries::get(task, crate::retries::RetryKind::Start)
        .await
        .unwrap()
        .is_some()
}

/// A requested `todo` start of Project 1, with its reservation, ready to resume.
async fn requested_start() -> i64 {
    let id = task("todo", NAME).await;
    tasks_store::request_start(id, Utc::now()).await.unwrap();
    id
}

/// Resumes the task's requested start, whose copy core holds until `gate` is notified and then refuses with a `503`
/// that would schedule an automatic retry, and returns once the attempt is mid-clone.
async fn attempt_mid_clone(
    fake: &Arc<wake_tests::Fake>,
    gate: &Arc<tokio::sync::Notify>,
) -> tokio::task::JoinHandle<()> {
    *fake.clone_refusal.lock().unwrap() = Some(Refusal::new(
        503,
        "instance.unavailable",
        "Core did not answer.",
    ));
    *fake.clone_gate.lock().unwrap() = Some(Arc::clone(gate));
    let host = fake.host();
    let resumed = laravel::task::spawn(async move {
        crate::lifecycle::resume_waiting(&host, None, crate::lifecycle::Claim::Wait)
            .await
            .unwrap();
    });
    tokio::time::timeout(Duration::from_secs(5), fake.clone_entered.notified())
        .await
        .expect("the attempt reached core's clone");
    resumed
}

#[laravel::test(app = app)]
async fn fencing_a_stale_attempt_binds_nothing_and_the_owning_attempt_binds(_app: Application) {
    let id = task("todo", NAME).await;
    let stale = crate::lifecycle::claim_for_test(id).await;
    let owner = crate::lifecycle::claim_for_test(id).await;
    assert_eq!(owner.generation, stale.generation + 1);
    assert_ne!(owner.owner, stale.owner);

    // The older attempt's copy came back late: it binds, flags and queues nothing.
    let refused = crate::lifecycle::bind(id, INSTANCE, &stale)
        .await
        .unwrap_err();
    assert_eq!(refused.code, crate::lifecycle::ATTEMPT_SUPERSEDED);
    assert_eq!(tasks::find(id).await.unwrap().status, "todo");
    let binding = tasks_store::task_instance(id).await.unwrap().unwrap();
    assert_eq!(binding.instance_id, None);
    assert!(store::workflow(id).await.unwrap().is_none());

    crate::lifecycle::bind(id, INSTANCE, &owner).await.unwrap();
    assert_eq!(tasks::find(id).await.unwrap().status, "running");
    pending(id).await;
}

#[laravel::test(app = app)]
async fn fencing_a_stale_attempt_moves_no_workflow_on(_app: Application) {
    let fake = fake("awake").await;
    let host = fake.host();
    let id = task("todo", NAME).await;
    tasks_store::provisioned(id, INSTANCE, Utc::now())
        .await
        .unwrap();
    let stale = crate::lifecycle::claim_for_test(id).await;
    let owner = crate::lifecycle::claim_for_test(id).await;

    let refused = start(&host, id, &stale, None).await.unwrap_err();
    assert_eq!(refused.code, crate::lifecycle::ATTEMPT_SUPERSEDED);
    assert!(store::workflow(id).await.unwrap().is_none());
    assert!(!fake.calls().contains(&"task_turn"));

    start(&host, id, &owner, None).await.unwrap();
    assert!(store::workflow(id).await.unwrap().is_some());
}

#[laravel::test(app = app)]
async fn fencing_a_recreated_reservation_never_matches_an_older_attempt(_app: Application) {
    let id = task("todo", NAME).await;
    let stale = crate::lifecycle::claim_for_test(id).await;
    // Core refused the copy: the reservation went, and a later start made it again, its generation starting over.
    assert!(tasks_store::release_reservation(id).await.unwrap());
    tasks_store::reserve_instance(id, "task-1-again")
        .await
        .unwrap();
    let owner = crate::lifecycle::claim_for_test(id).await;
    assert_eq!(
        owner.generation, stale.generation,
        "the generation started over"
    );
    assert_ne!(owner.owner, stale.owner);

    assert!(
        !tasks::transaction(async { Ok(tasks_store::fence(id, &stale).await?) })
            .await
            .unwrap()
    );
    let refused = crate::lifecycle::bind(id, INSTANCE, &stale)
        .await
        .unwrap_err();
    assert_eq!(refused.code, crate::lifecycle::ATTEMPT_SUPERSEDED);
    assert_eq!(
        tasks_store::task_instance(id)
            .await
            .unwrap()
            .unwrap()
            .instance_id,
        None
    );
    crate::lifecycle::bind(id, INSTANCE, &owner).await.unwrap();
}

#[laravel::test(app = app)]
async fn fencing_a_cancel_invalidates_the_running_attempt(_app: Application) {
    let id = task("todo", NAME).await;
    let attempt = crate::lifecycle::claim_for_test(id).await;
    // `task:cancel` ends the attempt's ownership before its teardown begins.
    assert!(
        tasks::transaction(async { Ok(tasks_store::invalidate_attempt(id).await?) })
            .await
            .unwrap()
    );
    let refused = crate::lifecycle::bind(id, INSTANCE, &attempt)
        .await
        .unwrap_err();
    assert_eq!(refused.code, crate::lifecycle::ATTEMPT_SUPERSEDED);
    assert_eq!(tasks::find(id).await.unwrap().status, "todo");
    assert!(store::workflow(id).await.unwrap().is_none());
}

#[laravel::test(app = app)]
async fn fencing_a_stale_failure_after_a_restart_takeover_ends_flags_and_retries_nothing(
    _app: Application,
) {
    let fake = fake("awake").await;
    let id = requested_start().await;
    let gate = Arc::new(tokio::sync::Notify::new());
    let resumed = attempt_mid_clone(&fake, &gate).await;

    // A restarted Hub's resume takes the start over while the old attempt still waits on core.
    let owner = crate::lifecycle::claim_for_test(id).await;
    gate.notify_one();
    tokio::time::timeout(Duration::from_secs(5), resumed)
        .await
        .expect("the stale attempt ended")
        .unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;

    // The stale attempt's transient failure changed nothing: the start is still requested, unflagged, with no retry.
    let row = tasks::find(id).await.unwrap();
    assert_eq!(row.status, "todo");
    assert!(row.attention.is_none(), "{:?}", row.attention);
    let binding = tasks_store::task_instance(id).await.unwrap().unwrap();
    assert!(binding.requested && binding.instance_id.is_none());
    assert!(!start_retry(id).await);
    assert!(
        tasks::transaction(async { Ok(tasks_store::fence(id, &owner).await?) })
            .await
            .unwrap(),
        "the newer attempt still owns the start"
    );
}

#[laravel::test(app = app)]
async fn fencing_the_owning_attempts_failure_still_flags_and_schedules_its_retry(
    _app: Application,
) {
    let fake = fake("awake").await;
    let id = requested_start().await;
    let gate = Arc::new(tokio::sync::Notify::new());
    let resumed = attempt_mid_clone(&fake, &gate).await;
    gate.notify_one();
    tokio::time::timeout(Duration::from_secs(5), resumed)
        .await
        .expect("the attempt ended")
        .unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;

    assert_eq!(
        tasks::find(id).await.unwrap().attention.map(|a| a.reason),
        Some(AttentionReason::StartFailed)
    );
    assert!(
        !tasks_store::task_instance(id)
            .await
            .unwrap()
            .unwrap()
            .requested
    );
    assert!(start_retry(id).await);
}

#[laravel::test(app = app)]
async fn fencing_a_cancelled_starts_late_failure_flags_and_retries_nothing(_app: Application) {
    let fake = fake("awake").await;
    let id = requested_start().await;
    let gate = Arc::new(tokio::sync::Notify::new());
    let resumed = attempt_mid_clone(&fake, &gate).await;

    // The task is cancelled while the attempt waits on core: its reservation goes with it.
    tasks_store::end(id, TaskStatus::Cancelled, Utc::now())
        .await
        .unwrap();
    gate.notify_one();
    tokio::time::timeout(Duration::from_secs(5), resumed)
        .await
        .expect("the stale attempt ended")
        .unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;

    let row = tasks::find(id).await.unwrap();
    assert_eq!(row.status, "cancelled");
    assert!(row.attention.is_none(), "{:?}", row.attention);
    assert!(tasks_store::task_instance(id).await.unwrap().is_none());
    assert!(!start_retry(id).await);
}

#[laravel::test(app = app)]
async fn queued_task_edit_reservation_wins_while_clone_is_in_flight(_app: Application) {
    let fake = fake("awake").await;
    let id = task("todo", NAME).await;
    tasks_store::release_reservation(id).await.unwrap();
    crate::lifecycle::record_start_request(id).await.unwrap();
    let edited = tasks::update(id, &json!({"title":"Before reservation"}))
        .await
        .unwrap();
    let gate = Arc::new(tokio::sync::Notify::new());
    let resumed = attempt_mid_clone(&fake, &gate).await;
    assert_eq!(
        tasks_store::task_instance(id)
            .await
            .unwrap()
            .unwrap()
            .instance_id,
        None
    );
    assert_eq!(
        tasks::update(id, &json!({"title":"Late"}))
            .await
            .unwrap_err()
            .code,
        "tasks.provisioning"
    );
    assert_eq!(
        tasks::destroy(id).await.unwrap_err().code,
        "tasks.provisioning"
    );
    assert_eq!(tasks::show(id).await.unwrap(), edited);
    gate.notify_one();
    resumed.await.unwrap();
    let op = fake.operation_inputs()[0].0;
    fake.settle(op).await;
    assert_eq!(tasks::find(id).await.unwrap().title, "Before reservation");
    assert!(start_retry(id).await);
}

#[laravel::test(app = app)]
async fn queued_task_edit_missing_objectives_cannot_be_edited_or_bound(_app: Application) {
    let _fake = fake("awake").await;
    let id = queued_task().await;
    tasks_store::sql("UPDATE tasks SET objectives=NULL WHERE id=?1")
        .unwrap()
        .bind(id)
        .statement()
        .await
        .unwrap();
    let refusal = crate::lifecycle::bind_claimed(id, INSTANCE)
        .await
        .unwrap_err();
    assert_eq!(refusal.code, "validation_failed");
    assert!(store::workflow(id).await.unwrap().is_none());
    tasks_store::release_reservation(id).await.unwrap();
    let before = tasks::show(id).await.unwrap();
    let refusal = tasks::update(id, &json!({"title":"Rejected"}))
        .await
        .unwrap_err();
    assert_eq!(refusal.code, "validation_failed");
    assert_eq!(tasks::show(id).await.unwrap(), before);
}

/// The only slot gets free right after a drain passed over the older start. The younger start, checked next, sees it free
/// and must not take it.
#[laravel::test(app = app)]
async fn a_slot_freed_during_a_drain_goes_to_the_older_start(_app: Application) {
    let fake = fake("awake").await;
    let mut names = Vec::new();
    for name in ["task-older", "task-younger"] {
        let id = task("todo", name).await;
        tasks_store::request_start(id, Utc::now()).await.unwrap();
        tasks_store::wait_linux_capacity(
            id,
            orbit_extension::INSTANCE_TASK_CAPACITY_REACHED,
            "No free slot.",
            Utc::now(),
        )
        .await
        .unwrap();
        names.push(name.to_owned());
    }
    // Full for the older start's first check only.
    fake.full_once.lock().unwrap().push(names[0].clone());
    crate::queue::drain_linux(&fake.host()).await.unwrap();
    assert_eq!(*fake.cloned_names.lock().unwrap(), names);
}

/// A restart finds a deferred wake and a queued start: the wake is admitted first, whichever waited longer.
#[laravel::test(app = app)]
async fn a_restart_admits_a_deferred_wake_before_a_queued_start(_app: Application) {
    let fake = fake("asleep").await;
    let start = task("todo", "task-start").await;
    tasks_store::request_start(start, Utc::now()).await.unwrap();
    tasks_store::wait_linux_capacity(
        start,
        orbit_extension::INSTANCE_TASK_CAPACITY_REACHED,
        "No free slot.",
        Utc::now(),
    )
    .await
    .unwrap();
    let parked = task("running", NAME).await;
    tasks_store::provisioned(parked, INSTANCE, Utc::now())
        .await
        .unwrap();
    tasks_store::request_wake(parked, Utc::now()).await.unwrap();

    crate::queue::wake_queued(&fake.host()).await.unwrap();
    crate::queue::settled().await;
    let started: Vec<_> = fake
        .operation_inputs()
        .into_iter()
        .map(|(_, kind, input)| (kind, input["task_id"].as_i64().unwrap()))
        .collect();
    assert_eq!(
        started[..2],
        [
            (crate::wake::KIND.to_owned(), parked),
            ("tasks.provision".to_owned(), start)
        ]
    );
    assert_eq!(*fake.cloned_names.lock().unwrap(), ["task-start"]);
}

/// A start queued for Linux task capacity.
async fn queued_for_capacity(name: &str) -> i64 {
    let id = task("todo", name).await;
    tasks_store::request_start(id, Utc::now()).await.unwrap();
    tasks_store::wait_linux_capacity(
        id,
        orbit_extension::INSTANCE_TASK_CAPACITY_REACHED,
        "No free slot.",
        Utc::now(),
    )
    .await
    .unwrap();
    id
}

/// The start worker passes over a task whose holder waits for a node to remove its copy, also when it waits for that task
/// already. The holder's end alone has the start looked at again.
#[laravel::test(app = app)]
async fn a_start_whose_copy_is_being_removed_is_passed_over_and_looked_at_again(_app: Application) {
    let fake = fake("awake").await;
    let host = fake.host();
    let held = queued_for_capacity("task-held").await;
    queued_for_capacity("task-free").await;
    let cloned = || fake.cloned_names.lock().unwrap().clone();

    // The worker reaches the task first, and the removal begins while it waits for the task's lock.
    let locks = Arc::clone(&fake);
    let key = held.to_string();
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    fake.task_lock_barriers
        .lock()
        .unwrap()
        .insert(key.clone(), barrier);
    crate::queue::wake_linux(&host).await;
    for _ in 0..500 {
        if !locks.task_lock_barriers.lock().unwrap().contains_key(&key) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(cloned(), [""; 0]);
    let node = Arc::new(tokio::sync::Notify::new());
    let answer = Arc::clone(&node);
    let removal = laravel::task::spawn(async move {
        crate::queue::removing(&host, held, answer.notified()).await;
    });
    tokio::time::timeout(Duration::from_secs(5), async {
        while cloned().is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the removal held up another start");
    // Another signal meanwhile passes it over at once.
    crate::queue::wake_linux(&fake.host()).await;
    tokio::time::timeout(Duration::from_secs(5), crate::queue::settled())
        .await
        .expect("the removal held up the queue");
    assert_eq!(cloned(), ["task-free"]);

    node.notify_one();
    removal.await.unwrap();
    crate::queue::settled().await;
    assert_eq!(cloned(), ["task-free", "task-held"]);
}

/// A Linux start leaves the node its copy failed on once, and survives a restart, a cancel or a newer attempt at every
/// step of the move ([`crate::failover`]).
mod start_failover_is_durable {
    use orbit_extension::{
        CreateFailure, INSTANCE_TASK_CAPACITY_REACHED, InstanceFacts, OperationFacts,
    };

    use super::{
        super::wake_tests::{CreateEnd, Fake, Placed, undrained_app},
        *,
    };
    use crate::{failover, lifecycle};

    const BROKEN: CreateEnd = CreateEnd::Failed(Some("incus.pool_missing"));

    /// A requested start whose next creates end as `ends`.
    async fn begin(ends: &[CreateEnd]) -> (Arc<Fake>, i64) {
        let fake = fake("awake").await;
        *fake.placed.lock().unwrap() = Some(Placed {
            ends: ends.iter().copied().collect(),
            ..Placed::default()
        });
        (fake, requested_start().await)
    }

    fn placed<T>(fake: &Fake, read: impl FnOnce(&mut Placed) -> T) -> T {
        read(fake.placed.lock().unwrap().as_mut().unwrap())
    }

    fn created(fake: &Fake) -> Vec<String> {
        placed(fake, |placed| placed.created.clone())
    }

    fn destroys(fake: &Fake) -> usize {
        let calls = fake.calls();
        calls
            .iter()
            .filter(|call| **call == "instance_destroy")
            .count()
    }

    async fn last(fake: &Fake) -> OperationFacts {
        let operation = fake.operation_inputs().last().expect("an Operation").0;
        fake.settle(operation).await.unwrap()
    }

    /// What the Hub's start or an admission signal does.
    async fn resume(fake: &Arc<Fake>) -> OperationFacts {
        lifecycle::resume_waiting(&fake.host(), None, lifecycle::Claim::Wait)
            .await
            .unwrap();
        last(fake).await
    }

    /// What the Linux FIFO worker does with the queued start.
    async fn drain(fake: &Arc<Fake>, id: i64) -> OperationFacts {
        lifecycle::start_linux_queued(&fake.host(), id)
            .await
            .unwrap();
        last(fake).await
    }

    /// The failed copy on `dev` that an attempt nobody watched left behind, created `age` before now.
    fn left_failed(fake: &Fake, age: chrono::TimeDelta) -> CreateFailure {
        let failure = CreateFailure {
            operation: Uuid::new_v4(),
            node: "dev".into(),
            cause: "incus.pool_missing".into(),
            started_at: Utc::now() - age,
        };
        placed(fake, |placed| {
            placed.copy = Some(copy("dev", "failed"));
            placed.failure = Some(failure.clone());
        });
        failure
    }

    fn copy(node: &str, status: &str) -> InstanceFacts {
        InstanceFacts {
            id: INSTANCE,
            project_id: 1,
            node: node.into(),
            name: NAME.into(),
            branch: Some(NAME.into()),
            domain: None,
            production: false,
            restricted: true,
            status: status.into(),
            power: "awake".into(),
            busy: false,
            starting_commit: None,
            vm_template: None,
        }
    }

    async fn claimed(id: i64) -> bool {
        tasks_store::sql(
            "SELECT claimed_at IS NOT NULL FROM task_start_failovers WHERE task_id = ?1",
        )
        .unwrap()
        .bind(id)
        .scalar::<bool>()
        .await
        .unwrap()
        .unwrap()
    }

    /// The start waits in the Linux queue, off `dev`, with nothing reserved, spent or flagged.
    async fn queued_elsewhere(id: i64) {
        let binding = tasks_store::start_record(id).await.unwrap().unwrap();
        assert!(
            binding.requested && !binding.reserved,
            "the reservation went back"
        );
        assert_eq!(
            binding.waiting.unwrap().code,
            INSTANCE_TASK_CAPACITY_REACHED
        );
        assert_eq!(tasks_store::linux_queued_starts().await.unwrap(), [id]);
        assert_eq!(
            failover::excluded_node(id).await.unwrap().as_deref(),
            Some("dev")
        );
        assert!(!claimed(id).await, "waiting spends no attempt");
        assert!(tasks::find(id).await.unwrap().attention.is_none());
    }

    /// The start's ready copy `copy` is its last: the attempt bound it, and neither a later signal nor another attempt
    /// starts or binds anything.
    async fn binds(fake: &Arc<Fake>, id: i64, copy: i64) {
        let done = last(fake).await;
        assert_eq!(done.status, OperationStatus::Succeeded, "{done:?}");
        let before = (created(fake), destroys(fake));
        let held = placed(fake, |placed| placed.copy.clone().unwrap());
        assert_eq!((held.id, held.status.as_str()), (copy, "active"));
        let task = tasks::find(id).await.unwrap();
        assert_eq!(task.status, "running");
        assert!(task.attention.is_none(), "{:?}", task.attention);
        let binding = tasks_store::task_instance(id).await.unwrap().unwrap();
        assert_eq!(binding.instance_id, Some(copy));
        assert!(!start_retry(id).await);

        lifecycle::resume_waiting(&fake.host(), None, lifecycle::Claim::Wait)
            .await
            .unwrap();
        assert_eq!((created(fake), destroys(fake)), before);
        let late = lifecycle::claim_for_test(id).await;
        let refused = lifecycle::bind(id, copy, &late).await.unwrap_err();
        assert_eq!(refused.code, "tasks.not_ready");
    }

    /// The start is over: flagged with `evidence`, with no request or retry left. Later signals start nothing.
    async fn stopped(fake: &Arc<Fake>, id: i64, evidence: &[&str]) {
        let task = tasks::find(id).await.unwrap();
        assert_eq!(task.status, "todo");
        let attention = task.attention.expect("needs attention");
        assert_eq!(attention.reason, AttentionReason::StartFailed);
        let message = attention.message.unwrap();
        for part in evidence.iter().chain(&["node dev", "task:start"]) {
            assert!(message.contains(part), "{part}: {message}");
        }
        // The reservation goes exactly when core has no copy left under its name.
        let copy = placed(fake, |placed| placed.copy.is_some());
        let binding = tasks_store::start_record(id).await.unwrap();
        assert_eq!(binding.map(|b| b.requested), copy.then_some(false));
        assert!(failover::get(id).await.unwrap().is_some());
        assert!(!start_retry(id).await);
        let before = (fake.operation_inputs().len(), created(fake));
        lifecycle::queue_unqueued(&*fake.host()).await.unwrap();
        lifecycle::resume_waiting(&fake.host(), None, lifecycle::Claim::Wait)
            .await
            .unwrap();
        lifecycle::start_linux_queued(&fake.host(), id)
            .await
            .unwrap();
        crate::retries::tick_at(&fake.host(), Utc::now() + chrono::TimeDelta::days(1))
            .await
            .unwrap();
        assert_eq!((fake.operation_inputs().len(), created(fake)), before);
    }

    #[laravel::test(app = undrained_app)]
    async fn a_partly_provisioned_copy_goes_first_and_the_other_node_binds_once(_app: Application) {
        let (fake, id) = begin(&[BROKEN, CreateEnd::Active]).await;
        let first = resume(&fake).await;
        assert_eq!(first.status, OperationStatus::Succeeded, "{first:?}");
        assert_eq!((created(&fake), destroys(&fake)), (vec!["dev".into()], 1));
        queued_elsewhere(id).await;

        // A deployment of the default holds the seed: the start keeps its place, where it hears of a lost node too.
        let refuse = |code, message| {
            let refusal = Some(Refusal::conflict(code, message));
            placed(&fake, |placed| placed.lost = refusal);
        };
        let before = fake.operation_inputs().len();
        refuse("instance.default_seed_in_flight", "The default deploys.");
        lifecycle::start_linux_queued(&fake.host(), id)
            .await
            .unwrap();
        assert_eq!(fake.operation_inputs().len(), before);
        queued_elsewhere(id).await;
        placed(&fake, |placed| placed.lost = None);

        // Core finds the other node full after all: the start waits again and still has its attempt.
        *fake.clone_refusal.lock().unwrap() = Some(Refusal::new(
            429,
            INSTANCE_TASK_CAPACITY_REACHED,
            "No free slot.",
        ));
        drain(&fake, id).await;
        queued_elsewhere(id).await;
        *fake.clone_refusal.lock().unwrap() = None;

        drain(&fake, id).await;
        assert_eq!(created(&fake), ["dev", "other"]);
        binds(&fake, id, INSTANCE + 1).await;
        assert!(claimed(id).await);
        // A late signal finds nothing to start.
        lifecycle::start_linux_queued(&fake.host(), id)
            .await
            .unwrap();
        assert_eq!((created(&fake).len(), destroys(&fake)), (2, 1));
    }

    #[laravel::test(app = undrained_app)]
    async fn a_failed_other_copy_stops_the_start_until_a_new_request(_app: Application) {
        let (fake, id) = begin(&[BROKEN, BROKEN, CreateEnd::Active]).await;
        resume(&fake).await;
        let second = drain(&fake, id).await;
        assert_eq!(
            second.error_code.as_deref(),
            Some("tasks.instance_operation_failed")
        );
        stopped(
            &fake,
            id,
            &[
                "incus.pool_missing",
                "node other, failed too",
                "the create on other broke",
            ],
        )
        .await;
        assert_eq!(
            (created(&fake).len(), destroys(&fake)),
            (2, 1),
            "the second copy stays"
        );

        // `task:start` is a new request: it tries the failed copy where it is, with a move of its own.
        lifecycle::start(fake.host(), id, lifecycle::Start::default())
            .await
            .unwrap();
        last(&fake).await;
        assert_eq!(created(&fake), ["dev", "other", "other"]);
        assert_eq!(failover::get(id).await.unwrap(), None);
        binds(&fake, id, INSTANCE + 1).await;
    }

    #[laravel::test(app = undrained_app)]
    async fn no_other_node_or_an_unconfirmed_removal_stops_the_start_and_keeps_the_copy(
        _app: Application,
    ) {
        let (fake, id) = begin(&[BROKEN, BROKEN]).await;
        placed(&fake, |placed| {
            placed.elsewhere = Some(Ok(false));
        });
        resume(&fake).await;
        stopped(&fake, id, &["No other healthy Linux task node"]).await;
        assert_eq!(destroys(&fake), 0);

        // The caller of `task:start` alone would miss it, so a requested start flags the task too.
        placed(&fake, |placed| placed.elsewhere = None);
        *fake.destroy_refusal.lock().unwrap() =
            Some(Refusal::conflict("node.offline", "node dev is offline"));
        crate::store::clear(id, Utc::now()).await.unwrap();
        lifecycle::start(fake.host(), id, lifecycle::Start::default())
            .await
            .unwrap();
        last(&fake).await;
        stopped(&fake, id, &["could not confirm", "node dev is offline"]).await;
        assert_eq!((created(&fake).len(), destroys(&fake)), (2, 1));
        assert!(placed(&fake, |placed| placed.copy.is_some()));
        assert_eq!(failover::excluded_node(id).await.unwrap(), None);
    }

    #[laravel::test(app = undrained_app)]
    async fn an_unconfirmed_failure_or_an_older_one_retries_in_place(_app: Application) {
        let (fake, id) = begin(&[CreateEnd::Failed(None)]).await;
        let failed = resume(&fake).await;
        assert_eq!(
            failed.error_code.as_deref(),
            Some("tasks.instance_operation_failed")
        );
        assert_eq!(
            (failover::get(id).await.unwrap(), destroys(&fake)),
            (None, 0)
        );

        // A copy that failed before this request, such as one from before Orbit kept causes, is created again in place.
        left_failed(&fake, chrono::TimeDelta::hours(1));
        placed(&fake, |placed| placed.ends = [CreateEnd::Active].into());
        lifecycle::start(fake.host(), id, lifecycle::Start::default())
            .await
            .unwrap();
        last(&fake).await;
        assert_eq!(
            (created(&fake), destroys(&fake)),
            (vec!["dev".into(), "dev".into()], 0)
        );
        binds(&fake, id, INSTANCE).await;
    }

    #[laravel::test(app = undrained_app)]
    async fn a_restart_continues_the_move_from_every_step(_app: Application) {
        // The create failed while the Hub was away: the resumed start moves without another create there.
        let (fake, id) = begin(&[CreateEnd::Active]).await;
        left_failed(&fake, chrono::TimeDelta::zero());
        resume(&fake).await;
        assert_eq!((created(&fake).len(), destroys(&fake)), (0, 1));
        queued_elsewhere(id).await;

        // Core removed the copy, but the Hub stopped before it queued the start again.
        tasks_store::reserve_queued(id).await.unwrap();
        tasks_store::clear_wait(id).await.unwrap();
        tasks_store::sql("UPDATE task_start_failovers SET rolled_back_at = NULL")
            .unwrap()
            .statement()
            .await
            .unwrap();
        resume(&fake).await;
        assert_eq!((created(&fake).len(), destroys(&fake)), (0, 1));
        queued_elsewhere(id).await;

        // It stopped again before core admitted the other copy. Nothing was spent, so the start still takes it.
        drain(&fake, id).await;
        assert_eq!(created(&fake), ["other"]);
        binds(&fake, id, INSTANCE).await;
    }

    #[laravel::test(app = undrained_app)]
    async fn a_lost_acknowledgement_never_makes_a_third_copy(_app: Application) {
        for (status, ready) in [("active", true), ("failed", false)] {
            let (fake, id) = begin(&[]).await;
            let failure = left_failed(&fake, chrono::TimeDelta::zero());
            failover::record(id, &failure).await.unwrap();
            failover::rolled_back(id).await.unwrap();
            failover::claim(id).await.unwrap();
            // Core made the other copy; the Hub stopped before its answer.
            placed(&fake, |placed| placed.copy = Some(copy("other", status)));
            resume(&fake).await;
            assert_eq!((created(&fake).len(), destroys(&fake)), (0, 0));
            if ready {
                binds(&fake, id, INSTANCE).await;
            } else {
                stopped(&fake, id, &["node other, failed too"]).await;
            }
            tasks_store::end(id, TaskStatus::Cancelled, Utc::now())
                .await
                .unwrap();
        }
    }

    #[laravel::test(app = undrained_app)]
    async fn a_first_copy_that_came_up_late_binds_and_is_not_removed(_app: Application) {
        let (fake, id) = begin(&[]).await;
        let failure = left_failed(&fake, chrono::TimeDelta::zero());
        failover::record(id, &failure).await.unwrap();
        placed(&fake, |placed| placed.copy = Some(copy("dev", "active")));
        resume(&fake).await;
        assert_eq!((created(&fake).len(), destroys(&fake)), (0, 0));
        binds(&fake, id, INSTANCE).await;
    }

    #[laravel::test(app = undrained_app)]
    async fn a_cancel_or_a_newer_attempt_during_the_removal_wins(_app: Application) {
        let (fake, id) = begin(&[BROKEN]).await;
        *fake.before_destroy.lock().unwrap() = Some(Arc::new(move || {
            Box::pin(async move {
                tasks_store::end(id, TaskStatus::Cancelled, Utc::now())
                    .await
                    .unwrap();
            })
        }));
        let done = resume(&fake).await;
        assert_eq!(
            done.error_code.as_deref(),
            Some(lifecycle::ATTEMPT_SUPERSEDED)
        );
        let task = tasks::find(id).await.unwrap();
        assert_eq!(task.status, "cancelled");
        assert!(task.attention.is_none());
        assert!(tasks_store::start_record(id).await.unwrap().is_none());

        // A second attempt takes the start over meanwhile. The first queues nothing; the second goes on.
        let (fake, id) = begin(&[BROKEN, CreateEnd::Active]).await;
        let removed = destroys(&fake);
        *fake.before_destroy.lock().unwrap() = Some(Arc::new(move || {
            Box::pin(async move {
                lifecycle::claim_for_test(id).await;
            })
        }));
        let done = resume(&fake).await;
        assert_eq!(
            done.error_code.as_deref(),
            Some(lifecycle::ATTEMPT_SUPERSEDED)
        );
        assert_eq!(failover::excluded_node(id).await.unwrap(), None);
        assert_eq!(tasks_store::linux_queued_starts().await.unwrap(), [0; 0]);
        resume(&fake).await;
        queued_elsewhere(id).await;
        drain(&fake, id).await;
        assert_eq!(created(&fake), ["dev", "other"]);
        assert_eq!(destroys(&fake), removed + 1);
        binds(&fake, id, INSTANCE + 1).await;
    }

    #[laravel::test(app = undrained_app)]
    async fn a_transient_refusal_before_the_other_copy_keeps_the_one_attempt(_app: Application) {
        let (fake, id) = begin(&[BROKEN, BROKEN]).await;
        placed(&fake, |placed| {
            placed.elsewhere = Some(Err(Refusal::new(503, "internal", "Try again.")));
        });
        resume(&fake).await;
        assert!(start_retry(id).await);
        placed(&fake, |placed| placed.elsewhere = None);

        // The automatic retry is the same request: it moves without another create on the failed node.
        lifecycle::retry_start(&fake.host(), id).await.unwrap();
        last(&fake).await;
        assert_eq!((created(&fake), destroys(&fake)), (vec!["dev".into()], 1));
        assert_eq!(
            failover::excluded_node(id).await.unwrap().as_deref(),
            Some("dev")
        );
        drain(&fake, id).await;
        stopped(&fake, id, &["node other, failed too"]).await;
        assert_eq!(created(&fake).len(), 2);
    }

    #[laravel::test(app = undrained_app)]
    async fn an_admitted_other_copy_that_goes_away_is_not_made_again(_app: Application) {
        // Its base lacks the merge of a blocker, as when the seed is behind. An ordinary start waits for a newer seed and
        // clones again; this one already had its other copy.
        let (fake, id) = begin(&[BROKEN, CreateEnd::Active]).await;
        let blocker = task("completed", "task-blocker").await;
        tasks_store::sql("UPDATE tasks SET merge_commit_sha = ?2, merged_at = 'now' WHERE id = ?1")
            .unwrap()
            .bind(blocker)
            .bind(wake_tests::HEAD)
            .statement()
            .await
            .unwrap();
        tasks_store::sql(
            "INSERT INTO task_dependencies (task_id, blocker_id, position) VALUES (?1, ?2, 0)",
        )
        .unwrap()
        .bind(id)
        .bind(blocker)
        .statement()
        .await
        .unwrap();
        *fake.instance_override.lock().unwrap() = Some(Box::new(|facts| {
            facts.starting_commit = Some(wake_tests::BASE.into());
        }));
        let pair = (wake_tests::HEAD.to_owned(), wake_tests::BASE.to_owned());
        fake.ancestry.lock().unwrap().insert(pair, false);
        resume(&fake).await;
        queued_elsewhere(id).await;
        drain(&fake, id).await;
        stopped(
            &fake,
            id,
            &[
                "one other copy cannot run the task",
                "does not contain the merge",
            ],
        )
        .await;
        assert_eq!((created(&fake).len(), destroys(&fake)), (2, 2));

        // The same after a restart that came between the removal and the end of the start.
        tasks_store::enqueue(id, NAME, Utc::now()).await.unwrap();
        tasks_store::reserve_queued(id).await.unwrap();
        crate::store::clear(id, Utc::now()).await.unwrap();
        resume(&fake).await;
        stopped(&fake, id, &["one other copy was removed"]).await;
        assert_eq!(created(&fake).len(), 2);
    }

    #[laravel::test(app = undrained_app)]
    async fn an_attempt_is_spent_only_with_the_admission_it_owns(_app: Application) {
        let (fake, id) = begin(&[BROKEN]).await;
        resume(&fake).await;
        tasks_store::reserve_queued(id).await.unwrap();
        // The attempt that asked core lost the start meanwhile: core admits nothing and nothing is spent.
        let gate = Arc::new(tokio::sync::Notify::new());
        *fake.clone_gate.lock().unwrap() = Some(Arc::clone(&gate));
        tasks_store::clear_wait(id).await.unwrap();
        let host = fake.host();
        let resumed = laravel::task::spawn(async move {
            lifecycle::resume_waiting(&host, None, lifecycle::Claim::Wait).await
        });
        fake.clone_entered.notified().await;
        lifecycle::claim_for_test(id).await;
        gate.notify_one();
        resumed.await.unwrap().unwrap();
        let done = last(&fake).await;
        assert_eq!(
            done.error_code.as_deref(),
            Some(lifecycle::ATTEMPT_SUPERSEDED)
        );
        assert_eq!(created(&fake), ["dev"]);
        assert!(!claimed(id).await);
        assert!(tasks::find(id).await.unwrap().attention.is_none());
    }

    /// A queued start that removes its failed copy waits for that copy's node without the start worker.
    #[laravel::test(app = app)]
    async fn removing_a_failed_copy_holds_up_no_other_queued_start(_app: Application) {
        let fake = fake("awake").await;
        *fake.placed.lock().unwrap() = Some(Placed {
            ends: [CreateEnd::Active, CreateEnd::Active].into(),
            ..Placed::default()
        });
        let first = queued_for_capacity(NAME).await;
        let second = queued_for_capacity("task-second").await;
        left_failed(&fake, chrono::TimeDelta::seconds(-1));
        let (entered, node) = (
            Arc::new(tokio::sync::Notify::new()),
            Arc::new(tokio::sync::Notify::new()),
        );
        let (enter, answer) = (Arc::clone(&entered), Arc::clone(&node));
        *fake.before_destroy.lock().unwrap() = Some(Arc::new(move || {
            let (enter, answer) = (Arc::clone(&enter), Arc::clone(&answer));
            Box::pin(async move {
                enter.notify_one();
                answer.notified().await;
            })
        }));

        crate::queue::wake_linux(&fake.host()).await;
        tokio::time::timeout(Duration::from_secs(5), entered.notified())
            .await
            .expect("the first start removes its failed copy");
        tokio::time::timeout(Duration::from_secs(5), crate::queue::settled())
            .await
            .expect("the removal held up the queue");
        let provisions = |task: i64| {
            let runs = fake.operation_inputs();
            let runs = runs.iter().filter(|(_, kind, input)| {
                kind == "tasks.provision" && input["task_id"].as_i64() == Some(task)
            });
            runs.count()
        };
        assert_eq!((provisions(first), provisions(second)), (1, 1));
        assert_eq!(created(&fake), [""; 0]);
        node.notify_one();
    }
}
