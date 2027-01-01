//! `task:resolve-conflicts` and the signed-event trigger on disposable GitHub, node and Conn fixtures: every refusal
//! starts nothing, MCP matches HTTP, an undelivered turn resumes with its own client request ID, a round whose base
//! was never fetched follows `main`, and a failed publication is retried only as a publication.

use std::sync::atomic::{AtomicUsize, Ordering};

use axum::http::Method;

use super::base_updates::Remote;
use super::webhook::{
    conflict_node_order, conflict_task, flagged_publication, operations, park_refused,
};
use super::*;

const KIND: &str = "tasks.resolve_conflicts";

fn path(task: i64) -> String {
    format!("/api/v1/tasks/{task}/resolve-conflicts")
}

async fn refused(s: &TestState, task: i64, expected: &str) {
    let (status, body) = call(s, Method::POST, &path(task), None).await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::CONFLICT, expected),
        "{body}"
    );
}

/// A signed `pull_request` event for the fixture's current head, which every refusal leaves without effect.
async fn signed_sync(s: &TestState, github: &MockGitHub) -> Value {
    let head = github.lock().unwrap().pulls[&61]["head"]["sha"].clone();
    let payload = json!({
        "action": "synchronize", "repository": {"full_name": "acme/probe-project"},
        "pull_request": {"number": 61, "head": {"sha": head}, "merged": false}
    });
    webhook::deliver_signed(s, "pull_request", &payload).await
}

async fn attention(task: i64, reason: Option<&str>) {
    db::sql(
        "UPDATE tasks SET attention_reason = ?2, attention_message = ?2,
             attention_since = CASE WHEN ?2 IS NULL THEN NULL ELSE ?3 END WHERE id = ?1",
    )
    .unwrap()
    .bind(task)
    .bind(reason)
    .bind(db::ts(Utc::now()))
    .statement()
    .await
    .unwrap();
}

#[tokio::test]
async fn resolve_conflicts_refuses_unsafe_rounds_on_request_and_event_without_starting_work() {
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), conflict_node_order, None);
    app.scope(async || {
        let s = state(&app).await;
        let (task, _) = conflict_task(&s, &github, Some(webhook::SECRET)).await;
        assert_eq!(patch_project(&s, json!({"auto_merge": "off"})).await.0, StatusCode::OK);
        let conflicted = {
            let mut github = github.lock().unwrap();
            let pull = github.pulls.get_mut(&61).unwrap();
            pull["mergeable"] = json!(false);
            pull.clone()
        };

        // GitHub's answer and the pull request's identity: each refusal is the same for a request and an event.
        type Change = fn(&mut GitHub);
        let cases: [(Change, &str); 9] = [
            (|g| g.pulls.get_mut(&61).unwrap()["mergeable"] = Value::Null, "tasks.mergeability_unknown"),
            (|g| g.pulls.get_mut(&61).unwrap()["mergeable"] = json!(true), "tasks.no_conflict"),
            // A clean answer computed for an older base, or for a target that moved since, is no answer.
            (|g| { let pull = g.pulls.get_mut(&61).unwrap(); pull["mergeable"] = json!(true); pull["base"]["sha"] = json!(WRONG_CHECK); }, "tasks.mergeability_unknown"),
            (|g| { g.pulls.get_mut(&61).unwrap()["mergeable"] = json!(true); g.tip = Some(MOVED); }, "tasks.mergeability_unknown"),
            (|g| g.pulls.get_mut(&61).unwrap()["head"]["sha"] = json!(MOVED), "tasks.publication_moved"),
            (|g| g.pulls.get_mut(&61).unwrap()["base"]["ref"] = json!("release"), "tasks.publication_moved"),
            (|g| g.pulls.get_mut(&61).unwrap()["draft"] = json!(true), "tasks.not_published"),
            (|g| g.pulls.get_mut(&61).unwrap()["user"] = json!({"id": 19, "login": "alice", "type": "User"}), "tasks.not_published"),
            (|g| g.pulls.get_mut(&61).unwrap()["head"]["ref"] = json!("other-branch"), "tasks.not_published"),
        ];
        for (change, expected) in cases {
            change(&mut github.lock().unwrap());
            refused(&s, task, expected).await;
            assert_eq!(signed_sync(&s, &github).await["data"]["handled"], "ignored", "{expected}");
            let mut github = github.lock().unwrap();
            github.pulls.insert(61, conflicted.clone());
            github.tip = None;
        }

        // A closed pull request is refused too. Its event is no refusal: a task pull request closed without a merge
        // cancels its task (`tasks_merge::cancel`), so only the request is checked here.
        github.lock().unwrap().pulls.get_mut(&61).unwrap()["state"] = json!("closed");
        refused(&s, task, "tasks.not_published").await;
        github.lock().unwrap().pulls.insert(61, conflicted.clone());

        // The task's own state: holds, its Instance and its room to run.
        attention(task, Some("agent_question")).await;
        refused(&s, task, "tasks.repair_held").await;
        assert_eq!(signed_sync(&s, &github).await["data"]["handled"], "ignored");
        attention(task, None).await;
        // An offline node refuses; a sleeping task instance does not (see the wake test below).
        let presence = &app.resolve::<crate::AppState>().await.presence;
        presence.forget(BUILD_NODE);
        refused(&s, task, "tasks.capacity_unavailable").await;
        assert_eq!(signed_sync(&s, &github).await["data"]["handled"], "ignored");
        assert!(crate::presence::test_seen(BUILD_NODE, "0.1.0", Utc::now()).await.unwrap());
        db::sql("UPDATE tasks SET status = 'running' WHERE id = ?1").unwrap().bind(task).statement().await.unwrap();
        refused(&s, task, "tasks.merge_round_unavailable").await;
        db::sql("UPDATE tasks SET status = 'waiting_for_review' WHERE id = ?1").unwrap().bind(task).statement().await.unwrap();
        // After `task:complete` the task Instance is gone: nothing is provisioned.
        db::sql("UPDATE task_instances SET instance_id = NULL WHERE task_id = ?1").unwrap().bind(task).statement().await.unwrap();
        refused(&s, task, "tasks.instance_unavailable").await;
        assert_eq!(signed_sync(&s, &github).await["data"]["handled"], "ignored");

        // The request's own checks, and the same refusals over MCP.
        let subtask: i64 = db::sql(
            "INSERT INTO tasks (project_id, parent_id, position, title, brief, status, created_at, updated_at)
             SELECT project_id, id, 1, 's', 's', 'todo', created_at, updated_at FROM tasks WHERE id = ?1 RETURNING id",
        ).unwrap().bind(task).scalar().await.unwrap().unwrap();
        refused(&s, subtask, "tasks.subtask_lifecycle").await;
        let (status, _) = call(&s, Method::POST, &path(999_999), None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, body) = call(&s, Method::POST, "/api/v1/tasks/nope/resolve-conflicts", None).await;
        assert_eq!((status, code(&body)), (StatusCode::UNPROCESSABLE_ENTITY, "validation_failed"), "{body}");
        let (result, error) = tool(&s, "task-resolve-conflicts", json!({"task": task})).await;
        assert!(error, "{result}");
        assert_eq!(code(&result), "tasks.instance_unavailable", "{result}");

        assert!(operations(KIND).await.is_empty());
        assert!(s.bus.agent().unwrap().runs().is_empty());
        assert!(github.lock().unwrap().queued.is_empty());
    })
    .await;
}

/// An interactive task takes no conflict round while its own turns still edit it, on request or event, and once
/// `task:finish` handed its candidate to delivery a signed event starts the round exactly as on an automated task.
#[tokio::test]
async fn resolve_conflicts_waits_for_finish_on_an_interactive_task_then_starts_the_automated_round()
{
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), conflict_node_order, None);
    app.scope(async || {
        let s = state(&app).await;
        let (task, _) = conflict_task(&s, &github, Some(webhook::SECRET)).await;
        assert_eq!(patch_project(&s, json!({"auto_merge": "off"})).await.0, StatusCode::OK);
        github.lock().unwrap().pulls.get_mut(&61).unwrap()["mergeable"] = json!(false);
        let interactive = |state: Value| async move {
            db::sql("UPDATE task_workflows SET state = json_set(state, '$.interactive', json(?2)) WHERE task_id = ?1")
                .unwrap().bind(task).bind(state.to_string()).statement().await.unwrap();
        };

        // Before `task:finish` nothing starts.
        db::sql("UPDATE tasks SET mode = 'interactive' WHERE id = ?1").unwrap().bind(task).statement().await.unwrap();
        interactive(json!({"turns": 1})).await;
        refused(&s, task, "tasks.merge_round_unavailable").await;
        assert_eq!(signed_sync(&s, &github).await["data"]["handled"], "ignored");
        assert!(operations(KIND).await.is_empty());
        assert!(webhook::runs(&s, rpc::kind::TASK_TURN).is_empty());

        // After `task:finish` the signed event starts one round on the published head, against the live tip.
        interactive(json!({"turns": 1, "finished_commit": HEAD})).await;
        assert_eq!(signed_sync(&s, &github).await["data"]["handled"], "scheduled");
        let rounds = operations(KIND).await;
        assert_eq!(rounds.len(), 1);
        let started = settled(&app, rounds[0].id, task).await;
        assert_eq!(started.status, db::Status::Succeeded, "{:?}", started.error);
        let result = started.result.unwrap();
        assert_eq!((&result["head"], &result["base"], &result["outcome"]), (&json!(HEAD), &json!(BASE), &json!("started")));
        assert_eq!(webhook::runs(&s, action::INSTANCE_TASK_MERGE_BASE).len(), 1);
        assert_eq!(webhook::runs(&s, rpc::kind::TASK_TURN).len(), 1);
        // The round keeps the finished interactive state.
        let finished = db::sql("SELECT json_extract(state, '$.interactive.finished_commit') FROM task_workflows WHERE task_id = ?1")
            .unwrap().bind(task).scalar::<String>().await.unwrap();
        assert_eq!(finished.as_deref(), Some(HEAD));
        assert!(github.lock().unwrap().queued.is_empty());
    })
    .await;
}

/// The conflict fixture's node, which also wakes a sleeping task instance.
fn waking_node_order(kind: &str, params: &Value) -> Result<Value, ActionError> {
    match kind {
        action::INSTANCE_WAKE => {
            assert_eq!(params["conn"], true);
            Ok(json!({"wake": "resumed", "restore": "complete", "automatic_sleep": true}))
        }
        _ => conflict_node_order(kind, params),
    }
}

/// A confirmed conflict on a task instance an operator put to sleep: the request records one round, the round's first
/// step wakes the task instance in its own `tasks.wake` Operation, and the end of the wake fetches the pinned base and
/// sends one implementer turn. A racing signed event and a repeat find the same round, and nothing is queued.
#[tokio::test]
async fn resolve_conflicts_wakes_a_sleeping_task_instance_then_fetches_the_base_and_sends_one_turn()
{
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), waking_node_order, None);
    app.scope(async || {
        let s = state(&app).await;
        let (task, instance) = conflict_task(&s, &github, Some(webhook::SECRET)).await;
        assert_eq!(
            patch_project(&s, json!({"auto_merge": "off"})).await.0,
            StatusCode::OK
        );
        {
            // GitHub found the conflict against a recorded base the target has since moved past: the round still
            // starts, pinned to the live tip `BASE`.
            let mut github = github.lock().unwrap();
            let pull = github.pulls.get_mut(&61).unwrap();
            pull["mergeable"] = json!(false);
            pull["base"]["sha"] = json!(WRONG_CHECK);
        }
        instances::set_power(instance, instances::power::ASLEEP, Utc::now())
            .await
            .unwrap();

        let (status, body) = call(&s, Method::POST, &path(task), None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let round: uuid::Uuid = body["data"]["id"].as_str().unwrap().parse().unwrap();
        assert_eq!(
            settled(&app, round, task).await.result.unwrap()["outcome"],
            "started"
        );
        // A racing signed event finds the recorded round and starts nothing.
        assert_eq!(signed_sync(&s, &github).await["data"]["handled"], "ignored");

        let turns = || webhook::runs(&s, rpc::kind::TASK_TURN);
        let fetches = || webhook::runs(&s, action::INSTANCE_TASK_MERGE_BASE);
        for _ in 0..400 {
            if !turns().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let kinds: Vec<String> = s
            .bus
            .agent()
            .unwrap()
            .runs()
            .into_iter()
            .map(|run| run.kind)
            .filter(|kind| {
                [
                    action::INSTANCE_WAKE,
                    action::INSTANCE_TASK_MERGE_BASE,
                    rpc::kind::TASK_TURN,
                ]
                .contains(&kind.as_str())
            })
            .collect();
        assert_eq!(
            kinds,
            [
                action::INSTANCE_WAKE,
                action::INSTANCE_TASK_MERGE_BASE,
                rpc::kind::TASK_TURN
            ]
        );
        assert_eq!(operations("tasks.wake").await.len(), 1);
        assert_eq!(fetches()[0]["base"], BASE);
        assert_eq!(
            instances::get(instance).await.unwrap().unwrap().power,
            instances::power::AWAKE
        );

        // A repeat returns the saved round; still one fetch, one turn, one round and no queue entry.
        let (status, body) = call(&s, Method::POST, &path(task), None).await;
        assert_eq!(
            (status, &body["data"]["id"]),
            (StatusCode::ACCEPTED, &json!(round)),
            "{body}"
        );
        assert_eq!((fetches().len(), turns().len()), (1, 1));
        assert_eq!(operations(KIND).await.len(), 1);
        assert!(github.lock().unwrap().queued.is_empty());
        let (_, shown) = call(&s, Method::GET, &format!("/api/v1/tasks/{task}"), None).await;
        assert_eq!(shown["data"]["needs_attention"], false, "{shown}");
    })
    .await;
}

/// Implementer turns Conn refuses before it accepts one.
static REFUSED_TURNS: AtomicUsize = AtomicUsize::new(0);

fn refusing_node_order(kind: &str, params: &Value) -> Result<Value, ActionError> {
    if kind == rpc::kind::TASK_TURN
        && REFUSED_TURNS
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                left.checked_sub(1)
            })
            .is_ok()
    {
        return Err(ActionError::coded("conn.unready", "Conn did not answer."));
    }
    conflict_node_order(kind, params)
}

#[tokio::test]
async fn resolve_conflicts_resumes_an_undelivered_turn_with_its_own_request_id() {
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), refusing_node_order, None);
    app.scope(async || {
        let s = state(&app).await;
        let (task, _) = conflict_task(&s, &github, Some(webhook::SECRET)).await;
        assert_eq!(
            patch_project(&s, json!({"auto_merge": "off"})).await.0,
            StatusCode::OK
        );
        github.lock().unwrap().pulls.get_mut(&61).unwrap()["mergeable"] = json!(false);
        REFUSED_TURNS.store(1, Ordering::SeqCst);

        let (status, body) = call(&s, Method::POST, &path(task), None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let round = body["data"]["id"].as_str().unwrap().parse().unwrap();
        settled(&app, round, task).await;
        let (_, shown) = call(&s, Method::GET, &format!("/api/v1/tasks/{task}"), None).await;
        assert_eq!(
            shown["data"]["attention"]["reason"], "turn_failed",
            "{shown}"
        );
        assert!(
            shown["data"]["attention"]["message"]
                .as_str()
                .unwrap()
                .contains("task:resolve-conflicts")
        );
        // An event never recovers a round.
        assert_eq!(signed_sync(&s, &github).await["data"]["handled"], "ignored");
        let turns = || webhook::runs(&s, rpc::kind::TASK_TURN);
        assert_eq!(turns().len(), 1);
        // The pinned base is already in the checkout: `main` moving on does not re-pin the round.
        github.lock().unwrap().tip = Some(TIP);

        // A moved head stops the resume before anything is sent.
        github.lock().unwrap().pulls.get_mut(&61).unwrap()["head"]["sha"] = json!(MOVED);
        refused(&s, task, "tasks.publication_moved").await;
        github.lock().unwrap().pulls.get_mut(&61).unwrap()["head"]["sha"] = json!(HEAD);
        assert_eq!(turns().len(), 1);

        // A managed PR is already back in draft when its first relay attempt fails.
        github.lock().unwrap().pulls.get_mut(&61).unwrap()["draft"] = json!(true);
        // Conn still does not answer: delivery stays uncertain and the task stays flagged.
        REFUSED_TURNS.store(1, Ordering::SeqCst);
        let (status, body) = call(&s, Method::POST, &path(task), None).await;
        assert_eq!(
            (status, code(&body)),
            (StatusCode::CONFLICT, "tasks.dispatch_unacknowledged"),
            "{body}"
        );
        let request = turns()[0]["request_id"].as_str().unwrap().to_owned();
        assert!(
            body["error"]["message"]
                .as_str()
                .unwrap()
                .contains(&request),
            "{body}"
        );

        let (status, body) = call(&s, Method::POST, &path(task), None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let id = body["data"]["id"].as_str().unwrap().parse().unwrap();
        assert_eq!(
            settled(&app, id, task).await.result.unwrap()["outcome"],
            "resumed"
        );
        // Every attempt is the same saved turn; the pinned base was fetched once.
        assert!(
            turns()
                .iter()
                .all(|turn| turn["request_id"] == request.as_str())
        );
        assert_eq!(turns().len(), 3);
        assert_eq!(webhook::runs(&s, action::INSTANCE_TASK_MERGE_BASE).len(), 1);
        assert_eq!(round_bases(task).await, [BASE]);
        let (_, shown) = call(&s, Method::GET, &format!("/api/v1/tasks/{task}"), None).await;
        assert_eq!(shown["data"]["needs_attention"], false);

        // Now the round is active: a repeat returns its Operation and sends nothing.
        let (status, body) = call(&s, Method::POST, &path(task), None).await;
        assert_eq!(
            (status, &body["data"]["id"]),
            (StatusCode::ACCEPTED, &json!(round)),
            "{body}"
        );
        assert_eq!(turns().len(), 3);
    })
    .await;
}

/// Later tips of `main`, after the round pinned [`BASE`].
const TIP: &str = "1111111111111111111111111111111111111111";
const NEXT_TIP: &str = "2222222222222222222222222222222222222222";

/// The pinned bases of the task's conflict rounds.
async fn round_bases(task: i64) -> Vec<String> {
    db::sql("SELECT base FROM task_conflict_rounds WHERE task_id = ?1 ORDER BY id")
        .unwrap()
        .bind(task)
        .select()
        .await
        .unwrap()
        .iter()
        .map(|row| row.try_get(0).unwrap())
        .collect()
}

/// Base fetches the node refuses because `main` moved past the pinned base.
static MOVED_FETCHES: AtomicUsize = AtomicUsize::new(0);

fn moving_node_order(kind: &str, params: &Value) -> Result<Value, ActionError> {
    match kind {
        action::INSTANCE_TASK_MERGE_BASE => {
            match MOVED_FETCHES.try_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                left.checked_sub(1)
            }) {
                Ok(_) => Err(ActionError::coded(
                    "tasks.merge_base_changed",
                    "The default branch advanced.",
                )),
                Err(_) => Ok(Value::Null),
            }
        }
        rpc::kind::TASK_REVIEW_READY => Ok(json!(true)),
        rpc::kind::TASK_TURN => {
            Ok(json!({"thread_id": "implementer", "run_id": params["request_id"]}))
        }
        _ => conflict_node_order(kind, params),
    }
}

/// `main` moved between admission and the first fetch: the pinned base is gone and the round is flagged `turn_failed`.
/// Resolve conflicts re-pins the unprepared round to the live tip under a fresh client request ID, keeps the flag while
/// `main` moves again, and sends exactly one turn once the fetch of the live tip succeeds, still in the same round.
#[tokio::test]
async fn resolve_conflicts_repins_a_round_whose_base_was_never_fetched() {
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), moving_node_order, None);
    app.scope(async || {
        let s = state(&app).await;
        let (task, _) = conflict_task(&s, &github, Some(webhook::SECRET)).await;
        assert_eq!(
            patch_project(&s, json!({"auto_merge": "off"})).await.0,
            StatusCode::OK
        );
        github.lock().unwrap().pulls.get_mut(&61).unwrap()["mergeable"] = json!(false);
        MOVED_FETCHES.store(1, Ordering::SeqCst);
        let reason = async || {
            let (_, shown) = call(&s, Method::GET, &format!("/api/v1/tasks/{task}"), None).await;
            shown["data"]["attention"]["reason"].clone()
        };
        let fetched = || -> Vec<Value> {
            webhook::runs(&s, action::INSTANCE_TASK_MERGE_BASE)
                .iter()
                .map(|fetch| fetch["base"].clone())
                .collect()
        };
        let turns = || webhook::runs(&s, rpc::kind::TASK_TURN);

        let (status, body) = call(&s, Method::POST, &path(task), None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let round: uuid::Uuid = body["data"]["id"].as_str().unwrap().parse().unwrap();
        settled(&app, round, task).await;
        assert_eq!(reason().await, "turn_failed");
        assert_eq!(fetched(), [BASE]);

        // `main` moves on and again during the retry's fetch: the round follows it and stays flagged.
        github.lock().unwrap().tip = Some(TIP);
        MOVED_FETCHES.store(1, Ordering::SeqCst);
        let (status, body) = call(&s, Method::POST, &path(task), None).await;
        assert_eq!(
            (status, code(&body)),
            (StatusCode::CONFLICT, "tasks.merge_base_changed"),
            "{body}"
        );
        assert_eq!(reason().await, "turn_failed");
        assert_eq!(fetched(), [BASE, TIP]);
        assert_eq!(round_bases(task).await, [TIP]);
        assert!(turns().is_empty());

        github.lock().unwrap().tip = Some(NEXT_TIP);
        let (status, body) = call(&s, Method::POST, &path(task), None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let id = body["data"]["id"].as_str().unwrap().parse().unwrap();
        let resumed = settled(&app, id, task).await.result.unwrap();
        assert_eq!(
            (&resumed["outcome"], &resumed["base"]),
            (&json!("resumed"), &json!(NEXT_TIP))
        );
        assert_eq!(fetched(), [BASE, TIP, NEXT_TIP]);
        assert_eq!(round_bases(task).await, [NEXT_TIP]);
        let sent = turns();
        assert_eq!(sent.len(), 1);
        let prompt = sent[0]["prompt"].as_str().unwrap();
        assert!(
            prompt.contains(&format!("fetched main at {NEXT_TIP}")),
            "{prompt}"
        );
        assert!(!prompt.contains(BASE) && !prompt.contains(TIP), "{prompt}");
        assert!(prompt.contains("regenerate any conflicting generated files or recorded digests"));
        assert_eq!(prompt.matches("Do not run full test suites.").count(), 1);
        assert!(!prompt.contains("run the relevant checks"));
        let request: String =
            db::sql("SELECT request_id FROM task_conflict_rounds WHERE task_id = ?1")
                .unwrap()
                .bind(task)
                .scalar()
                .await
                .unwrap()
                .unwrap();
        assert_eq!(sent[0]["request_id"], request.as_str());
        assert_eq!(reason().await, Value::Null);

        // Still the one round: a repeat returns the Operation that started it and sends nothing.
        let (status, body) = call(&s, Method::POST, &path(task), None).await;
        assert_eq!(
            (status, &body["data"]["id"]),
            (StatusCode::ACCEPTED, &json!(round)),
            "{body}"
        );
        assert_eq!(turns().len(), 1);
    })
    .await;
}

/// A round saved under the instruction template before its generated-files sentence (`bc07212a`) is re-pinned too: the
/// sent prompt names the live tip and never the vanished base.
/// Refuses only the fetch of [`BASE`], which `main` already left.
fn left_base_node_order(kind: &str, params: &Value) -> Result<Value, ActionError> {
    match kind {
        action::INSTANCE_TASK_MERGE_BASE if params["base"] == BASE => Err(ActionError::coded(
            "tasks.merge_base_changed",
            "The default branch advanced.",
        )),
        action::INSTANCE_TASK_MERGE_BASE => Ok(Value::Null),
        _ => moving_node_order(kind, params),
    }
}

#[tokio::test]
async fn resolve_conflicts_repins_a_round_saved_under_the_earlier_instruction() {
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), left_base_node_order, None);
    app.scope(async || {
        let s = state(&app).await;
        let (task, _) = conflict_task(&s, &github, Some(webhook::SECRET)).await;
        assert_eq!(
            patch_project(&s, json!({"auto_merge": "off"})).await.0,
            StatusCode::OK
        );
        github.lock().unwrap().pulls.get_mut(&61).unwrap()["mergeable"] = json!(false);
        let (status, body) = call(&s, Method::POST, &path(task), None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        settled(&app, body["data"]["id"].as_str().unwrap().parse().unwrap(), task).await;

        // The earlier template ended at the delivery receipt sentence.
        let earlier = db::sql(
            "UPDATE task_workflows SET state = replace(state, ?2, ?3) WHERE task_id = ?1 AND instr(state, ?2) > 0",
        )
        .unwrap()
        .bind(task)
        .bind(
            "Resolve the conflicts, regenerate any conflicting generated files or recorded digests, \
             and commit the merge.",
        )
        .bind("Resolve the conflicts, run the relevant checks, commit the merge, and write a delivery receipt for the new commit.")
        .statement()
        .await
        .unwrap();
        assert_eq!(earlier.rows_affected(), 1);

        github.lock().unwrap().tip = Some(TIP);
        let (status, body) = call(&s, Method::POST, &path(task), None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        settled(&app, body["data"]["id"].as_str().unwrap().parse().unwrap(), task).await;
        assert_eq!(round_bases(task).await, [TIP]);
        let sent = webhook::runs(&s, rpc::kind::TASK_TURN);
        assert_eq!(sent.len(), 1);
        let prompt = sent[0]["prompt"].as_str().unwrap();
        assert!(
            prompt.contains(&format!(
                "fetched main at {TIP} into this checkout. Merge that exact commit"
            )) && prompt.contains("write a delivery receipt for the new commit.\n"),
            "{prompt}"
        );
        assert!(!prompt.contains(BASE) && !prompt.contains("regenerate any conflicting"), "{prompt}");
    })
    .await;
}

#[tokio::test]
async fn resolve_conflicts_retries_only_the_publication_and_stops_on_unrelated_changes() {
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), conflict_node_order, None);
    app.scope(async || {
        let s = state(&app).await;
        let (task, instance) = conflict_task(&s, &github, Some(webhook::SECRET)).await;
        assert_eq!(patch_project(&s, json!({"auto_merge": "off"})).await.0, StatusCode::OK);
        github.lock().unwrap().pulls.get_mut(&61).unwrap()["mergeable"] = json!(false);
        let (status, body) = call(&s, Method::POST, &path(task), None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        settled(&app, body["data"]["id"].as_str().unwrap().parse().unwrap(), task).await;

        // A delivery that names the pinned head again is not a merge: refused without running the check.
        observe(&s, instance, "implementer", json!({
            "candidate_commit": HEAD, "check_results": [], "objective_evidence":[{"id":"tests","evidence":"Checked changes"}],"verification_summary": "Nothing merged"
        })).await;
        let unchanged = operations("tasks.check").await.remove(0);
        assert_eq!(settled(&app, unchanged.id, task).await.status, db::Status::Failed);
        assert!(webhook::runs(&s, action::INSTANCE_CHECK).is_empty());

        // A passing check attempts publication. Hold the resulting park until it can be observed.
        let agent = s.bus.agent().unwrap();
        let sleeps = || webhook::runs(&s, action::INSTANCE_SLEEP_FROZEN).len();
        assert_eq!(sleeps(), 0);
        agent.hold_kind(action::INSTANCE_SLEEP_FROZEN);
        observe(&s, instance, "implementer", json!({
            "candidate_commit": MOVED, "check_results": [], "objective_evidence":[{"id":"tests","evidence":"Checked changes"}],"verification_summary": "Merged main",
            "assumptions": ["Kept the order of main."]
        })).await;
        let check = operations("tasks.check").await.into_iter().find(|op| op.id != unchanged.id).unwrap();
        assert_eq!(settled(&app, check.id, task).await.status, db::Status::Succeeded);
        flagged_publication(&app, &s, task).await;
        park_refused(&app, task, instance).await;
        let turns = webhook::runs(&s, rpc::kind::TASK_TURN).len();
        let exports = || webhook::runs(&s, action::INSTANCE_TASK_EXPORT).len();
        assert_eq!(exports(), 1);

        // An unrelated commit or a closed pull request stops the retry: nothing is pushed.
        github.lock().unwrap().pulls.get_mut(&61).unwrap()["head"]["sha"] = json!(WRONG_CHECK);
        let (status, body) = call(&s, Method::POST, &path(task), None).await;
        assert_eq!((status, code(&body)), (StatusCode::CONFLICT, "tasks.publication_moved"), "{body}");
        assert!(body["error"]["message"].as_str().unwrap().contains(WRONG_CHECK));
        {
            let mut github = github.lock().unwrap();
            let pull = github.pulls.get_mut(&61).unwrap();
            pull["head"]["sha"] = json!(HEAD);
            pull["state"] = json!("closed");
        }
        refused(&s, task, "tasks.publication_moved").await;

        // The branch still has the pinned head: only the publication runs again, never the implementer or reviewer.
        github.lock().unwrap().pulls.get_mut(&61).unwrap()["state"] = json!("open");
        let (status, body) = call(&s, Method::POST, &path(task), None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let retry = settled(&app, body["data"]["id"].as_str().unwrap().parse().unwrap(), task).await;
        assert_eq!(retry.status, db::Status::Failed, "the fixture's export fails again");
        let (_, shown) = call(&s, Method::GET, &format!("/api/v1/tasks/{task}"), None).await;
        assert_eq!(shown["data"]["attention"]["reason"], "publish_failed", "{shown}");
        assert_eq!(webhook::runs(&s, rpc::kind::TASK_TURN).len(), turns);
        assert_eq!(webhook::runs(&s, action::INSTANCE_CHECK).len(), 1);
        assert_eq!(exports(), 2, "the retry ran the export again");

        // The same round can already have a published draft between the pinned
        // head and this failed repair. Retry against that recorded revision.
        publication(task, 61, PENDING).await;
        {
            let mut gh = github.lock().unwrap();
            let pull = gh.pulls.get_mut(&61).unwrap();
            pull["head"]["sha"] = json!(PENDING);
            pull["draft"] = json!(true);
        }
        let (status, body) = call(&s, Method::POST, &path(task), None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let retry = settled(&app, body["data"]["id"].as_str().unwrap().parse().unwrap(), task).await;
        assert_eq!(retry.status, db::Status::Failed, "export fails again before the push");
        assert_eq!(exports(), 3);
        assert_eq!(webhook::runs(&s, rpc::kind::TASK_TURN).len(), turns);
        github.lock().unwrap().pulls.get_mut(&61).unwrap()["head"]["sha"] = json!(MOVED);
        github.lock().unwrap().pulls.get_mut(&61).unwrap()["mergeable"] = json!(true);
        github.lock().unwrap().pulls.get_mut(&61).unwrap()["body"] =
            json!("Original approved description.");
        github.lock().unwrap().text_fails = true;
        // A publication step a restart cut off is still recorded: once the branch has the approved commit it holds
        // nothing, so the next request is not refused `tasks.repair_held`.
        db::sql("UPDATE task_workflows SET state = json_set(state, '$.publish_operation', ?2) WHERE task_id = ?1")
            .unwrap().bind(task).bind(uuid::Uuid::now_v7().to_string()).statement().await.unwrap();
        let (status, body) = call(&s, Method::POST, &path(task), None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        // Conflict recovery on an already-Ready pull request preserves its existing GitHub description, so
        // `tasks.pr_ready` skips PATCH (unaffected by `text_fails`) and records the pushed commit directly.
        let done = settled(&app, body["data"]["id"].as_str().unwrap().parse().unwrap(), task).await;
        assert_eq!(done.status, db::Status::Succeeded);
        assert_eq!(done.result.unwrap()["outcome"], "already_published");
        {
            let gh = github.lock().unwrap();
            assert_eq!(gh.pulls[&61]["body"], "Original approved description.");
        }
        github.lock().unwrap().text_fails = false;
        assert_eq!((exports(), webhook::runs(&s, action::INSTANCE_CHECK).len()), (3, 1), "no push, no check");
        assert_eq!(webhook::runs(&s,rpc::kind::TASK_TURN).len(),turns+1);
        crate::extensions::settle_background().await;
        observe(&s, instance, "mcp:review:reviewer", json!({
            "commit": MOVED, "objective_evidence":[{"id":"tests","evidence":"Checked changes"}],"verdict": "approved", "blocking_findings": [], "title": "Merge main", "body": "Reviewed"
        })).await;
        // Both the recovered publication and the receipt trigger a background
        // read followed by a park check. Let those release the task lock.
        crate::extensions::settle_background().await;
        // The approved draft only waits for hosted CI now, so the task looks at parking a second time.
        assert_eq!((sleeps(), operations("instance.sleep").await.len()), (2, 2));
        // Green CI completes the round. The next request asks about the new head.
        github.lock().unwrap().moved_green=true;
        app.resolve::<dyn TaskMergeQueue>().await.task_published(task).await.unwrap();
        assert_eq!(github.lock().unwrap().ready_calls,1);
        assert_eq!(
            github.lock().unwrap().pulls[&61]["body"],
            "Original approved description."
        );
        refused(&s, task, "tasks.no_conflict").await;
        let rounds: i64 = db::sql("SELECT COUNT(*) FROM task_conflict_rounds WHERE completed_at IS NOT NULL")
            .unwrap().scalar().await.unwrap().unwrap();
        assert_eq!(rounds, 1);
        assert!(github.lock().unwrap().queued.is_empty());
        // Only the first failed publication and the approved draft parked: the retry and the completed round started no
        // sleep.
        assert_eq!((sleeps(), operations("instance.sleep").await.len()), (2, 2));
    })
    .await;
}

/// Only a conflict the reconciler's own read shows costs Tasks a second read of GitHub: an unknown mergeability reads no
/// live target or queue entry, and a running round still keeps its pull request out of the queue.
#[tokio::test]
async fn only_a_read_conflict_costs_a_conflict_read_and_a_running_round_still_holds() {
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), conflict_node_order, None);
    app.scope(async || {
        let s = state(&app).await;
        let (task, _) = conflict_task(&s, &github, Some(webhook::SECRET)).await;
        assert_eq!(
            patch_project(&s, json!({"auto_merge": "off"})).await.0,
            StatusCode::OK
        );
        let conflict_reads = |requests: &[String]| {
            requests
                .iter()
                .filter(|line| line.ends_with("/commits/main") || line.as_str() == "POST /graphql")
                .count()
        };
        requests(&github);

        assert_eq!(signed_sync(&s, &github).await["data"]["handled"], "ignored");
        assert_eq!(conflict_reads(&requests(&github)), 0);
        assert_eq!(
            webhook::admission_refusal(&s, task).await,
            "tasks.pr_merge.auto_merge_off"
        );

        github.lock().unwrap().pulls.get_mut(&61).unwrap()["mergeable"] = json!(false);
        assert_eq!(
            signed_sync(&s, &github).await["data"]["handled"],
            "scheduled"
        );
        assert_eq!(conflict_reads(&requests(&github)), 2);

        // GitHub recomputes while the round runs: the round still holds the pull request, without a conflict read.
        github.lock().unwrap().pulls.get_mut(&61).unwrap()["mergeable"] = Value::Null;
        assert_eq!(signed_sync(&s, &github).await["data"]["handled"], "ignored");
        assert_eq!(conflict_reads(&requests(&github)), 0);
        assert_eq!(
            webhook::admission_refusal(&s, task).await,
            "tasks.pr_merge.conflict"
        );
    })
    .await;
}

/// The callback confirmed a conflict on A, then paused to refresh A's recorded CI failure.
/// Its refusal must not follow the publication to B.
#[tokio::test]
async fn delayed_conflict_callback_cannot_stamp_a_new_publication() {
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), conflict_node_order, None);
    app.scope(async || {
        let s = state(&app).await;
        let (task, _) = conflict_task(&s, &github, Some(webhook::SECRET)).await;
        let started = Arc::new(tokio::sync::Notify::new());
        let resume = Arc::new(tokio::sync::Notify::new());
        {
            let mut gh = github.lock().unwrap();
            gh.pulls.get_mut(&61).unwrap()["mergeable"] = json!(false);
            gh.pause_checks = Some((Arc::clone(&started), Arc::clone(&resume)));
        }
        let mut event = webhook::check_run(HEAD, "failure");
        event["check_run"]["name"] = json!("lint");
        let advance = async {
            started.notified().await;
            let first = operations(KIND).await[0].id;
            assert_eq!(
                settled(&app, first, task).await.status,
                db::Status::Succeeded
            );
            publication(task, 61, MOVED).await;
            managed_draft(task, MOVED, DraftReview::Pending).await;
            let mut gh = github.lock().unwrap();
            let pull = gh.pulls.get_mut(&61).unwrap();
            pull["head"]["sha"] = json!(MOVED);
            pull["draft"] = json!(true);
            pull["mergeable"] = json!(true);
            resume.notify_one();
        };
        let (late, ()) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(webhook::deliver_signed(&s, "check_run", &event), advance)
        })
        .await
        .unwrap();
        assert_eq!(late["data"]["handled"], "scheduled");
        assert_eq!(webhook::admission_refusal(&s, task).await, Value::Null);
        assert_eq!(round_bases(task).await, [BASE]);
    })
    .await;
}

fn ci_repair_node(kind: &str, params: &Value) -> Result<Value, ActionError> {
    match kind {
        action::INSTANCE_CHECK if params["candidate_commit"] == PENDING => {
            assert_eq!(params["merge_round"]["head"], HEAD);
            assert_eq!(params["merge_round"]["base"], BASE);
            Ok(json!({"exit_code":0,"output":""}))
        }
        rpc::kind::TASK_TURN if params["target"]["commit"] == PENDING => {
            Ok(json!({"thread_id":"mcp:review:ci","run_id":params["request_id"]}))
        }
        rpc::kind::TASK_TURN if params["prompt"].as_str().unwrap().contains("lint") => {
            Ok(json!({"thread_id":"implementer","run_id":params["request_id"]}))
        }
        _ => conflict_node_order(kind, params),
    }
}

/// A conflicts, B resolves it but fails CI, and C repairs CI under A's original pins.
#[tokio::test]
async fn conflict_round_holds_admission_without_blocking_a_clean_ci_successor() {
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), ci_repair_node, None);
    app.scope(async || {
        let s = state(&app).await;
        let (task, instance) = conflict_task(&s, &github, Some(webhook::SECRET)).await;
        db::sql("INSERT INTO task_published_revisions (task_id,commit_sha,pr_number,pr_url,published_at)
                 SELECT task_id,?2,61,json_extract(pull_request,'$.url'),?3 FROM task_publications WHERE task_id=?1")
            .unwrap().bind(task).bind(HEAD).bind(db::ts(Utc::now())).statement().await.unwrap();
        github.lock().unwrap().pulls.get_mut(&61).unwrap()["mergeable"] = json!(false);
        assert_eq!(signed_sync(&s, &github).await["data"]["handled"], "scheduled");
        let first = operations(KIND).await[0].id;
        assert_eq!(settled(&app, first, task).await.status, db::Status::Succeeded);

        let publish = async |head: &str| {
            webhook::checked_publication(&app, &s, task, instance, head).await;
            {
                let mut gh = github.lock().unwrap();
                let pull = gh.pulls.get_mut(&61).unwrap();
                pull["head"]["sha"] = json!(head);
                pull["draft"] = json!(true);
                pull["mergeable"] = json!(true);
            }
            let (status, body) = call(&s, Method::POST, &path(task), None).await;
            assert_eq!(status, StatusCode::ACCEPTED, "{body}");
            let retry = body["data"]["id"].as_str().unwrap().parse().unwrap();
            assert_eq!(settled(&app, retry, task).await.result.unwrap()["outcome"], "already_published");
            crate::extensions::settle_background().await;
            crate::api::tests::task_settled(&app, task).await;
        };
        let approve = async |head: &str, reviewer: &str| {
            observe(&s, instance, reviewer, json!({
                "commit":head, "verdict":"approved", "blocking_findings":[], "title":"Repair", "body":"Reviewed",
                "objective_evidence":[{"id":"tests","evidence":"Checked changes"}]
            })).await;
            crate::extensions::settle_background().await;
            crate::api::tests::task_settled(&app, task).await;
        };
        {
            let mut gh = github.lock().unwrap();
            gh.moved_green = true;
            gh.actions = vec![("lint", "completed", Some("failure"))];
            gh.logs.insert("lint", Ok("lint error".into()));
        }
        publish(MOVED).await;
        approve(MOVED, "mcp:review:reviewer").await;
        let turns = webhook::runs(&s, rpc::kind::TASK_TURN);
        assert_eq!(turns.len(), 3);
        assert!(turns[2]["prompt"].as_str().unwrap().contains("lint"));
        assert_eq!(signed_sync(&s, &github).await["data"]["handled"], "ignored");
        assert_eq!(webhook::admission_refusal(&s, task).await, Value::Null);

        github.lock().unwrap().actions.clear();
        publish(PENDING).await;
        let refresh = async |mergeable: Option<bool>| {
            github.lock().unwrap().pulls.get_mut(&61).unwrap()["mergeable"] = json!(mergeable);
            assert_eq!(signed_sync(&s, &github).await["data"]["handled"], "ignored");
            webhook::admission_refusal(&s, task).await
        };
        assert_eq!(refresh(None).await, Value::Null);
        let reviews = app.resolve::<dyn orbit_extension::task_merge::TaskReviews>().await;
        reviews.set_admission_refusal(task, Some("tasks.pr_merge.ci_not_green".into())).await.unwrap();
        assert_eq!(refresh(Some(true)).await, "tasks.pr_merge.ci_not_green");
        // A conflict during review must wait for the verdict before it can replace the pins.
        assert_eq!(refresh(Some(false)).await, "tasks.pr_merge.conflict");
        assert_eq!(refresh(None).await, "tasks.pr_merge.conflict");
        assert_eq!(refresh(Some(true)).await, Value::Null);
        approve(PENDING, "mcp:review:ci").await;
        for old in [HEAD, MOVED] {
            let event = webhook::check_run(old, "failure");
            assert_eq!(webhook::deliver_signed(&s, "check_run", &event).await["data"]["handled"], "ignored");
        }
        let (_, shown) = call(&s, Method::GET, &format!("/api/v1/tasks/{task}"), None).await;
        let task_view = &shown["data"];
        assert_eq!(task_view["last_admission_refusal"], Value::Null);
        let revision = &task_view["delivery_revisions"][2];
        assert_eq!(revision["commit"], PENDING, "{shown}");
        assert_eq!(revision["stages"]["queue"]["state"], "pending");
        assert_eq!(revision["stages"]["queue"]["detail"], Value::Null);
        assert_eq!(round_bases(task).await, [BASE]);
        assert_eq!(github.lock().unwrap().ready_calls, 0);
        assert!(github.lock().unwrap().enqueues.is_empty());

        github.lock().unwrap().known.insert(PENDING, "success");
        assert_eq!(signed_sync(&s, &github).await["data"]["handled"], "scheduled");
        let admission = operations("tasks.pr_merge").await[0].id;
        assert_eq!(settled(&app, admission, task).await.status, db::Status::Succeeded);
        assert_eq!(github.lock().unwrap().enqueues, [61]);
        assert_eq!(round_bases(task).await, [BASE]);
        assert_eq!(webhook::runs(&s, action::INSTANCE_TASK_MERGE_BASE).len(), 1);
    }).await;
}

fn repeated_conflict_node(kind: &str, params: &Value) -> Result<Value, ActionError> {
    match kind {
        action::INSTANCE_TASK_MERGE_BASE if params["commit"] == MOVED => {
            assert_eq!(params["base"], TIP);
            Ok(Value::Null)
        }
        rpc::kind::TASK_TURN if params["prompt"].as_str().unwrap().contains(TIP) => {
            assert!(params["prompt"].as_str().unwrap().contains(MOVED));
            Ok(json!({"thread_id":"implementer","run_id":params["request_id"]}))
        }
        _ => conflict_node_order(kind, params),
    }
}

/// A is reviewed and waits for hosted CI. Its checked repair B conflicts with the
/// next tip before GitHub starts any checks on B either. B's running review settles first.
#[tokio::test]
async fn conflicted_draft_and_checked_successor_recover_once_without_ci() {
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), repeated_conflict_node, None);
    app.scope(async || {
        let s = state(&app).await;
        let (task, instance) = conflict_task(&s, &github, Some(webhook::SECRET)).await;
        assert_eq!(patch_project(&s, json!({"auto_merge":"off"})).await.0, StatusCode::OK);
        db::sql("UPDATE tasks SET status='reviewing', objectives=json_set(objectives,'$[0].requires_hosted_ci',json('true')) WHERE id=?1")
            .unwrap().bind(task).statement().await.unwrap();
        db::sql("UPDATE task_workflows SET state=?2 WHERE task_id=?1")
            .unwrap().bind(task).bind(json!({
                "step":{"Agent":{"id":task,"candidate":HEAD,"nudged":false,
                    "turn":{"Pending":{"request_id":uuid::Uuid::now_v7(),"prompt":"Review","event_id":null}}}},
                "review":{"draft":{"head":HEAD,"needs_evidence":true,"reviewed":true,"ci":null}}
            }).to_string()).statement().await.unwrap();
        {
            let mut gh = github.lock().unwrap();
            gh.check_page = Some(json!({"total_count":0,"check_runs":[]}));
            gh.status_page = Some(json!({"sha":HEAD,"total_count":0,"statuses":[]}));
            let pull = gh.pulls.get_mut(&61).unwrap();
            pull["draft"] = json!(true);
            pull["mergeable"] = json!(false);
            pull["head"]["sha"] = json!(WRONG_CHECK);
        }
        let queue = app.resolve::<dyn TaskMergeQueue>().await;
        queue.task_published(task).await.unwrap();
        refused(&s, task, "tasks.publication_moved").await;
        github.lock().unwrap().pulls.get_mut(&61).unwrap()["head"]["sha"] = json!(HEAD);
        attention(task, Some("agent_question")).await;
        queue.task_published(task).await.unwrap();
        refused(&s, task, "tasks.repair_held").await;
        assert!(operations(KIND).await.is_empty());
        attention(task, None).await;

        db::sql("INSERT INTO task_feedback_fixups (task_id, source) VALUES (?1, 'review:17')")
            .unwrap().bind(task).statement().await.unwrap();
        refused(&s, task, "tasks.repair_held").await;
        db::sql("UPDATE task_feedback_fixups SET completed_at=?2 WHERE task_id=?1")
            .unwrap().bind(task).bind(db::ts(Utc::now())).statement().await.unwrap();
        assert_eq!(signed_sync(&s, &github).await["data"]["handled"], "scheduled");
        let first = operations(KIND).await[0].id;
        assert_eq!(settled(&app, first, task).await.status, db::Status::Succeeded);
        queue.task_published(task).await.unwrap();
        assert_eq!(signed_sync(&s, &github).await["data"]["handled"], "ignored");
        assert_eq!(github.lock().unwrap().ci_reads, 0);
        assert_eq!(webhook::runs(&s, rpc::kind::TASK_TURN).len(), 1);
        assert_eq!(round_bases(task).await, [BASE]);

        s.bus.agent().unwrap().hold_kind(action::INSTANCE_SLEEP_FROZEN);
        observe(&s, instance, "implementer", json!({
            "candidate_commit":MOVED, "check_results":[], "verification_summary":"Merged main",
            "objective_evidence":[{"id":"tests","evidence":"Checked changes"}],
            "assumptions": ["Kept the order of main."]
        })).await;
        let check = operations("tasks.check").await[0].id;
        assert_eq!(settled(&app, check, task).await.status, db::Status::Succeeded);
        flagged_publication(&app, &s, task).await;
        park_refused(&app, task, instance).await;
        {
            let mut gh = github.lock().unwrap();
            gh.tip = Some(TIP);
            gh.pulls.get_mut(&61).unwrap()["head"]["sha"] = json!(MOVED);
            gh.pulls.get_mut(&61).unwrap()["body"] =
                json!("Reversible assumptions of this delivery:\n\n    Sorted by name.");
            gh.text_fails = true;
            gh.status_page = Some(json!({"sha":MOVED,"total_count":0,"statuses":[]}));
        }
        // On an unpromoted draft, `tasks.pr_ready` updates the pending text: a failed PATCH keeps `publish_failed`
        // and starts no review until a retry succeeds.
        let (status, body) = call(&s, Method::POST, &path(task), None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let failed = settled(&app, body["data"]["id"].as_str().unwrap().parse().unwrap(), task).await;
        assert_eq!(failed.status, db::Status::Failed);
        let (_, shown) = call(&s, Method::GET, &format!("/api/v1/tasks/{task}"), None).await;
        assert_eq!(shown["data"]["attention"]["reason"], "publish_failed", "{shown}");
        assert_eq!(webhook::runs(&s, rpc::kind::TASK_TURN).len(), 1);
        github.lock().unwrap().text_fails = false;
        let (status, body) = call(&s, Method::POST, &path(task), None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let retry = body["data"]["id"].as_str().unwrap().parse().unwrap();
        assert_eq!(settled(&app, retry, task).await.result.unwrap()["outcome"], "already_published");
        {
            let gh = github.lock().unwrap();
            let text = gh.pulls[&61]["body"].as_str().unwrap();
            assert!(text.contains(MOVED) && text.ends_with("\n    Kept the order of main."), "{text}");
            assert!(!text.contains("Sorted by name."), "{text}");
        }
        crate::extensions::settle_background().await;
        crate::api::tests::task_settled(&app, task).await;
        assert_eq!(round_bases(task).await, [BASE]);
        assert_eq!(webhook::runs(&s, rpc::kind::TASK_TURN).len(), 2);
        observe(&s, instance, "mcp:review:reviewer", json!({
            "commit":MOVED, "verdict":"approved", "blocking_findings":[], "title":"Merge main", "body":"Reviewed",
            "objective_evidence":[{"id":"tests","evidence":"Checked changes"}]
        })).await;
        crate::extensions::settle_background().await;
        crate::api::tests::task_settled(&app, task).await;
        assert_eq!(round_bases(task).await, [BASE, TIP]);
        assert_eq!(github.lock().unwrap().ci_reads, 0);
        assert_eq!(signed_sync(&s, &github).await["data"]["handled"], "ignored");
        reconcile::tick().await;
        let (status, replay) = call(&s, Method::POST, &path(task), None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{replay}");
        let second = replay["data"]["id"].as_str().unwrap().parse().unwrap();
        assert_ne!(first, second);
        let result = settled(&app, second, task).await.result.unwrap();
        assert_eq!(result["head"], MOVED);
        assert_eq!(result["base"], TIP);
        assert_eq!(webhook::runs(&s, action::INSTANCE_TASK_MERGE_BASE).len(), 2);
        assert_eq!(webhook::runs(&s, rpc::kind::TASK_TURN).len(), 3);
        assert_eq!(github.lock().unwrap().ready_calls, 0);
        let prior = db::sql("SELECT published FROM task_conflict_rounds WHERE task_id=?1 AND completed_at IS NOT NULL")
            .unwrap().bind(task).scalar::<String>().await.unwrap();
        assert_eq!(prior.as_deref(), Some(MOVED));
        assert_eq!(round_bases(task).await, [BASE, TIP]);
    }).await;
}

/// B is the checked repair of A. While its reviewer works the target
/// advances again. The receipt alone must refresh B before dispatching.
async fn rejected_successor(conflicts: bool, already_red: bool) {
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), repeated_conflict_node, None);
    app.scope(async || {
        let s = state(&app).await;
        let (task, instance) = conflict_task(&s, &github, Some(webhook::SECRET)).await;
        assert_eq!(patch_project(&s, json!({"auto_merge":"off"})).await.0, StatusCode::OK);
        github.lock().unwrap().pulls.get_mut(&61).unwrap()["mergeable"] = json!(false);
        assert_eq!(signed_sync(&s, &github).await["data"]["handled"], "scheduled");
        let first = operations(KIND).await[0].id;
        assert_eq!(settled(&app, first, task).await.status, db::Status::Succeeded);
        webhook::checked_publication(&app, &s, task, instance, MOVED).await;
        {
            let mut gh = github.lock().unwrap();
            let pull = gh.pulls.get_mut(&61).unwrap();
            pull["head"]["sha"] = json!(MOVED);
            pull["draft"] = json!(true);
            pull["mergeable"] = Value::Null;
            if already_red {
                gh.moved_green = true;
                gh.actions = vec![("lint", "completed", Some("failure"))];
            } else {
                gh.check_page = Some(json!({"total_count":0,"check_runs":[]}));
                gh.status_page = Some(json!({"sha":MOVED,"total_count":0,"statuses":[]}));
            }
        }
        let (status, body) = call(&s, Method::POST, &path(task), None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let retry = body["data"]["id"].as_str().unwrap().parse().unwrap();
        assert_eq!(settled(&app, retry, task).await.result.unwrap()["outcome"], "already_published");
        crate::extensions::settle_background().await;
        let ci = db::sql("SELECT json_extract(state,'$.review.draft.ci') FROM task_workflows WHERE task_id=?1")
            .unwrap().bind(task).scalar::<Option<String>>().await.unwrap().flatten();
        assert_eq!(ci.as_deref(), already_red.then_some("Red"));
        if conflicts {
            {
                let mut gh = github.lock().unwrap();
                gh.tip = Some(TIP);
                gh.pulls.get_mut(&61).unwrap()["mergeable"] = json!(false);
                gh.ci_reads = 0;
            }
            for _ in 0..2 {
                assert_eq!(signed_sync(&s, &github).await["data"]["handled"], "ignored");
            }
        }
        assert_eq!(webhook::runs(&s, rpc::kind::TASK_TURN).len(), 2);
        assert_eq!(round_bases(task).await, [BASE]);
        observe(&s, instance, "mcp:review:reviewer", json!({
            "commit":MOVED, "verdict":"changes_requested",
            "blocking_findings":[{"category":"regression","description":"Handle empty checkout paths."}]
        })).await;
        crate::extensions::settle_background().await;
        crate::api::tests::task_settled(&app, task).await;
        let turns = webhook::runs(&s, rpc::kind::TASK_TURN);
        assert_eq!(turns.len(), 3);
        let prompt = turns[2]["prompt"].as_str().unwrap();
        assert!(prompt.contains("Handle empty checkout paths.") && prompt.contains(MOVED));
        if conflicts {
            assert_eq!(round_bases(task).await, [BASE, TIP]);
            assert!(prompt.contains(&format!("fetched main at {TIP}")));
            assert_eq!(github.lock().unwrap().ci_reads, 0);
            assert_eq!(webhook::runs(&s, action::INSTANCE_TASK_MERGE_BASE).len(), 2);
        } else {
            assert_eq!(round_bases(task).await, [BASE]);
            assert!(
                !prompt.contains(&format!("fetched main at {BASE}")),
                "{prompt}"
            );
            assert!(
                !prompt.contains("GitHub confirmed a merge conflict"),
                "{prompt}"
            );
            assert_eq!(webhook::runs(&s, action::INSTANCE_TASK_MERGE_BASE).len(), 1);
        }
        assert_eq!(signed_sync(&s, &github).await["data"]["handled"], "ignored");
        reconcile::tick().await;
        assert_eq!(webhook::runs(&s, rpc::kind::TASK_TURN).len(), 3);
        assert_eq!(github.lock().unwrap().ready_calls, 0);
    }).await;
}

#[tokio::test]
async fn conflicted_draft_rejection_repins_the_successor_and_keeps_findings_without_ci() {
    rejected_successor(true, false).await;
}

#[tokio::test]
async fn conflicted_draft_rejection_keeps_findings_after_red_ci() {
    rejected_successor(true, true).await;
}

#[tokio::test]
async fn draft_rejection_without_a_confirmed_conflict_returns_findings_before_ci() {
    rejected_successor(false, false).await;
}

/// The task's `problem`, the same on show and both lists.
pub(super) async fn problem(s: &TestState, task: i64) -> Value {
    let (_, shown) = call(s, Method::GET, &format!("/api/v1/tasks/{task}"), None).await;
    let shown = shown["data"]["problem"].clone();
    for list in ["/api/v1/tasks", "/api/v1/tasks?view=summary"] {
        let (_, page) = call(s, Method::GET, list, None).await;
        let rows = page["data"].as_array().unwrap();
        let row = rows.iter().find(|row| row["id"] == task).unwrap();
        assert_eq!(row.get("problem"), Some(&shown), "{list}");
    }
    shown
}

/// The regular tick finds a managed draft that is no longer the task's own: its Instance failed, with a conflict or
/// without, someone else opened it, or it was retargeted. Each is a problem, records no merge refusal, and goes once the
/// draft is the task's again.
#[tokio::test]
async fn a_tick_says_why_a_managed_draft_is_left_alone() {
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), conflict_node_order, None);
    app.scope(async || {
        let s = state(&app).await;
        let (task, instance) = conflict_task(&s, &github, Some(webhook::SECRET)).await;
        db::sql("UPDATE tasks SET status = 'reviewing' WHERE id = ?1")
            .unwrap().bind(task).statement().await.unwrap();
        // Its review ended, and it waits for checks.
        db::sql("UPDATE task_workflows SET state = ?2 WHERE task_id = ?1")
            .unwrap()
            .bind(task)
            .bind(json!({
                "step": {"Agent": {"id": task, "candidate": HEAD, "nudged": false, "turn": {"Accepted":
                    {"run_id": "run-1", "requests": [], "terminal": true}}}},
                "review": {"draft": {"head": HEAD, "needs_evidence": false, "reviewed": true, "ci": null}}
            }).to_string())
            .statement()
            .await
            .unwrap();
        let pull = |edit: &dyn Fn(&mut Value)| edit(github.lock().unwrap().pulls.get_mut(&61).unwrap());
        let instance_status = async |status: &'static str| {
            db::sql("UPDATE instances SET status = ?2 WHERE id = ?1")
                .unwrap().bind(instance).bind(status).statement().await.unwrap();
        };
        github.lock().unwrap().actions = vec![("lint", "in_progress", None)];
        pull(&|pull| {
            pull["draft"] = json!(true);
            pull["mergeable"] = json!(true);
        });
        reconcile::tick().await;
        assert_eq!(problem(&s, task).await, Value::Null);

        instance_status("failed").await;
        reconcile::tick().await;
        assert_eq!(problem(&s, task).await["cause"], "Task machine is gone");
        pull(&|pull| pull["mergeable"] = json!(false));
        reconcile::tick().await;
        let conflict = problem(&s, task).await;
        assert_eq!(conflict["cause"], "Merge conflict");
        assert!(conflict["explanation"].as_str().unwrap().contains("no longer exists"), "{conflict}");
        reconcile::tick().await;
        assert_eq!(problem(&s, task).await, conflict);
        instance_status("active").await;
        pull(&|pull| pull["mergeable"] = json!(true));
        reconcile::tick().await;
        assert_eq!(problem(&s, task).await, Value::Null);

        pull(&|pull| pull["base"]["ref"] = json!("release"));
        reconcile::tick().await;
        assert_eq!(problem(&s, task).await["cause"], "Wrong repository or branch");
        pull(&|pull| {
            pull["base"]["ref"] = json!("main");
            pull["user"] = json!({"id": 99, "login": "someone", "type": "User"});
        });
        reconcile::tick().await;
        assert_eq!(problem(&s, task).await["cause"], "Pull request from someone else");
        pull(&|pull| pull["user"] = app_bot());
        reconcile::tick().await;
        assert_eq!(problem(&s, task).await, Value::Null);
        assert_eq!(webhook::admission_refusal(&s, task).await, Value::Null);
        assert!(operations(KIND).await.is_empty());
    })
    .await;
}

/// A person who turns a blocked, conflicted pull request back into a draft has decided: no tick shows a problem, also
/// while what blocked the repair is still missing. Ready again, it is a problem again.
#[tokio::test]
async fn a_human_redraft_of_a_blocked_pull_request_is_no_problem() {
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), conflict_node_order, None);
    app.scope(async || {
        let s = state(&app).await;
        let (task, instance) = conflict_task(&s, &github, Some(webhook::SECRET)).await;
        let pull = |key: &str, value: Value| {
            github.lock().unwrap().pulls.get_mut(&61).unwrap()[key] = value;
        };
        db::sql("UPDATE task_agents SET conversation_id = NULL WHERE task_id = ?1 AND role = 'implementer'")
            .unwrap().bind(task).statement().await.unwrap();
        pull("mergeable", json!(false));
        reconcile::tick().await;
        let blocked = problem(&s, task).await;
        assert_eq!(blocked["cause"], "Merge conflict", "{blocked}");

        pull("draft", json!(true));
        for mergeable in [json!(false), Value::Null, json!(true)] {
            pull("mergeable", mergeable);
            reconcile::tick().await;
            assert_eq!(problem(&s, task).await, Value::Null);
        }
        db::sql("UPDATE instances SET status = 'failed' WHERE id = ?1")
            .unwrap().bind(instance).statement().await.unwrap();
        reconcile::tick().await;
        assert_eq!(problem(&s, task).await, Value::Null);

        db::sql("UPDATE instances SET status = 'active' WHERE id = ?1")
            .unwrap().bind(instance).statement().await.unwrap();
        pull("mergeable", json!(false));
        pull("draft", json!(false));
        reconcile::tick().await;
        assert_eq!(problem(&s, task).await["explanation"], blocked["explanation"]);
        assert!(operations(KIND).await.is_empty());
    })
    .await;
}

/// Someone updates the approved pull request's own branch from `main` on GitHub: "Update branch" merges it, and a rebase
/// rewrites it. The next read proves the update from the remote's Git objects and moves the approval and the publication
/// to that exact head, once, without a reviewer turn or a push of its own.
#[tokio::test]
async fn clean_update_carries_once() {
    for rebase in [false, true] {
        let remote = Remote::new();
        let github = MockGitHub::default();
        let app = merge_app_on(
            Arc::clone(&github),
            node_order,
            None,
            Some(remote.path().to_owned()),
        );
        app.scope(async || {
            let s = state(&app).await;
            let task = base_updates::approved(&s, &github, &remote).await;
            assert_eq!(
                patch_project(&s, json!({"auto_merge": "off"})).await.0,
                StatusCode::OK
            );
            let receipts = base_updates::reviews(task).await;
            let update = || {
                if rebase {
                    remote.rebase()
                } else {
                    remote.merge()
                }
            };
            let kind = if rebase { "rebase" } else { "merge" };
            let before = (remote.approved.to_owned(), remote.approved.to_owned());

            // Only the task's own pull request, opened by the App from its branch to the default branch, may move.
            let head = update();
            base_updates::show(&github, head, "pending");
            let pull = github.lock().unwrap().pulls[&61].clone();
            let foreign: [fn(&mut Value); 3] = [
                |pull| pull["user"] = json!({"id": 19, "login": "alice", "type": "User"}),
                |pull| pull["base"]["ref"] = json!("release"),
                |pull| pull["head"]["ref"] = json!("other-branch"),
            ];
            for change in foreign {
                change(github.lock().unwrap().pulls.get_mut(&61).unwrap());
                reconcile::tick().await;
                assert_eq!(base_updates::standing(task).await, before);
                github.lock().unwrap().pulls.insert(61, pull.clone());
            }
            // An operator's hold and a pending request of a person keep the task as it is.
            attention(task, Some("agent_question")).await;
            reconcile::tick().await;
            attention(task, None).await;
            db::sql("INSERT INTO task_feedback_fixups (task_id, source) VALUES (?1, 'review:17')")
                .unwrap()
                .bind(task)
                .statement()
                .await
                .unwrap();
            reconcile::tick().await;
            assert_eq!(base_updates::standing(task).await, before);
            assert!(base_updates::carries(task).await.is_empty());
            db::sql("DELETE FROM task_feedback_fixups WHERE task_id = ?1")
                .unwrap()
                .bind(task)
                .statement()
                .await
                .unwrap();

            // A signed event carries it; the event again, a tick and a publication callback find nothing to do.
            signed_sync(&s, &github).await;
            let mut expected = vec![(head.to_owned(), kind.to_owned())];
            for _ in 0..2 {
                assert_eq!(
                    base_updates::standing(task).await,
                    (head.to_owned(), head.to_owned())
                );
                assert_eq!(base_updates::carries(task).await, expected);
                signed_sync(&s, &github).await;
                reconcile::tick().await;
                let queue = app.resolve::<dyn TaskMergeQueue>().await;
                queue.task_published(task).await.unwrap();
            }

            // The original receipt is the only review, and the revision says where its approval comes from.
            assert_eq!(base_updates::reviews(task).await, receipts);
            let (_, shown) = call(&s, Method::GET, &format!("/api/v1/tasks/{task}"), None).await;
            let shown = &shown["data"];
            let revision = shown["delivery_revisions"]
                .as_array()
                .unwrap()
                .last()
                .unwrap();
            assert_eq!(
                (&revision["commit"], &revision["current"]),
                (&json!(head), &json!(true))
            );
            assert_eq!(revision["stages"]["review"]["state"], "passed");
            let detail = revision["stages"]["review"]["detail"].as_str().unwrap();
            assert!(
                detail.contains(remote.approved)
                    && detail.contains(&format!("clean {kind} of main")),
                "{detail}"
            );
            assert_eq!(shown["pull_request"]["commit"], head);
            assert_eq!(shown["status"], "waiting_for_review");
            assert_eq!(shown["hub"]["head_sha"], head, "{}", shown["hub"]);
            // The board reads the same approval for its whole page at once.
            let (_, page) = call(&s, Method::GET, "/api/v1/tasks?view=summary", None).await;
            let row = page["data"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["id"] == task)
                .unwrap();
            assert_eq!(row["hub"]["head_sha"], head, "{}", row["hub"]);

            // The next clean update is proven from the same receipt.
            remote.advance("second\nfirst\n");
            let next = update();
            base_updates::show(&github, next, "pending");
            reconcile::tick().await;
            expected.push((next.to_owned(), kind.to_owned()));
            assert_eq!(base_updates::carries(task).await, expected);
            assert_eq!(base_updates::standing(task).await.0, next);

            // The branch goes back to the update before, whose own CI is green, and then to a new update from the older
            // main. Neither moves past what is published, so the approval and the publication stay.
            base_updates::show(&github, head, "success");
            reconcile::tick().await;
            assert_eq!(base_updates::carries(task).await, expected);
            assert_eq!(
                base_updates::standing(task).await,
                (next.to_owned(), next.to_owned())
            );
            remote.git(&["checkout", "-qB", BRANCH, remote.approved]);
            if rebase {
                remote.git(&["rebase", "-q", "main~1"]);
                remote.git(&[
                    "commit",
                    "-q",
                    "--amend",
                    "--no-edit",
                    "--date=2026-01-01T00:00:00Z",
                ]);
            } else {
                remote.git(&["merge", "-q", "-m", "Update again", "main~1"]);
            }
            let stale = remote.head();
            base_updates::show(&github, stale, "success");
            reconcile::tick().await;
            expected.push((stale.to_owned(), "the base did not advance".to_owned()));
            assert_eq!(base_updates::carries(task).await, expected);
            assert_eq!(base_updates::standing(task).await.0, next);
            remote.git(&["checkout", "-qB", BRANCH, next]);

            // An edit hidden in an update is compared once and stays unapproved.
            remote.advance("third\nsecond\nfirst\n");
            update();
            std::fs::write(remote.path().join("added"), "added \n").unwrap();
            remote.git(&["commit", "-qa", "--amend", "--no-edit"]);
            let edited = remote.head();
            base_updates::show(&github, edited, "success");
            for _ in 0..2 {
                reconcile::tick().await;
                let compared = base_updates::carries(task).await;
                assert_eq!(compared.len(), 4);
                assert_eq!(
                    compared[3],
                    (
                        edited.to_owned(),
                        "the pull request's patch changed".to_owned()
                    )
                );
                assert_eq!(base_updates::standing(task).await.0, next);
            }

            // Hub only read: no push, no order to the task Instance and no draft change.
            assert_eq!(remote.git(&["rev-parse", BRANCH]), edited);
            assert!(s.bus.agent().unwrap().runs().is_empty());
            let gh = github.lock().unwrap();
            assert_eq!(gh.ready_calls, 0);
            assert!(gh.queued.is_empty() && gh.merges.is_empty());
        })
        .await;
    }
}

/// A checked delivery that repairs red CI by merging `main` into the approved head: once published, the approval carries
/// before any reviewer turn, and green CI on that head makes the draft Ready. A delivery that rewrote the published head
/// never carries, whatever its patch.
#[tokio::test]
async fn clean_update_of_a_delivery_carries_only_onto_the_published_head() {
    for rebase in [false, true] {
        let remote = Remote::new();
        let github = MockGitHub::default();
        let app = merge_app_on(
            Arc::clone(&github),
            node_order,
            None,
            Some(remote.path().to_owned()),
        );
        app.scope(async || {
            let s = state(&app).await;
            let task = base_updates::approved(&s, &github, &remote).await;
            assert_eq!(
                patch_project(&s, json!({"auto_merge": "off"})).await.0,
                StatusCode::OK
            );
            let head = if rebase { remote.rebase() } else { remote.merge() };
            base_updates::show(&github, head, "pending");
            base_updates::delivered(&github, &remote, task, head).await;
            let reviewed = async || {
                db::sql("SELECT json_extract(state, '$.review.draft.reviewed') FROM task_workflows WHERE task_id = ?1")
                    .unwrap().bind(task).scalar::<bool>().await.unwrap().unwrap()
            };
            reconcile::tick().await;
            crate::extensions::settle_background().await;
            if rebase {
                assert_eq!(
                    base_updates::carries(task).await,
                    [(
                        head.to_owned(),
                        "the update does not build on the published head".to_owned()
                    )]
                );
                assert!(!reviewed().await);
                return;
            }
            assert_eq!(base_updates::carries(task).await, [(head.to_owned(), "merge".to_owned())]);
            assert!(reviewed().await);
            // Pending CI on the new head keeps the draft; green CI joins the carried review.
            assert_eq!(github.lock().unwrap().ready_calls, 0);
            base_updates::show(&github, head, "success");
            reconcile::tick().await;
            crate::extensions::settle_background().await;
            assert_eq!(
                base_updates::standing(task).await,
                (head.to_owned(), head.to_owned())
            );
            assert_eq!(github.lock().unwrap().ready_calls, 1);
            assert!(webhook::runs(&s, rpc::kind::TASK_TURN).is_empty());
            assert_eq!(base_updates::carries(task).await.len(), 1);
        })
        .await;
    }
}

/// An objective that needs hosted CI keeps needing it after a carry: no reviewer reads the results, so the Hub verifies
/// the Actions jobs of the new head itself. No check at all, or a green commit status alone, makes nothing Ready.
#[tokio::test]
async fn carried_draft_waits_for_verified_hosted_ci_on_its_own_head() {
    let remote = Remote::new();
    let github = MockGitHub::default();
    let app = merge_app_on(
        Arc::clone(&github),
        node_order,
        None,
        Some(remote.path().to_owned()),
    );
    app.scope(async || {
        let s = state(&app).await;
        let task = base_updates::approved(&s, &github, &remote).await;
        assert_eq!(
            patch_project(&s, json!({"auto_merge": "off"})).await.0,
            StatusCode::OK
        );
        base_updates::needs_hosted_ci(task, &remote).await;
        let head = remote.merge();
        base_updates::show(&github, head, "success");
        base_updates::delivered(&github, &remote, task, head).await;
        let answer = |statuses: Value| {
            let mut gh = github.lock().unwrap();
            gh.check_page = Some(json!({"total_count": 0, "check_runs": []}));
            gh.status_page = Some(json!({
                "sha": head, "total_count": statuses.as_array().unwrap().len(), "statuses": statuses
            }));
        };
        let refresh = async || {
            reconcile::tick().await;
            crate::extensions::settle_background().await;
        };
        // Actions has not posted its first job yet.
        answer(json!([]));
        for _ in 0..2 {
            refresh().await;
            assert_eq!(
                base_updates::carries(task).await,
                [(head.to_owned(), "merge".to_owned())]
            );
            assert_eq!(base_updates::hosted(task).await.as_deref(), Some("pending"));
            assert_eq!(github.lock().unwrap().ready_calls, 0);
        }
        // A status anyone can set.
        answer(json!([{"context": "test", "state": "success"}]));
        refresh().await;
        assert_eq!(github.lock().unwrap().ready_calls, 0);
        assert_eq!(
            webhook::admission_refusal(&s, task).await,
            "tasks.pr_merge.ci_not_green"
        );
        // A green Actions check whose run belongs to another head.
        {
            let mut gh = github.lock().unwrap();
            gh.check_page = None;
            gh.status_page = None;
            gh.actions = vec![("verify", "completed", Some("success"))];
            gh.logs.insert("verify", Ok("verified".into()));
        }
        refresh().await;
        assert_eq!(github.lock().unwrap().ready_calls, 0);
        assert_eq!(base_updates::hosted(task).await.as_deref(), Some("pending"));
        // The job of this head.
        github.lock().unwrap().run_head = Some(head);
        refresh().await;
        assert_eq!(
            base_updates::hosted(task).await.as_deref(),
            Some("verified")
        );
        assert_eq!(github.lock().unwrap().ready_calls, 1);
        assert_eq!(
            base_updates::standing(task).await,
            (head.to_owned(), head.to_owned())
        );
        assert!(webhook::runs(&s, rpc::kind::TASK_TURN).is_empty());
    })
    .await;
}

/// Another provider reports a failure before Actions posts its first job, on a project without required contexts and with
/// a green base. That starts no repair, spends or exhausts no round and asks nobody. Once Actions jobs of this head are
/// verified, a person is asked about it, since no job says what failed. A failed job that the change can have caused joins
/// the carried review once.
#[tokio::test]
async fn carried_draft_joins_red_ci_only_beside_verified_hosted_jobs() {
    for exhausted in [false, true] {
        let remote = Remote::new();
        let github = MockGitHub::default();
        let app = merge_app_on(
            Arc::clone(&github),
            node_order,
            None,
            Some(remote.path().to_owned()),
        );
        app.scope(async || {
            let s = state(&app).await;
            let task = base_updates::approved(&s, &github, &remote).await;
            assert_eq!(
                patch_project(&s, json!({"auto_merge": "off"})).await.0,
                StatusCode::OK
            );
            base_updates::needs_hosted_ci(task, &remote).await;
            let head = remote.merge();
            base_updates::show(&github, head, "failure");
            base_updates::delivered(&github, &remote, task, head).await;
            if exhausted {
                // With the round that delivered this head, both repairs ran: the next red join holds the task.
                db::sql("INSERT INTO task_feedback_fixups (task_id, source, completed_at) VALUES (?1, 'checks:earlier', ?2)")
                    .unwrap().bind(task).bind(db::ts(Utc::now())).statement().await.unwrap();
            }
            let refresh = async || {
                reconcile::tick().await;
                crate::extensions::settle_background().await;
            };
            let repair = format!("checks:{head}");
            let repaired = async || {
                db::sql("SELECT count(*) FROM task_feedback_fixups WHERE task_id = ?1 AND source = ?2")
                    .unwrap().bind(task).bind(repair.as_str()).scalar::<i64>().await.unwrap().unwrap()
            };
            // The carried review still waits: no join consumed it, nothing holds the task and nobody was asked.
            let waits = async || {
                let row = db::sql(
                    "SELECT json_extract(w.state, '$.step.Agent.candidate'), json_extract(w.state, '$.review.draft.reviewed'),
                            json_extract(w.state, '$.review.draft.ci'), t.attention_reason
                     FROM task_workflows w JOIN tasks t ON t.id = w.task_id WHERE w.task_id = ?1",
                )
                .unwrap().bind(task).select_one().await.unwrap().unwrap();
                assert_eq!(row.try_get::<Option<String>>(0).unwrap().as_deref(), Some(head));
                assert_eq!(row.try_get::<Option<bool>>(1).unwrap(), Some(true));
                assert_eq!(row.try_get::<Option<String>>(2).unwrap(), None);
                assert_eq!(row.try_get::<Option<String>>(3).unwrap(), None);
                assert_eq!(repaired().await, 0);
                assert_eq!(base_updates::hosted(task).await.as_deref(), Some("pending"));
                assert!(webhook::runs(&s, rpc::kind::TASK_TURN).is_empty());
                assert_eq!(github.lock().unwrap().ready_calls, 0);
            };

            github.lock().unwrap().check_page = Some(json!({"total_count": 0, "check_runs": []}));
            for _ in 0..2 {
                refresh().await;
                assert_eq!(base_updates::carries(task).await, [(head.to_owned(), "merge".to_owned())]);
                waits().await;
                assert_eq!(
                    webhook::admission_refusal(&s, task).await,
                    "tasks.pr_merge.ci_not_green"
                );
            }
            // A finished Actions job that ran on another head proves nothing either.
            {
                let mut gh = github.lock().unwrap();
                gh.check_page = None;
                gh.actions = vec![("verify", "completed", Some("success"))];
                gh.logs.insert("verify", Ok("verified".into()));
            }
            refresh().await;
            waits().await;

            github.lock().unwrap().run_head = Some(head);
            let queue = app.resolve::<dyn TaskMergeQueue>().await;
            queue.task_published(task).await.unwrap();
            crate::extensions::settle_background().await;
            assert_eq!(base_updates::hosted(task).await.as_deref(), Some("red"));
            assert_eq!(repaired().await, 0);
            let (_, shown) = call(&s, Method::GET, &format!("/api/v1/tasks/{task}"), None).await;
            assert_eq!(shown["data"]["attention"]["reason"], "check_failed", "{shown}");

            {
                let mut gh = github.lock().unwrap();
                gh.known.insert(head, "success");
                gh.actions = vec![("verify", "completed", Some("failure"))];
            }
            queue.task_published(task).await.unwrap();
            crate::extensions::settle_background().await;
            assert_eq!(base_updates::hosted(task).await.as_deref(), Some("red"));
            assert_eq!(repaired().await, 1);
            let state = db::sql(
                "SELECT json_extract(state, '$.review.rejected'), coalesce(json_extract(state, '$.review.held'), 0)
                 FROM task_workflows WHERE task_id = ?1",
            )
            .unwrap().bind(task).select_one().await.unwrap().unwrap();
            assert_eq!(state.try_get::<Option<String>>(0).unwrap().as_deref(), Some(head));
            assert_eq!(state.try_get::<bool>(1).unwrap(), exhausted);
            if exhausted {
                // Recorded, so this head gets no second repair, but never sent, so it is not counted.
                let charge = db::sql("SELECT ci_charge FROM task_feedback_fixups WHERE task_id = ?1 AND source = ?2")
                    .unwrap().bind(task).bind(repair.as_str()).scalar::<String>().await.unwrap();
                assert_eq!(charge.as_deref(), Some("none"));
            }
            // The join happened once.
            refresh().await;
            assert_eq!(repaired().await, 1);
            assert_eq!(github.lock().unwrap().ready_calls, 0);
        })
        .await;
    }
}
