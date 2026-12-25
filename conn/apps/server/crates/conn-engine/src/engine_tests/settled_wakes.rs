//! A settled thread takes work only from its user: every automatic or agent message is refused
//! or dropped, and its delegated children's results are recorded without a wake.

use super::*;

async fn send(engine: &SqliteEngine, command: Value) -> Result<(), String> {
    engine
        .inner()
        .dispatch_value(command)
        .await
        .map(|_| ())
        .map_err(|e| e.to_string())
}

async fn settle(engine: &SqliteEngine, thread: &str, command: &str) {
    dispatch(
        engine,
        json!({"type": "thread.settle", "commandId": command, "threadId": thread}),
    )
    .await;
}

async fn unsettle(engine: &SqliteEngine, thread: &str, command: &str) {
    dispatch(
        engine,
        json!({"type": "thread.unsettle", "commandId": command, "threadId": thread, "reason": "user"}),
    )
    .await;
}

/// One message per marker and per actor that is not a person. The ones with a marker keep the
/// user's `createdBy` where the server allows it, as a scheduled task's message does.
fn non_human(thread: &str, prefix: &str) -> Vec<(&'static str, Value)> {
    [
        ("scheduled", json!({"scheduledTaskId": "task:1"})),
        (
            "notification",
            json!({"createdBy": "agent", "creationSource": "server", "notification": {
                "source": {"kind": "background_task"}, "outcome": "updated", "summary": "Updated"}}),
        ),
        (
            "delegated",
            json!({"createdBy": "agent", "creationSource": "server", "delegatedCompletion": {
                "parentRunId": "run:none", "generation": 1, "taskIds": ["node:none"]}}),
        ),
        ("limit", json!({"usageLimitContinuationOfRunId": "run:none"})),
        ("restart", json!({"restartContinuationOfRunId": "run:none"})),
        ("agent", json!({"createdBy": "agent", "creationSource": "mcp"})),
        ("system", json!({"createdBy": "system", "creationSource": "server"})),
    ]
    .into_iter()
    .map(|(name, extra)| {
        let mut command = message_with(
            thread,
            &format!("{prefix}-{name}"),
            name,
            json!({"type": "queue_after_active"}),
            None,
        );
        command
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        (name, command)
    })
    .collect()
}

fn count_of(p: &Value, kind: &str) -> usize {
    p[kind].as_array().unwrap().len()
}

/// The stored task row `id` of `t1`.
fn task(p: &Value, id: &str) -> Value {
    p["subagents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == id)
        .unwrap()
        .clone()
}

/// Messages an agent or the server sent into the thread.
fn agent_messages(p: &Value) -> usize {
    p["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "user" && m["createdBy"] != "user")
        .count()
}

async fn answer(engine: &SqliteEngine, command: &str, thread: &str, request: &Value) {
    dispatch(
        engine,
        json!({"type": "runtime-request.respond", "commandId": command, "threadId": thread,
               "requestId": request["id"], "answers": {"q": "yes"}}),
    )
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn a_settled_thread_refuses_every_message_no_person_sent() {
    let db = TempDb::new("settled-refusals");
    let (engine, _) = open(&db);
    dispatch(&engine, create("t1", "c1")).await;
    settle(&engine, "t1", "s1").await;
    for (name, command) in non_human("t1", "settled") {
        assert_eq!(
            send(&engine, command).await,
            Err("Thread t1 is settled and only receives messages from its user.".into()),
            "{name}"
        );
    }
    let p = projection(&engine, "t1").await;
    assert_eq!((count_of(&p, "runs"), count_of(&p, "messages")), (0, 0));

    // A person's message runs, and the thread stays settled.
    dispatch(&engine, message("t1", "c2", "hello")).await;
    let p = run_to_end(&engine, "t1", "run:t1:1").await;
    assert_eq!(p["runs"][0]["status"], "completed");
    assert_eq!(p["thread"]["settledOverride"], "settled");

    // Unsettled, the same messages are accepted. No limit is due, so that one starts no run.
    unsettle(&engine, "t1", "u1").await;
    for (name, command) in non_human("t1", "active") {
        assert_eq!(send(&engine, command).await, Ok(()), "{name}");
    }
    let p = projection(&engine, "t1").await;
    assert_eq!(count_of(&p, "runs"), 1 + 6);
}

#[tokio::test(flavor = "current_thread")]
async fn an_archived_thread_keeps_its_own_refusal_when_it_was_settled() {
    let db = TempDb::new("settled-archived");
    let (engine, _) = open(&db);
    for (thread, settled) in [("t1", false), ("t2", true)] {
        dispatch(&engine, create(thread, &format!("create-{thread}"))).await;
        if settled {
            settle(&engine, thread, "s1").await;
        }
        dispatch(
            &engine,
            json!({"type": "thread.archive", "commandId": format!("archive-{thread}"), "threadId": thread}),
        )
        .await;
        for (name, command) in non_human(thread, thread)
            .into_iter()
            .filter(|(name, _)| matches!(*name, "scheduled" | "agent"))
        {
            assert_eq!(
                send(&engine, command).await,
                Err(format!(
                    "Thread {thread} is archived and cannot receive messages."
                )),
                "{name}"
            );
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn a_settled_thread_drops_a_provider_continuation() {
    let db = TempDb::new("settled-continuation");
    let (engine, _) = open(&db);
    dispatch(&engine, create("t1", "c1")).await;
    settle(&engine, "t1", "s1").await;
    dispatch(&engine, message("t1", "c2", "background")).await;
    let p = run_to_end(&engine, "t1", "run:t1:1").await;
    assert_eq!(p["runs"][0]["status"], "completed");
    // The run's end closes its session, so the next turn runs in a new one, and the request
    // the old session sent behind its turn starts no run between them.
    dispatch(&engine, message("t1", "c3", "hello")).await;
    let p = run_to_end(&engine, "t1", "run:t1:2").await;
    assert_eq!(
        run_statuses(&p),
        [
            ("run:t1:1".into(), "completed".into()),
            ("run:t1:2".into(), "completed".into())
        ]
    );
    assert_eq!(run_for(&p, "c3")["id"], "run:t1:2");
    assert_eq!(agent_messages(&p), 0);
    assert_eq!(p["thread"]["settledOverride"], "settled");

    unsettle(&engine, "t1", "u1").await;
    dispatch(&engine, message("t1", "c4", "background")).await;
    let p = run_to_end(&engine, "t1", "run:t1:4").await;
    assert_eq!(agent_messages(&p), 1, "the next continuation runs");
}

#[tokio::test(flavor = "current_thread")]
async fn a_settled_parent_keeps_its_childs_result_and_is_not_woken() {
    let db = TempDb::new("settled-parent-result");
    let (engine, _) = open(&db);
    hanging_parent(&engine).await;
    // The parent's blocking wait holds the question, so no wake is queued before the settle.
    dispatch(&engine, delegate("d1", "question", Some("settled_only"))).await;
    let (child, id) = ("thread:delegated-task:d1", "node:delegated-task:d1");
    let request = until_question(&engine, child).await;
    dispatch(
        &engine,
        json!({"type": "run.interrupt", "commandId": "stop", "threadId": "t1", "runId": "run:t1:1"}),
    )
    .await;
    run_to_end(&engine, "t1", "run:t1:1").await;
    settle(&engine, "t1", "s1").await;
    let running = projection(&engine, child).await;
    assert!(
        matches!(
            running["runs"][0]["status"].as_str(),
            Some("running" | "waiting")
        ),
        "settling the parent leaves the child running: {}",
        running["runs"][0]
    );
    assert!(task(&projection(&engine, "t1").await, id)["completedAt"].is_null());

    answer(&engine, "a1", child, &request).await;
    let done = run_to_end(&engine, child, &format!("run:{child}:1")).await;
    assert_eq!(done["runs"][0]["status"], "completed");
    let p = until_projected(&engine, "t1", |p| !task(p, id)["completedAt"].is_null()).await;
    let row = task(&p, id);
    assert_eq!(row["status"], "completed");
    assert!(row["result"].is_string(), "{row}");
    assert_eq!(row["completionDelivery"]["state"], "disposed");
    assert_eq!((count_of(&p, "runs"), agent_messages(&p)), (1, 0));

    // The dropped wake is not replayed after an unsettle; the next child wakes the parent.
    unsettle(&engine, "t1", "u1").await;
    dispatch(&engine, message("t1", "c3", "hello")).await;
    let p = run_to_end(&engine, "t1", "run:t1:2").await;
    assert_eq!((count_of(&p, "runs"), agent_messages(&p)), (2, 0));
    dispatch(&engine, message("t1", "c4", "hang")).await;
    until_projected(&engine, "t1", |p| p["runs"][2]["status"] == "running").await;
    let mut next = delegate("d2", "look around", Some("always"));
    next["parentRunId"] = json!("run:t1:3");
    next["parentNodeId"] = json!("node:run:t1:3:root");
    dispatch(&engine, next).await;
    let second = "thread:delegated-task:d2";
    run_to_end(&engine, second, &format!("run:{second}:1")).await;
    let p = until_projected(&engine, "t1", |p| agent_messages(p) == 1).await;
    assert_eq!(count_of(&p, "runs"), 4);
    assert_eq!(
        task(&p, "node:delegated-task:d2")["completionDelivery"]["state"],
        "delivered"
    );
}

/// A settled thread that is itself a delegated child owes its own parent a result: the wake it
/// does not get must not hold that task open.
#[tokio::test(flavor = "current_thread")]
async fn a_settled_child_still_reports_to_its_parent() {
    let db = TempDb::new("settled-middle");
    let (engine, _) = open(&db);
    hanging_parent(&engine).await;
    dispatch(&engine, delegate("d1", "look around", Some("always"))).await;
    let middle = "thread:delegated-task:d1";
    run_to_end(&engine, middle, &format!("run:{middle}:1")).await;
    // A follow-up task of the settled child, whose run leaves a child of its own at work.
    let mut follow_up = message(middle, "f1", "hang");
    follow_up["createdBy"] = json!("agent");
    follow_up["creationSource"] = json!("mcp");
    follow_up["senderThreadId"] = json!("t1");
    dispatch(&engine, follow_up).await;
    let run = format!("run:{middle}:2");
    let mut nested = delegate("d2", "hang", Some("always"));
    nested["parentThreadId"] = json!(middle);
    nested["parentRunId"] = json!(run);
    nested["parentNodeId"] = json!(format!("node:{run}:root"));
    until_projected(&engine, middle, |p| p["runs"][1]["status"] == "running").await;
    dispatch(&engine, nested).await;
    let stop = |command: &str, thread: &str, run: &str| json!({"type": "run.interrupt", "commandId": command, "threadId": thread, "runId": run});
    dispatch(&engine, stop("s1", middle, &run)).await;
    let p = run_to_end(&engine, middle, &run).await;
    let owner = p["runs"][1]["delegatedTaskId"].as_str().unwrap().to_owned();
    settle(&engine, middle, "settle-middle").await;
    assert!(task(&projection(&engine, "t1").await, &owner)["completedAt"].is_null());

    let leaf = "thread:delegated-task:d2";
    let leaf_run = format!("run:{leaf}:1");
    until_projected(&engine, leaf, |p| p["runs"][0]["status"] == "running").await;
    dispatch(&engine, stop("s2", leaf, &leaf_run)).await;
    run_to_end(&engine, leaf, &leaf_run).await;
    until_projected(&engine, "t1", |p| !task(p, &owner)["completedAt"].is_null()).await;
    assert_eq!(count_of(&projection(&engine, middle).await, "runs"), 2);
}

#[tokio::test(flavor = "current_thread")]
async fn a_settled_parent_is_not_woken_for_a_question_or_a_remote_request() {
    let db = TempDb::new("settled-parent-question");
    let (engine, _) = open(&db);
    hanging_parent(&engine).await;
    let remote_task = |command: &str| {
        remote(
            command,
            "delegated_task.remote.request",
            json!({
                "parentRunId": "run:t1:1", "parentNodeId": "node:run:t1:1:root",
                "task": "look there", "title": "There", "driver": "remote",
                "modelSelection": {"instanceId": "claudeAgent", "model": "claude-haiku-4-5"},
                "remoteChild": {"environmentId": "env:b", "threadId": "thread:b", "label": "B", "runId": "run:b"},
                "completionWake": "always",
            }),
        )
    };
    let pending = |command: &str, request: &str| {
        remote(
            command,
            "delegated_task.remote.pending",
            json!({"taskId": "node:delegated-task:r1",
                   "request": {"requestId": request, "kind": "user_input"}}),
        )
    };
    engine.remote_task(remote_task("r1")).await.unwrap();
    dispatch(
        &engine,
        json!({"type": "run.interrupt", "commandId": "stop", "threadId": "t1", "runId": "run:t1:1"}),
    )
    .await;
    run_to_end(&engine, "t1", "run:t1:1").await;
    settle(&engine, "t1", "s1").await;

    // The user's own turn runs in the settled thread and delegates.
    dispatch(&engine, message("t1", "c3", "hang")).await;
    until_projected(&engine, "t1", |p| p["runs"][1]["status"] == "running").await;
    let from_run_2 = |command: &str| {
        let mut request = delegate(command, "question", Some("always"));
        request["parentRunId"] = json!("run:t1:2");
        request["parentNodeId"] = json!("node:run:t1:2:root");
        request
    };
    dispatch(&engine, from_run_2("d1")).await;
    until_question(&engine, "thread:delegated-task:d1").await;
    engine
        .remote_task(pending("p1", "request-1"))
        .await
        .unwrap();
    let p = projection(&engine, "t1").await;
    assert!(question_wakes(&p).is_empty());
    assert_eq!(count_of(&p, "runs"), 2);
    assert_eq!(
        task(&p, "node:delegated-task:r1")["remoteChild"]["pendingRequest"]["requestId"],
        "request-1",
        "the request is still recorded"
    );

    unsettle(&engine, "t1", "u1").await;
    dispatch(&engine, from_run_2("d2")).await;
    until_question(&engine, "thread:delegated-task:d2").await;
    assert_eq!(question_wakes(&projection(&engine, "t1").await).len(), 1);
    engine
        .remote_task(pending("p2", "request-2"))
        .await
        .unwrap();
    assert_eq!(question_wakes(&projection(&engine, "t1").await).len(), 2);

    // A remote result under a settled parent is recorded the same way.
    dispatch(
        &engine,
        json!({"type": "thread.stop", "commandId": "stop-all", "threadId": "t1"}),
    )
    .await;
    let before = until_projected(&engine, "t1", |p| {
        p["runs"].as_array().unwrap().iter().all(|r| {
            !matches!(
                r["status"].as_str(),
                Some("preparing" | "starting" | "running" | "waiting")
            )
        })
    })
    .await;
    settle(&engine, "t1", "s2").await;
    engine
        .remote_task(remote(
            "rc1",
            "delegated_task.remote.complete",
            json!({"taskId": "node:delegated-task:r1", "status": "completed",
                   "result": "done there", "stoppedThere": "ran-out"}),
        ))
        .await
        .unwrap();
    let p = projection(&engine, "t1").await;
    let row = task(&p, "node:delegated-task:r1");
    assert_eq!(row["result"], "done there");
    assert_eq!(row["completionDelivery"]["state"], "disposed");
    assert_eq!(count_of(&p, "runs"), count_of(&before, "runs"));
}
