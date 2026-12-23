//! Exercise the full check Operation, the work it selects and the turn it dispatches.
use super::super::review_guard_tests::{deliver, group_task, review, sha, start};
use super::*;
use orbit_proto::instance_check::Command;

fn passing() -> Checked {
    serde_json::from_value(json!({
        "exit_code":0, "output":"project green",
        "report":{"status":"passed","exit_code":0},
        "deliverables":[
            {"id":"measure","command":"measure","status":"passed","exit_code":0,"seconds":1.5,"output":"42 samples"},
            {"id":"verify","command":"verify","status":"passed","exit_code":0,"seconds":2.5,"output":"all green"}
        ]
    })).unwrap()
}

fn failed(code: Option<i64>, tail: &str) -> Checked {
    let mut reply = json!(passing());
    reply["project_exit_code"] = json!(0);
    reply["exit_code"] = json!(code.filter(|code| *code != 0).unwrap_or(1));
    reply["deliverables"][0]["exit_code"] = json!(code);
    reply["deliverables"][0]["status"] = json!("failed");
    reply["deliverables"][0]["output"] = json!(tail);
    reply["deliverables"][1]["exit_code"] = Value::Null;
    reply["deliverables"][1]["status"] = json!("not_run");
    reply["deliverables"][1]["output"] = json!("");
    serde_json::from_value(reply).unwrap()
}

fn commands() -> Value {
    json!([
        {"id":"measure","type":"command","command":"measure","directory":"app","description":"Measure."},
        {"id":"manual","type":"review","description":"Inspect."},
        {"id":"verify","type":"command","command":"verify","description":"Verify.","fails_on_base":false}
    ])
}

async fn fixture(project: Option<&str>, items: Value) -> (i64, Arc<Fake>) {
    let group = task_with_instance().await;
    if let Some(command) = project {
        check::set_command(group.project_id, &json!(command))
            .await
            .unwrap();
    }
    if !items.is_null() {
        tasks_store::sql("UPDATE tasks SET deliverables = ?2 WHERE id = ?1")
            .unwrap()
            .bind(group.id)
            .bind(items.to_string())
            .statement()
            .await
            .unwrap();
    }
    let workflow = queue(
        &group,
        &group,
        TaskOrchestration::default(),
        Role::Implementer,
        None,
        "Implement.",
    )
    .await
    .unwrap();
    store::save(group.id, &workflow).await.unwrap();
    deliver(group.id, "delivery", &sha(1)).await;
    (group.id, fake("awake").await)
}

async fn run(task: i64, fake: &Arc<Fake>, answer: Checked) -> OperationFacts {
    fake.check_results.lock().unwrap().push_back(Ok(answer));
    check::start(
        &fake.host(),
        task,
        pending_check(task).await.unwrap().unwrap(),
    )
    .await
    .unwrap();
    let id = *fake.check_operations().last().unwrap();
    fake.settle(id).await.unwrap()
}

fn sent(fake: &Fake) -> String {
    let prompts = fake.prompts.lock().unwrap();
    assert_eq!(prompts.len(), 1);
    prompts[0].clone()
}

#[laravel::test(app = app)]
async fn hub_deliverables_two_commands_reach_reviewer_context(_app: Application) {
    let (task, fake) = fixture(Some("project"), commands()).await;
    assert_eq!(
        run(task, &fake, passing()).await.status,
        OperationStatus::Succeeded
    );
    let prompt = sent(&fake);
    for expected in [
        "Write a review receipt",
        "project green",
        "Verified command deliverable measure: passed",
        "1.50 seconds",
        "42 samples",
        "Verified command deliverable verify: passed",
        "all green",
    ] {
        assert!(
            prompt.contains(expected),
            "{expected} missing from {prompt}"
        );
    }
    let calls = fake.check_calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].deliverables.len(), 2);
    assert_eq!(calls[0].deliverables[0].directory, "app");
    assert_eq!(calls[0].deliverables[1].directory, ".");
}

#[laravel::test(app = app)]
async fn hub_deliverables_failure_sends_repair_turn_and_queues_no_reviewer(_app: Application) {
    let (task, fake) = fixture(Some("project"), commands()).await;
    let op = run(task, &fake, failed(Some(2), "missing samples")).await;
    assert_eq!(op.error_code.as_deref(), Some("tasks.check_failed"));
    assert!(op.error.unwrap().contains("measure"));
    let prompt = sent(&fake);
    assert!(
        prompt.contains("Write a delivery receipt") && !prompt.contains("Write a review receipt")
    );
    assert!(prompt.contains("missing samples") && prompt.contains("verify: not run"));
    let row = &task_checks::list(task, None).await.unwrap()[0];
    assert_eq!(row["failure"], "check");
    assert_eq!(row["report"]["status"], "passed");
    assert_eq!(row["report"]["exit_code"], 0);
    assert_eq!(row["deliverables"][0]["exit_code"], 2);
}

#[laravel::test(app = app)]
async fn hub_deliverables_timeout_and_dirty_tree_are_repairable(_app: Application) {
    let group = group_task().await;
    for (n, code, tail) in [
        (1, None, "15-minute per-command limit"),
        (2, Some(0), "modified: Cargo.toml"),
    ] {
        deliver(group.id, &format!("delivery-{n}"), &sha(n)).await;
        let failure = super::super::setup_failure_tests::settle(group.id, failed(code, tail))
            .await
            .unwrap();
        assert_eq!(failure.code, "tasks.check_failed");
        let prompt = super::super::review_guard_tests::implementer_prompt(group.id).await;
        assert!(prompt.contains(tail) && prompt.contains("measure"));
    }
}

#[laravel::test(app = app)]
async fn hub_deliverables_incomplete_or_duplicate_results_are_error(_app: Application) {
    let (task, fake) = fixture(Some("project"), commands()).await;
    for (index, mode) in ["missing", "duplicate", "unknown"].into_iter().enumerate() {
        if index > 0 {
            // A check error schedules a park. Wake the instance before sending the next order.
            crate::park::settled().await;
            fake.instance_wake(INSTANCE).await.unwrap();
        }
        let mut reply = passing();
        match mode {
            "missing" => reply.deliverables.clear(),
            "duplicate" => reply.deliverables[1] = reply.deliverables[0].clone(),
            _ => reply.deliverables[1].record.id = "unknown".into(),
        }
        let op = run(task, &fake, reply).await;
        assert_eq!(fake.check_calls.lock().unwrap().len(), index + 1, "{mode}");
        assert_eq!(
            op.error_code.as_deref(),
            Some("instance.check_reply_invalid")
        );
        assert!(
            op.error
                .unwrap()
                .contains("node agent too old or answer incomplete")
        );
        assert_eq!(
            task_checks::list(task, None).await.unwrap().last().unwrap()["status"],
            "error"
        );
        assert!(fake.prompts.lock().unwrap().is_empty());
    }
}

#[laravel::test(app = app)]
async fn hub_deliverables_order_sent_before_change_and_old_rows_settle_as_today(_app: Application) {
    let (task, fake) = fixture(Some("project"), commands()).await;
    let previous = fake.ended_operation(
        "tasks.check",
        OperationStatus::Failed,
        Some(check::INTERRUPTED),
    );
    record_check(task, previous).await.unwrap();
    let old = serde_json::from_value(json!({"exit_code":0,"output":"old check"})).unwrap();
    assert_eq!(
        run(task, &fake, old).await.status,
        OperationStatus::Succeeded
    );
    assert!(fake.check_calls.lock().unwrap()[0].deliverables.is_empty());
    assert!(sent(&fake).contains("old check"));
    tasks_store::sql("INSERT INTO task_checks (task_id, work_id, handoff_id, kind, commit_sha, status, safe_summary, created_at) VALUES (?1,?1,99,'command',?2,'passed','ok','2026-01-01')").unwrap().bind(task).bind(HEAD).statement().await.unwrap();
    assert_eq!(
        task_checks::list(task, None).await.unwrap()[1]["deliverables"],
        json!([])
    );
}

#[test]
fn hub_deliverables_covered_only_same_command_and_directory() {
    let mut item = Command {
        id: "test".into(),
        command: "test".into(),
        directory: "app".into(),
        covered: false,
    };
    let root = orbit_proto::INSTANCE_WORKSPACE;
    assert!(item.covered_by(Some("test"), &format!("{root}/app")));
    assert!(!item.covered_by(Some("test"), root));
    assert!(!item.covered_by(Some("other"), &format!("{root}/app")));
    item.command = "./monorepo/task-check.sh".into();
    assert!(!item.covered_by(Some("wrapper"), root));
    item.directory = ".".into();
    assert!(item.covered_by(Some("wrapper"), root));
    assert!(!item.covered_by(None, root));
}

#[laravel::test(app = app)]
async fn hub_deliverables_rereview_same_commit_runs_no_check(_app: Application) {
    let group = group_task().await;
    let commit = sha(1);
    deliver(group.id, "delivery", &commit).await;
    assert!(
        super::super::setup_failure_tests::settle(group.id, passing())
            .await
            .is_none()
    );
    review(
        group.id,
        "review",
        &super::super::blocked_review_tests::blocked_on(&commit, "gateway_api"),
    )
    .await;
    let (_, _, held) = super::super::blocked_review_tests::reviewer_turn(group.id).await;
    assert!(held.contains("Verified command deliverable measure: passed"));
    assert!(start(group.id).await);
    let (_, candidate, prompt) = super::super::blocked_review_tests::reviewer_turn(group.id).await;
    assert_eq!(candidate, commit);
    assert_eq!(prompt, held);
    assert_eq!(task_checks::list(group.id, None).await.unwrap().len(), 1);
    assert!(pending_check(group.id).await.unwrap().is_none());
}

#[laravel::test(app = app)]
async fn hub_deliverables_none_keeps_todays_check_and_context(_app: Application) {
    let (task, fake) = fixture(Some("project"), Value::Null).await;
    let mut reply = passing();
    reply.deliverables.clear();
    assert_eq!(
        run(task, &fake, reply).await.status,
        OperationStatus::Succeeded
    );
    let prompt = sent(&fake);
    assert!(prompt.contains("project green") && !prompt.contains("Verified command deliverable"));
    assert!(fake.check_calls.lock().unwrap()[0].deliverables.is_empty());
}

#[laravel::test(app = app)]
async fn hub_deliverables_run_without_project_task_check(_app: Application) {
    let (task, fake) = fixture(None, commands()).await;
    let mut reply = passing();
    reply.report = None;
    reply.output.clear();
    assert_eq!(
        run(task, &fake, reply).await.status,
        OperationStatus::Succeeded
    );
    let prompt = sent(&fake);
    assert!(prompt.contains("42 samples") && !prompt.contains("Gateway ran no command"));
    assert!(fake.check_calls.lock().unwrap()[0].command.is_none());
}

#[laravel::test(app = app)]
async fn hub_deliverables_row_keeps_no_output_and_redacts_tails(_app: Application) {
    let (task, fake) = fixture(Some("project"), commands()).await;
    let mut reply = passing();
    reply.deliverables[0].output = format!(
        "omitted marker\n{}TOKEN=synthetic-private-value\n{}end marker",
        "line\n".repeat(39),
        "x".repeat(180)
    );
    assert_eq!(
        run(task, &fake, reply).await.status,
        OperationStatus::Succeeded
    );
    let prompt = sent(&fake);
    assert!(prompt.contains("last 40 lines") && prompt.contains("[REDACTED]"));
    for omitted in ["omitted marker", "synthetic-private-value", "end marker"] {
        assert!(!prompt.contains(omitted));
    }
    let raw = tasks_store::sql("SELECT deliverables FROM task_checks WHERE task_id = ?1")
        .unwrap()
        .bind(task)
        .scalar::<String>()
        .await
        .unwrap()
        .unwrap();
    for omitted in ["output", "synthetic-private-value", "all green", "marker"] {
        assert!(!raw.contains(omitted));
    }
    let kept = task_checks::observation(task, task, &sha(1))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(kept.deliverables.len(), 2);
    assert!(kept.deliverables.iter().all(|(_, output)| output.is_none()));
}
