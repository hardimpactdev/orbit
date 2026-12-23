//! Before `task:complete` or `task:cancel` destroys an awake task instance, the Hub captures the history of every
//! recorded conversation and of the threads each delegated to directly (`crate::capture`), against the wake tests' fake
//! Host. The capture never wakes a task instance, never fails or holds up the end, preserves earlier turns,
//! stays within its deadline and limits, and handles the node's repeated cursor by asking again without children.
//! Cancel takes the last usage reading as Complete does.

use std::sync::atomic::Ordering;

use orbit_proto::conn::{HistoryChild, HistoryItem, TASK_HISTORY_VERSION};
use orbit_proto::rpc::{TaskHistory, TaskHistoryReply, TaskHistoryStatus};

use super::*;
use crate::archive::history::{Capture, Export, store_child_export, store_export};
use crate::capture;
use crate::evidence::history;
use crate::teardown;

const ENV: &str = "env-1";
/// The implementer's first conversation and the reviewer's superseded one.
const FIRST: &str = "thread-first";
const REVIEW: &str = "thread-review";
const FIRST_ID: i64 = 900;
const REVIEW_ID: i64 = 901;

fn calls_of(fake: &Fake, step: &str) -> usize {
    fake.calls().iter().filter(|call| **call == step).count()
}

/// A published task waiting for review with its task instance `power`, an implementer agent with conversation
/// [`FIRST_ID`] and a reviewer whose conversation [`REVIEW_ID`] a later round superseded.
async fn waiting(power: &'static str) -> (Row, Arc<Fake>) {
    let group = task_with_instance().await;
    published(&group).await;
    tasks_store::sql(
        "INSERT INTO task_agents (id, task_id, scope_id, role, scope, provider, model, effort, state,
                                  environment_id, conversation_id, created_at)
         VALUES (90, ?1, ?1, 'implementer', 'per_task_group', 'codex', 'm', 'high', 'done', ?2, ?3, 't0')",
    )
    .unwrap()
    .bind(group.id)
    .bind(ENV)
    .bind(FIRST)
    .statement()
    .await
    .unwrap();
    // The reviewer the publication queued, now in a later conversation.
    let reviewer: i64 = tasks_store::sql(
        "UPDATE task_agents SET environment_id = ?2, conversation_id = 'thread-review-2'
         WHERE task_id = ?1 AND role = 'reviewer' RETURNING id",
    )
    .unwrap()
    .bind(group.id)
    .bind(ENV)
    .scalar()
    .await
    .unwrap()
    .unwrap();
    tasks_store::sql(
        "INSERT INTO task_agent_conversations (id, agent_id, environment_id, conversation_id, provider, model)
         VALUES (?1, 90, ?3, ?4, 'codex', 'm'), (?2, ?6, ?3, ?5, 'claude', 'm')",
    )
    .unwrap()
    .bind(FIRST_ID)
    .bind(REVIEW_ID)
    .bind(ENV)
    .bind(FIRST)
    .bind(REVIEW)
    .bind(reviewer)
    .statement()
    .await
    .unwrap();
    let fake = fake(power).await;
    (tasks::find(group.id).await.unwrap(), fake)
}

fn item(id: &str, text: &str) -> HistoryItem {
    serde_json::from_value(json!({
        "itemId": id, "runId": null, "type": "user_message", "role": "user", "text": text,
        "attachmentCount": 0,
    }))
    .unwrap()
}

fn child(thread: &str, parent: Option<(&str, &str)>) -> HistoryChild {
    serde_json::from_value(json!({
        "threadId": thread, "projectId": null, "createdAt": null, "archived": false,
        "delegatedFrom": parent.map(|(environment, thread)| json!({"environmentId": environment, "threadId": thread})),
    }))
    .unwrap()
}

/// A complete page of `thread` with `items` and no more of either part.
fn page(thread: &str, items: Vec<HistoryItem>) -> TaskHistoryReply {
    TaskHistoryReply {
        version: TASK_HISTORY_VERSION,
        thread_id: thread.into(),
        delegated_from: None,
        status: TaskHistoryStatus::Complete,
        reason: None,
        items,
        omitted_items: 0,
        oversized_items: Vec::new(),
        export_next_cursor: None,
        export_has_more: false,
        children: Vec::new(),
        children_next_cursor: None,
        children_has_more: false,
    }
}

fn answer(
    fake: &Fake,
    answer: impl Fn(&TaskHistory) -> HostResult<TaskHistoryReply> + Send + Sync + 'static,
) {
    *fake.history.lock().unwrap() = Some(Arc::new(answer));
}

/// The stored capture of a conversation: status, reason and messages.
async fn stored(conversation: i64) -> Option<(String, Option<String>, Value)> {
    let rows = tasks_store::sql(
        "SELECT status, reason, messages FROM task_conversation_exports WHERE conversation_id = ?1",
    )
    .unwrap()
    .bind(conversation)
    .select()
    .await
    .unwrap();
    rows.first().map(|row| {
        (
            row.try_get(0).unwrap(),
            row.try_get(1).unwrap(),
            serde_json::from_str(&row.try_get::<String>(2).unwrap()).unwrap(),
        )
    })
}

async fn stored_children(conversation: i64) -> Vec<(String, String)> {
    tasks_store::sql(
        "SELECT child_thread_id, status FROM task_conversation_child_exports WHERE conversation_id = ?1
         ORDER BY child_thread_id",
    )
    .unwrap()
    .bind(conversation)
    .select()
    .await
    .unwrap()
    .iter()
    .map(|row| (row.try_get(0).unwrap(), row.try_get(1).unwrap()))
    .collect()
}

fn ids(messages: &Value) -> Vec<String> {
    messages
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["itemId"].as_str().unwrap().to_owned())
        .collect()
}

async fn cancel(fake: &Arc<Fake>, group: &Row) -> HostResult<()> {
    lifecycle::close(
        &fake.host(),
        group.id,
        lifecycle::End::Cancel,
        teardown::Check::Work,
    )
    .await
}

/// Every conversation, the superseded reviewer's included, and each directly delegated child is paged and stored
/// before the destroy; a child Conn lists under another parent is left out, and a child listed twice is read once.
#[laravel::test(app = app)]
async fn task_history_capture_pages_every_conversation_and_its_children_before_the_destroy(
    _app: Application,
) {
    let (group, fake) = waiting("awake").await;
    answer(&fake, |call| {
        Ok(
            match (call.thread_id.as_str(), call.export_cursor.as_deref()) {
                (FIRST, None) => TaskHistoryReply {
                    export_next_cursor: Some("e1".into()),
                    export_has_more: true,
                    children: vec![
                        child("child-a", Some((ENV, FIRST))),
                        child("child-other", Some((ENV, "another-thread"))),
                    ],
                    children_next_cursor: Some("c1".into()),
                    children_has_more: true,
                    ..page(FIRST, vec![item("m1", "Fix it")])
                },
                (FIRST, Some("e1")) => {
                    assert_eq!(call.children_cursor.as_deref(), Some("c1"));
                    TaskHistoryReply {
                        children: vec![child("child-a", Some((ENV, FIRST)))],
                        ..page(FIRST, vec![item("m2", "Done")])
                    }
                }
                ("child-a", None) => {
                    assert!(
                        !call.include_children,
                        "children are captured one level deep"
                    );
                    TaskHistoryReply {
                        delegated_from: Some(orbit_proto::conn::DelegatedFrom {
                            environment_id: ENV.into(),
                            thread_id: FIRST.into(),
                        }),
                        ..page("child-a", vec![item("c1", "Look")])
                    }
                }
                (REVIEW, None) => page(REVIEW, vec![item("r1", "Approved")]),
                other => panic!("unexpected page {other:?}"),
            },
        )
    });
    cancel(&fake, &group).await.unwrap();

    let calls = fake.calls();
    let last_read = calls.iter().rposition(|c| *c == "task_history").unwrap();
    let destroyed = calls.iter().position(|c| *c == "instance_destroy").unwrap();
    assert!(last_read < destroyed, "{calls:?}");
    let (status, reason, messages) = stored(FIRST_ID).await.unwrap();
    assert_eq!((status.as_str(), reason), ("complete", None));
    assert_eq!(ids(&messages), ["m1", "m2"]);
    assert_eq!(stored(REVIEW_ID).await.unwrap().0, "complete");
    assert_eq!(
        stored_children(FIRST_ID).await,
        [("child-a".to_owned(), "complete".to_owned())]
    );
    let child_reads = fake
        .history_calls
        .lock()
        .unwrap()
        .iter()
        .filter(|call| call.thread_id == "child-a")
        .count();
    assert_eq!(child_reads, 1);
    assert_eq!(calls_of(&fake, "instance_wake"), 0);
}

/// `task:cancel` takes the last usage reading of the current agents before the destroy, as `task:complete` does.
#[laravel::test(app = app)]
async fn task_history_capture_cancel_takes_the_last_usage_reading(_app: Application) {
    let (group, fake) = waiting("awake").await;
    answer(&fake, |call| Ok(page(&call.thread_id, Vec::new())));
    cancel(&fake, &group).await.unwrap();
    assert!(
        fake.metrics_reads.load(Ordering::SeqCst) >= 2,
        "both agents are read"
    );
    assert_eq!(calls_of(&fake, "instance_destroy"), 1);
    assert_eq!(
        tasks::status_of(&tasks::find(group.id).await.unwrap()).unwrap(),
        TaskStatus::Cancelled
    );
}

/// A `task.history` call that fails stores an explicit unavailable capture and never fails or holds up the end.
#[laravel::test(app = app)]
async fn task_history_capture_a_failed_rpc_records_unavailable_and_the_end_goes_on(
    _app: Application,
) {
    let (group, fake) = waiting("awake").await;
    cancel(&fake, &group).await.unwrap();
    assert_eq!(calls_of(&fake, "instance_destroy"), 1);
    for conversation in [FIRST_ID, REVIEW_ID] {
        let (status, reason, messages) = stored(conversation).await.unwrap();
        assert_eq!(status, "incomplete");
        assert_eq!(reason.as_deref(), Some(capture::UNAVAILABLE));
        assert_eq!(messages, json!([]));
    }
    assert_eq!(stored_children(FIRST_ID).await, Vec::new());
}

/// The capture ends at its deadline: a Conn that does not answer leaves each conversation timed out, and the end goes
/// on at once.
#[laravel::test(app = app)]
async fn task_history_capture_stops_at_its_deadline(_app: Application) {
    let (group, fake) = waiting("awake").await;
    answer(&fake, |call| Ok(page(&call.thread_id, Vec::new())));
    *fake.history_delay.lock().unwrap() = Some(Duration::from_secs(30));
    let started = tokio::time::Instant::now();
    capture::snapshot(
        &*fake.host(),
        group.id,
        u64::try_from(INSTANCE).unwrap(),
        started + Duration::from_millis(200),
    )
    .await;
    assert!(started.elapsed() < Duration::from_secs(5));
    for conversation in [FIRST_ID, REVIEW_ID] {
        let (status, reason, _) = stored(conversation).await.unwrap();
        assert_eq!(status, "incomplete");
        assert_eq!(reason.as_deref(), Some(capture::TIMED_OUT));
    }
    // Only the first conversation's first page went out; the deadline had passed before the second.
    assert_eq!(fake.history_calls.lock().unwrap().len(), 1);
    assert_eq!(capture::DEADLINE, Duration::from_secs(60));
}

/// The node returns the export cursor it was given, with no entries, when the next entry fits only an answer without
/// children: the capture asks again for the export alone. A cursor that repeats then too stops as stalled.
#[laravel::test(app = app)]
async fn task_history_capture_retries_a_repeated_cursor_without_children(_app: Application) {
    let (group, fake) = waiting("awake").await;
    answer(&fake, |call| {
        Ok(match (call.thread_id.as_str(), call.include_children) {
            (FIRST, true) if call.children_cursor.is_none() => TaskHistoryReply {
                export_next_cursor: call.export_cursor.clone(),
                export_has_more: true,
                children: vec![child("child-a", Some((ENV, FIRST)))],
                children_next_cursor: Some("c1".into()),
                children_has_more: true,
                ..page(FIRST, Vec::new())
            },
            (FIRST, false) => page(FIRST, vec![item("big", &"x".repeat(1024))]),
            (FIRST, true) => {
                assert!(!call.include_export, "the export is done");
                assert_eq!(call.children_cursor.as_deref(), Some("c1"));
                page(FIRST, Vec::new())
            }
            ("child-a", false) => page("child-a", Vec::new()),
            // The reviewer's export keeps the cursor even without children.
            (REVIEW, _) => TaskHistoryReply {
                export_next_cursor: call.export_cursor.clone(),
                export_has_more: true,
                ..page(REVIEW, Vec::new())
            },
            other => panic!("unexpected page {other:?}"),
        })
    });
    cancel(&fake, &group).await.unwrap();
    let first: Vec<TaskHistory> = fake
        .history_calls
        .lock()
        .unwrap()
        .iter()
        .filter(|call| call.thread_id == FIRST)
        .cloned()
        .collect();
    assert_eq!(first.len(), 3, "{first:?}");
    assert!(first[0].include_children);
    assert!(
        !first[1].include_children,
        "the repeated cursor is asked again without children"
    );
    assert!(first[1].include_export);
    assert_eq!(
        first[1].export_cursor, None,
        "the same cursor is asked again"
    );
    assert!(
        first[2].include_children,
        "the children go on after the retry"
    );
    assert_eq!(stored_children(FIRST_ID).await.len(), 1);
    let (status, _, messages) = stored(FIRST_ID).await.unwrap();
    assert_eq!(status, "complete");
    assert_eq!(ids(&messages), ["big"]);
    let (status, reason, _) = stored(REVIEW_ID).await.unwrap();
    assert_eq!(status, "incomplete");
    assert_eq!(reason.as_deref(), Some(capture::STALLED));
}

/// A child without a parent, under another environment, naming the conversation itself, or whose export names another
/// parent, is never stored; an answer for another thread is malformed.
#[laravel::test(app = app)]
async fn task_history_capture_leaves_out_children_with_a_malformed_identity(_app: Application) {
    let (group, fake) = waiting("awake").await;
    answer(&fake, |call| {
        Ok(match call.thread_id.as_str() {
            FIRST => TaskHistoryReply {
                children: vec![
                    child("orphan", None),
                    child("elsewhere", Some(("env-2", FIRST))),
                    child(FIRST, Some((ENV, FIRST))),
                    child("", Some((ENV, FIRST))),
                    child("impostor", Some((ENV, FIRST))),
                    child("good", Some((ENV, FIRST))),
                ],
                ..page(FIRST, vec![item("m1", "Fix it")])
            },
            "impostor" => TaskHistoryReply {
                delegated_from: Some(orbit_proto::conn::DelegatedFrom {
                    environment_id: ENV.into(),
                    thread_id: "someone-else".into(),
                }),
                ..page("impostor", vec![item("i1", "secret")])
            },
            "good" => page("good", vec![item("g1", "ok")]),
            REVIEW => page("not-the-review", Vec::new()),
            other => panic!("unexpected thread {other}"),
        })
    });
    cancel(&fake, &group).await.unwrap();
    assert_eq!(
        stored_children(FIRST_ID).await,
        [("good".to_owned(), "complete".to_owned())]
    );
    let threads: Vec<String> = fake
        .history_calls
        .lock()
        .unwrap()
        .iter()
        .map(|call| call.thread_id.clone())
        .collect();
    for never in ["orphan", "elsewhere", ""] {
        assert!(
            !threads.iter().any(|t| t == never),
            "{never:?} in {threads:?}"
        );
    }
    // The impostor's export was left out, so the conversation is not complete and a retry reads it again.
    let (status, reason, _) = stored(FIRST_ID).await.unwrap();
    assert_eq!(status, "incomplete");
    assert_eq!(reason.as_deref(), Some(capture::CHILDREN_INCOMPLETE));
    let (status, reason, _) = stored(REVIEW_ID).await.unwrap();
    assert_eq!(status, "incomplete");
    assert_eq!(reason.as_deref(), Some(capture::MALFORMED));
}

/// A complete capture is protected from partial and disjoint recaptures, including child writes;
/// an incomplete capture gives way to a complete one.
#[laravel::test(app = app)]
async fn task_history_capture_never_replaces_a_complete_capture_with_a_lesser_one(
    _app: Application,
) {
    let (group, fake) = waiting("awake").await;
    let kept = Export {
        messages: r#"[{"itemId":"kept"}]"#,
        tool_activity: "{}",
        capture: Capture::COMPLETE,
    };
    store_export(FIRST_ID, kept).await.unwrap();
    store_child_export(FIRST_ID, ENV, "child-a", kept)
        .await
        .unwrap();
    let omitted = json!({});
    let lesser = Export {
        messages: "[]",
        tool_activity: "{}",
        capture: Capture {
            envelope_version: 1,
            status: TaskHistoryStatus::Incomplete,
            reason: Some(capture::UNAVAILABLE),
            omitted: Some(&omitted),
        },
    };
    assert!(!store_export(FIRST_ID, lesser).await.unwrap());
    assert!(
        !store_child_export(FIRST_ID, ENV, "child-a", lesser)
            .await
            .unwrap()
    );
    assert!(
        !store_export(
            FIRST_ID,
            Export {
                messages: "[1,2,3]",
                ..kept
            }
        )
        .await
        .unwrap(),
        "a disjoint capture must not erase saved turns"
    );
    // The reviewer's earlier attempt failed; the next capture completes it.
    assert!(store_export(REVIEW_ID, lesser).await.unwrap());

    answer(&fake, |call| {
        Ok(page(&call.thread_id, vec![item("r1", "Approved")]))
    });
    cancel(&fake, &group).await.unwrap();
    let (status, _, messages) = stored(FIRST_ID).await.unwrap();
    assert_eq!(status, "complete");
    assert_eq!(messages, json!([{"itemId": "kept"}]));
    let (status, _, messages) = stored(REVIEW_ID).await.unwrap();
    assert_eq!(status, "complete");
    assert_eq!(ids(&messages), ["r1"]);
}

/// Once its task is archived, the database refuses a capture's writes, and the capture of an archived task reads
/// nothing.
#[laravel::test(app = app)]
async fn task_history_capture_is_refused_after_the_archive(_app: Application) {
    let (group, fake) = waiting("awake").await;
    tasks_store::sql("UPDATE tasks SET status = 'cancelled', archived_at = '2026-12-18 10:00:00+00:00' WHERE id = ?1")
        .unwrap()
        .bind(group.id)
        .statement()
        .await
        .unwrap();
    let export = Export {
        messages: "[]",
        tool_activity: "{}",
        capture: Capture::COMPLETE,
    };
    assert_eq!(
        store_export(FIRST_ID, export).await.unwrap_err().code,
        "tasks.archived"
    );
    assert_eq!(
        store_child_export(FIRST_ID, ENV, "child", export)
            .await
            .unwrap_err()
            .code,
        "tasks.archived"
    );
    answer(&fake, |call| Ok(page(&call.thread_id, Vec::new())));
    let archived = tasks::find(group.id).await.unwrap();
    capture::snapshot(
        &*fake.host(),
        archived.id,
        u64::try_from(INSTANCE).unwrap(),
        tokio::time::Instant::now() + capture::DEADLINE,
    )
    .await;
    assert_eq!(calls_of(&fake, "task_history"), 0);
    assert!(stored(FIRST_ID).await.is_none());
}

/// A sleeping task instance is never woken for the capture or the usage reading: a forced end reads nothing of it.
#[laravel::test(app = app)]
async fn task_history_capture_skips_a_sleeping_task_instance_without_a_wake(_app: Application) {
    let (group, fake) = waiting("asleep").await;
    answer(&fake, |call| Ok(page(&call.thread_id, Vec::new())));
    lifecycle::close(
        &fake.host(),
        group.id,
        lifecycle::End::Cancel,
        teardown::Check::Skip,
    )
    .await
    .unwrap();
    assert_eq!(calls_of(&fake, "instance_wake"), 0);
    assert_eq!(calls_of(&fake, "task_history"), 0);
    assert_eq!(fake.metrics_reads.load(Ordering::SeqCst), 0);
    assert_eq!(calls_of(&fake, "instance_destroy"), 1);
    assert!(stored(FIRST_ID).await.is_none());
}

/// Retrying a failed destroy refreshes every attempt without losing history when Conn no longer answers.
#[laravel::test(app = app)]
async fn task_history_capture_survives_a_failed_destroy_and_its_retry(_app: Application) {
    let (group, fake) = waiting("awake").await;
    answer(&fake, |call| {
        Ok(match call.thread_id.as_str() {
            FIRST => page(FIRST, vec![item("m1", "Fix it")]),
            _ => TaskHistoryReply {
                status: TaskHistoryStatus::Incomplete,
                reason: Some(
                    "item_too_large: an exported entry exceeds the reply budget by itself".into(),
                ),
                oversized_items: vec!["huge".into()],
                ..page(REVIEW, vec![item("r1", "Approved")])
            },
        })
    });
    *fake.destroy_refusal.lock().unwrap() = Some(Refusal::conflict(
        "instance.destroy_failed",
        "The container is still there.",
    ));
    assert_eq!(
        cancel(&fake, &group).await.unwrap_err().code,
        "instance.destroy_failed"
    );
    assert_eq!(stored(FIRST_ID).await.unwrap().0, "complete");
    let (status, reason, _) = stored(REVIEW_ID).await.unwrap();
    assert_eq!(status, "incomplete");
    assert!(reason.unwrap().starts_with("item_too_large"));

    // The retry: Conn no longer answers.
    *fake.destroy_refusal.lock().unwrap() = None;
    *fake.history.lock().unwrap() = None;
    fake.history_calls.lock().unwrap().clear();
    cancel(&fake, &group).await.unwrap();
    let retried: Vec<String> = fake
        .history_calls
        .lock()
        .unwrap()
        .iter()
        .map(|call| call.thread_id.clone())
        .collect();
    assert_eq!(
        retried,
        [REVIEW, FIRST],
        "each attempt may have gained turns"
    );
    let (status, _, messages) = stored(FIRST_ID).await.unwrap();
    assert_eq!(status, "complete");
    assert_eq!(ids(&messages), ["m1"]);
    let (status, reason, messages) = stored(REVIEW_ID).await.unwrap();
    assert_eq!(status, "incomplete");
    assert!(
        reason.unwrap().starts_with("item_too_large"),
        "the fuller capture is kept"
    );
    assert_eq!(ids(&messages), ["r1"]);
    assert_eq!(
        tasks::status_of(&tasks::find(group.id).await.unwrap()).unwrap(),
        TaskStatus::Cancelled
    );
}

/// A thread that never stops paging ends at the page limit, stored as incomplete with what was read.
#[laravel::test(app = app)]
async fn task_history_capture_stops_at_the_page_limit(_app: Application) {
    let (group, fake) = waiting("awake").await;
    answer(&fake, |call| {
        let n = call
            .export_cursor
            .as_deref()
            .map_or(0, |cursor| cursor.parse::<usize>().unwrap());
        Ok(TaskHistoryReply {
            export_next_cursor: Some((n + 1).to_string()),
            export_has_more: true,
            ..page(&call.thread_id, vec![item(&format!("m{n}"), "more")])
        })
    });
    cancel(&fake, &group).await.unwrap();
    let (status, reason, messages) = stored(FIRST_ID).await.unwrap();
    assert_eq!(status, "incomplete");
    assert_eq!(reason.as_deref(), Some(capture::PAGE_LIMIT));
    assert_eq!(messages.as_array().unwrap().len(), capture::MAX_PAGES);
}

/// `task:complete` confirmed live on GitHub (its merged webhook never arrived) captures every conversation before the
/// destroy, as an end after the webhook does, and leaves the archive boundary alone: completion never archives.
#[laravel::test(app = app)]
async fn task_history_capture_runs_before_a_live_confirmed_completion_and_never_archives(
    _app: Application,
) {
    let (group, fake) = waiting("awake").await;
    answer(&fake, |call| {
        Ok(page(&call.thread_id, vec![item("m1", "Done")]))
    });
    let queue: Arc<MergeQueue> = laravel::container::resolve::<MergeQueue>()
        .await
        .unwrap()
        .into();
    *queue.state.lock().unwrap() = Some(Ok(orbit_extension::task_merge::PullRequestState::Merged(
        orbit_extension::task_merge::MergedPullRequest {
            base_branch: "main".into(),
            head: Some(commit(HEAD)),
            merged_at: Utc::now(),
            merge_commit_sha: None,
        },
    )));
    lifecycle::end(
        fake.host(),
        group.id,
        lifecycle::End::Complete,
        teardown::EndInput::default(),
    )
    .await
    .unwrap();
    let ids: Vec<Uuid> = fake
        .operations
        .lock()
        .unwrap()
        .iter()
        .map(|run| run.facts.id)
        .collect();
    for id in ids {
        fake.settle(id).await;
    }

    let calls = fake.calls();
    let last_read = calls.iter().rposition(|c| *c == "task_history").unwrap();
    let destroyed = calls.iter().position(|c| *c == "instance_destroy").unwrap();
    assert!(last_read < destroyed, "{calls:?}");
    assert_eq!(calls_of(&fake, "instance_wake"), 0);
    assert_eq!(stored(FIRST_ID).await.unwrap().0, "complete");
    assert_eq!(stored(REVIEW_ID).await.unwrap().0, "complete");
    let row = tasks::find(group.id).await.unwrap();
    assert_eq!(tasks::status_of(&row).unwrap(), TaskStatus::Completed);
    assert!(row.merged_at.is_some());
    assert!(row.archived_at.is_none());
}

async fn park(fake: &Arc<Fake>, task: i64) {
    assert!(crate::park::consider(&fake.host(), task).await.unwrap());
    assert_eq!(fake.power(), "asleep");
}

fn turns(fake: &Fake, count: usize) {
    answer(fake, move |call| {
        let items = (1..=count)
            .map(|id| item(&format!("m{id}"), "Turn"))
            .collect();
        let mut reply = page(&call.thread_id, items);
        if call.thread_id == FIRST {
            reply.children.push(child("child-a", Some((ENV, FIRST))));
        }
        Ok(reply)
    });
}

#[laravel::test(app = app)]
async fn task_history_capture_park_capture_survives_parked_completion(_app: Application) {
    let (group, fake) = waiting("awake").await;
    turns(&fake, 1);
    park(&fake, group.id).await;
    let calls = fake.calls();
    assert!(
        calls.iter().rposition(|c| *c == "task_history").unwrap()
            < calls
                .iter()
                .position(|c| *c == "instance_sleep_frozen")
                .unwrap()
    );
    tasks_store::sql("UPDATE tasks SET merged_at = ?2 WHERE id = ?1")
        .unwrap()
        .bind(group.id)
        .bind(tasks_store::ts(Utc::now()))
        .statement()
        .await
        .unwrap();
    lifecycle::close(
        &fake.host(),
        group.id,
        lifecycle::End::Complete,
        teardown::Check::Work,
    )
    .await
    .unwrap();
    assert_eq!(calls_of(&fake, "instance_wake"), 0);
    assert_eq!(calls_of(&fake, "task_history"), 3);
    let access = history::authorize(&*fake, &operator()).await.unwrap();
    let view = history::read(access, group.id, &history::Args::default())
        .await
        .unwrap();
    let first = &view["data"]["attempts"][0];
    assert_eq!(ids(&first["history"]["messages"]), ["m1"]);
    assert_eq!(ids(&first["children"][0]["history"]["messages"]), ["m1"]);
}

#[laravel::test(app = app)]
async fn task_history_capture_later_capture_adds_turns_without_duplicates(_app: Application) {
    let (group, fake) = waiting("awake").await;
    for count in 1..=2 {
        turns(&fake, count);
        park(&fake, group.id).await;
        assert_eq!(ids(&stored(FIRST_ID).await.unwrap().2).len(), count);
        *fake.power.lock().unwrap() = "awake";
    }
    turns(&fake, 3);
    cancel(&fake, &group).await.unwrap();
    assert_eq!(ids(&stored(FIRST_ID).await.unwrap().2), ["m1", "m2", "m3"]);
    let children = crate::conversations::child_exports(&[FIRST_ID])
        .await
        .unwrap();
    assert_eq!(children.len(), 1);
    assert_eq!(
        ids(&serde_json::from_str(&children[0].export.messages).unwrap()),
        ["m1", "m2", "m3"]
    );
}

#[laravel::test(app = app)]
async fn task_history_capture_failed_recapture_keeps_park_snapshot(_app: Application) {
    let (group, fake) = waiting("awake").await;
    turns(&fake, 2);
    park(&fake, group.id).await;
    let saved = stored(FIRST_ID).await.unwrap();
    *fake.power.lock().unwrap() = "awake";
    *fake.history.lock().unwrap() = None;
    park(&fake, group.id).await;
    assert_eq!(stored(FIRST_ID).await.unwrap(), saved);
    *fake.power.lock().unwrap() = "awake";
    answer(&fake, |call| {
        Ok(TaskHistoryReply {
            status: TaskHistoryStatus::Incomplete,
            ..page(&call.thread_id, vec![item("m1", &"x".repeat(1024))])
        })
    });
    cancel(&fake, &group).await.unwrap();
    assert_eq!(stored(FIRST_ID).await.unwrap(), saved);
    assert_eq!(stored_children(FIRST_ID).await.len(), 1);
}

#[laravel::test(app = app)]
async fn task_history_capture_failed_park_capture_still_parks(_app: Application) {
    let (group, fake) = waiting("awake").await;
    park(&fake, group.id).await;
    let (status, reason, messages) = stored(FIRST_ID).await.unwrap();
    assert_eq!(status, "incomplete");
    assert_eq!(reason.as_deref(), Some(capture::UNAVAILABLE));
    assert_eq!(messages, json!([]));
    assert!(tasks::find(group.id).await.unwrap().attention.is_none());
}
