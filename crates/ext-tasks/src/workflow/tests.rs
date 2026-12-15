use laravel::Application;
use orbit_extension::AcceptedTaskTurn;
use orbit_proto::conn::ReceiptFile;

use super::*;

const HEAD: &str = "0123456789abcdef0123456789abcdef01234567";
const OTHER: &str = "0123456789abcdef0123456789abcdef01234568";

fn delivery() -> Value {
    json!({
        "candidate_commit": HEAD,
        "check_results": [{"command": "cargo test", "status": "passed"}],
        "verification_summary": "The targeted tests passed.",
    })
}

fn approved(commit: &str) -> Value {
    json!({
        "verdict": "approved",
        "commit": commit,
        "blocking_findings": [],
        "title": "Fix checkout",
        "body": "Describe what changed.",
    })
}

fn changes_requested() -> Value {
    json!({
        "verdict": "changes_requested",
        "commit": HEAD,
        "blocking_findings": [{"category": "regression", "description": "Empty carts crash."}],
    })
}

fn finished(run: &str, file: ReceiptFile) -> Event {
    Event::TurnFinished {
        run_id: run.into(),
        receipt: file,
    }
}

fn present(value: &Value) -> ReceiptFile {
    ReceiptFile::Present(value.to_string())
}

fn active(candidate: Option<Commit>) -> ActiveAgent {
    ActiveAgent {
        id: 1,
        candidate,
        nudged: false,
        turn: Turn::Accepted {
            run_id: "run-1".into(),
            requests: Vec::new(),
            terminal: false,
        },
    }
}

#[test]
fn task_receipt_parser_checks_types_and_binds_the_review_to_the_candidate() {
    assert!(matches!(
        active(None).observe(&finished("run-1", present(&delivery()))),
        Transition::Deliver(_)
    ));
    for field in ["candidate_commit", "check_results", "verification_summary"] {
        let mut incomplete = delivery();
        incomplete.as_object_mut().unwrap().remove(field);
        assert!(
            receipt::read::<Delivery>(&present(&incomplete)).is_none(),
            "{field}"
        );
    }
    let mut bad = delivery();
    bad["candidate_commit"] = json!("01234567");
    assert!(receipt::read::<Delivery>(&present(&bad)).is_none());
    bad = delivery();
    bad["check_results"][0]["status"] = json!(true);
    assert!(receipt::read::<Delivery>(&present(&bad)).is_none());

    let mut reviewer = active(Commit::parse(HEAD));
    assert!(matches!(
        reviewer.observe(&finished("run-1", present(&approved(OTHER)))),
        Transition::Nudge
    ));
    assert!(matches!(
        reviewer.observe(&finished("run-1", present(&approved(HEAD)))),
        Transition::Review(_)
    ));
    for field in ["title", "body", "blocking_findings"] {
        let mut incomplete = approved(HEAD);
        incomplete.as_object_mut().unwrap().remove(field);
        assert!(
            receipt::read::<Review>(&present(&incomplete)).is_none(),
            "{field}"
        );
    }
    let mut wrong = changes_requested();
    wrong["blocking_findings"][0]["category"] = json!("cosmetic");
    assert!(receipt::read::<Review>(&present(&wrong)).is_none());
    wrong["blocking_findings"] = json!([]);
    assert!(receipt::read::<Review>(&present(&wrong)).is_none());
    wrong = changes_requested();
    wrong["verdict"] = json!("approved");
    wrong["title"] = json!("Title");
    wrong["body"] = json!("Body");
    assert!(receipt::read::<Review>(&present(&wrong)).is_none());
}

#[test]
fn task_attention_matches_requests_and_nudges_once_per_receipt() {
    let mut implementer = active(None);
    let input = |run: &str| Event::Input {
        request_id: "question".into(),
        run_id: Some(run.into()),
    };
    let clear = |request: &str| Event::Cleared {
        request_id: request.into(),
    };
    assert!(matches!(
        implementer.observe(&input("old-run")),
        Transition::Ignore
    ));
    assert!(matches!(
        implementer.observe(&input("run-1")),
        Transition::Attention(AttentionReason::AgentQuestion)
    ));
    assert!(matches!(
        implementer.observe(&input("run-1")),
        Transition::Ignore
    ));
    assert!(matches!(
        implementer.observe(&Event::Approval {
            request_id: "approval".into(),
            run_id: Some("run-1".into())
        }),
        Transition::Attention(AttentionReason::Approval)
    ));
    assert!(matches!(
        implementer.observe(&clear("other")),
        Transition::Ignore
    ));
    assert!(matches!(
        implementer.observe(&clear("approval")),
        Transition::Attention(AttentionReason::AgentQuestion)
    ));
    assert!(matches!(
        implementer.observe(&clear("question")),
        Transition::Resume
    ));

    assert!(matches!(
        implementer.observe(&finished("run-1", ReceiptFile::Missing)),
        Transition::Nudge
    ));
    implementer.nudge("write the receipt".into());
    assert!(matches!(
        implementer.observe(&finished("run-1", ReceiptFile::Missing)),
        Transition::Ignore
    ));
    implementer.turn = Turn::Accepted {
        run_id: "run-2".into(),
        requests: Vec::new(),
        terminal: false,
    };
    assert!(matches!(
        implementer.observe(&finished("run-1", ReceiptFile::Missing)),
        Transition::Ignore
    ));
    assert!(matches!(
        implementer.observe(&finished("run-2", ReceiptFile::Present("{broken".into()))),
        Transition::Attention(AttentionReason::MissingReceipt)
    ));
    assert!(matches!(
        implementer.observe(&finished("run-2", ReceiptFile::Missing)),
        Transition::Ignore
    ));
    assert!(matches!(
        implementer.observe(&finished("run-2", present(&delivery()))),
        Transition::Deliver(_)
    ));

    let mut failed = active(None);
    let failure = Event::TurnFailed {
        run_id: "run-1".into(),
        error_class: Some("provider".into()),
        error_code: None,
    };
    assert!(matches!(
        failed.observe(&failure),
        Transition::Attention(AttentionReason::TurnFailed)
    ));
    assert!(matches!(failed.observe(&failure), Transition::Ignore));
}

fn app() -> Application {
    crate::tests::app()
}

async fn insert_task(parent: Option<(i64, i64)>) -> Row {
    let id = tasks_store::insert(
        &tasks_store::New {
            project_id: 1,
            parent,
            title: "Work",
            brief: "Fix checkout",
            status: if parent.is_some() { "todo" } else { "running" },
            deliverables: None,
            issue: None,
            pr_mode: None,
            runner: None,
            ready_at: None,
        },
        Utc::now(),
    )
    .await
    .unwrap();
    tasks::find(id).await.unwrap()
}

async fn accept(task: i64, run: &str, role: Role, expected_prompt: &str) -> (i64, String) {
    let mut workflow = store::workflow(task).await.unwrap().unwrap();
    let Step::Agent(active) = &mut workflow.step else {
        panic!("expected an active agent")
    };
    let Turn::Pending { prompt, .. } = &active.turn else {
        panic!("expected a queued prompt")
    };
    assert!(prompt.contains(expected_prompt), "{prompt}");
    let id = active.id;
    let agent = store::agent(id).await.unwrap();
    assert_eq!(agent.role, role);
    let conversation = format!("agent-{id}");
    store::accept(
        id,
        &AcceptedTaskTurn {
            environment_id: "env".into(),
            thread_id: conversation.clone(),
            run_id: run.into(),
        },
    )
    .await
    .unwrap();
    active.turn = Turn::Accepted {
        run_id: run.into(),
        requests: Vec::new(),
        terminal: false,
    };
    store::save(task, &workflow).await.unwrap();
    (id, conversation)
}

async fn observe_receipt(task: i64, turn: &(i64, String), run: &str, receipt: &Value) {
    let observation = Observation {
        instance_id: 1,
        event_id: format!("finished-{run}"),
        thread_id: turn.1.clone(),
        project_id: "project".into(),
        delegated: false,
        occurred_at: Utc::now(),
        initial: false,
        event: finished(run, present(receipt)),
    };
    let turn = prepare(task, &observation).await.unwrap().unwrap();
    tasks::transaction(async { advance(task, &observation, turn).await })
        .await
        .unwrap();
    assert!(prepare(task, &observation).await.unwrap().is_none());
}

async fn check(task: i64) {
    let candidate = pending_check(task).await.unwrap().unwrap();
    let wrong = Commit::parse(OTHER).unwrap();
    assert_eq!(
        checking(task, candidate.handoff_id, &wrong)
            .await
            .unwrap_err()
            .code,
        "tasks.stale_check"
    );
    assert_eq!(
        checking(task, candidate.handoff_id - 1, &candidate.commit)
            .await
            .unwrap_err()
            .code,
        "tasks.stale_check"
    );
    tasks::transaction(async {
        let workflow = checking(task, candidate.handoff_id, &candidate.commit).await?;
        checked_delivery(task, workflow, candidate.commit).await
    })
    .await
    .unwrap();
}

#[laravel::test(app = app)]
async fn task_orchestration_reuses_the_configured_agents_across_subtasks(_app: Application) {
    tasks_store::sql("INSERT INTO projects (id, name, slug, code, source_access) VALUES (1, 'p', 'p', 'PPP', 'github_app')")
        .unwrap().statement().await.unwrap();

    for &implementer_agent in AgentScope::ALL {
        for &reviewer_agent in AgentScope::ALL {
            let orchestration = TaskOrchestration {
                implementer_agent,
                reviewer_agent,
            };
            let group = insert_task(None).await;
            let first = insert_task(Some((group.id, 1))).await;
            let second = insert_task(Some((group.id, 2))).await;
            let initial = queue(
                &group,
                &first,
                orchestration,
                Role::Implementer,
                None,
                "Implement first.",
            )
            .await
            .unwrap();
            store::save(group.id, &initial).await.unwrap();

            let implementer = accept(
                group.id,
                "delivery-1",
                Role::Implementer,
                "Implement first.",
            )
            .await;
            observe_receipt(group.id, &implementer, "delivery-1", &delivery()).await;
            assert_eq!(store::agents(group.id, None).await.unwrap().len(), 1);
            check(group.id).await;
            let reviewer = accept(group.id, "review-1", Role::Reviewer, HEAD).await;
            observe_receipt(group.id, &reviewer, "review-1", &changes_requested()).await;

            let retry = accept(
                group.id,
                "delivery-2",
                Role::Implementer,
                "[regression] Empty carts crash.",
            )
            .await;
            assert_eq!(retry, implementer);
            observe_receipt(group.id, &retry, "delivery-2", &delivery()).await;
            check(group.id).await;
            let rereview = accept(group.id, "review-2", Role::Reviewer, HEAD).await;
            assert_eq!(rereview, reviewer);
            observe_receipt(group.id, &rereview, "review-2", &approved(HEAD)).await;
            assert_eq!(tasks::find(first.id).await.unwrap().status, "completed");
            assert_eq!(tasks::find(second.id).await.unwrap().status, "running");

            let next = accept(
                group.id,
                "delivery-3",
                Role::Implementer,
                "Implement the requested work.",
            )
            .await;
            assert_eq!(
                next == implementer,
                implementer_agent == AgentScope::PerTaskGroup,
                "{orchestration:?}"
            );
            observe_receipt(group.id, &next, "delivery-3", &delivery()).await;
            check(group.id).await;
            let next_review = accept(group.id, "review-3", Role::Reviewer, HEAD).await;
            assert_eq!(
                next_review == reviewer,
                reviewer_agent == AgentScope::PerTaskGroup,
                "{orchestration:?}"
            );
            observe_receipt(group.id, &next_review, "review-3", &approved(HEAD)).await;
            assert_eq!(tasks::find(second.id).await.unwrap().status, "completed");
            assert_eq!(
                tasks::find(group.id).await.unwrap().status,
                "waiting_for_review"
            );

            let receipts = tasks_store::sql(
                "SELECT kind, receipt FROM task_handoffs WHERE task_id = ?1 ORDER BY id",
            )
            .unwrap()
            .bind(group.id)
            .select()
            .await
            .unwrap();
            assert_eq!(receipts.len(), 6);
            let final_receipt: Review =
                serde_json::from_str(&receipts[5].try_get::<String>(1).unwrap()).unwrap();
            assert!(
                matches!(final_receipt.verdict, Verdict::Approved { title, .. } if title == "Fix checkout")
            );
        }
    }
}

#[laravel::test(app = app)]
async fn prepare_start_requeues_terminal_turn_failed_reviewer_for_retry(_app: Application) {
    tasks_store::sql("INSERT INTO projects (id, name, slug, code, source_access) VALUES (1, 'p', 'p', 'PPP', 'github_app')")
        .unwrap()
        .statement()
        .await
        .unwrap();

    let group = insert_task(None).await;
    let initial = queue(
        &group,
        &group,
        TaskOrchestration::default(),
        Role::Reviewer,
        Some(Commit::parse(HEAD).unwrap()),
        &format!("Independently review checked commit {HEAD}."),
    )
    .await
    .unwrap();
    store::save(group.id, &initial).await.unwrap();
    let (_, thread) = accept(group.id, "review-1", Role::Reviewer, HEAD).await;

    let failed = Observation {
        instance_id: 1,
        event_id: "failed-review-1".into(),
        thread_id: thread,
        project_id: "project".into(),
        delegated: false,
        occurred_at: Utc::now(),
        initial: false,
        event: Event::TurnFailed {
            run_id: "review-1".into(),
            error_class: Some("provider_error".into()),
            error_code: None,
        },
    };
    let turn = prepare(group.id, &failed).await.unwrap().unwrap();
    tasks::transaction(async { advance(group.id, &failed, turn).await })
        .await
        .unwrap();
    assert_eq!(
        tasks::find(group.id)
            .await
            .unwrap()
            .attention
            .unwrap()
            .reason,
        AttentionReason::TurnFailed
    );

    assert!(
        tasks::transaction(async { prepare_start(group.id).await })
            .await
            .unwrap()
    );
    let requeued = store::workflow(group.id).await.unwrap().unwrap();
    let Step::Agent(active) = requeued.step else {
        panic!("expected active reviewer agent");
    };
    assert_eq!(active.candidate.as_ref().map(Commit::as_str), Some(HEAD));
    let Turn::Pending { prompt, .. } = active.turn else {
        panic!("expected Turn::Pending after TurnFailed retry");
    };
    assert!(prompt.contains(HEAD), "{prompt}");
    assert_eq!(store::agent(active.id).await.unwrap().state, "working");
}

async fn project() {
    tasks_store::sql("INSERT INTO projects (id, name, slug, code, source_access) VALUES (1, 'p', 'p', 'PPP', 'github_app')")
        .unwrap()
        .statement()
        .await
        .unwrap();
}

async fn recovery_of(task: i64) -> Recovery {
    let workflow = store::workflow(task).await.unwrap().unwrap();
    let group = tasks::find(task).await.unwrap();
    recovery(task, &workflow, &group).await.unwrap()
}

#[laravel::test(app = app)]
async fn prepare_start_requeues_terminal_missing_receipt_implementer(_app: Application) {
    project().await;
    let group = insert_task(None).await;
    let initial = queue(
        &group,
        &group,
        TaskOrchestration::default(),
        Role::Implementer,
        None,
        "Implement first.",
    )
    .await
    .unwrap();
    store::save(group.id, &initial).await.unwrap();
    let (_, thread) = accept(
        group.id,
        "delivery-1",
        Role::Implementer,
        "Implement first.",
    )
    .await;
    let mut workflow = store::workflow(group.id).await.unwrap().unwrap();
    let Step::Agent(active) = &mut workflow.step else {
        panic!("expected an active agent")
    };
    active.nudged = true;
    store::save(group.id, &workflow).await.unwrap();

    let ended = Observation {
        instance_id: 1,
        event_id: "finished-delivery-1".into(),
        thread_id: thread,
        project_id: "project".into(),
        delegated: false,
        occurred_at: Utc::now(),
        initial: false,
        event: finished("delivery-1", ReceiptFile::Missing),
    };
    let turn = prepare(group.id, &ended).await.unwrap().unwrap();
    tasks::transaction(async { advance(group.id, &ended, turn).await })
        .await
        .unwrap();
    assert_eq!(
        tasks::find(group.id)
            .await
            .unwrap()
            .attention
            .unwrap()
            .reason,
        AttentionReason::MissingReceipt
    );
    // The wedged turn is terminal, so reconcile leaves it to task:start.
    assert_eq!(recovery_of(group.id).await, Recovery::None);

    assert!(
        tasks::transaction(async { prepare_start(group.id).await })
            .await
            .unwrap()
    );
    let requeued = store::workflow(group.id).await.unwrap().unwrap();
    let Step::Agent(active) = requeued.step else {
        panic!("expected active implementer agent");
    };
    assert!(!active.nudged);
    let Turn::Pending { prompt, .. } = active.turn else {
        panic!("expected Turn::Pending after MissingReceipt retry");
    };
    assert!(prompt.contains("without a valid receipt"), "{prompt}");
    assert_eq!(store::agent(active.id).await.unwrap().state, "working");
}

#[laravel::test(app = app)]
async fn reconcile_resends_unacknowledged_pending_turns(_app: Application) {
    project().await;
    let group = insert_task(None).await;
    // A crash after this commit and before the Conn request leaves only the pending turn.
    let queued = queue(
        &group,
        &group,
        TaskOrchestration::default(),
        Role::Reviewer,
        Some(Commit::parse(HEAD).unwrap()),
        "Review.",
    )
    .await
    .unwrap();
    store::save(group.id, &queued).await.unwrap();
    assert_eq!(tasks::find(group.id).await.unwrap().status, "reviewing");
    assert_eq!(recovery_of(group.id).await, Recovery::Dispatch);

    // A refused request flags TurnFailed and waits for task:start instead of retrying each pass.
    tasks_store::flag(
        group.id,
        AttentionReason::TurnFailed,
        Some("Conn did not acknowledge the agent prompt."),
        Utc::now(),
    )
    .await
    .unwrap();
    assert_eq!(recovery_of(group.id).await, Recovery::None);

    // Once accepted, nothing is left to resend.
    tasks_store::clear(group.id, Utc::now()).await.unwrap();
    accept(group.id, "review-1", Role::Reviewer, "Review.").await;
    assert_eq!(recovery_of(group.id).await, Recovery::None);
}

#[laravel::test(app = app)]
async fn active_workflows_include_reviewing_tasks(_app: Application) {
    project().await;
    let running = insert_task(None).await;
    let reviewing = insert_task(None).await;
    let waiting = insert_task(None).await;
    let done = insert_task(None).await;
    for (task, role, candidate) in [
        (&running, Role::Implementer, None),
        (&reviewing, Role::Reviewer, Commit::parse(HEAD)),
        (&waiting, Role::Implementer, None),
        (&done, Role::Implementer, None),
    ] {
        let workflow = queue(
            task,
            task,
            TaskOrchestration::default(),
            role,
            candidate,
            "Go.",
        )
        .await
        .unwrap();
        store::save(task.id, &workflow).await.unwrap();
    }
    store::progress(waiting.id, waiting.id, TaskStatus::WaitingForReview)
        .await
        .unwrap();
    store::progress(done.id, done.id, TaskStatus::Completed)
        .await
        .unwrap();

    let mut active = store::active_workflows().await.unwrap();
    active.sort_unstable();
    assert_eq!(active, vec![running.id, reviewing.id, waiting.id]);
}

#[laravel::test(app = app)]
async fn reconcile_flags_an_unpublished_merge_round(_app: Application) {
    project().await;
    let group = insert_task(None).await;
    let commit = Commit::parse(HEAD).unwrap();
    let mut workflow = queue(
        &group,
        &group,
        TaskOrchestration::default(),
        Role::Implementer,
        None,
        "Go.",
    )
    .await
    .unwrap();
    workflow.step = Step::Approved(commit.clone());
    store::save(group.id, &workflow).await.unwrap();
    // Without a publication reason the approved commit waits for task:complete.
    assert_eq!(recovery_of(group.id).await, Recovery::None);

    workflow.merge_round = Some(MergeRound {
        head: Commit::parse(OTHER).unwrap(),
        base: Commit::parse(OTHER).unwrap(),
        base_branch: "main".into(),
    });
    store::save(group.id, &workflow).await.unwrap();
    assert_eq!(
        recovery_of(group.id).await,
        Recovery::Flag {
            operation: None,
            reason: AttentionReason::PublishFailed,
            message: "Task publication did not finish. Use task:complete to retry it.",
        }
    );

    tasks_store::flag(group.id, AttentionReason::PublishFailed, None, Utc::now())
        .await
        .unwrap();
    assert_eq!(recovery_of(group.id).await, Recovery::None);
}

fn agent_with_profile(role: Role, provider: &str, model: &str, effort: &str) -> Agent {
    Agent {
        id: 1,
        scope_id: 1,
        role,
        scope: AgentScope::PerSubtask,
        provider: provider.into(),
        model: model.into(),
        effort: effort.into(),
        state: "idle".into(),
        environment_id: None,
        conversation_id: None,
        created_at: "2026-12-15T00:00:00Z".into(),
        usage: None,
        line_diff: None,
        scope_status: TaskStatus::Running,
    }
}

#[test]
fn role_profiles_default_to_opus_medium_implementer_and_high_reviewer() {
    assert_eq!(
        Role::Implementer.profile(),
        ("claudeAgent", "claude-opus-5-5", "medium")
    );
    assert_eq!(
        Role::Reviewer.profile(),
        ("claudeAgent", "claude-opus-5-5", "high")
    );
}

#[test]
fn agent_target_maps_effort_option_key_by_provider() {
    let implementer = agent_with_profile(
        Role::Implementer,
        "claudeAgent",
        "claude-opus-5-5",
        "medium",
    );
    assert_eq!(
        implementer.target("Fix checkout"),
        TaskTurnTarget::New {
            title: "Implementer agent · Fix checkout".into(),
            model: TaskTurnModel {
                instance_id: "claudeAgent".into(),
                model: "claude-opus-5-5".into(),
                options: [("effort".into(), ModelOption::Text("medium".into()))].into(),
            },
        }
    );

    let reviewer = agent_with_profile(Role::Reviewer, "claudeAgent", "claude-opus-5-5", "high");
    assert_eq!(
        reviewer.target("Fix checkout"),
        TaskTurnTarget::New {
            title: "Reviewer agent · Fix checkout".into(),
            model: TaskTurnModel {
                instance_id: "claudeAgent".into(),
                model: "claude-opus-5-5".into(),
                options: [("effort".into(), ModelOption::Text("high".into()))].into(),
            },
        }
    );

    let persisted_codex = agent_with_profile(Role::Implementer, "codex", "gpt-6.2-sol", "high");
    assert_eq!(
        persisted_codex.target("Fix checkout"),
        TaskTurnTarget::New {
            title: "Implementer agent · Fix checkout".into(),
            model: TaskTurnModel {
                instance_id: "codex".into(),
                model: "gpt-6.2-sol".into(),
                options: [("reasoningEffort".into(), ModelOption::Text("high".into()))].into(),
            },
        }
    );
}

#[test]
fn required_models_deduplicates_shared_role_models() {
    assert_eq!(required_models(), vec!["claude-opus-5-5"]);
}
