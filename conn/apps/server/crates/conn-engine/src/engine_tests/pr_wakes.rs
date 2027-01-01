use super::*;

async fn sync(engine: &SqliteEngine, id: &str, number: u64, state: Value, kinds: &[&str]) -> Value {
    let mut watch = current_watch(engine, number).await;
    watch["headSha"] = json!("be0ded50f");
    watch
        .as_object_mut()
        .unwrap()
        .extend(state.as_object().unwrap().clone());
    let mut command = json!({"commandId": format!("sync-{id}"), "threadId": "t1",
        "host": "github.com", "repository": "o/r", "number": number,
        "startedAt": watch["startedAt"], "watch": watch});
    if !kinds.is_empty() {
        command["changeKinds"] = json!(kinds);
        command["wake"] = json!({"messageId": id, "text": id,
            "notification": {"source": {"kind": "monitor"}, "outcome": "updated", "summary": id}});
    }
    command
}

async fn send(engine: &SqliteEngine, id: &str, state: Value, kinds: &[&str]) {
    let command = sync(engine, id, 7, state, kinds).await;
    engine.sync_pull_request_watch(command).await.unwrap();
}

#[tokio::test]
async fn rejoining_the_merge_queue_retires_both_removals_before_replay() {
    let db = TempDb::new("pr-rejoin");
    {
        let (engine, _) = open(&db);
        hanging_parent(&engine).await;
        dispatch(&engine, watch_command("watch", 1534, true)).await;
        for id in ["R1", "R2"] {
            let command = sync(
                &engine,
                id,
                1534,
                json!({"inMergeQueue":false,"mergeQueueRemovalId":id}),
                &["merge-queue-removed"],
            )
            .await;
            engine.sync_pull_request_watch(command).await.unwrap();
            let p = projection(&engine, "t1").await;
            assert_eq!(run_for(&p, id)["status"], "queued");
            if id == "R2" {
                assert_eq!(run_for(&p, "R1")["status"], "cancelled");
            }
        }
        let rejoined = sync(&engine, "rejoin", 1534, json!({"inMergeQueue":true}), &[]).await;
        engine.sync_pull_request_watch(rejoined).await.unwrap();
        assert_eq!(
            run_for(&projection(&engine, "t1").await, "R2")["status"],
            "cancelled"
        );
        engine
            .inner()
            .end_run_for_test("t1", "run:t1:1", "completed")
            .await;
    }
    let engine = open_held(&db);
    let p = projection(&engine, "t1").await;
    assert_eq!(run_statuses(&p).len(), 3);
    for id in ["R1", "R2"] {
        assert_eq!(run_for(&p, id)["status"], "cancelled");
        assert!(run_for(&p, id)["startedAt"].is_null());
    }
}

fn notice<'a>(p: &'a Value, id: &str) -> &'a Value {
    p["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == id)
        .unwrap()
}

async fn busy(engine: &SqliteEngine) {
    hanging_parent(engine).await;
    dispatch(engine, watch_command("watch", 7, true)).await;
}

#[tokio::test]
async fn only_the_status_that_cleared_or_was_replaced_is_cancelled() {
    let db = TempDb::new("pr-status");
    let (engine, _) = open(&db);
    busy(&engine).await;
    send(
        &engine,
        "conflict",
        json!({"conflicting":true}),
        &["conflicting"],
    )
    .await;
    send(
        &engine,
        "rebase",
        json!({"rebaseRequired":true}),
        &["needs-rebase"],
    )
    .await;
    let mut failed = sync(
        &engine,
        "failed",
        7,
        json!({"failedChecks":["ci","lint"]}),
        &["checks-failed"],
    )
    .await;
    failed["failedChecks"] = json!(["lint"]);
    engine.sync_pull_request_watch(failed).await.unwrap();
    let p = projection(&engine, "t1").await;
    for id in ["conflict", "rebase", "failed"] {
        assert_eq!(run_for(&p, id)["status"], "queued");
    }
    assert_eq!(
        notice(&p, "failed")["notification"]["source"]["pullRequest"]["failedChecks"],
        json!(["lint"])
    );
    send(
        &engine,
        "only-ci",
        json!({"failedChecks":["ci"],"rebaseRequired":false}),
        &[],
    )
    .await;
    let p = projection(&engine, "t1").await;
    assert_eq!(run_for(&p, "failed")["status"], "cancelled");
    assert_eq!(run_for(&p, "rebase")["status"], "cancelled");
    assert_eq!(run_for(&p, "conflict")["status"], "queued");
    send(
        &engine,
        "failed-again",
        json!({"failedChecks":["test"]}),
        &["checks-failed"],
    )
    .await;
    send(
        &engine,
        "retry",
        json!({"checksPending":true,"failedChecks":[],"conflicting":false}),
        &[],
    )
    .await;
    let p = projection(&engine, "t1").await;
    assert_eq!(run_for(&p, "failed-again")["status"], "cancelled");
    assert_eq!(run_for(&p, "conflict")["status"], "cancelled");
    send(
        &engine,
        "failed-retry",
        json!({"failedChecks":["test"]}),
        &["checks-failed"],
    )
    .await;
    send(
        &engine,
        "required",
        json!({"passed":true,"failedChecks":[],"passedChecks":["ci"]}),
        &["checks-passed"],
    )
    .await;
    let p = projection(&engine, "t1").await;
    assert_eq!(run_for(&p, "failed-retry")["status"], "cancelled");
    assert_eq!(run_for(&p, "required")["status"], "queued");
    send(
        &engine,
        "optional",
        json!({"checksPending":false,"passedChecks":["ci","test"]}),
        &["checks-passed"],
    )
    .await;
    let p = projection(&engine, "t1").await;
    assert_eq!(run_for(&p, "required")["status"], "cancelled");
    assert_eq!(run_for(&p, "optional")["status"], "queued");
}

#[tokio::test]
async fn remarks_survive_reentry_and_a_new_head_but_only_terminal_endings_retire_them() {
    for (outcome, exhausted, terminal) in [
        ("updated", false, true),
        ("completed", false, true),
        ("updated", true, false),
        ("failed", false, false),
    ] {
        let db = TempDb::new("pr-end");
        let (engine, _) = open(&db);
        busy(&engine).await;
        send(
            &engine,
            "comment",
            json!({"mergeQueueRemovalId":"R1","inMergeQueue":false}),
            &["merge-queue-removed", "remarks"],
        )
        .await;
        send(&engine, "rejoin", json!({"inMergeQueue":true}), &[]).await;
        assert_eq!(
            run_for(&projection(&engine, "t1").await, "comment")["status"],
            "queued"
        );
        send(&engine, "push", json!({"headSha":"another-head"}), &[]).await;
        assert_eq!(
            run_for(&projection(&engine, "t1").await, "comment")["status"],
            "queued"
        );
        let mut end = sync(&engine, "end", 7, json!({}), &[]).await;
        end["wake"] = json!({"messageId":"end","text":"end",
            "notification":{"source":{"kind":"monitor"},"outcome":outcome,"summary":"end"}});
        if exhausted {
            end["endedWatch"] = end["watch"].clone();
        }
        end["watch"] = Value::Null;
        engine.sync_pull_request_watch(end).await.unwrap();
        let p = projection(&engine, "t1").await;
        assert!(p["thread"]["pullRequests"][0]["snapshot"].is_null());
        let stamp = &notice(&p, "end")["notification"]["source"]["pullRequest"];
        assert_eq!(stamp["watchEnded"], true);
        assert_eq!(stamp["watchTerminal"] == true, terminal);
        assert_eq!(
            run_for(&p, "comment")["status"],
            if terminal { "cancelled" } else { "queued" }
        );
        assert_eq!(run_for(&p, "end")["status"], "queued");
    }
}

async fn batch(engine: &SqliteEngine, id: &str) {
    let mut command = sync(engine, id, 7, json!({"passed":true}), &["checks-passed"]).await;
    let other = current_watch(engine, 8).await;
    command["others"] = json!([{"host":"github.com","repository":"o/r","number":8,
        "startedAt":other["startedAt"], "watch":other, "changeKinds":["checks-failed"],"failedChecks":["ci"]}]);
    command["others"][0]["watch"]["failedChecks"] = json!(["ci"]);
    command["wake"]["sections"] =
        json!([{"text":"required passed","outcome":"completed","summary":"passed"},section(8)]);
    engine.sync_pull_request_watch(command).await.unwrap();
}

fn assert_narrowed(p: &Value, id: &str) {
    let msg = notice(p, id);
    assert_eq!(msg["text"], section(8)["text"]);
    assert_eq!(msg["notification"]["summary"], section(8)["summary"]);
    let source = &msg["notification"]["source"];
    assert_eq!(source["pullRequest"]["number"], 8);
    assert_eq!(
        source["pullRequest"]["changeKinds"],
        json!(["checks-failed"])
    );
    assert_eq!(source["pullRequest"]["failedChecks"], json!(["ci"]));
    assert!(source.get("otherPullRequests").is_none());
}

#[tokio::test]
async fn newer_pass_narrows_a_queued_batch_and_an_edit_detaches_the_survivor() {
    let db = TempDb::new("pr-edit");
    let (engine, _) = open(&db);
    busy(&engine).await;
    dispatch(&engine, watch_command("watch8", 8, true)).await;
    batch(&engine, "batch").await;
    send(
        &engine,
        "optional",
        json!({"passed":true}),
        &["checks-passed"],
    )
    .await;
    let p = projection(&engine, "t1").await;
    assert_narrowed(&p, "batch");
    assert_eq!(run_for(&p, "batch")["status"], "queued");
    dispatch(
        &engine,
        json!({"type":"queued-run.edit","commandId":"edit","threadId":"t1",
        "runId":run_for(&p,"batch")["id"],"text":"Keep my request"}),
    )
    .await;
    let cleared = sync(&engine, "cleared", 8, json!({"failedChecks":[]}), &[]).await;
    engine.sync_pull_request_watch(cleared).await.unwrap();
    let p = projection(&engine, "t1").await;
    let edited = notice(&p, "batch");
    assert_eq!(edited["text"], "Keep my request");
    assert_eq!(edited["creationSource"], "web");
    assert_eq!(edited["createdBy"], "user");
    assert!(edited.get("notification").is_none() && edited.get("activeWake").is_none());
    assert_eq!(run_for(&p, "batch")["status"], "queued");
}

#[tokio::test]
async fn restart_rechecks_durable_watch_state_before_holding_the_queue() {
    let db = TempDb::new("pr-recover");
    {
        let (engine, _) = open(&db);
        busy(&engine).await;
        dispatch(&engine, watch_command("watch8", 8, true)).await;
        batch(&engine, "both").await;
        send(
            &engine,
            "old",
            json!({"inMergeQueue":false,"mergeQueueRemovalId":"R1"}),
            &["merge-queue-removed"],
        )
        .await;
        send(&engine, "valid", json!({}), &["remarks"]).await;
        // A previous process saved the new status without reconciling its queue.
        engine
            .inner()
            .write(|tx| {
                let mut thread = tx.thread("t1")?.unwrap();
                let watch = &mut thread["pullRequests"][0]["watch"];
                watch["inMergeQueue"] = json!(true);
                watch["passed"] = json!(false);
                tx.append(crate::store::Draft::new(
                    "t1",
                    "thread.pull-request-synced",
                    thread,
                ))?;
                Ok(())
            })
            .await
            .unwrap();
        assert_eq!(
            run_for(&projection(&engine, "t1").await, "old")["status"],
            "queued"
        );
    }
    let engine = open_held(&db);
    let p = projection(&engine, "t1").await;
    assert_eq!(run_for(&p, "old")["status"], "cancelled");
    assert_narrowed(&p, "both");
    for id in ["both", "valid"] {
        assert_eq!(run_for(&p, id)["status"], "queued");
        assert_eq!(run_for(&p, id)["queueHeld"], true);
    }
}

async fn watching_goal(engine: &SqliteEngine) {
    dispatch(engine, create("t1", "c1")).await;
    dispatch(engine, message("t1", "c2", "hang-complete")).await;
    until_projected(engine, "t1", |p| {
        p["providerTurns"][0]["status"] == "running"
    })
    .await;
    engine
        .inner()
        .write(|tx| {
            let run = tx.entity("t1", "runs", "run:t1:1")?.unwrap();
            let mut pt = tx
                .entity(
                    "t1",
                    "providerThreads",
                    run["providerThreadId"].as_str().unwrap(),
                )?
                .unwrap();
            pt["goal"] = json!({"status":"active","objective":"hang"});
            tx.append(crate::store::Draft::new(
                "t1",
                "provider-thread.updated",
                pt,
            ))?;
            Ok(())
        })
        .await
        .unwrap();
    dispatch(engine, watch_command("watch", 7, true)).await;
}

async fn pending_status(engine: &SqliteEngine) -> String {
    engine
        .inner()
        .read(|store| {
            store
                .raw()
                .query_row(
                    "SELECT status FROM effect_outbox WHERE effect_type = 'provider-turn.steer'
         AND payload ->> '$.messageId' = 'pending'",
                    [],
                    |row| row.get(0),
                )
                .map_err(crate::store::err)
        })
        .await
        .unwrap()
}

#[tokio::test]
async fn supersession_skips_a_claimed_steer_and_cancels_a_pending_one() {
    let db = TempDb::new("pr-skip");
    let (engine, provider) = open_with(
        &db,
        FakeProvider::new("claudeAgent").leaving_steers_unread(),
    );
    watching_goal(&engine).await;
    let (entered, paused) = tokio::sync::oneshot::channel();
    let (release, resume) = tokio::sync::oneshot::channel();
    crate::lock(&engine.inner().worker_hooks).steer_before_turn_pause = Some((entered, resume));
    send(
        &engine,
        "claimed",
        json!({"passed":true}),
        &["checks-passed"],
    )
    .await;
    paused.await.unwrap();
    send(
        &engine,
        "pending",
        json!({"passed":true}),
        &["checks-passed"],
    )
    .await;
    assert_eq!(pending_status(&engine).await, "pending");
    send(
        &engine,
        "latest",
        json!({"passed":true}),
        &["checks-passed"],
    )
    .await;
    assert_eq!(pending_status(&engine).await, "cancelled");
    release.send(()).unwrap();
    unread_steer(&engine, &provider, "latest", false).await;
    assert_eq!(count(&provider.steer_calls), 1);
    assert_eq!(run_statuses(&projection(&engine, "t1").await).len(), 1);
}

#[tokio::test]
async fn a_claimed_steer_delivers_only_current_sections() {
    let db = TempDb::new("pr-steer-narrow");
    let (engine, _) = open(&db);
    watching_goal(&engine).await;
    dispatch(&engine, watch_command("watch8", 8, true)).await;
    let (entered, paused) = tokio::sync::oneshot::channel();
    let (release, resume) = tokio::sync::oneshot::channel();
    crate::lock(&engine.inner().worker_hooks).steer_before_turn_pause = Some((entered, resume));
    batch(&engine, "batch").await;
    paused.await.unwrap();
    send(
        &engine,
        "pending",
        json!({"passed":false,"checksPending":true}),
        &[],
    )
    .await;
    release.send(()).unwrap();
    let p = run_to_end(&engine, "t1", "run:t1:1").await;
    assert_narrowed(&p, "batch");
    assert_eq!(
        item_of(&p, "turn-item:batch")["source"]["pullRequest"]["number"],
        8
    );
    assert!(item_texts(&p).contains(&format!(
        "assistant_message steered: {}",
        section(8)["text"].as_str().unwrap()
    )));
}

#[tokio::test]
async fn neither_a_late_decline_nor_an_unread_steer_requeues_a_resolved_failure() {
    for decline in [false, true] {
        let db = TempDb::new("pr-follow-up");
        let (engine, provider) = open_with(
            &db,
            FakeProvider::new("claudeAgent").leaving_steers_unread(),
        );
        watching_goal(&engine).await;
        send(
            &engine,
            "failed",
            json!({"failedChecks":["ci"]}),
            &["checks-failed"],
        )
        .await;
        unread_steer(&engine, &provider, "failed", false).await;
        send(
            &engine,
            "retry",
            json!({"checksPending":true,"failedChecks":[]}),
            &[],
        )
        .await;
        if decline {
            provider
                .speak([from_json(json!({"type":"steer.declined","threadId":"t1",
                "runId":"run:t1:1","messageId":"failed"}))
                .unwrap()])
                .await;
        }
        provider.finish_turn.notify_one();
        let p = run_to_end(&engine, "t1", "run:t1:1").await;
        assert_eq!(run_statuses(&p).len(), 1);
    }
}

fn remark() -> Value {
    json!({"kind":"remarks","outcome":"updated","summary":"new comments",
        "text":"- Review comment\n  - Please keep this."})
}

fn failure() -> Value {
    json!({"kind":"checks-failed","outcome":"failed","summary":"checks failed",
        "text":"- Optional lint failed","failedChecks":["lint"]})
}

fn removal() -> Value {
    json!({"kind":"merge-queue-removed","outcome":"failed","summary":"removed from merge queue",
        "text":"- Removed from queue","mergeQueueRemovalId":"R1"})
}

async fn structured(engine: &SqliteEngine, id: &str, number: u64, changes: Vec<Value>) -> Value {
    let mut command = sync(engine, id, number, json!({}), &[]).await;
    for change in &changes {
        match change["kind"].as_str().unwrap() {
            "checks-failed" => command["watch"]["failedChecks"] = change["failedChecks"].clone(),
            "checks-passed" => command["watch"]["passed"] = json!(true),
            "merge-queue-removed" => {
                command["watch"]["inMergeQueue"] = json!(false);
                command["watch"]["mergeQueueRemovalId"] = change["mergeQueueRemovalId"].clone();
            }
            "remarks" => command["includesRemarks"] = json!(true),
            _ => unreachable!(),
        }
    }
    let header = format!("PR #{number}");
    let wake =
        conn_source_control_core::wake::render(number, &header, "Keep watching", false, &changes);
    command["header"] = json!(header);
    command["footer"] = json!("Keep watching");
    command["wake"] = json!({"messageId":id,"text":wake.text,"notification":wake.notification()});
    conn_source_control_core::wake::set_changes(command.as_object_mut().unwrap(), changes);
    command
}

fn assert_remark_only(p: &Value, id: &str, number: u64) {
    let msg = notice(p, id);
    let note = &msg["notification"];
    let stamp = &note["source"]["pullRequest"];
    assert_eq!(
        msg["text"],
        format!("PR #{number}\n- Review comment\n  - Please keep this.\n\nKeep watching")
    );
    assert_eq!(note["summary"], format!("#{number}: new comments"));
    assert_eq!(note["outcome"], "updated");
    assert_eq!(stamp["number"], number);
    assert_eq!(stamp["changeKinds"], json!(["remarks"]));
    assert_eq!(stamp["changes"], json!([remark()]));
    for key in ["section", "failedChecks", "mergeQueueRemovalId"] {
        assert!(stamp.get(key).is_none(), "{stamp}");
    }
    assert!(note["source"].get("otherPullRequests").is_none());
}

#[tokio::test]
async fn required_success_keeps_a_live_optional_failure_until_that_check_clears() {
    let db = TempDb::new("pr-optional-failure");
    let (engine, _) = open(&db);
    busy(&engine).await;
    let failed = structured(&engine, "failed", 7, vec![failure()]).await;
    engine.sync_pull_request_watch(failed).await.unwrap();
    send(
        &engine,
        "required",
        json!({"passed":true,"passedChecks":["ci"]}),
        &["checks-passed"],
    )
    .await;
    let p = projection(&engine, "t1").await;
    assert_eq!(run_for(&p, "failed")["status"], "queued");
    assert_eq!(notice(&p, "failed")["notification"]["outcome"], "failed");
    send(
        &engine,
        "lint-fixed",
        json!({"failedChecks":["other"]}),
        &[],
    )
    .await;
    assert_eq!(
        run_for(&projection(&engine, "t1").await, "failed")["status"],
        "cancelled"
    );
}

#[tokio::test]
async fn reentry_push_and_later_pass_each_remove_only_the_obsolete_bullet() {
    let pass = json!({"kind":"checks-passed","outcome":"completed","summary":"checks passed","text":"- CI passed"});
    for (change, state, kinds) in [
        (removal(), json!({"inMergeQueue":true}), vec![]),
        (failure(), json!({"headSha":"new-head"}), vec![]),
        (pass, json!({"passed":true}), vec!["checks-passed"]),
    ] {
        let db = TempDb::new("pr-mixed");
        let (engine, _) = open(&db);
        busy(&engine).await;
        let command = structured(&engine, "mixed", 7, vec![remark(), change]).await;
        engine.sync_pull_request_watch(command).await.unwrap();
        let before = projection(&engine, "t1").await;
        let note = &notice(&before, "mixed")["notification"];
        assert_eq!(note["source"]["pullRequest"]["headSha"], "be0ded50f");
        if kinds.is_empty() {
            assert_eq!(note["outcome"], "failed");
        }
        send(&engine, "later", state, &kinds).await;
        let p = projection(&engine, "t1").await;
        assert_eq!(run_for(&p, "mixed")["status"], "queued");
        assert_remark_only(&p, "mixed", 7);
    }
}

#[tokio::test]
async fn a_batch_can_lose_one_bullet_and_then_a_whole_pr() {
    let db = TempDb::new("pr-batch-changes");
    let (engine, _) = open(&db);
    busy(&engine).await;
    dispatch(&engine, watch_command("watch8", 8, true)).await;
    let mut command = structured(&engine, "both", 7, vec![removal()]).await;
    let mut other = structured(&engine, "other", 8, vec![failure(), remark()]).await;
    let section_of = |entry: &Value| {
        json!({"text":entry["wake"]["text"],
        "summary":entry["wake"]["notification"]["summary"], "outcome":entry["wake"]["notification"]["outcome"]})
    };
    command["wake"]["sections"] = json!([section_of(&command), section_of(&other)]);
    other.as_object_mut().unwrap().remove("wake");
    command["others"] = json!([other]);
    engine.sync_pull_request_watch(command).await.unwrap();
    let pass = sync(
        &engine,
        "pass",
        8,
        json!({"passed":true,"failedChecks":[]}),
        &[],
    )
    .await;
    engine.sync_pull_request_watch(pass).await.unwrap();
    let p = projection(&engine, "t1").await;
    let msg = notice(&p, "both");
    let second = &msg["notification"]["source"]["otherPullRequests"][0];
    assert_eq!(second["section"]["summary"], "#8: new comments");
    assert_eq!(second["section"]["outcome"], "updated");
    assert_eq!(second["changeKinds"], json!(["remarks"]));
    assert!(!msg["text"].as_str().unwrap().contains("lint"));
    send(&engine, "rejoin", json!({"inMergeQueue":true}), &[]).await;
    assert_remark_only(&projection(&engine, "t1").await, "both", 8);
}

#[tokio::test]
async fn restart_recovers_only_unclaimed_current_steers_as_held_follow_ups() {
    for case in ["merged", "rejoined", "mixed"] {
        let db = TempDb::new("pr-recover-steer");
        let (engine, _) = open_with(
            &db,
            FakeProvider::new("claudeAgent").with_non_interrupting_steering(),
        );
        watching_goal(&engine).await;
        let (entered, paused) = tokio::sync::oneshot::channel();
        let (release, resume) = tokio::sync::oneshot::channel();
        crate::lock(&engine.inner().worker_hooks).run_pause =
            Some(("provider-turn.steer", entered, resume));
        send(&engine, "claimed", json!({}), &["remarks"]).await;
        paused.await.unwrap();
        let pending = match case {
            "merged" => {
                let mut end = sync(&engine, "pending", 7, json!({}), &[]).await;
                end["watch"] = Value::Null;
                end["wake"] = json!({"messageId":"pending","text":"PR merged",
                    "notification":{"source":{"kind":"monitor"},"outcome":"completed","summary":"merged"}});
                end
            }
            "mixed" => structured(&engine, "pending", 7, vec![removal(), remark()]).await,
            _ => structured(&engine, "pending", 7, vec![removal()]).await,
        };
        engine.sync_pull_request_watch(pending).await.unwrap();
        assert_eq!(
            outbox_statuses(&db, "provider-turn.steer"),
            ["running", "pending"]
        );
        if case == "merged" {
            // The thread has no unfinished run. Duplicate delivery rows still owe one follow-up.
            engine
                .inner()
                .end_run_for_test("t1", "run:t1:1", "completed")
                .await;
            engine.inner().write(|tx| {
                tx.sql().execute("INSERT INTO effect_outbox (thread_id,lane,effect_type,payload,status,created_at,updated_at)
                    SELECT thread_id,lane,effect_type,payload,status,created_at,updated_at FROM effect_outbox
                    WHERE effect_type='provider-turn.steer' AND status='pending'",[]).map_err(crate::store::err)?;
                Ok(())
            }).await.unwrap();
        } else {
            // Simulate a store whose last sweep saved only the new watch state.
            engine
                .inner()
                .write(|tx| {
                    let mut thread = tx.thread("t1")?.unwrap();
                    thread["pullRequests"][0]["watch"]["inMergeQueue"] = json!(true);
                    tx.append(crate::store::Draft::new(
                        "t1",
                        "thread.pull-request-synced",
                        thread,
                    ))?;
                    Ok(())
                })
                .await
                .unwrap();
        }
        drop(engine);
        let engine = open_held(&db);
        let _ = release.send(());
        let p = projection(&engine, "t1").await;
        let runs = p["runs"].as_array().unwrap();
        assert!(!runs.iter().any(|r| r["userMessageId"] == "claimed"));
        let recovered: Vec<_> = runs
            .iter()
            .filter(|r| r["userMessageId"] == "pending")
            .collect();
        if case == "rejoined" {
            assert!(recovered.is_empty(), "{runs:?}");
            continue;
        }
        assert_eq!(recovered.len(), 1, "{runs:?}");
        let run = recovered[0];
        assert_eq!(run["status"], "queued");
        assert_eq!(run["queueHeld"], true);
        assert_eq!(run["steerFollowUpOfRunId"], "run:t1:1");
        assert!(run["startedAt"].is_null());
        if case == "mixed" {
            assert_remark_only(&p, "pending", 7);
            assert_eq!(
                item_of(&p, "turn-item:pending")["summary"],
                "#7: new comments"
            );
        } else {
            let msg = notice(&p, "pending");
            assert_eq!(msg["text"], "PR merged");
            assert_eq!(
                msg["notification"]["source"]["pullRequest"]["watchTerminal"],
                true
            );
            assert_eq!(runs.len(), 2);
        }
    }
}

#[tokio::test]
async fn exhaustion_filters_earlier_notices_against_ended_watch() {
    let db = TempDb::new("pr-exhaust-filter");
    let (engine, _) = open(&db);
    hanging_parent(&engine).await;
    dispatch(&engine, watch_command("watch", 7, true)).await;

    let removed = structured(&engine, "removed", 7, vec![removal()]).await;
    engine.sync_pull_request_watch(removed).await.unwrap();
    let mixed = structured(&engine, "mixed", 7, vec![removal(), remark()]).await;
    engine.sync_pull_request_watch(mixed).await.unwrap();

    let mut ended_watch = current_watch(&engine, 7).await;
    ended_watch["headSha"] = json!("be0ded50f");
    ended_watch["inMergeQueue"] = json!(true);
    let exhaust = json!({
        "commandId": "sync-exhaust",
        "threadId": "t1",
        "host": "github.com",
        "repository": "o/r",
        "number": 7,
        "startedAt": ended_watch["startedAt"],
        "watch": Value::Null,
        "endedWatch": ended_watch,
        "changeKinds": ["remarks"],
        "wake": {
            "messageId": "exhaust",
            "text": "Update on pull request #7: exhausted",
            "notification": {
                "source": {"kind": "monitor"},
                "outcome": "updated",
                "summary": "#7: new comments, stopped watching"
            }
        }
    });
    engine.sync_pull_request_watch(exhaust).await.unwrap();

    let p = projection(&engine, "t1").await;
    assert_eq!(run_for(&p, "removed")["status"], "cancelled");
    assert_eq!(run_for(&p, "mixed")["status"], "queued");
    assert_remark_only(&p, "mixed", 7);
    assert_eq!(run_for(&p, "exhaust")["status"], "queued");
}

#[tokio::test]
async fn failed_startup_preserves_pending_steer_for_next_open() {
    let db = TempDb::new("pr-failed-startup");
    let (engine, _) = open_with(
        &db,
        FakeProvider::new("claudeAgent").with_non_interrupting_steering(),
    );
    watching_goal(&engine).await;
    let (entered, paused) = tokio::sync::oneshot::channel();
    let (release, resume) = tokio::sync::oneshot::channel();
    crate::lock(&engine.inner().worker_hooks).run_pause =
        Some(("provider-turn.steer", entered, resume));
    send(&engine, "claimed", json!({}), &["remarks"]).await;
    paused.await.unwrap();
    let mut end = sync(&engine, "pending", 7, json!({}), &[]).await;
    end["watch"] = Value::Null;
    end["wake"] = json!({"messageId":"pending","text":"PR merged",
        "notification":{"source":{"kind":"monitor"},"outcome":"completed","summary":"merged"}});
    engine.sync_pull_request_watch(end).await.unwrap();
    assert_eq!(
        outbox_statuses(&db, "provider-turn.steer"),
        ["running", "pending"]
    );
    drop(engine);

    // Fail startup after reconciliation would have run, before commit.
    let mut bad = EngineConfig::new(db.path());
    let conflict = db.path().parent().unwrap().join("scratch-conflict");
    bad.scratch = Some(conflict.clone());
    bad.projects = vec![ProjectConfig {
        title: "Conflict".into(),
        workspace_root: conflict.to_string_lossy().into_owned(),
    }];
    bad.providers = vec![Arc::new(FakeProvider::new("claudeAgent"))];
    assert!(SqliteEngine::open(bad).is_err());
    assert_eq!(
        outbox_statuses(&db, "provider-turn.steer"),
        ["running", "pending"]
    );

    let engine = open_held(&db);
    let _ = release.send(());
    let p = projection(&engine, "t1").await;
    let run = run_for(&p, "pending");
    assert_eq!(run["status"], "queued");
    assert_eq!(run["queueHeld"], true);
    assert_eq!(notice(&p, "pending")["text"], "PR merged");
}
