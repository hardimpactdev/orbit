use axum::{Json, Router, extract::Path, routing::get};
use orbit_extension::task_merge::{LivePullRequest, TaskReviews};

use super::*;
use crate::{
    PullRequestReactions,
    workflow::{
        review_guard_tests::{approval_of, delivery_of, publish_checked, review, run_check, sha},
        tests,
    },
};

async fn checked_draft() -> (Arc<Fake>, i64, Commit) {
    let group = task_with_instance().await;
    let initial = queue(&group, Role::Implementer, None, "Implement.")
        .await
        .unwrap();
    store::save(group.id, &initial).await.unwrap();
    let head = publish_checked(group.id, 1).await;
    (fake("awake").await, group.id, head)
}

fn job(head: &str, name: &str, workflow: u64, id: u64, conclusion: Option<&str>) -> Value {
    json!({
        "name": name, "id": id, "head_sha": head, "app": {"id": 15368, "slug": "github-actions"},
        "status": if conclusion.is_some() {"completed"} else {"in_progress"}, "conclusion": conclusion,
        "details_url": format!("https://github.com/acme/shop/actions/runs/{workflow}/job/{id}")
    })
}

async fn github(
    fake: &Fake,
    head: &Commit,
    mergeable: Option<bool>,
    jobs: Vec<Value>,
    main: Vec<Value>,
) {
    let repo = json!({"id": 1, "full_name":"acme/shop"});
    let bot = json!({"type":"Bot","login":"orbit[bot]","id":9});
    let pull = json!({
        "number":42, "node_id":"PR_42", "user":bot, "state":"open", "draft":true, "mergeable":mergeable,
        "head":{"sha":head.as_str(), "ref":NAME, "repo":repo}, "base":{"sha":BASE, "ref":"main", "repo":repo}
    });
    let routes = Router::new()
        .route("/users/{bot}", get(async move || Json(bot)))
        .route("/repos/acme/shop/pulls/42", get(async move || Json(pull)))
        .route("/repos/acme/shop/commits/main", get(|| async { Json(json!({"sha":BASE})) }))
        .route("/repos/acme/shop/rules/branches/main", get(|| async { Json(json!([{
            "type":"required_status_checks", "parameters":{"required_status_checks":[{"context":"Required checks","integration_id":15368}]}
        }])) }))
        .route("/repos/acme/shop/branches/main", get(|| async { Json(json!({"protection":{}})) }))
        .route("/repos/acme/shop/commits/{sha}/check-runs", get(async move |Path(sha): Path<String>| {
            let runs = if sha == BASE { main } else { jobs };
            Json(json!({"total_count":runs.len(),"check_runs":runs}))
        }))
        .route("/repos/acme/shop/commits/{sha}/status", get(|Path(sha): Path<String>| async move {
            Json(json!({"sha":sha, "total_count":0, "statuses":[]}))
        }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    *fake.github_api.lock().unwrap() = Some(format!("http://{}", listener.local_addr().unwrap()));
    tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
}

async fn red_ci(conclusion: &str, main: Vec<Value>) -> (Arc<Fake>, i64) {
    let (fake, task, head) = checked_draft().await;
    review(task, "approval", &approval_of(&head)).await;
    let mut jobs = vec![
        job(head.as_str(), "Required checks", 10, 1, Some("failure")),
        job(head.as_str(), "server", 10, 2, Some(conclusion)),
        job(head.as_str(), "pending", 10, 3, None),
        job(head.as_str(), "proofs-spike", 11, 4, Some("failure")),
    ];
    if conclusion == "cancelled" {
        jobs.push(job(head.as_str(), "lint", 10, 5, Some("timed_out")));
    }
    github(&fake, &head, None, jobs, main).await;
    PullRequestReactions.task_published(task).await.unwrap();
    (fake, task)
}

#[laravel::test(app = app)]
async fn red_ci_required_includes_only_failed_workflow_sibling_logs(_app: Application) {
    let (fake, task) = red_ci("failure", vec![]).await;
    assert_eq!(feedback::red_rounds(task).await.unwrap(), 1);
    let prompts = fake.prompts.lock().unwrap();
    let prompt = prompts.last().unwrap();
    assert!(prompt.contains("server (failure)") && prompt.contains("| job 2 failed at checkout"));
    assert!(prompt.contains("[REDACTED]") && !prompt.contains("ghp_"));
    assert!(!prompt.contains("proofs-spike") && !prompt.contains("job 4 failed"));
}

#[laravel::test(app = app)]
async fn red_ci_required_cancelled_sibling_holds_for_infrastructure(_app: Application) {
    let (_, task) = red_ci("cancelled", vec![]).await;
    assert_eq!(
        tasks::find(task)
            .await
            .unwrap()
            .admission_refusal
            .as_deref(),
        Some("tasks.pr_merge.ci_infra_failure")
    );
    assert_eq!(feedback::red_rounds(task).await.unwrap(), 0);
}

#[laravel::test(app = app)]
async fn red_ci_required_shared_sibling_failure_holds_for_main(_app: Application) {
    let (_, task) = red_ci("failure", vec![job(BASE, "server", 20, 5, Some("failure"))]).await;
    assert_eq!(
        tasks::find(task)
            .await
            .unwrap()
            .admission_refusal
            .as_deref(),
        Some("tasks.pr_merge.main_red")
    );
    assert_eq!(feedback::red_rounds(task).await.unwrap(), 0);
}

#[laravel::test(app = app)]
async fn conflicted_draft_unknown_mergeability_keeps_approved_green_head_in_draft(
    _app: Application,
) {
    let (fake, task, head) = checked_draft().await;
    review(task, "approval", &approval_of(&head)).await;
    let green = job(head.as_str(), "Required checks", 10, 1, Some("success"));
    github(&fake, &head, None, vec![green], vec![]).await;
    PullRequestReactions.task_published(task).await.unwrap();

    let draft = draft(task).await.unwrap().unwrap();
    assert_eq!(draft.ci, Some(CiOutcome::Green));
    assert!(crate::merge::Reviews.approved(task, &head).await.unwrap());
    assert!(!draft.ready);
}

async fn first_repair() -> (Arc<Fake>, i64, String) {
    let (fake, task, head) = checked_draft().await;
    let queue = laravel::resolve::<MergeQueue>().await.unwrap();
    *queue.live.lock().unwrap() = Some(LivePullRequest {
        number: 42,
        head: head.clone(),
        head_branch: NAME.into(),
        base: commit(BASE),
        base_tip: commit(BASE),
        base_branch: "main".into(),
        open: true,
        draft: true,
        mergeable: Some(false),
        queued: false,
    });
    github(&fake, &head, None, vec![], vec![]).await;
    PullRequestReactions.task_published(task).await.unwrap();
    assert_eq!(*queue.reads.lock().unwrap(), 0);
    assert_eq!(draft(task).await.unwrap().unwrap().head, head);
    // GitHub may still be computing mergeability when the reviewer needs dispatch.
    assert_eq!(fake.calls(), ["task_turn"]);
    let old_thread = thread_of(task).await;
    github(&fake, &head, Some(false), vec![], vec![]).await;
    PullRequestReactions.task_published(task).await.unwrap();
    let (id, _, _) = fake
        .operation_inputs()
        .into_iter()
        .find(|(_, kind, _)| kind == crate::conflict::KIND)
        .expect("conflict round");
    fake.settle(id).await.unwrap();
    assert!(draft(task).await.unwrap().is_none());
    let late = tests::observation(&old_thread, "late", tests::finished("run-1"));
    assert!(!tests::apply(task, &late).await);
    observe_ci(task, &head, CiOutcome::Green, None)
        .await
        .unwrap();
    assert!(!join(task, &head, None).await.unwrap());
    assert!(!crate::merge::Reviews.approved(task, &head).await.unwrap());

    deliver_repair(&fake, task, head, commit(BASE), sha(2)).await;
    let mut live = queue.live.lock().unwrap();
    let pull = live.as_mut().unwrap();
    pull.head = sha(2);
    pull.base = sha(4);
    pull.base_tip = sha(4);
    (fake, task, old_thread)
}

async fn deliver_repair(fake: &Fake, task: i64, head: Commit, base: Commit, repaired: Commit) {
    let active = store::workflow(task).await.unwrap().unwrap();
    let Step::Agent(ActiveAgent {
        turn: Turn::Accepted { run_id, .. },
        ..
    }) = active.step
    else {
        panic!("expected repair turn")
    };
    let handoff = handoff_in(fake.prompts.lock().unwrap().last().unwrap());
    let thread = thread_of(task).await;
    let (event, files) = tests::settled(
        &run_id,
        &[(
            &handoff,
            ReceiptFile::Present(delivery_of(&repaired).to_string()),
        )],
    );
    assert!(
        tests::apply(
            task,
            &tests::observation(&thread, &format!("end-{run_id}"), tests::finished(&run_id))
        )
        .await
    );
    assert!(
        tests::apply_with(
            task,
            &tests::observation(&thread, &format!("settle-{run_id}"), event),
            &files
        )
        .await
    );
    let pins = pending_check(task)
        .await
        .unwrap()
        .unwrap()
        .merge_round
        .unwrap();
    assert_eq!((pins.head, pins.base), (head, base));
    assert!(!should_publish(task).await.unwrap());
    assert!(run_check(task).await.is_none());
    assert!(publication(task).await.unwrap().unwrap().draft);
    publish::published(
        task,
        &TaskPullRequest {
            number: 42,
            url: "https://github.com/acme/shop/pull/42".into(),
            commit: repaired.clone(),
        },
    )
    .await
    .unwrap();
    assert!(ready(task, &repaired).await.is_err());
}

async fn settle_second_conflict(fake: &Fake, task: i64) {
    // The trigger must have superseded the draft before either duplicate arrives.
    assert!(draft(task).await.unwrap().is_none());
    PullRequestReactions.task_published(task).await.unwrap();
    let rounds: Vec<_> = fake
        .operation_inputs()
        .into_iter()
        .filter(|(_, kind, _)| kind == crate::conflict::KIND)
        .collect();
    assert_eq!(rounds.len(), 2);
    fake.settle(rounds[1].0).await.unwrap();
    PullRequestReactions.task_published(task).await.unwrap();
    assert_eq!(
        fake.calls(),
        [
            "task_turn",
            "prepare_task_merge",
            "task_turn",
            "prepare_task_merge",
            "task_turn"
        ]
    );
    assert!(draft(task).await.unwrap().is_none());
    let pins = conflict_view(task).await.unwrap().unwrap().round.unwrap();
    assert_eq!((pins.head, pins.base), (sha(2), sha(4)));
    let published = crate::store::sql(
        "SELECT published FROM task_conflict_rounds
         WHERE task_id = ?1 AND head = ?2 AND base = ?3 AND completed_at IS NOT NULL",
    )
    .unwrap()
    .bind(task)
    .bind(sha(1).as_str())
    .bind(BASE)
    .scalar::<String>()
    .await
    .unwrap();
    assert_eq!(published.as_deref(), Some(sha(2).as_str()));
}

#[laravel::test(app = app)]
async fn conflicted_draft_restarts_once_on_a_conflicting_repair_before_ci(_app: Application) {
    let (fake, task, old_thread) = first_repair().await;
    github(&fake, &sha(2), Some(false), vec![], vec![]).await;
    PullRequestReactions.task_published(task).await.unwrap();
    settle_second_conflict(&fake, task).await;

    let repaired = sha(3);
    deliver_repair(&fake, task, sha(2), sha(4), repaired.clone()).await;
    review(task, "fresh", &approval_of(&repaired)).await;
    assert_ne!(thread_of(task).await, old_thread);
    assert!(!join(task, &repaired, None).await.unwrap());
    assert!(ready(task, &repaired).await.is_err());
    observe_ci(task, &repaired, CiOutcome::Green, None)
        .await
        .unwrap();
    assert!(join(task, &repaired, None).await.unwrap());
    assert!(
        crate::merge::Reviews
            .approved(task, &repaired)
            .await
            .unwrap()
    );
    ready(task, &repaired).await.unwrap();
}

#[laravel::test(app = app)]
async fn conflicted_draft_manual_request_checks_the_new_head(_app: Application) {
    let (fake, task, _) = first_repair().await;
    github(&fake, &sha(2), Some(false), vec![], vec![]).await;
    let response = crate::conflict::request(fake.host(), task).await.unwrap();
    assert_eq!(response.status(), 202);
    settle_second_conflict(&fake, task).await;
}
