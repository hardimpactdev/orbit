//! The first turn of a start is durable: binding the task's Instance and saving the implementer's first turn commit
//! together, a restart after that commit resends the turn, a task left without a workflow is flagged, and every
//! `tasks.*` Operation records the task it runs for.

use std::sync::Arc;

use chrono::Utc;
use laravel::Application;
use serde_json::json;

use super::{
    wake_tests::{INSTANCE, NAME, app, fake},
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
            project_id: 1,
            parent: None,
            title: "Work",
            brief: "Fix checkout",
            status,
            deliverables: None,
            issue: None,
            pr_mode: None,
            runner: None,
            mode: None,
            ready_at: None,
        },
        Utc::now(),
    )
    .await
    .unwrap();
    tasks_store::reserve_instance(id, name).await.unwrap();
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
async fn a_restart_after_the_instance_is_bound_resends_the_saved_first_turn(_app: Application) {
    let fake = fake("awake").await;
    let host = fake.host();
    let id = task("todo", NAME).await;

    // The copy is ready and bound; the Gateway stops before it hands the first turn to Conn.
    crate::lifecycle::bind(id, INSTANCE, "{}").await.unwrap();
    let group = tasks::find(id).await.unwrap();
    assert_eq!(group.status, "running");
    assert!(group.attention.is_none());
    let (request_id, prompt) = pending(id).await;
    assert!(prompt.contains("Implement the requested work."), "{prompt}");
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
    crate::lifecycle::bind(normal, INSTANCE + 1, "{}")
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
    start(&host, stranded, None).await.unwrap();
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
