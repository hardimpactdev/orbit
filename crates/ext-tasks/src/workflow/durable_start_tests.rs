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
async fn task(status: &str, name: &str) -> i64 {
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
            objectives: None,
            project_id: 1,
            parent: None,
            title: "Work",
            brief: "## Problem\n- Fix checkout\n## Expected outcome\n- Works\n## Guardrails\n- Keep cart\n## Proof\n- Check totals",
            status,
            deliverables: Some(&[crate::deliverable::Deliverable::Review { id: "look".into(), description: "Check totals.".into() }]),
            issue: None,
            runner: None,
            mode: None,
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

    // The copy is ready and bound; the Gateway stops before it hands the first turn to Conn.
    crate::lifecycle::bind_claimed(id, INSTANCE, "{}")
        .await
        .unwrap();
    let group = tasks::find(id).await.unwrap();
    assert_eq!(group.status, "running");
    assert!(group.attention.is_none());
    let (request_id, prompt) = pending(id).await;
    assert!(prompt.contains("Implement the requested work."), "{prompt}");
    assert!(prompt.contains("Corrected checkout"));
    assert!(!fake.calls().contains(&"task_turn"));

    // The Gateway's start reconciles: the saved turn goes out once, under its saved request ID.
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
    crate::lifecycle::bind_claimed(normal, INSTANCE + 1, "{}")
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
                ended_at: None,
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
    assert!(tasks::find(normal).await.unwrap().attention.is_none());
    assert!(tasks::find(waiting).await.unwrap().attention.is_none());
    // Flagged once: it is no longer listed.
    assert_eq!(tasks_store::stranded().await.unwrap(), Vec::<i64>::new());

    // `task:start` queues and sends the first turn; its acceptance clears the flag.
    start_claimed(&host, stranded, None).await.unwrap();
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
    assert!(decision.contains("guarded: true"), "{decision}");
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
    crate::lifecycle::bind_claimed(id, INSTANCE, "{}")
        .await
        .unwrap();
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
    // The guard tag landed before the node fetched a credential: a guarded record with no credential.
    credentials_sql(
        "INSERT INTO ai_router_instance_credentials (instance_id, guarded, updated_at) VALUES (41, 1, 'now')",
    )
    .await;

    // A restart recovers the saved first turn, which is refused before it reaches Conn.
    reconcile(&host).await.unwrap();
    held(&fake, id, request_id, "credential_missing ").await;
    assert!(
        turn_failed(id)
            .await
            .ends_with("Orbit retries the agent prompt automatically; task:start retries it now.")
    );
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
    start_claimed(&host, id, None).await.unwrap();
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

#[laravel::test(app = app)]
async fn a_restricted_task_instance_whose_credential_lost_its_guard_tag_cannot_dispatch(
    _app: Application,
) {
    let fake = fake("awake").await;
    let host = fake.host();
    ai_router_configured().await;
    let (id, request_id) = bound().await;
    issue(&*host, INSTANCE).await;
    // An untagged container could reach every model: a restricted task Instance must carry the guard tag.
    credentials_sql("UPDATE ai_router_instance_credentials SET guarded = 0 WHERE instance_id = 41")
        .await;

    let refused = dispatch_inner(&*host, Some(&host), id, None)
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(refused.code, "ai_router.credential_mismatch");
    held(&fake, id, request_id, "credential_mismatch ").await;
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

const SLICE: &str = "**Slice:** the checkout page";

/// A `todo` task of two subtasks with its start requested, its brief unreviewed: a start that is about to
/// bind its copy.
async fn queued_group() -> (i64, i64) {
    let id = task("todo", NAME).await;
    tasks_store::sql("UPDATE tasks SET deliverables=NULL WHERE id=?1")
        .unwrap()
        .bind(id)
        .statement()
        .await
        .unwrap();
    let mut subtasks = Vec::new();
    for position in 1..=2 {
        subtasks.push(
            tasks_store::insert(
                &tasks_store::New {
                    objectives: None,
                    project_id: 1,
                    parent: Some((id, position)),
                    title: "Part",
                    brief: SLICE,
                    status: "todo",
                    deliverables: Some(&[crate::deliverable::Deliverable::Review {
                        id: "look".into(),
                        description: "Reads well.".into(),
                    }]),
                    issue: None,
                    runner: None,
                    mode: None,
                    ready_at: None,
                },
                Utc::now(),
            )
            .await
            .unwrap(),
        );
    }
    crate::brief_review::record(id, Utc::now()).await.unwrap();
    tasks_store::request_start(id, Utc::now()).await.unwrap();
    (id, subtasks[1])
}

#[laravel::test(app = app)]
async fn queued_task_edit_final_fence_rechecks_lint_before_first_turn(_app: Application) {
    let _fake = fake("awake").await;
    let (id, subtask) = queued_group().await;
    // Admission passes without a verdict.
    let group = tasks::find(id).await.unwrap();
    crate::lifecycle::check_start(&group, None).await.unwrap();
    let read = crate::brief_review::state(id)
        .await
        .unwrap()
        .version
        .unwrap();

    // While the copy is being made, a subtask edit commits: a new brief version no one approved.
    tasks::update(
        subtask,
        &json!({"brief": format!("{SLICE}, with the totals")}),
    )
    .await
    .unwrap();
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
    let refused = crate::lifecycle::bind_claimed(id, INSTANCE, "{}")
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
    crate::lifecycle::bind_claimed(id, INSTANCE, "{}")
        .await
        .unwrap();
    assert_eq!(tasks::find(id).await.unwrap().status, "running");
    let (_, prompt) = pending(id).await;
    assert!(prompt.contains("Implement the requested work."), "{prompt}");
}

#[laravel::test(app = app)]
async fn brief_review_running_task_recovery_needs_no_fresh_approval(_app: Application) {
    let fake = fake("awake").await;
    let host = fake.host();
    let (id, subtask) = queued_group().await;
    crate::lifecycle::bind_claimed(id, INSTANCE, "{}")
        .await
        .unwrap();
    // A todo subtask of a running task still changes: the brief moves to a version no one approved.
    tasks::update(subtask, &json!({"title": "Part, renamed"}))
        .await
        .unwrap();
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
    let caller = orbit_extension::Caller::Node("operator".into());
    let created = tasks::create(
        Some(tasks::Reader {
            host: &*host,
            caller: &caller,
        }),
        &json!({
            "project_id": 1,
            "title": "Work",
            "brief": "## Problem\n- Broken checkout.\n## Expected outcome\n- Works.\n## Guardrails\n- Preserve cart.\n## Proof\n- Inspect cart.",
            "deliverables": [{"id": "look", "type": "review", "description": "Reads well."}],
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

#[laravel::test(app = app)]
async fn task_family_quota_retry_keeps_the_waiting_allowlist_across_promotion(_app: Application) {
    use crate::lifecycle::{Start, start};
    use orbit_extension::INSTANCE_TASK_CAPACITY_REACHED;

    let id = task("todo", NAME).await;
    let fake = fake("awake").await;
    *fake.clone_refusal.lock().unwrap() = Some(Refusal::conflict(
        INSTANCE_TASK_CAPACITY_REACHED,
        "No free slots.",
    ));
    wake_tests::catalog("pin").await;
    crate::roles::set_project(
        1,
        &json!({"implementer":{"provider_instance_id":"codex","model":"astra"}}),
    )
    .await
    .unwrap();
    let models = ["gpt-6.3-astra", "claude-opus-5-5"];
    let quota = || Start::parse(br#"{"max_requests":12}"#).unwrap();
    let fixed = Start::parse(json!({"allowed_models":models}).to_string().as_bytes()).unwrap();
    for (request, limit) in [(fixed, None), (quota(), Some(12))] {
        start(fake.host(), id, request).await.unwrap();
        let op = fake.operation_inputs().last().unwrap().0;
        let done = fake.settle(op).await.unwrap();
        assert_eq!(done.status, OperationStatus::Succeeded, "{done:?}");
        let binding = tasks_store::start_record(id).await.unwrap().unwrap();
        assert_eq!(binding.instance_id, None);
        assert_eq!(
            binding.waiting.unwrap().code,
            INSTANCE_TASK_CAPACITY_REACHED
        );
        let policy: Value = serde_json::from_str(&binding.start_policy.unwrap()).unwrap();
        assert_eq!(policy["allowed_models"], json!(models));
        assert_eq!(policy["max_requests"], json!(limit));
    }

    wake_tests::catalog("clear").await;
    let denied = start(fake.host(), id, quota()).await.unwrap_err();
    assert_eq!(denied.code, "validation_failed");
    assert!(denied.message.contains("gpt-6.10-astra"));
    assert_eq!(fake.clone_calls(), 2);
    assert!(fake.targets.lock().unwrap().is_empty());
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
    let refused = crate::lifecycle::bind(id, INSTANCE, "{}", &stale)
        .await
        .unwrap_err();
    assert_eq!(refused.code, crate::lifecycle::ATTEMPT_SUPERSEDED);
    assert_eq!(tasks::find(id).await.unwrap().status, "todo");
    let binding = tasks_store::task_instance(id).await.unwrap().unwrap();
    assert_eq!(binding.instance_id, None);
    assert_eq!(tasks_store::applied_policy(id).await.unwrap(), None);
    assert!(store::workflow(id).await.unwrap().is_none());

    crate::lifecycle::bind(id, INSTANCE, "{}", &owner)
        .await
        .unwrap();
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

    let refused = start(&host, id, None, &stale).await.unwrap_err();
    assert_eq!(refused.code, crate::lifecycle::ATTEMPT_SUPERSEDED);
    assert!(store::workflow(id).await.unwrap().is_none());
    assert!(!fake.calls().contains(&"task_turn"));

    start(&host, id, None, &owner).await.unwrap();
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
    let refused = crate::lifecycle::bind(id, INSTANCE, "{}", &stale)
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
    crate::lifecycle::bind(id, INSTANCE, "{}", &owner)
        .await
        .unwrap();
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
    let refused = crate::lifecycle::bind(id, INSTANCE, "{}", &attempt)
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

    // A restarted Gateway's resume takes the start over while the old attempt still waits on core.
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
async fn queued_task_edit_single_child_cannot_be_edited_or_bound(_app: Application) {
    let _fake = fake("awake").await;
    let (id, child) = queued_group().await;
    tasks_store::sql("DELETE FROM tasks WHERE id=?1")
        .unwrap()
        .bind(child)
        .statement()
        .await
        .unwrap();
    let refusal = crate::lifecycle::bind_claimed(id, INSTANCE, "{}")
        .await
        .unwrap_err();
    assert_eq!(refusal.code, "tasks.one_subtask");
    assert!(store::workflow(id).await.unwrap().is_none());
    tasks_store::release_reservation(id).await.unwrap();
    let before = tasks::show(id).await.unwrap();
    let refusal = tasks::update(id, &json!({"title":"Rejected"}))
        .await
        .unwrap_err();
    assert_eq!(refusal.code, "tasks.one_subtask");
    assert_eq!(tasks::show(id).await.unwrap(), before);
}
