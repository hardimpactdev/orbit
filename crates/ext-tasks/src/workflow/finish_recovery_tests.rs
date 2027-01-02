//! Focused reproduction and regression tests for explicit operator recovery of a verified
//! task-branch commit through `task:finish` after initial interactive `dispatch_failed`.

use std::sync::Arc;

use chrono::Utc;
use laravel::Application;
use orbit_extension::{OperationStatus, Refusal};
use orbit_proto::{
    conn::{Event, Observation, OpenRequest, ReceiptFile, RequestKind, Standing},
    instance_check::{Checked, Commit},
};
use serde_json::json;
use tokio::sync::Notify;
use uuid::Uuid;

use super::{
    wake_tests::{BASE, Fake, HEAD, INSTANCE, NAME, app, fake, interactive_started},
    *,
};

const OTHER_COMMIT: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

async fn seed_instance_row(branch: Option<&str>, base: Option<&str>) {
    tasks_store::sql(
        "INSERT INTO instances (id, project_id, node, branch, root, starting_commit)
         VALUES (?1, 1, (SELECT id FROM nodes WHERE name = 'dev'), ?2, NULL, ?3)",
    )
    .unwrap()
    .bind(INSTANCE)
    .bind(branch)
    .bind(base)
    .statement()
    .await
    .unwrap();
}

/// Seeds an interactive task in the exact initial `dispatch_failed` state (`turns=0`,
/// `last_run_id=None`, `candidate_commit=None`, `agent.state=failed`, `agent.thread_id=None`).
async fn dispatch_failed_task(fake: &Arc<Fake>) -> (Row, Uuid) {
    let group = interactive_started().await;
    seed_instance_row(Some(NAME), Some(BASE)).await;
    let host = fake.host();
    *fake.turn_refusal.lock().unwrap() = Some(Refusal::new(502, "conn.prompt_failed", "timed out"));

    start_claimed(&host, group.id).await.unwrap();
    *fake.turn_refusal.lock().unwrap() = None;

    let task = tasks::find(group.id).await.unwrap();
    let view = interactive_view(&task).await.unwrap();
    assert_eq!(view["phase"], "dispatch_failed", "{view}");
    let pending_request_id = Uuid::parse_str(view["pending_request_id"].as_str().unwrap()).unwrap();
    (task, pending_request_id)
}

fn recovery_input(commit: &str, pending_request_id: Uuid) -> InteractiveFinishInput {
    InteractiveFinishInput::Recover(FinishRecovery {
        commit: Commit::parse(commit).unwrap(),
        pending_request_id,
    })
}

fn obs(event_id: &str, thread_id: &str, event: Event) -> Observation {
    Observation {
        instance_id: u64::try_from(INSTANCE).unwrap(),
        event_id: event_id.into(),
        thread_id: thread_id.into(),
        project_id: "proj-ws".into(),
        delegated: false,
        occurred_at: Utc::now(),
        initial: false,
        event,
    }
}

fn delivery_receipt_file(commit: &str) -> ReceiptFile {
    ReceiptFile::Present(
        json!({
            "candidate_commit": commit,
            "check_results": [{"command": "cargo test", "status": "passed"}],
            "objective_evidence":[{"id":"test","evidence":"Checked checkout."}], "verification_summary": "Targeted checks passed.",
        })
        .to_string(),
    )
}

#[test]
fn parse_validates_empty_normal_and_paired_recovery_inputs() {
    assert_eq!(
        InteractiveFinishInput::parse(b"").unwrap(),
        InteractiveFinishInput::Normal
    );
    assert_eq!(
        InteractiveFinishInput::parse(b" \n\t ").unwrap(),
        InteractiveFinishInput::Normal
    );
    assert_eq!(
        InteractiveFinishInput::parse(b"{}").unwrap(),
        InteractiveFinishInput::Normal
    );

    let req = Uuid::new_v4();
    let upper_sha = HEAD.to_ascii_uppercase();
    let parsed = InteractiveFinishInput::parse(
        format!(r#"{{"candidate_commit":"{upper_sha}","pending_request_id":"{req}"}}"#).as_bytes(),
    )
    .unwrap();
    assert_eq!(parsed, recovery_input(HEAD, req));

    let sha256 = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    let parsed_256 = InteractiveFinishInput::parse(
        format!(r#"{{"candidate_commit":"{sha256}","pending_request_id":"{req}"}}"#).as_bytes(),
    )
    .unwrap();
    assert_eq!(parsed_256, recovery_input(sha256, req));

    let bad_bodies: Vec<String> = vec![
        "not json".into(),
        "[]".into(),
        "null".into(),
        r#"{"candidate_commit": null}"#.into(),
        r#"{"pending_request_id": null}"#.into(),
        r#"{"candidate_commit": null, "pending_request_id": null}"#.into(),
        format!(r#"{{"candidate_commit":"{HEAD}"}}"#),
        format!(r#"{{"pending_request_id":"{req}"}}"#),
        format!(r#"{{"candidate_commit":"{HEAD}","pending_request_id":"{req}","extra":true}}"#),
        format!(
            r#"{{"candidate_commit":"{HEAD}","candidate_commit":"{HEAD}","pending_request_id":"{req}"}}"#
        ),
        format!(r#"{{"candidate_commit":"1234","pending_request_id":"{req}"}}"#),
        format!(
            r#"{{"candidate_commit":"{HEAD}","pending_request_id":"{}"}}"#,
            Uuid::nil()
        ),
        format!(r#"{{"candidate_commit":"{HEAD}","pending_request_id":"not-a-uuid"}}"#),
    ];
    for body in &bad_bodies {
        let err = InteractiveFinishInput::parse(body.as_bytes()).unwrap_err();
        assert_eq!(err.status, 422, "body={body}");
        assert_eq!(err.code, "validation_failed", "body={body}");
    }
}

#[laravel::test(app = app)]
async fn reproduces_initial_interactive_dispatch_failed_refuses_finish_without_redispatch(
    _app: Application,
) {
    let fake = fake("awake").await;
    let host = fake.host();
    let (task, _pending_request_id) = dispatch_failed_task(&fake).await;

    let view = interactive_view(&task).await.unwrap();
    assert_eq!(view["phase"], "dispatch_failed", "{view}");
    assert_eq!(view["turns"], 0, "{view}");
    assert!(view["last_run_id"].is_null(), "{view}");
    assert!(view["candidate_commit"].is_null(), "{view}");
    assert_eq!(view["ready_to_finish"], false, "{view}");
    assert!(view["pending_request_id"].is_string(), "{view}");
    assert_eq!(view["agent"]["state"], "failed", "{view}");
    assert!(view["agent"]["thread_id"].is_null(), "{view}");

    // Startup reconciliation must not redispatch the failed initial prompt.
    reconcile(&host).await.unwrap();
    assert_eq!(fake.calls(), ["task_turn"]);

    // Normal Finish continues to refuse with `tasks.dispatch_unacknowledged`.
    let refused = check_interactive_finish(&*host, &task, &InteractiveFinishInput::Normal)
        .await
        .unwrap_err();
    assert_eq!(refused.status, 409);
    assert_eq!(refused.code, "tasks.dispatch_unacknowledged");
}

#[laravel::test(app = app)]
async fn recovers_verified_commit_into_normal_check_and_independent_review_without_redispatch(
    _app: Application,
) {
    let fake = fake("awake").await;
    let host = fake.host();
    let (task, pending_request_id) = dispatch_failed_task(&fake).await;
    fake.receipts
        .lock()
        .unwrap()
        .insert(pending_request_id.to_string(), delivery_receipt_file(HEAD));
    let original_prompt = fake.prompts.lock().unwrap()[0].clone();
    check::set_command(task.project_id, &json!("cargo test --locked"))
        .await
        .unwrap();

    let input = recovery_input(HEAD, pending_request_id);
    check_interactive_finish(&*host, &task, &input)
        .await
        .unwrap();

    // Hold call #2 (`tasks.check`) until `interactive_finish` finishes `record_check`, matching the
    // real Hub where the task lock prevents `check_finished` from racing `record_check`.
    let check_gate = Arc::new(Notify::new());
    {
        let mut gates = fake.check_gates.lock().unwrap();
        gates.push_back(None);
        gates.push_back(Some(Arc::clone(&check_gate)));
    }

    let outcome = interactive_finish(&host, task.id, input).await.unwrap();
    assert_eq!(outcome.task_id, task.id);
    assert_eq!(outcome.candidate_commit.as_str(), HEAD);
    assert!(!outcome.already_finishing);
    let check_op = outcome
        .check_operation_id
        .expect("tasks.check operation started");

    // The operator provided a real delivery receipt for the saved objective.
    assert!(store::has_handoffs(task.id).await.unwrap());

    // Verify durable workflow & view right after recovery commits.
    let updated = tasks::find(task.id).await.unwrap();
    assert!(updated.attention.is_none());
    let view = interactive_view(&updated).await.unwrap();
    assert_eq!(view["phase"], "finishing", "{view}");
    assert_eq!(view["turns"], 0, "{view}");
    assert!(view["last_run_id"].is_null(), "{view}");
    assert_eq!(view["candidate_commit"], HEAD, "{view}");
    assert!(view["pending_request_id"].is_null(), "{view}");
    assert_eq!(view["agent"]["state"], "done", "{view}");
    assert!(view["agent"]["thread_id"].is_null(), "{view}");

    let wf = store::workflow(task.id).await.unwrap().unwrap();
    assert!(matches!(
        wf.step,
        Step::Checking {
            handoff: 1..,
            ref commit,
            operation: Some(op),
            corrected: false,
        } if commit.as_str() == HEAD && op == check_op
    ));
    assert_eq!(
        wf.interactive.as_ref().unwrap().recovered_request_id,
        Some(pending_request_id)
    );

    // Release `tasks.check` and wait for it to settle and launch the independent Reviewer.
    check_gate.notify_one();
    let settled = fake.settle(check_op).await.unwrap();
    assert_eq!(settled.status, OperationStatus::Succeeded);

    // Inspect both `instance_check` calls:
    // #1: recovery verification with `command: None` and baseline `merge_round`.
    // #2: normal `tasks.check` with project check command and `merge_round: None`.
    let checks = fake.check_calls.lock().unwrap().clone();
    assert_eq!(checks.len(), 2, "{checks:?}");
    assert_eq!(checks[0].instance, INSTANCE);
    assert_eq!(checks[0].candidate.as_str(), HEAD);
    assert_eq!(checks[0].command, None);
    let baseline = checks[0]
        .merge_round
        .as_ref()
        .expect("baseline merge_round");
    assert_eq!(baseline.head.as_str(), BASE);
    assert_eq!(baseline.base.as_str(), BASE);
    assert_eq!(baseline.base_branch, "main");
    assert_eq!(checks[1].instance, INSTANCE);
    assert_eq!(checks[1].candidate.as_str(), HEAD);
    assert_eq!(checks[1].command.as_deref(), Some("cargo test --locked"));
    assert!(checks[1].merge_round.is_none());

    // Task moved to `reviewing` and launched an independent Reviewer, never resending the original prompt.
    let reviewing = tasks::find(task.id).await.unwrap();
    assert_eq!(tasks::status_of(&reviewing).unwrap(), TaskStatus::Reviewing);
    let agents = store::agents(task.id, None).await.unwrap();
    let reviewer = agents
        .iter()
        .find(|agent| agent.role == Role::Reviewer)
        .expect("independent reviewer created");
    assert_eq!(
        reviewer.state,
        AgentState::Working.as_str(),
        "calls={:?} agents={agents:?} wf={:?}",
        fake.calls(),
        store::workflow(task.id).await.unwrap()
    );
    let prompts = fake.prompts.lock().unwrap().clone();
    assert_eq!(prompts.len(), 2);
    assert_ne!(prompts[1], original_prompt);
    assert!(
        prompts[1].contains(&format!("{BASE}..{HEAD}")),
        "reviewer prompt missing diff range: {}",
        prompts[1]
    );
}

#[laravel::test(app = app)]
async fn refuses_recovery_for_mismatch_empty_instance_and_checkout_failures(_app: Application) {
    let fake = fake("awake").await;
    let host = fake.host();
    let (task, pending_request_id) = dispatch_failed_task(&fake).await;

    // Wrong pending_request_id.
    let err = check_interactive_finish(&*host, &task, &recovery_input(HEAD, Uuid::new_v4()))
        .await
        .unwrap_err();
    assert_eq!(err.code, "tasks.pending_request_mismatch");

    // Empty candidate commit (matches starting_commit baseline).
    let err = check_interactive_finish(&*host, &task, &recovery_input(BASE, pending_request_id))
        .await
        .unwrap_err();
    assert_eq!(err.code, "tasks.recovery_empty_candidate");

    // Asleep instance.
    *fake.power.lock().unwrap() = "asleep";
    let err = check_interactive_finish(&*host, &task, &recovery_input(HEAD, pending_request_id))
        .await
        .unwrap_err();
    assert_eq!(err.code, "tasks.instance_unavailable");
    *fake.power.lock().unwrap() = "awake";

    // Busy instance.
    *fake.instance_override.lock().unwrap() = Some(Box::new(|facts| facts.busy = true));
    let err = check_interactive_finish(&*host, &task, &recovery_input(HEAD, pending_request_id))
        .await
        .unwrap_err();
    assert_eq!(err.code, "tasks.instance_unavailable");

    // Non-restricted or wrong branch instance.
    *fake.instance_override.lock().unwrap() = Some(Box::new(|facts| facts.restricted = false));
    let err = check_interactive_finish(&*host, &task, &recovery_input(HEAD, pending_request_id))
        .await
        .unwrap_err();
    assert_eq!(err.code, "tasks.instance_unavailable");

    *fake.instance_override.lock().unwrap() =
        Some(Box::new(|facts| facts.branch = Some("main".into())));
    let err = check_interactive_finish(&*host, &task, &recovery_input(HEAD, pending_request_id))
        .await
        .unwrap_err();
    assert_eq!(err.code, "tasks.instance_unavailable");
    *fake.instance_override.lock().unwrap() = None;

    // Offline node.
    *fake.node_offline.lock().unwrap() = true;
    let err = check_interactive_finish(&*host, &task, &recovery_input(HEAD, pending_request_id))
        .await
        .unwrap_err();
    assert_eq!(err.code, "tasks.instance_unavailable");
    *fake.node_offline.lock().unwrap() = false;

    // Pending wake request.
    tasks_store::request_wake(task.id, Utc::now())
        .await
        .unwrap();
    let err = check_interactive_finish(&*host, &task, &recovery_input(HEAD, pending_request_id))
        .await
        .unwrap_err();
    assert_eq!(err.code, "tasks.instance_waking");
    tasks_store::clear_wake(task.id).await.unwrap();

    // Missing starting_commit baseline.
    tasks_store::sql("UPDATE instances SET starting_commit = NULL WHERE id = ?1")
        .unwrap()
        .bind(INSTANCE)
        .statement()
        .await
        .unwrap();
    let err = check_interactive_finish(&*host, &task, &recovery_input(HEAD, pending_request_id))
        .await
        .unwrap_err();
    assert_eq!(err.code, "tasks.instance_unavailable");
    tasks_store::sql("UPDATE instances SET starting_commit = ?2 WHERE id = ?1")
        .unwrap()
        .bind(INSTANCE)
        .bind(BASE)
        .statement()
        .await
        .unwrap();

    // Dirty / wrong-HEAD / wrong-branch checkout reported by `instance_check`.
    fake.check_results.lock().unwrap().push_back(Ok(Checked {
        objective_results: vec![],
        project_exit_code: None,
        deliverables: Vec::new(),
        exit_code: 1,
        output: "The task branch has uncommitted changes:\n M src/lib.rs".into(),
        report: None,
    }));
    let err = interactive_finish(&host, task.id, recovery_input(HEAD, pending_request_id))
        .await
        .unwrap_err();
    assert_eq!(err.code, "tasks.recovery_checkout_mismatch");
    assert!(
        err.message.contains("uncommitted changes"),
        "{}",
        err.message
    );

    // Non-ancestor refusal text from `instance_check` is rewritten to mention starting_commit.
    fake.check_results.lock().unwrap().push_back(Ok(Checked {
        objective_results: vec![],
        project_exit_code: None,
        deliverables: Vec::new(),
        exit_code: 1,
        output: CHECK_ANCESTRY_REFUSED.into(),
        report: None,
    }));
    let err = interactive_finish(&host, task.id, recovery_input(HEAD, pending_request_id))
        .await
        .unwrap_err();
    assert_eq!(err.code, "tasks.recovery_checkout_mismatch");
    assert!(
        err.message.contains("starting commit") && err.message.contains(BASE),
        "{}",
        err.message
    );

    // Transport/host failure during `instance_check` propagates and leaves state untouched.
    fake.check_results
        .lock()
        .unwrap()
        .push_back(Err(Refusal::new(
            503,
            "instance.check_unavailable",
            "node unreachable",
        )));
    let err = interactive_finish(&host, task.id, recovery_input(HEAD, pending_request_id))
        .await
        .unwrap_err();
    assert_eq!(err.code, "instance.check_unavailable");

    // After all refusals, task stays in `dispatch_failed` with zero handoffs and zero `tasks.check`.
    let unchanged = tasks::find(task.id).await.unwrap();
    let view = interactive_view(&unchanged).await.unwrap();
    assert_eq!(view["phase"], "dispatch_failed", "{view}");
    assert_eq!(view["turns"], 0, "{view}");
    assert!(!store::has_handoffs(task.id).await.unwrap());
    assert!(pending_check(task.id).await.unwrap().is_none());
}

#[laravel::test(app = app)]
async fn refuses_recovery_for_non_initial_active_acknowledged_or_ended_states(_app: Application) {
    let fake = fake("awake").await;
    let host = fake.host();
    let (task, pending_request_id) = dispatch_failed_task(&fake).await;
    let input = recovery_input(HEAD, pending_request_id);

    // 1. Attention cleared (`phase == "working"`, not `dispatch_failed`).
    tasks_store::clear(task.id, Utc::now()).await.unwrap();
    let fresh = tasks::find(task.id).await.unwrap();
    let err = check_interactive_finish(&*host, &fresh, &input)
        .await
        .unwrap_err();
    assert_eq!(err.code, "tasks.recovery_not_applicable");
    tasks_store::flag(
        task.id,
        AttentionReason::TurnFailed,
        Some("failed"),
        Utc::now(),
    )
    .await
    .unwrap();

    // 2. Existing accepted turn row in `task_agent_turns`.
    let agent_id = store::agents(task.id, None).await.unwrap()[0].id;
    tasks_store::sql(
        "INSERT INTO task_agent_turns (agent_id, request_id, provider, model, effort, state, created_at)
         VALUES (?1, ?2, 'codex', 'gpt-5', NULL, 'accepted', ?3)",
    )
    .unwrap()
    .bind(agent_id)
    .bind(Uuid::new_v4().to_string())
    .bind(tasks_store::ts(Utc::now()))
    .statement()
    .await
    .unwrap();
    let fresh = tasks::find(task.id).await.unwrap();
    let err = check_interactive_finish(&*host, &fresh, &input)
        .await
        .unwrap_err();
    assert_eq!(err.code, "tasks.recovery_not_applicable");
    tasks_store::sql("DELETE FROM task_agent_turns WHERE agent_id = ?1 AND state = 'accepted'")
        .unwrap()
        .bind(agent_id)
        .statement()
        .await
        .unwrap();

    // 3. Agent not in `failed` state (e.g., `working`).
    store::state(agent_id, AgentState::Working).await.unwrap();
    let fresh = tasks::find(task.id).await.unwrap();
    let err = check_interactive_finish(&*host, &fresh, &input)
        .await
        .unwrap_err();
    assert_eq!(err.code, "tasks.recovery_not_applicable");
    store::state(agent_id, AgentState::Failed).await.unwrap();

    // 4. Existing handoff row.
    tasks_store::sql(
        "INSERT INTO task_handoffs (task_id, work_id, agent_id, run_id, kind, commit_sha, receipt, created_at)
         VALUES (?1, ?1, ?2, 'run-x', 'delivery', ?3, '{}', ?4)",
    )
    .unwrap()
    .bind(task.id)
    .bind(agent_id)
    .bind(HEAD)
    .bind(tasks_store::ts(Utc::now()))
    .statement()
    .await
    .unwrap();
    let fresh = tasks::find(task.id).await.unwrap();
    let err = check_interactive_finish(&*host, &fresh, &input)
        .await
        .unwrap_err();
    assert_eq!(err.code, "tasks.recovery_not_applicable");
    tasks_store::sql("DELETE FROM task_handoffs WHERE task_id = ?1")
        .unwrap()
        .bind(task.id)
        .statement()
        .await
        .unwrap();

    // 5. Existing accepted/running turn (after `start` succeeds).
    start_claimed(&host, task.id).await.unwrap();
    let fresh = tasks::find(task.id).await.unwrap();
    let err = check_interactive_finish(&*host, &fresh, &input)
        .await
        .unwrap_err();
    assert_eq!(err.code, "tasks.turn_in_progress");

    // 6. Settled `InteractiveIdle` turn: recovery refused, normal Finish works.
    let agent = store::agents(task.id, None).await.unwrap().pop().unwrap();
    let thread_id = agent.conversation_id.unwrap();
    let wf = store::workflow(task.id).await.unwrap().unwrap();
    let Step::Agent(active) = wf.step else {
        panic!("expected active agent");
    };
    let Turn::Accepted { run_id, .. } = active.turn else {
        panic!("expected accepted turn");
    };
    fake.receipts
        .lock()
        .unwrap()
        .insert(pending_request_id.to_string(), delivery_receipt_file(HEAD));
    observe(
        Arc::clone(&host),
        &obs(
            "ev-fin",
            &thread_id,
            Event::TurnFinished {
                run_id: run_id.clone(),
            },
        ),
    )
    .await
    .unwrap();
    observe(
        Arc::clone(&host),
        &obs(
            "ev-settle",
            &thread_id,
            Event::WorkSettled {
                run_id: run_id.clone(),
            },
        ),
    )
    .await
    .unwrap();

    let idle = tasks::find(task.id).await.unwrap();
    let err = check_interactive_finish(&*host, &idle, &input)
        .await
        .unwrap_err();
    assert_eq!(err.code, "tasks.recovery_not_applicable");

    // Normal Finish succeeds on idle, and subsequent recovery call with arbitrary payload is refused.
    let normal = interactive_finish(&host, task.id, InteractiveFinishInput::Normal)
        .await
        .unwrap();
    assert_eq!(normal.candidate_commit.as_str(), HEAD);
    let finishing = tasks::find(task.id).await.unwrap();
    let err = check_interactive_finish(&*host, &finishing, &input)
        .await
        .unwrap_err();
    assert_eq!(err.code, "tasks.already_finishing");
}

#[laravel::test(app = app)]
async fn handles_buffered_observations_and_delayed_delivery_before_and_after_recovery(
    _app: Application,
) {
    let fake = fake("awake").await;
    let host = fake.host();
    let (task, pending_request_id) = dispatch_failed_task(&fake).await;
    let input = recovery_input(HEAD, pending_request_id);

    // 1. Open buffered Input request -> refuses `tasks.awaiting_input`.
    observe(
        Arc::clone(&host),
        &obs(
            "ev-1",
            "thread-late",
            Event::Input {
                run_id: Some("run-late".into()),
                request_id: "req-1".into(),
            },
        ),
    )
    .await
    .unwrap();
    let fresh = tasks::find(task.id).await.unwrap();
    let err = check_interactive_finish(&*host, &fresh, &input)
        .await
        .unwrap_err();
    assert_eq!(err.code, "tasks.awaiting_input");

    // 2. Cleared without WorkSettled -> still unsettled -> refuses `tasks.turn_in_progress`.
    observe(
        Arc::clone(&host),
        &obs(
            "ev-2",
            "thread-late",
            Event::Cleared {
                request_id: "req-1".into(),
            },
        ),
    )
    .await
    .unwrap();
    let fresh = tasks::find(task.id).await.unwrap();
    let err = check_interactive_finish(&*host, &fresh, &input)
        .await
        .unwrap_err();
    assert_eq!(err.code, "tasks.turn_in_progress");

    // 3. TurnFinished without WorkSettled -> still refuses `tasks.turn_in_progress`.
    observe(
        Arc::clone(&host),
        &obs(
            "ev-3",
            "thread-late",
            Event::TurnFinished {
                run_id: "run-late".into(),
            },
        ),
    )
    .await
    .unwrap();
    let fresh = tasks::find(task.id).await.unwrap();
    let err = check_interactive_finish(&*host, &fresh, &input)
        .await
        .unwrap_err();
    assert_eq!(err.code, "tasks.turn_in_progress");

    // Neither a refused wait nor a failed run confirms that delegated work settled.
    for (id, event) in [
        (
            "ev-refused",
            Event::WaitRefused {
                run_id: "run-late".into(),
                message: "wait refused".into(),
            },
        ),
        (
            "ev-failed",
            Event::TurnFailed {
                run_id: "run-late-2".into(),
                error_class: None,
                error_code: None,
                error_reason: None,
            },
        ),
    ] {
        observe(Arc::clone(&host), &obs(id, "thread-late", event))
            .await
            .unwrap();
        let err = check_interactive_finish(&*host, &task, &input)
            .await
            .unwrap_err();
        assert_eq!(err.code, "tasks.turn_in_progress");
    }
    assert!(fake.receipt_reads.lock().unwrap().is_empty());

    // 4. Read only the pending handoff after settlement. An unavailable node cannot prove absence.
    fake.receipts.lock().unwrap().insert(
        pending_request_id.to_string(),
        delivery_receipt_file(OTHER_COMMIT),
    );
    observe(
        Arc::clone(&host),
        &obs(
            "ev-4",
            "thread-late",
            Event::WorkSettled {
                run_id: "run-late".into(),
            },
        ),
    )
    .await
    .unwrap();
    let fresh = tasks::find(task.id).await.unwrap();
    *fake.receipt_refusal.lock().unwrap() =
        Some(Refusal::new(502, "conn.receipt_failed", "node unavailable"));
    let unavailable = check_interactive_finish(&*host, &fresh, &input)
        .await
        .unwrap_err();
    assert_eq!(unavailable.code, "conn.receipt_failed");
    *fake.receipt_refusal.lock().unwrap() = None;
    let err = check_interactive_finish(&*host, &fresh, &input)
        .await
        .unwrap_err();
    assert_eq!(err.code, "tasks.recovery_conflict");

    assert_eq!(
        *fake.receipt_reads.lock().unwrap(),
        [pending_request_id.to_string()]
    );

    fake.receipts
        .lock()
        .unwrap()
        .insert(pending_request_id.to_string(), ReceiptFile::Unreadable);
    let unreadable = check_interactive_finish(&*host, &fresh, &input)
        .await
        .unwrap_err();
    assert_eq!(unreadable.code, "tasks.recovery_conflict");
    fake.receipts.lock().unwrap().clear();
    assert_eq!(
        check_interactive_finish(&*host, &fresh, &input)
            .await
            .unwrap_err()
            .code,
        "tasks.recovery_conflict"
    );

    // 5. A matching receipt under the same handoff ID clears the conflict.
    fake.receipts
        .lock()
        .unwrap()
        .insert(pending_request_id.to_string(), delivery_receipt_file(HEAD));
    observe(
        Arc::clone(&host),
        &obs(
            "ev-5",
            "thread-late",
            Event::WorkSettled {
                run_id: "run-late-2".into(),
            },
        ),
    )
    .await
    .unwrap();
    let fresh = tasks::find(task.id).await.unwrap();
    check_interactive_finish(&*host, &fresh, &input)
        .await
        .unwrap();

    // Hold `tasks.check` (call #2) open so delayed observations arrive while `Step::Checking` is active.
    let gate = Arc::new(Notify::new());
    {
        let mut gates = fake.check_gates.lock().unwrap();
        gates.push_back(None);
        gates.push_back(Some(Arc::clone(&gate)));
    }
    fake.check_results.lock().unwrap().push_back(Ok(Checked {
        objective_results: vec![],
        project_exit_code: None,
        deliverables: Vec::new(),
        exit_code: 0,
        output: String::new(),
        report: None,
    }));
    let outcome = interactive_finish(&host, task.id, input).await.unwrap();
    assert!(!outcome.already_finishing);
    let check_op = outcome.check_operation_id.unwrap();

    // 6. Delayed observations arriving AFTER recovery committed Step::Checking are ignored.
    observe(
        Arc::clone(&host),
        &obs(
            "ev-6",
            "thread-late",
            Event::TurnFailed {
                run_id: "run-late".into(),
                error_class: None,
                error_code: None,
                error_reason: None,
            },
        ),
    )
    .await
    .unwrap();
    observe(
        Arc::clone(&host),
        &obs(
            "ev-7",
            "thread-late",
            Event::WorkSettled {
                run_id: "run-late-3".into(),
            },
        ),
    )
    .await
    .unwrap();
    let wf = store::workflow(task.id).await.unwrap().unwrap();
    assert!(
        matches!(wf.step, Step::Checking { handoff: 1.., .. }),
        "late observation must not disturb Step::Checking"
    );
    gate.notify_one();
    let settled = fake.settle(check_op).await.unwrap();
    assert_eq!(settled.status, OperationStatus::Succeeded);
}

#[laravel::test(app = app)]
async fn refuses_recovery_when_late_acceptance_or_settlement_races_instance_check(
    _app: Application,
) {
    let fake = fake("awake").await;
    let host = fake.host();
    let (task, pending_request_id) = dispatch_failed_task(&fake).await;
    fake.receipts
        .lock()
        .unwrap()
        .insert(pending_request_id.to_string(), delivery_receipt_file(HEAD));

    let entered = Arc::new(Notify::new());
    let gate = Arc::new(Notify::new());
    *fake.check_entered.lock().unwrap() = Some(Arc::clone(&entered));
    fake.check_gates
        .lock()
        .unwrap()
        .push_back(Some(Arc::clone(&gate)));

    let host_task = Arc::clone(&host);
    let finish_job = laravel::task::spawn(async move {
        interactive_finish(
            &host_task,
            task.id,
            recovery_input(HEAD, pending_request_id),
        )
        .await
    });
    tokio::time::timeout(std::time::Duration::from_secs(5), entered.notified())
        .await
        .expect("instance_check entered");

    // Simulate late acceptance mutating the task to `Turn::Accepted` while `instance_check` was in flight.
    let mut wf = store::workflow(task.id).await.unwrap().unwrap();
    let Step::Agent(active) = &mut wf.step else {
        panic!("expected active agent");
    };
    let agent_id = active.id;
    active.turn = Turn::Accepted {
        run_id: "run-late-accept".into(),
        requests: Vec::new(),
        ended: false,
        terminal: false,
        later: Vec::new(),
        accepted_at: Some(Utc::now()),
        last_progress_at: Some(Utc::now()),
        baseline_progress: None,
        progress: None,
        checkpoint: None,
        ended_at: None,
        unreachable: false,
    };
    store::save(task.id, &wf).await.unwrap();
    tasks_store::sql(
        "UPDATE task_agents SET environment_id = 'env', conversation_id = 'thread-late-accept', state = 'working' WHERE id = ?1",
    )
    .unwrap()
    .bind(agent_id)
    .statement()
    .await
    .unwrap();
    tasks_store::clear(task.id, Utc::now()).await.unwrap();

    gate.notify_one();
    let err = finish_job.await.unwrap().unwrap_err();
    assert_eq!(err.code, "tasks.turn_in_progress");

    // Recovery must not have overwritten the late-accepted turn or started `tasks.check`.
    let wf_after = store::workflow(task.id).await.unwrap().unwrap();
    assert!(matches!(
        wf_after.step,
        Step::Agent(ActiveAgent {
            turn: Turn::Accepted { ref run_id, .. },
            ..
        }) if run_id == "run-late-accept"
    ));
    assert!(wf_after.interactive.unwrap().finished_commit.is_none());
    assert_eq!(fake.check_calls.lock().unwrap().len(), 1);
}

#[laravel::test(app = app)]
async fn handles_recovery_retries_interrupted_check_and_mismatched_replays(_app: Application) {
    let fake = fake("awake").await;
    let host = fake.host();
    let (task, pending_request_id) = dispatch_failed_task(&fake).await;
    fake.receipts
        .lock()
        .unwrap()
        .insert(pending_request_id.to_string(), delivery_receipt_file(HEAD));
    let input = recovery_input(HEAD, pending_request_id);

    // The node fails immediately. As in the Hub, check_finished must wait for
    // Finish to record and return the operation ID before it can clear that ID.
    let settlement = Arc::new(tokio::sync::Barrier::new(2));
    fake.task_lock_barriers
        .lock()
        .unwrap()
        .insert(task.id.to_string(), Arc::clone(&settlement));
    fake.check_results.lock().unwrap().push_back(Ok(Checked {
        objective_results: vec![],
        project_exit_code: None,
        deliverables: Vec::new(),
        exit_code: 0,
        output: String::new(),
        report: None,
    }));
    fake.check_results
        .lock()
        .unwrap()
        .push_back(Err(Refusal::new(
            503,
            "instance.check_unavailable",
            "interrupted",
        )));

    let first = interactive_finish(&host, task.id, input.clone())
        .await
        .unwrap();
    assert!(!first.already_finishing);
    let op1 = first.check_operation_id.unwrap();
    assert_eq!(fake.check_operations(), [op1]);
    assert_eq!(
        pending_check(task.id).await.unwrap().unwrap().operation,
        Some(op1)
    );
    tokio::time::timeout(std::time::Duration::from_secs(5), settlement.wait())
        .await
        .expect("failed check reached the task lock");
    let settled1 = fake.settle(op1).await.unwrap();
    assert_eq!(settled1.status, OperationStatus::Failed);

    // Task is now in Step::Checking { operation: None } with AttentionReason::CheckFailed.
    assert!(
        pending_check(task.id)
            .await
            .unwrap()
            .unwrap()
            .operation
            .is_none()
    );
    let after_fail = tasks::find(task.id).await.unwrap();
    assert_eq!(
        after_fail.attention.as_ref().unwrap().reason,
        AttentionReason::CheckFailed
    );

    // Mismatched commit or mismatched pending_request_id refuses `tasks.already_finishing`.
    let err = check_interactive_finish(
        &*host,
        &after_fail,
        &recovery_input(OTHER_COMMIT, pending_request_id),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, "tasks.already_finishing");

    let err = check_interactive_finish(&*host, &after_fail, &recovery_input(HEAD, Uuid::new_v4()))
        .await
        .unwrap_err();
    assert_eq!(err.code, "tasks.already_finishing");

    // The failed task parks while nobody is there; the retry finds its task instance awake again.
    super::wake_tests::rested(&fake).await;
    // Gate the retried `tasks.check` so we can verify in-flight idempotent retries.
    let check_entered = Arc::new(Notify::new());
    let check_gate = Arc::new(Notify::new());
    *fake.check_entered.lock().unwrap() = Some(Arc::clone(&check_entered));
    fake.check_gates
        .lock()
        .unwrap()
        .push_back(Some(Arc::clone(&check_gate)));

    let retried = interactive_finish(&host, task.id, input.clone())
        .await
        .unwrap();
    assert!(retried.already_finishing);
    assert_eq!(retried.candidate_commit.as_str(), HEAD);
    let op2 = retried.check_operation_id.unwrap();
    assert_ne!(op2, op1);
    tokio::time::timeout(std::time::Duration::from_secs(5), check_entered.notified())
        .await
        .expect("retried tasks.check entered");
    // The started check superseded the last one's diagnosis: no stale `check_failed` while it runs.
    assert!(tasks::find(task.id).await.unwrap().attention.is_none());

    // In-flight repeat with same recovery payload returns the running op without starting another.
    let same_replay = interactive_finish(&host, task.id, input).await.unwrap();
    assert!(same_replay.already_finishing);
    assert_eq!(same_replay.check_operation_id, Some(op2));

    // In-flight repeat with empty Normal payload also returns the running op.
    let normal_replay = interactive_finish(&host, task.id, InteractiveFinishInput::Normal)
        .await
        .unwrap();
    assert!(normal_replay.already_finishing);
    assert_eq!(normal_replay.check_operation_id, Some(op2));

    // `start` while checking runs must not redispatch the original implementer prompt.
    start_claimed(&host, task.id).await.unwrap();
    assert_eq!(
        fake.calls()
            .into_iter()
            .filter(|call| *call == "task_turn")
            .count(),
        1
    );

    assert_eq!(fake.check_operations(), [op1, op2]);

    // Release check -> succeeds -> Reviewer launches once.
    check_gate.notify_one();
    let settled2 = fake.settle(op2).await.unwrap();
    assert_eq!(settled2.status, OperationStatus::Succeeded);
    assert_eq!(fake.check_operations(), [op1, op2]);
    assert_eq!(
        tasks::status_of(&tasks::find(task.id).await.unwrap()).unwrap(),
        TaskStatus::Reviewing
    );
    assert_eq!(
        fake.calls()
            .into_iter()
            .filter(|call| *call == "task_turn")
            .count(),
        2
    );
}

/// A check that starts clears the task's stale `check_failed` at once, while it is still in flight; a check that does
/// not start, and any other hold, keep the task's attention.
#[laravel::test(app = app)]
async fn a_started_check_clears_a_stale_check_failed_while_it_runs(_app: Application) {
    let fake = fake("awake").await;
    let host = fake.host();
    let (task, _) = dispatch_failed_task(&fake).await;
    let mut workflow = store::workflow(task.id).await.unwrap().unwrap();
    workflow.step = Step::Checking {
        handoff: 1,
        commit: Commit::parse(HEAD).unwrap(),
        operation: None,
        corrected: false,
    };
    store::save(task.id, &workflow).await.unwrap();
    let reason = |task: i64| async move {
        tasks::find(task)
            .await
            .unwrap()
            .attention
            .map(|attention| attention.reason)
    };

    // A start the busy check lock refuses keeps the diagnosis.
    tasks_store::flag(
        task.id,
        AttentionReason::CheckFailed,
        Some("The Project check failed."),
        Utc::now(),
    )
    .await
    .unwrap();
    fake.busy.lock().unwrap().push(format!("check:{}", task.id));
    let pending = pending_check(task.id).await.unwrap().unwrap();
    crate::check::start(&host, task.id, pending)
        .await
        .unwrap_err();
    assert_eq!(reason(task.id).await, Some(AttentionReason::CheckFailed));
    assert_eq!(fake.check_operations(), Vec::<Uuid>::new());
    fake.busy.lock().unwrap().clear();

    // A stale `check_failed` is cleared as soon as the started check is recorded, while it still runs.
    let gate = Arc::new(Notify::new());
    fake.check_gates
        .lock()
        .unwrap()
        .push_back(Some(Arc::clone(&gate)));
    let pending = pending_check(task.id).await.unwrap().unwrap();
    crate::check::start(&host, task.id, pending).await.unwrap();
    let [first] = <[Uuid; 1]>::try_from(fake.check_operations()).unwrap();
    assert_eq!(
        pending_check(task.id).await.unwrap().unwrap().operation,
        Some(first)
    );
    assert_eq!(reason(task.id).await, None);
    gate.notify_one();
    let facts = fake.settle(first).await.unwrap();
    assert_eq!(
        facts.status,
        OperationStatus::Succeeded,
        "{:?}",
        facts.error
    );

    // Another hold stays through a started check.
    let mut workflow = store::workflow(task.id).await.unwrap().unwrap();
    workflow.step = Step::Checking {
        handoff: 1,
        commit: Commit::parse(HEAD).unwrap(),
        operation: None,
        corrected: false,
    };
    store::save(task.id, &workflow).await.unwrap();
    tasks_store::flag(task.id, AttentionReason::NodeOffline, None, Utc::now())
        .await
        .unwrap();
    let gate = Arc::new(Notify::new());
    fake.check_gates
        .lock()
        .unwrap()
        .push_back(Some(Arc::clone(&gate)));
    let pending = pending_check(task.id).await.unwrap().unwrap();
    crate::check::start(&host, task.id, pending).await.unwrap();
    let second = *fake.check_operations().last().unwrap();
    assert_ne!(second, first);
    assert_eq!(reason(task.id).await, Some(AttentionReason::NodeOffline));
    // The step this test put back is no longer the reviewed candidate's: only drain its check.
    gate.notify_one();
    fake.settle(second).await.unwrap();
}

#[laravel::test(app = app)]
async fn objective_check_task_objective_recovery_requires_and_records_the_exact_delivery(
    _app: Application,
) {
    let fake = fake("awake").await;
    let host = fake.host();
    let (mut task, request) = dispatch_failed_task(&fake).await;
    task.objectives = Some(
        serde_json::from_value(
            json!([{"id":"api","position":1,"title":"Query","verify_command":"test -f api"}]),
        )
        .unwrap(),
    );
    tasks_store::save(&task, Utc::now()).await.unwrap();
    let input = recovery_input(HEAD, request);
    let mut receipt = json!({"candidate_commit":HEAD,"check_results":[],"objective_evidence":[{"id":"test","evidence":"Checked checkout."}], "verification_summary":"Inspected queries"});
    for reports in [json!([]), json!([{"id":"other","evidence":"Inspected"}])] {
        receipt["objective_evidence"] = reports;
        fake.receipts.lock().unwrap().insert(
            request.to_string(),
            ReceiptFile::Present(receipt.to_string()),
        );
        assert_eq!(
            check_interactive_finish(&*host, &task, &input)
                .await
                .unwrap_err()
                .code,
            "tasks.recovery_conflict"
        );
    }
    assert!(!store::has_handoffs(task.id).await.unwrap());
    receipt["objective_evidence"] = json!([{"id":"api","evidence":"Inspected query limits"}]);
    fake.receipts.lock().unwrap().insert(
        request.to_string(),
        ReceiptFile::Present(receipt.to_string()),
    );
    fake.check_results.lock().unwrap().extend([
        Ok(serde_json::from_value(json!({"exit_code":0,"output":""})).unwrap()),
        Ok(
            serde_json::from_value(json!({"exit_code":0,"output":"","objective_results":[
                {"id":"api","status":"passed","exit_code":0,"output":"verified","seconds":0.1}
            ]}))
            .unwrap(),
        ),
    ]);
    let gate = Arc::new(Notify::new());
    fake.check_gates
        .lock()
        .unwrap()
        .extend([None, Some(Arc::clone(&gate))]);
    let outcome = interactive_finish(&host, task.id, input).await.unwrap();
    let evidence = crate::evidence::of(task.id, None).await.unwrap();
    assert_eq!(
        evidence["deliveries"][0]["objective_evidence"],
        receipt["objective_evidence"]
    );
    assert!(tasks::find(task.id).await.unwrap().objectives.unwrap()[0].checked);
    gate.notify_one();
    assert_eq!(
        fake.settle(outcome.check_operation_id.unwrap())
            .await
            .unwrap()
            .status,
        OperationStatus::Succeeded
    );
    let checks = fake.check_calls.lock().unwrap().clone();
    assert_eq!(checks.len(), 2);
    assert!(checks[0].objectives.is_empty() && checks[0].command.is_none());
    assert_eq!(checks[1].objectives[0].id, "api");
    let evidence = crate::evidence::of(task.id, None).await.unwrap();
    assert_eq!(
        evidence["checks"][0]["objective_results"][0]["output"],
        "verified"
    );
    let kept = task_checks::observation(task.id, task.id, &checks[1].candidate)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(kept.objective_results[0].id, "api");
    assert!(
        fake.prompts
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .contains("Objective api: passed")
    );
    let replay = interactive_finish(&host, task.id, recovery_input(HEAD, request))
        .await
        .unwrap();
    assert!(replay.already_finishing);
    assert_eq!(fake.check_calls.lock().unwrap().len(), 2);
}

/// The thread of an unacknowledged dispatch was stopped. That answers no request and settles nothing: its subagents may still
/// work. Only the settle after it lets the recovery go on, however the node's statement is told again.
#[laravel::test(app = app)]
async fn a_stopped_run_does_not_let_a_recovery_finish_before_its_work_settles(_app: Application) {
    let fake = fake("awake").await;
    let host = fake.host();
    let (task, pending_request_id) = dispatch_failed_task(&fake).await;
    let input = recovery_input(HEAD, pending_request_id);
    fake.receipts
        .lock()
        .unwrap()
        .insert(pending_request_id.to_string(), delivery_receipt_file(HEAD));
    let states = |standing, open: &[&str]| Event::Current {
        run_id: "run-late".into(),
        standing,
        requests: open
            .iter()
            .map(|id| OpenRequest {
                request_id: (*id).into(),
                kind: RequestKind::Input,
                run_id: Some("run-late".into()),
            })
            .collect(),
    };
    let run_id = || "run-late".to_owned();
    let asks = Event::Input {
        request_id: "req-1".into(),
        run_id: Some(run_id()),
    };
    let waits = Some("tasks.awaiting_input");
    let works = Some("tasks.turn_in_progress");
    for (n, (event, refusal)) in [
        (states(Standing::Running, &[]), works),
        (asks, waits),
        (states(Standing::Stopped, &["req-1"]), waits),
        (states(Standing::Stopped, &[]), works),
        (states(Standing::Unreachable, &[]), works),
        (states(Standing::Stopped, &[]), works),
        (Event::WorkSettled { run_id: run_id() }, None),
        (states(Standing::Settled, &[]), None),
        // Another run began meanwhile.
        (states(Standing::Running, &[]), works),
        (states(Standing::Settled, &[]), None),
    ]
    .into_iter()
    .enumerate()
    {
        observe(
            Arc::clone(&host),
            &obs(&format!("ev-{n}"), "thread-late", event),
        )
        .await
        .unwrap();
        let fresh = tasks::find(task.id).await.unwrap();
        let checked = check_interactive_finish(&*host, &fresh, &input).await;
        assert_eq!(checked.err().map(|error| error.code), refusal, "{n}");
    }
    let outcome = interactive_finish(&host, task.id, input).await.unwrap();
    assert!(!outcome.already_finishing);
}
