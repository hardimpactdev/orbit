//! `blocked_by`: its validation, the change of only `blocked_by` in `todo`, the blocked wait with no Instance, slot or
//! queue place, the release after a blocker's end, and the starting commit check.

use std::sync::{Arc, atomic::Ordering};

use chrono::Utc;
use laravel::Application;
use serde_json::{Value, json};

use super::*;
use crate::workflow::wake_tests::{BASE, Fake, HEAD, app, fake};

const READY: &str = "**Problem:**\n- It is broken.\n\n**Expected outcome:**\n- It works.\n\n**Guardrails:**\n- Must hold: nothing else changes.";

fn command() -> Value {
    json!([{"id": "tests", "position": 1,"title":"Tests pass.","verify_command": "cargo test"}])
}

async fn project(id: i64) {
    sql("INSERT OR IGNORE INTO projects (id, name, slug, code, source_access) VALUES (?1, 'p', ?2, ?2, 'github_app')")
        .unwrap()
        .bind(id)
        .bind(format!("P{id}"))
        .statement()
        .await
        .unwrap();
}

/// A ready, unreviewed `backlog` task of Project `project`.
async fn backlog(project_id: i64) -> i64 {
    project(project_id).await;
    let created = tasks::create(
        None,
        &json!({"project_id": project_id, "title": "Work", "brief": READY, "objectives": command(),
                "owner": {"environment_id": "env", "thread_id": uuid::Uuid::new_v4().to_string()}}),
    )
    .await
    .unwrap();
    created["id"].as_i64().unwrap()
}

/// A `todo` task of Project 1 that waits for `blockers`, moved to `todo` as `task:update` moves it.
async fn todo(blockers: &[i64]) -> i64 {
    let id = backlog(1).await;
    tasks::update(id, &json!({"blocked_by": blockers, "status": "todo"}))
        .await
        .unwrap();
    id
}

async fn end(id: i64, status: TaskStatus) {
    tasks::transaction(async { Ok(store::end(id, status, Utc::now()).await?) })
        .await
        .unwrap();
}

async fn merge_commit(id: i64, sha: &str) {
    sql("UPDATE tasks SET merge_commit_sha = ?2, merged_at = ?3 WHERE id = ?1")
        .unwrap()
        .bind(id)
        .bind(sha)
        .bind(store::ts(Utc::now()))
        .statement()
        .await
        .unwrap();
}

/// Waits for every start spawned so far and every `tasks.provision` Operation they began.
async fn settled(fake: &Arc<Fake>) {
    crate::lifecycle::starts_settled().await;
    for (id, _, _) in fake.operation_inputs() {
        fake.settle(id).await;
    }
    crate::lifecycle::starts_settled().await;
}

fn host(fake: &Arc<Fake>) -> Arc<dyn Host> {
    fake.host()
}

fn code(refusal: &Refusal) -> &str {
    refusal.code
}

fn fields(refusal: &Refusal) -> Vec<String> {
    refusal.details.as_ref().unwrap()["fields"]
        .as_object()
        .unwrap()
        .keys()
        .cloned()
        .collect()
}

#[laravel::test(app = app)]
async fn blocked_by_refuses_self_subtasks_unknown_duplicates_and_cycles(_app: Application) {
    let a = backlog(1).await;
    let b = backlog(2).await;
    let c = backlog(1).await;
    let subtask = sql(
        "INSERT INTO tasks(project_id,parent_id,position,status,title,brief,created_at,updated_at)
         SELECT project_id,id,1,'todo',title,brief,created_at,updated_at FROM tasks WHERE id=?1 RETURNING id",
    )
    .unwrap()
    .bind(a)
    .scalar::<i64>()
    .await
    .unwrap()
    .unwrap();
    for (body, field) in [
        (json!({"blocked_by": [a]}), "blocked_by.0"),
        (json!({"blocked_by": [b, subtask]}), "blocked_by.1"),
        (json!({"blocked_by": [999_999]}), "blocked_by.0"),
        (json!({"blocked_by": [b, b]}), "blocked_by.1"),
        (json!({"blocked_by": [0]}), "blocked_by.0"),
        (json!({"blocked_by": "x"}), "blocked_by"),
    ] {
        let refused = tasks::update(a, &body).await.unwrap_err();
        assert_eq!(code(&refused), "validation_failed", "{body}");
        assert_eq!(fields(&refused), [field], "{body}");
    }
    // A subtask waits for nothing itself.
    let refused = tasks::update(subtask, &json!({"blocked_by": [b]}))
        .await
        .unwrap_err();
    assert_eq!(code(&refused), "validation_failed");
    // A task of another Project is a valid blocker; direct and indirect cycles are refused.
    tasks::update(a, &json!({"blocked_by": [b]})).await.unwrap();
    let refused = tasks::update(b, &json!({"blocked_by": [a]}))
        .await
        .unwrap_err();
    assert_eq!(fields(&refused), ["blocked_by.0"]);
    tasks::update(c, &json!({"blocked_by": [a]})).await.unwrap();
    let refused = tasks::update(b, &json!({"blocked_by": [c]}))
        .await
        .unwrap_err();
    assert_eq!(code(&refused), "validation_failed");
    // A create checks the same rules, and the shown list carries each blocker's status.
    let refused = tasks::create(
        None,
        &json!({"project_id": 1, "title": "W", "brief": READY,"objectives":command(), "blocked_by": [subtask]}),
    )
    .await
    .unwrap_err();
    assert_eq!(fields(&refused), ["blocked_by.0"]);
    let created = tasks::create(
        None,
        &json!({"project_id": 1, "title": "W", "brief": READY,"objectives":command(), "blocked_by": [b, a]}),
    )
    .await
    .unwrap();
    assert_eq!(
        created["blocked_by"],
        json!([
            {"id": b, "project_id": 2, "status": "backlog"},
            {"id": a, "project_id": 1, "status": "backlog"},
        ])
    );
    // An empty list clears it.
    let cleared = tasks::update(a, &json!({"blocked_by": []})).await.unwrap();
    assert_eq!(cleared["blocked_by"], json!([]));
}

#[laravel::test(app = app)]
async fn a_blocked_todo_task_waits_with_no_instance_slot_or_queue_place(_app: Application) {
    let fake = fake("awake").await;
    let blocker = backlog(2).await;
    let id = todo(&[blocker]).await;
    settled(&fake).await;
    assert_eq!(fake.clone_calls(), 0);
    assert!(store::task_instance(id).await.unwrap().is_none());
    let binding = store::start_record(id).await.unwrap().unwrap();
    assert!(binding.requested);
    assert_eq!(binding.instance_id, None);
    assert_eq!(binding.host, None);
    assert!(!binding.slot_held);
    assert_eq!(binding.waiting.unwrap().code, BLOCKED);
    assert_eq!(store::position(id).await.unwrap(), None);
    let shown = tasks::show(id).await.unwrap();
    assert_eq!(shown["status"], "todo");
    assert_eq!(shown["instance_id"], Value::Null);
    assert_eq!(shown["start_waiting"]["code"], BLOCKED);
    assert_eq!(shown["start_waiting"]["blocker_ids"], json!([blocker]));
    assert_eq!(shown["start_waiting"]["position"], Value::Null);
    assert_eq!(shown["needs_attention"], false);
    // No start selection takes it.
    assert!(!store::requested_starts(None).await.unwrap().contains(&id));
    assert!(!store::unqueued_todo().await.unwrap().contains(&id));
    assert!(!store::linux_queued_starts().await.unwrap().contains(&id));
    // A Hub start and a copy-admission signal start nothing.
    recover(&host(&fake)).await.unwrap();
    crate::lifecycle::queue_unqueued(&*host(&fake))
        .await
        .unwrap();
    crate::lifecycle::resume_waiting(&host(&fake), None, crate::lifecycle::Claim::Wait)
        .await
        .unwrap();
    // A manual start waits too, and records no failure.
    crate::lifecycle::resume_task(host(&fake), id, crate::lifecycle::Claim::Wait).await;
    settled(&fake).await;
    assert_eq!(fake.clone_calls(), 0);
    let shown = tasks::show(id).await.unwrap();
    assert_eq!(shown["start_waiting"]["code"], BLOCKED);
    assert_eq!(shown["needs_attention"], false);
}

#[laravel::test(app = app)]
async fn blocker_edits_return_the_new_wait_before_any_background_work(_app: Application) {
    let fake = fake("awake").await;
    let (first, second) = (backlog(2).await, backlog(2).await);
    let id = backlog(1).await;
    // A ready todo whose start has not been picked up yet.
    sql("UPDATE tasks SET status = 'todo' WHERE id = ?1")
        .unwrap()
        .bind(id)
        .statement()
        .await
        .unwrap();
    for (body, blocker) in [
        (json!({"blocked_by": [first]}), first),
        (
            json!({"blocked_by": [second], "title": "New title"}),
            second,
        ),
        (json!({"blocked_by": [first]}), first),
    ] {
        let updated = tasks::update(id, &body).await.unwrap();
        let wait = &updated["start_waiting"];
        assert_eq!(wait["code"], BLOCKED);
        assert_eq!(wait["blocker_ids"], json!([blocker]));
        assert!(
            wait["message"]
                .as_str()
                .unwrap()
                .contains(&format!("#{blocker}"))
        );
        assert_eq!(&tasks::show(id).await.unwrap()["start_waiting"], wait);
    }
    assert_eq!(fake.clone_calls(), 0);
    fake.clone_succeeds.store(true, Ordering::SeqCst);
    let released = tasks::update(id, &json!({"blocked_by": [], "status": "todo"}))
        .await
        .unwrap();
    assert_eq!(released["start_waiting"], Value::Null);
    settled(&fake).await;
    assert_eq!(fake.clone_calls(), 1);
    let started = tasks::show(id).await.unwrap();
    assert_eq!(started["status"], "running", "{started}");
    assert_eq!(started["start_waiting"], Value::Null);
}

#[laravel::test(app = app)]
async fn queued_task_edit_reserved_blocker_wait_allows_only_blocked_by(_app: Application) {
    let fake = fake("awake").await;
    let first = backlog(2).await;
    let second = backlog(2).await;
    let id = todo(&[first]).await;
    settled(&fake).await;
    let version = crate::brief_review::state(id).await.unwrap();
    tasks::transaction(async { Ok(store::reserve_queued(id).await?) })
        .await
        .unwrap();
    let before = tasks::show(id).await.unwrap();
    assert_eq!(
        tasks::destroy(id).await.unwrap_err().code,
        "tasks.provisioning"
    );
    // Every other change stays refused while the start is reserved.
    for body in [
        json!({"title": "New"}),
        json!({"blocked_by": [second], "objectives": command()}),
        json!({"status": "backlog"}),
    ] {
        let refused = tasks::update(id, &body).await.unwrap_err();
        assert_eq!(code(&refused), "tasks.provisioning", "{body}");
    }
    assert_eq!(tasks::show(id).await.unwrap(), before);
    let shown = tasks::update(id, &json!({"blocked_by": [second, first]}))
        .await
        .unwrap();
    assert_eq!(shown["blocked_by"][0]["id"], second);
    settled(&fake).await;
    assert_eq!(fake.clone_calls(), 0);
    let shown = tasks::show(id).await.unwrap();
    assert_eq!(
        shown["start_waiting"]["blocker_ids"],
        json!([second, first])
    );
    assert_eq!(
        crate::brief_review::state(id).await.unwrap(),
        version,
        "the brief and its review do not change"
    );
    // A running task's blockers are fixed.
    let running = backlog(1).await;
    sql("UPDATE tasks SET status = 'running' WHERE id = ?1")
        .unwrap()
        .bind(running)
        .statement()
        .await
        .unwrap();
    let refused = tasks::update(running, &json!({"blocked_by": []}))
        .await
        .unwrap_err();
    assert_eq!(code(&refused), "tasks.blocked_by_locked");
    // Clearing the list releases the start at once, through the normal start path, once.
    let released = tasks::update(id, &json!({"blocked_by": []})).await.unwrap();
    assert_eq!(released["start_waiting"], Value::Null);
    settled(&fake).await;
    assert_eq!(fake.clone_calls(), 1);
}

#[laravel::test(app = app)]
async fn a_completed_blocker_releases_its_dependants_once_in_ready_order(_app: Application) {
    let fake = fake("awake").await;
    let blocker = backlog(2).await;
    let other = backlog(2).await;
    let first = todo(&[blocker]).await;
    let second = todo(&[blocker, other]).await;
    settled(&fake).await;
    // A recorded merge alone releases nothing; only the end does.
    merge_commit(blocker, HEAD).await;
    recover(&host(&fake)).await.unwrap();
    settled(&fake).await;
    assert_eq!(fake.clone_calls(), 0);
    end(blocker, TaskStatus::Completed).await;
    released(&host(&fake), blocker).await;
    settled(&fake).await;
    assert_eq!(fake.clone_calls(), 1, "only the released task starts");
    // The default clone refusal ended the one start; the other task still waits for its second blocker.
    assert_eq!(
        tasks::show(second).await.unwrap()["start_waiting"]["blocker_ids"],
        json!([other])
    );
    // A duplicate end changes nothing.
    released(&host(&fake), blocker).await;
    settled(&fake).await;
    assert_eq!(fake.clone_calls(), 1);
    assert_ne!(
        store::task_instance(first)
            .await
            .unwrap()
            .and_then(|b| b.waiting)
            .map(|w| w.code),
        Some(BLOCKED.to_owned())
    );
}

#[laravel::test(app = app)]
async fn a_cancelled_or_gone_blocker_flags_the_waiting_task_and_never_releases_it(
    _app: Application,
) {
    let fake = fake("awake").await;
    let cancelled = backlog(2).await;
    let id = todo(&[cancelled]).await;
    end(cancelled, TaskStatus::Cancelled).await;
    released(&host(&fake), cancelled).await;
    settled(&fake).await;
    assert_eq!(fake.clone_calls(), 0);
    let shown = tasks::show(id).await.unwrap();
    assert_eq!(shown["attention"]["reason"], "blocker_ended");
    assert_eq!(shown["start_waiting"]["code"], BLOCKED);
    assert_eq!(shown["blocked_by"][0]["status"], "cancelled");
    // A blocker already cancelled when it is added flags at once.
    let late = todo(&[cancelled]).await;
    assert_eq!(
        tasks::show(late).await.unwrap()["attention"]["reason"],
        "blocker_ended"
    );
    // A blocker gone with its Project keeps its ID and is unresolved.
    settled(&fake).await;
    let before = fake.clone_calls();
    sql("DELETE FROM tasks WHERE id = ?1")
        .unwrap()
        .bind(cancelled)
        .statement()
        .await
        .unwrap();
    reevaluate(&host(&fake), id, Then::Resume).await.unwrap();
    settled(&fake).await;
    let shown = tasks::show(id).await.unwrap();
    assert_eq!(
        shown["blocked_by"],
        json!([{"id": cancelled, "project_id": null, "status": null}])
    );
    assert_eq!(shown["attention"]["reason"], "blocker_ended");
    assert_eq!(fake.clone_calls(), before);
    // Removing the blocker clears the flag and starts the task once.
    tasks::update(id, &json!({"blocked_by": []})).await.unwrap();
    settled(&fake).await;
    assert_eq!(fake.clone_calls(), before + 1);
    assert_ne!(
        tasks::show(id).await.unwrap()["attention"]["reason"],
        "blocker_ended"
    );
}

#[laravel::test(app = app)]
async fn the_starting_commit_must_hold_each_same_project_blocker_merge(_app: Application) {
    let fake = fake("awake").await;
    fake.clone_succeeds.store(true, Ordering::SeqCst);
    *fake.instance_override.lock().unwrap() = Some(Box::new(|facts| {
        facts.starting_commit = Some(BASE.into());
    }));
    let same = backlog(1).await;
    let elsewhere = backlog(2).await;
    let id = todo(&[same, elsewhere]).await;
    // The other Project's blocker is checked for its completion only.
    merge_commit(same, HEAD).await;
    end(same, TaskStatus::Completed).await;
    end(elsewhere, TaskStatus::Completed).await;
    fake.ancestry
        .lock()
        .unwrap()
        .insert((HEAD.to_owned(), BASE.to_owned()), false);
    released(&host(&fake), elsewhere).await;
    settled(&fake).await;
    // The copy started from BASE, before the blocker merged at HEAD: it goes and the start waits.
    assert_eq!(fake.clone_calls(), 1);
    assert!(fake.calls().contains(&"instance_destroy"));
    let shown = tasks::show(id).await.unwrap();
    assert_eq!(shown["status"], "todo");
    assert_eq!(shown["instance_id"], Value::Null);
    assert_eq!(shown["start_waiting"]["code"], BASE_BEHIND);
    assert_eq!(shown["needs_attention"], false);
    assert!(
        store::requested_starts(Some(1))
            .await
            .unwrap()
            .contains(&id)
    );
    // A newer seed that holds the merge: the next copy-admission signal clones once more and passes the check.
    *fake.instance_override.lock().unwrap() = Some(Box::new(|facts| {
        facts.starting_commit = Some(HEAD.into());
    }));
    let reads = fake.ancestry_reads.load(Ordering::SeqCst);
    crate::lifecycle::resume_waiting(&host(&fake), Some(1), crate::lifecycle::Claim::Wait)
        .await
        .unwrap();
    settled(&fake).await;
    assert_eq!(fake.clone_calls(), 2);
    assert_eq!(
        fake.ancestry_reads.load(Ordering::SeqCst),
        reads,
        "the starting commit is the merge itself"
    );
    let shown = tasks::show(id).await.unwrap();
    assert_eq!(shown["start_waiting"], Value::Null, "{shown}");
    assert_eq!(shown["status"], "running", "{shown}");
    assert_eq!(shown["attention"], Value::Null, "{shown}");
}

/// A copy that started at the default branch, past the blocker's merge, runs at once: no newer seed is waited for.
#[laravel::test(app = app)]
async fn a_copy_that_started_past_the_blocker_merge_runs_without_a_newer_seed(_app: Application) {
    let fake = fake("awake").await;
    fake.clone_succeeds.store(true, Ordering::SeqCst);
    *fake.instance_override.lock().unwrap() = Some(Box::new(|facts| {
        facts.starting_commit = Some(HEAD.into());
    }));
    let blocker = backlog(1).await;
    let id = todo(&[blocker]).await;
    merge_commit(blocker, BASE).await;
    end(blocker, TaskStatus::Completed).await;
    fake.ancestry
        .lock()
        .unwrap()
        .insert((BASE.to_owned(), HEAD.to_owned()), true);
    let reads = fake.ancestry_reads.load(Ordering::SeqCst);
    released(&host(&fake), blocker).await;
    settled(&fake).await;
    assert_eq!(fake.clone_calls(), 1);
    assert!(fake.ancestry_reads.load(Ordering::SeqCst) > reads);
    assert!(!fake.calls().contains(&"instance_destroy"));
    let shown = tasks::show(id).await.unwrap();
    assert_eq!(shown["status"], "running", "{shown}");
    assert_eq!(shown["start_waiting"], Value::Null, "{shown}");
}

#[laravel::test(app = app)]
async fn queued_task_edit_reserved_unverified_blocker_ends_resumed_and_manual_starts(
    _app: Application,
) {
    let fake = fake("awake").await;
    for manual in [false, true] {
        let blocker = backlog(1).await;
        let id = todo(&[blocker]).await;
        settled(&fake).await;
        // A pre-upgrade blocked start already holds its name, but has no copy.
        tasks::transaction(async { Ok(store::reserve_queued(id).await?) })
            .await
            .unwrap();
        let before = store::task_instance(id).await.unwrap().unwrap();
        assert!(before.requested);
        assert_eq!(before.instance_id, None);
        assert_eq!(before.waiting.unwrap().code, BLOCKED);
        let count = fake.operation_inputs().len();
        end(blocker, TaskStatus::Completed).await;
        if manual {
            lifecycle::start(host(&fake), id, lifecycle::Start::default())
                .await
                .unwrap();
        } else {
            let kind = crate::retries::RetryKind::Start;
            crate::retries::record(id, kind, "temporary failure", None)
                .await
                .unwrap();
            released(&host(&fake), blocker).await;
        }
        settled(&fake).await;
        let operations = fake.operation_inputs();
        assert_eq!(operations.len(), count + 1);
        let (op, kind, _) = &operations[count];
        assert_eq!(kind, "tasks.provision");
        let failure = fake.settle(*op).await.unwrap();
        assert_eq!(
            failure.error_code.as_deref(),
            Some("tasks.blocker_unverified")
        );
        let after = store::task_instance(id).await.unwrap().unwrap();
        assert_eq!(after.name, before.name);
        assert_eq!(after.instance_id, None);
        assert!(!after.requested);
        assert!(after.waiting.is_none());
        assert!(
            crate::retries::get(id, crate::retries::RetryKind::Start)
                .await
                .unwrap()
                .is_none()
        );
        let shown = tasks::show(id).await.unwrap();
        assert_eq!(shown["status"], "todo");
        if manual {
            assert_eq!(shown["needs_attention"], false);
        } else {
            assert_eq!(shown["attention"]["reason"], "start_failed");
            assert_eq!(shown["attention"]["message"], failure.error.unwrap());
        }
        lifecycle::resume_task(host(&fake), id, lifecycle::Claim::Wait).await;
        settled(&fake).await;
        assert_eq!(fake.operation_inputs().len(), count + 1);
        assert_eq!(fake.clone_calls(), 0);
    }
}

#[laravel::test(app = app)]
async fn a_same_project_blocker_without_merge_evidence_flags_and_clones_nothing(_app: Application) {
    let fake = fake("awake").await;
    let blocker = backlog(1).await;
    let id = todo(&[blocker]).await;
    end(blocker, TaskStatus::Completed).await;
    released(&host(&fake), blocker).await;
    settled(&fake).await;
    assert_eq!(fake.clone_calls(), 0);
    let shown = tasks::show(id).await.unwrap();
    assert_eq!(shown["attention"]["reason"], "start_failed");
    assert!(
        shown["attention"]["message"]
            .as_str()
            .unwrap()
            .contains("merge commit"),
        "{shown}"
    );
    // An unknown ancestry on a copy also runs no turn.
    let fake = fake;
    fake.clone_succeeds.store(true, Ordering::SeqCst);
    *fake.instance_override.lock().unwrap() = Some(Box::new(|facts| {
        facts.starting_commit = Some(BASE.into());
    }));
    let merged = backlog(1).await;
    let unknown = todo(&[merged]).await;
    merge_commit(merged, HEAD).await;
    end(merged, TaskStatus::Completed).await;
    released(&host(&fake), merged).await;
    settled(&fake).await;
    assert_eq!(fake.clone_calls(), 1);
    let shown = tasks::show(unknown).await.unwrap();
    assert_eq!(shown["attention"]["reason"], "start_failed");
    assert_eq!(shown["instance_id"], Value::Null);
    assert_eq!(shown["status"], "todo");
}

#[laravel::test(app = app)]
async fn a_hub_start_releases_a_task_whose_blocker_completed_while_it_was_down(_app: Application) {
    let fake = fake("awake").await;
    let blocker = backlog(2).await;
    let id = todo(&[blocker]).await;
    settled(&fake).await;
    // The blocker ended while no release ran.
    end(blocker, TaskStatus::Completed).await;
    recover(&host(&fake)).await.unwrap();
    crate::lifecycle::resume_waiting(&host(&fake), None, crate::lifecycle::Claim::Try)
        .await
        .unwrap();
    settled(&fake).await;
    assert_eq!(fake.clone_calls(), 1);
    // A second Hub start does not start it again: the failed start waits for its operator.
    recover(&host(&fake)).await.unwrap();
    crate::lifecycle::resume_waiting(&host(&fake), None, crate::lifecycle::Claim::Try)
        .await
        .unwrap();
    settled(&fake).await;
    assert_eq!(fake.clone_calls(), 1);
    let _ = id;
}

#[laravel::test(app = app)]
async fn a_blocker_deleted_with_its_project_stays_gone_when_a_new_task_takes_its_id(
    _app: Application,
) {
    let fake = fake("awake").await;
    let id = backlog(1).await;
    // The blocker holds the highest task ID, so SQLite gives it to the next task once it is deleted.
    let blocker = backlog(2).await;
    tasks::update(id, &json!({"blocked_by": [blocker], "status": "todo"}))
        .await
        .unwrap();
    end(blocker, TaskStatus::Cancelled).await;
    tasks::transaction(async {
        project_deleting(2).await?;
        sql("DELETE FROM tasks WHERE project_id = 2")?
            .statement()
            .await
            .map_err(store::Error::from)?;
        sql("DELETE FROM projects WHERE id = 2")?
            .statement()
            .await
            .map_err(store::Error::from)?;
        Ok(())
    })
    .await
    .unwrap();
    settled(&fake).await;
    let shown = tasks::show(id).await.unwrap();
    assert_eq!(shown["attention"]["reason"], "blocker_ended", "{shown}");

    // An unrelated task takes the same ID and completes.
    let reused = backlog(1).await;
    assert_eq!(
        reused, blocker,
        "the new task reuses the deleted blocker's ID"
    );
    end(reused, TaskStatus::Completed).await;
    released(&host(&fake), reused).await;
    recover(&host(&fake)).await.unwrap();
    crate::lifecycle::resume_waiting(&host(&fake), None, crate::lifecycle::Claim::Try)
        .await
        .unwrap();
    settled(&fake).await;
    assert_eq!(fake.clone_calls(), 0, "the dependant never starts");
    let shown = tasks::show(id).await.unwrap();
    assert_eq!(shown["start_waiting"]["code"], BLOCKED, "{shown}");
    assert_eq!(shown["start_waiting"]["blocker_ids"], json!([blocker]));
    assert_eq!(shown["attention"]["reason"], "blocker_ended", "{shown}");
    assert_eq!(
        shown["blocked_by"],
        json!([{"id": blocker, "project_id": null, "status": null}])
    );

    // Keeping the gone blocker in an edited list keeps it gone; removing it starts the task once.
    let other = backlog(1).await;
    tasks::update(id, &json!({"blocked_by": [blocker, other]}))
        .await
        .unwrap();
    settled(&fake).await;
    assert_eq!(fake.clone_calls(), 0);
    assert_eq!(
        tasks::show(id).await.unwrap()["blocked_by"][0]["status"],
        Value::Null
    );
    tasks::update(id, &json!({"blocked_by": []})).await.unwrap();
    settled(&fake).await;
    assert_eq!(fake.clone_calls(), 1);
}

#[laravel::test(app = app)]
async fn queued_task_edit_deletion_keeps_edges_unresolved_after_id_reuse(_app: Application) {
    let fake = fake("awake").await;
    project(1).await;
    let draft = |title| {
        json!({
            "project_id": 1,
            "title": title,
            "brief": READY,
            "objectives": command(),
            "owner": {"environment_id": "env", "thread_id": uuid::Uuid::new_v4().to_string()},
        })
    };
    let first = tasks::create(None, &draft("First")).await.unwrap()["id"]
        .as_i64()
        .unwrap();
    let last = tasks::create(None, &draft("Last")).await.unwrap()["id"]
        .as_i64()
        .unwrap();
    let mut body = draft("Middle");
    body["status"] = json!("todo");
    body["blocked_by"] = json!([first]);
    let created = tasks::create(None, &body).await.unwrap();
    let middle = created["id"].as_i64().unwrap();
    tasks::update(last, &json!({"blocked_by":[middle],"status":"todo"}))
        .await
        .unwrap();
    let edited = tasks::update(middle, &json!({"title":"Corrected"}))
        .await
        .unwrap();
    for field in [
        "id",
        "ready_at",
        "start_requested_at",
        "blocked_by",
        "start_waiting",
        "objectives",
        "brief",
    ] {
        assert_eq!(edited[field], created[field], "{field}");
    }
    let waiting: Vec<i64> = blockers(last)
        .await
        .unwrap()
        .iter()
        .filter(|b| !b.resolved_for(1))
        .map(|b| b.id)
        .collect();
    assert_eq!(waiting, [middle]);
    assert_eq!(tasks::destroy(middle).await.unwrap(), edited);
    let replacement = tasks::create(None, &draft("Unrelated")).await.unwrap();
    assert_eq!(replacement["id"], middle);
    end(middle, TaskStatus::Completed).await;
    released(&host(&fake), middle).await;
    settled(&fake).await;
    let shown = tasks::show(last).await.unwrap();
    assert_eq!(shown["attention"]["reason"], "blocker_ended");
    assert_eq!(
        shown["blocked_by"],
        json!([{"id":middle,"project_id":null,"status":null}])
    );
    assert_eq!(
        store::requested_starts(None).await.unwrap(),
        Vec::<i64>::new()
    );
    assert_eq!(fake.clone_calls(), 0);
    tasks::update(last, &json!({"blocked_by":[]}))
        .await
        .unwrap();
    settled(&fake).await;
    assert_eq!(fake.clone_calls(), 1);
}

#[laravel::test(app = app)]
async fn queued_task_edit_restart_promotes_only_requested_clean_drafts_once(_app: Application) {
    let fake = fake("awake").await;
    project(1).await;
    let draft = |title| {
        json!({
            "project_id": 1,
            "title": title,
            "brief": READY,
            "objectives": command(),
            "owner": {"environment_id": "env", "thread_id": uuid::Uuid::new_v4().to_string()},
        })
    };
    let ordinary = tasks::create(None, &draft("Ordinary")).await.unwrap();
    let mut requested = Vec::new();
    for title in ["Pending", "Changes", "Invalid"] {
        let mut body = draft(title);
        body["blocked_by"] = json!([ordinary["id"]]);
        if title == "Invalid" {
            body["brief"] = json!("Draft");
        }
        let id = tasks::create(None, &body).await.unwrap()["id"]
            .as_i64()
            .unwrap();
        if title == "Changes" {
            let submission = crate::brief_review::VerdictSubmission::parse(&json!({
                "version": 1, "verdict": "changes_requested", "reviewer": "operator", "findings": "Check scope"
            })).unwrap();
            crate::brief_review::submit(id, submission).await.unwrap();
        }
        // A pre-upgrade Save and start recorded intent in task_instances.
        store::reserve_instance(id, &format!("legacy-{id}"))
            .await
            .unwrap();
        store::request_start(id, Utc::now()).await.unwrap();
        requested.push(tasks::show(id).await.unwrap());
    }
    let reserved = todo(&[ordinary["id"].as_i64().unwrap()]).await;
    store::reserve_queued(reserved).await.unwrap();
    for statement in crate::start_queue_migration::BACKFILL {
        sql(statement).unwrap().statement().await.unwrap();
    }
    assert!(store::task_instance(reserved).await.unwrap().is_some());
    for row in &requested {
        let id = row["id"].as_i64().unwrap();
        let intent = store::start_record(id).await.unwrap().unwrap();
        assert!(!intent.reserved);
        assert_eq!(intent.name, format!("legacy-{id}"));
    }
    let mut times = Vec::new();
    for pass in 0..2 {
        tasks::recover_requested().await.unwrap();
        recover(&host(&fake)).await.unwrap();
        lifecycle::queue_unqueued(&*host(&fake)).await.unwrap();
        for (index, before) in requested.iter().enumerate() {
            let id = before["id"].as_i64().unwrap();
            let after = tasks::show(id).await.unwrap();
            if index == 2 {
                assert_eq!(after, *before);
                assert_eq!(after["todo_readiness"]["ready"], false);
                continue;
            }
            assert_eq!(after["status"], "todo");
            assert_eq!(after["start_waiting"]["code"], BLOCKED);
            assert!(store::task_instance(id).await.unwrap().is_none());
            for key in ["start_requested_at", "blocked_by", "brief_review"] {
                assert_eq!(after[key], before[key]);
            }
            if pass == 0 {
                times.push(after["ready_at"].clone());
            } else {
                assert_eq!(after["ready_at"], times[index]);
            }
        }
    }
    assert_eq!(
        tasks::show(ordinary["id"].as_i64().unwrap()).await.unwrap(),
        ordinary
    );
    assert_eq!(fake.clone_calls(), 0);
}

#[laravel::test(app = app)]
async fn queued_task_edit_dependency_release_rechecks_saved_work(_app: Application) {
    let fake = fake("awake").await;
    let blocker = backlog(2).await;
    let id = todo(&[blocker]).await;
    sql("UPDATE tasks SET objectives = NULL WHERE id = ?1")
        .unwrap()
        .bind(id)
        .statement()
        .await
        .unwrap();
    end(blocker, TaskStatus::Completed).await;
    reevaluate(&host(&fake), id, Then::Resume).await.unwrap();
    settled(&fake).await;
    assert_eq!(fake.clone_calls(), 0);
    assert!(store::task_instance(id).await.unwrap().is_none());
    assert_eq!(
        tasks::show(id).await.unwrap()["attention"]["reason"],
        "start_failed"
    );
}

/// A task of Project `project_id` in `todo` since `at`, inserted without a start.
async fn waiting_since(project_id: i64, at: DateTime<Utc>) -> i64 {
    project(project_id).await;
    store::insert(
        &store::New {
            objectives: None,
            project_id,
            parent: None,
            title: "Work",
            brief: READY,
            status: "todo",
            issue: None,
            runner: None,
            mode: None,
            owner: None,
            ready_at: Some(at),
        },
        at,
    )
    .await
    .unwrap()
}

async fn completed_at(id: i64, at: DateTime<Utc>) {
    store::end(id, TaskStatus::Completed, at).await.unwrap();
}

/// The task's blocked and unblocked wait in milliseconds up to its last count, or `None` when nothing tracks it.
async fn wait(id: i64) -> Option<(i64, i64)> {
    let row = sql("SELECT blocked_wait_ms,
                CAST(round(unixepoch(blocked_wait_at, 'subsec') * 1000) AS INTEGER)
                    - CAST(round(unixepoch(todo_since, 'subsec') * 1000) AS INTEGER)
         FROM tasks WHERE id = ?1")
    .unwrap()
    .bind(id)
    .select_one()
    .await
    .unwrap()
    .unwrap();
    let blocked: Option<i64> = row.try_get(0).unwrap();
    let total: Option<i64> = row.try_get(1).unwrap();
    blocked.map(|blocked| (blocked, total.unwrap() - blocked))
}

async fn counted_at(id: i64) -> DateTime<Utc> {
    let at: String = sql("SELECT blocked_wait_at FROM tasks WHERE id = ?1")
        .unwrap()
        .bind(id)
        .scalar()
        .await
        .unwrap()
        .unwrap();
    store::parse_time(&at).unwrap()
}

#[laravel::test(app = app)]
async fn queue_wait_tracks_dependency_edits(_app: Application) {
    let fake = fake("awake").await;
    let ready = Utc::now() - chrono::TimeDelta::hours(1);
    let at = |seconds| ready + chrono::TimeDelta::seconds(seconds);

    // Overlapping blockers count once, until each completed: a recorded merge ends nothing.
    let (first, second) = (waiting_since(2, ready).await, waiting_since(2, ready).await);
    let both = waiting_since(1, ready).await;
    set(both, &[first, second], ready).await.unwrap();
    merge_commit(second, HEAD).await;
    completed_at(first, at(20)).await;
    completed_at(second, at(60)).await;
    store::provisioned(both, 41, at(100)).await.unwrap();
    assert_eq!(wait(both).await, Some((60_000, 40_000)));

    // A blocker that completed before, and none at all, block nothing.
    let earlier = waiting_since(2, ready).await;
    completed_at(earlier, at(-10)).await;
    for blockers in [vec![earlier], vec![]] {
        let id = waiting_since(1, ready).await;
        set(id, &blockers, ready).await.unwrap();
        store::provisioned(id, 42, at(100)).await.unwrap();
        assert_eq!(wait(id).await, Some((0, 100_000)), "{blockers:?}");
    }

    // Added at 20, removed unresolved at 50, added again at 70 and completed at 80. Repeated edits and Hub starts in
    // between, and an edit that rolls back, count nothing twice.
    let blocker = waiting_since(2, ready).await;
    let edited = waiting_since(1, ready).await;
    set(edited, &[blocker], at(20)).await.unwrap();
    set(edited, &[blocker], at(30)).await.unwrap();
    set(edited, &[blocker], at(30)).await.unwrap();
    recover(&host(&fake)).await.unwrap();
    recover(&host(&fake)).await.unwrap();
    assert_eq!(wait(edited).await, Some((10_000, 20_000)));
    let rolled_back = tasks::transaction(async {
        set(edited, &[], at(45)).await?;
        Err::<(), _>(blocked())
    })
    .await;
    assert_eq!(code(&rolled_back.unwrap_err()), BLOCKED);
    assert_eq!(wait(edited).await, Some((10_000, 20_000)));
    set(edited, &[], at(50)).await.unwrap();
    set(edited, &[blocker], at(70)).await.unwrap();
    completed_at(blocker, at(80)).await;
    store::provisioned(edited, 43, at(100)).await.unwrap();
    assert_eq!(wait(edited).await, Some((40_000, 60_000)));

    // A blocker that completed at 20 blocks again once its Project is deleted: only its removal resolves it.
    let gone = waiting_since(3, ready).await;
    let orphan = waiting_since(1, ready).await;
    set(orphan, &[gone], ready).await.unwrap();
    completed_at(gone, at(20)).await;
    tasks::transaction(async { project_deleting(3).await })
        .await
        .unwrap();
    settled(&fake).await;
    assert_eq!(wait(orphan).await.unwrap().0, 20_000);
    let removed = counted_at(orphan).await + chrono::TimeDelta::seconds(10);
    set(orphan, &[], removed).await.unwrap();
    assert_eq!(wait(orphan).await.unwrap().0, 30_000);

    // A clock that went back leaves the wait untracked.
    let reversed = waiting_since(1, ready).await;
    store::provisioned(reversed, 44, at(-1)).await.unwrap();
    assert_eq!(wait(reversed).await, None);
}

#[laravel::test(app = app)]
async fn queue_wait_is_untracked_until_a_fresh_todo_admission(_app: Application) {
    let fake = fake("awake").await;
    let (blocker, other) = (backlog(2).await, backlog(2).await);
    let id = backlog(1).await;
    // An edit in backlog waits for nothing.
    tasks::update(id, &json!({"blocked_by": [blocker]}))
        .await
        .unwrap();
    assert_eq!(wait(id).await, None);
    tasks::update(id, &json!({"status": "todo"})).await.unwrap();
    assert_eq!(wait(id).await, Some((0, 0)));
    // An edit counts the wait for the old blockers, all of it blocked.
    let edited = json!({"blocked_by": [other]});
    tasks::update(id, &edited).await.unwrap();
    settled(&fake).await;
    let (on_blockers, rest) = wait(id).await.unwrap();
    assert!(on_blockers > 0);
    assert_eq!(rest, 0);
    // A wait from before it was tracked stays so through edits.
    sql("UPDATE tasks SET blocked_wait_ms = NULL, blocked_wait_at = NULL WHERE id = ?1")
        .unwrap()
        .bind(id)
        .statement()
        .await
        .unwrap();
    for blockers in [vec![blocker], vec![other, blocker]] {
        tasks::update(id, &json!({"blocked_by": blockers}))
            .await
            .unwrap();
        settled(&fake).await;
        assert_eq!(wait(id).await, None);
    }
    // Back in backlog and admitted again, it starts from zero at the new entry.
    tasks::update(id, &json!({"status": "backlog"}))
        .await
        .unwrap();
    assert_eq!(wait(id).await, None);
    let again = tasks::update(id, &json!({"status": "todo"})).await.unwrap();
    assert_eq!(wait(id).await, Some((0, 0)));
    assert_eq!(again["start_waiting"]["code"], BLOCKED);
    let started = counted_at(id).await + chrono::TimeDelta::seconds(5);
    store::provisioned(id, 41, started).await.unwrap();
    assert_eq!(wait(id).await, Some((5_000, 0)));
    assert_eq!(fake.clone_calls(), 0, "the counts start nothing");
}
