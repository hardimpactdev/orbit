//! The task numbers and the other fields a board card shows, over the writes and reads that own them.

use laravel::Application;

use super::list_tests::{page, projects};
use super::*;
use crate::workflow::wake_tests::{HEAD, app, fake};

const READY: &str = "**Problem:**\n- It is broken.\n\n**Expected outcome:**\n- It works.\n\n**Guardrails:**\n- Must hold: nothing else changes.";

fn body(project: i64) -> Value {
    json!({"project_id": project, "title": "Work", "brief": READY,
           "objectives": [crate::objective::review("test", "Verify")]})
}

async fn created(project: i64) -> i64 {
    create(None, &body(project)).await.unwrap()["id"]
        .as_i64()
        .unwrap()
}

async fn run(statement: &'static str) {
    store::sql(statement).unwrap().statement().await.unwrap();
}

async fn number(id: i64) -> Option<i64> {
    find(id).await.unwrap().number
}

#[laravel::test(app = app)]
async fn each_project_counts_its_tasks_and_never_repeats_a_number(_app: Application) {
    projects().await;
    for expected in 1..=3 {
        for project in [1, 2] {
            assert_eq!(number(created(project).await).await, Some(expected));
        }
    }
    // A failed create takes no number.
    let failed = Box::pin(transaction::<()>(async {
        assert_eq!(number(created(1).await).await, Some(4));
        Err(crate::validation("fails after the insert"))
    }))
    .await;
    assert!(failed.is_err());
    let newest = created(1).await;
    assert_eq!(number(newest).await, Some(4));
    // Deleting the newest task does not free its number, whatever ID the next one gets.
    run("UPDATE tasks SET status = 'todo' WHERE project_id = 1 AND number = 4").await;
    destroy(newest).await.unwrap();
    assert_eq!(number(created(1).await).await, Some(5));
    // A historical child uses none up.
    run("INSERT INTO tasks (project_id, parent_id, position, title, brief, status, created_at, updated_at)
         SELECT project_id, id, 1, 's', 's', 'completed', created_at, updated_at FROM tasks WHERE project_id = 1 AND number = 1").await;

    let together = futures::future::join_all((0..8).map(|_| created(1))).await;
    let mut numbers = Vec::new();
    for id in together {
        numbers.push(number(id).await.unwrap());
    }
    numbers.sort_unstable();
    assert_eq!(numbers, (6..14).collect::<Vec<_>>());
}

/// HTTP and MCP share `create`, and the routine and the base branch repairs share `create_ready`.
#[laravel::test(app = app)]
async fn every_create_path_takes_the_next_number(_app: Application) {
    projects().await;
    fake("awake").await;
    let first = created(1).await;
    let ready = create_ready(
        1,
        orbit_extension::task_groups::ReadyTaskGroup {
            title: "Repair main".into(),
            brief: READY.into(),
            review: "Confirm main is green.",
            items: Vec::new(),
        },
    )
    .await
    .unwrap();
    let annotated = transaction(create_annotator_task(
        1,
        "Notes".into(),
        "Draft.".into(),
        vec![crate::objective::review("test", "Verify")],
        None,
    ))
    .await
    .unwrap();
    for (id, expected) in [(first, 1), (ready, 2), (annotated, 3)] {
        assert_eq!(number(id).await, Some(expected));
    }
}

#[laravel::test(app = app)]
#[expect(
    clippy::disallowed_methods,
    reason = "migration tests need the SQLite transaction handle and run without a Hub lock map"
)]
async fn the_migration_numbers_existing_tasks_in_creation_order(_app: Application) {
    projects().await;
    // Text order would put every `T` time after every time with a space on the same day.
    run("INSERT INTO tasks (id, project_id, parent_id, position, title, brief, status, ready_at, created_at, updated_at) VALUES
        (1, 1, NULL, NULL, 't', 'b', 'todo', '2026-12-02 09:00:00+00:00', '2026-12-01 12:00:00.5+00:00', 'u'),
        (2, 1, NULL, NULL, 't', 'b', 'backlog', NULL, '2026-12-01T09:00:00Z', 'u'),
        (3, 1, 1, 1, 's', 'b', 'done', NULL, '2026-12-01T08:00:00Z', 'u'),
        (4, 2, NULL, NULL, 't', 'b', 'backlog', NULL, '2026-12-01T10:00:00Z', 'u'),
        (6, 1, NULL, NULL, 't', 'b', 'backlog', NULL, '2026-12-01T12:00:00.500Z', 'u'),
        (5, 1, NULL, NULL, 't', 'b', 'backlog', NULL, '2026-12-01T14:00:00.5+02:00', 'u'),
        (7, 1, NULL, NULL, 't', 'b', 'backlog', NULL, '2026-12-01 10:00:00+00:00', 'u')").await;
    laravel::db::transaction(async |tx| crate::number_migration::backfill(tx).await)
        .await
        .unwrap();
    let rows = store::sql("SELECT id, number, todo_since IS ready_at FROM tasks ORDER BY id")
        .unwrap()
        .select()
        .await
        .unwrap();
    let numbers: Vec<(i64, Option<i64>)> = rows
        .iter()
        .map(|row| {
            assert!(row.try_get::<bool>(2).unwrap());
            (row.try_get(0).unwrap(), row.try_get(1).unwrap())
        })
        .collect();
    assert_eq!(
        numbers,
        [
            (1, Some(3)),
            (2, Some(1)),
            (3, None),
            (4, Some(1)),
            (5, Some(4)),
            (6, Some(5)),
            (7, Some(2)),
        ]
    );
    // New tasks go on from there.
    assert_eq!(number(created(1).await).await, Some(6));
    assert_eq!(number(created(2).await).await, Some(2));
}

#[laravel::test(app = app)]
async fn todo_since_is_the_last_entry_to_todo_and_merged_at_the_merge(_app: Application) {
    projects().await;
    fake("awake").await;
    let blocker = created(1).await;
    let id = created(1).await;
    let shown = show(id).await.unwrap();
    assert_eq!(shown["todo_since"], Value::Null);
    assert_eq!(shown["merged_at"], Value::Null);
    // The blocker holds the start in the queue, so the task stays editable.
    let first = update(id, &json!({"blocked_by": [blocker], "status": "todo"}))
        .await
        .unwrap();
    assert!(first["todo_since"].is_string());
    assert_eq!(first["todo_since"], first["ready_at"]);
    let back = update(id, &json!({"status": "backlog"})).await.unwrap();
    assert_eq!(back["todo_since"], first["todo_since"]);
    let again = update(id, &json!({"status": "todo"})).await.unwrap();
    assert_ne!(again["todo_since"], first["todo_since"]);
    assert_eq!(again["ready_at"], first["ready_at"]);
    let edited = update(id, &json!({"title": "Edited"})).await.unwrap();
    assert_eq!(edited["todo_since"], again["todo_since"]);

    // A capacity wait, the start, a retried start's flag and a later round move neither time.
    let now = Utc::now();
    transaction(async { Ok(store::reserve_queued(id).await?) })
        .await
        .unwrap();
    store::wait_linux_capacity(
        id,
        orbit_extension::INSTANCE_TASK_CAPACITY_REACHED,
        "Queued",
        now,
    )
    .await
    .unwrap();
    store::flag(id, crate::model::AttentionReason::StartFailed, None, now)
        .await
        .unwrap();
    store::clear(id, now).await.unwrap();
    assert_eq!(show(id).await.unwrap()["todo_since"], again["todo_since"]);
    store::provisioned(id, 41, now).await.unwrap();
    let started = show(id).await.unwrap()["started_at"].clone();
    for status in [
        TaskStatus::Reviewing,
        TaskStatus::WaitingForReview,
        TaskStatus::Running,
    ] {
        crate::workflow::store::progress(id, status).await.unwrap();
    }
    let running = show(id).await.unwrap();
    assert_eq!(running["started_at"], started);
    assert_eq!(running["todo_since"], again["todo_since"]);

    // Cleanup ends the task long after its merge.
    run("UPDATE tasks SET merged_at = '2026-12-01 10:00:00+00:00' WHERE number = 2").await;
    store::end(id, TaskStatus::Completed, Utc::now())
        .await
        .unwrap();
    let done = show(id).await.unwrap();
    assert_eq!(done["merged_at"], "2026-12-01T10:00:00Z");
    assert_ne!(done["ended_at"], done["merged_at"]);
    assert_eq!(done["todo_since"], again["todo_since"]);
}

async fn publication(task: i64, repository: &str, number: i64) {
    store::sql("INSERT INTO task_publications (task_id, pull_request) VALUES (?1, ?2)")
        .unwrap()
        .bind(task)
        .bind(
            json!({"number": number, "commit": HEAD,
                   "url": format!("https://github.com/{repository}/pull/{number}")})
            .to_string(),
        )
        .statement()
        .await
        .unwrap();
}

#[laravel::test(app = app)]
async fn the_linked_pull_request_shows_only_its_own_observation(_app: Application) {
    projects().await;
    run("INSERT INTO pr_sources (project_id, repository_id, repository) VALUES (1, 500, 'Acme/Shop')")
        .await;
    // #7 belongs to another repository under the same number, #9 to the repository the Project had before.
    run("INSERT INTO pull_requests (project_id, repository_id, number, url, state, checks_state, additions, deletions) VALUES
        (1, 500, 1, 'https://github.com/Acme/Shop/pull/1', 'open', 'pending', 12, 3),
        (1, 500, 2, 'https://github.com/acme/shop/pull/2', 'merged', 'failing', 0, 0),
        (1, 500, 3, 'https://github.com/acme/shop/pull/3', 'closed', 'passing', 1, 0),
        (1, 500, 4, 'https://github.com/acme/shop/pull/4', 'open', NULL, 5, 5),
        (1, 500, 5, 'https://github.com/acme/shop/pull/5', 'open', 'passing', 5, 5),
        (1, 500, 7, 'https://github.com/acme/other/pull/7', 'open', 'passing', 9, 9),
        (1, 400, 9, 'https://github.com/acme/shop/pull/9', 'open', 'passing', 9, 9)").await;
    let diff =
        |additions: i64, deletions: i64| json!({"additions": additions, "deletions": deletions});
    for (pull, state, checks, lines) in [
        (1, json!("open"), json!("pending"), diff(12, 3)),
        (2, json!("merged"), json!("failing"), diff(0, 0)),
        (3, json!("closed"), json!("passing"), diff(1, 0)),
        (4, json!("open"), Value::Null, diff(5, 5)),
        // The recorded merge is ahead of the observation.
        (5, json!("merged"), json!("passing"), diff(5, 5)),
        // No observation, another repository and an earlier repository.
        (6, Value::Null, Value::Null, Value::Null),
        (7, Value::Null, Value::Null, Value::Null),
        (9, Value::Null, Value::Null, Value::Null),
    ] {
        let id = created(1).await;
        publication(id, "acme/shop", pull).await;
        if pull == 5 {
            store::sql("UPDATE tasks SET merged_at = '2026-12-01 10:00:00+00:00' WHERE id = ?1")
                .unwrap()
                .bind(id)
                .statement()
                .await
                .unwrap();
        }
        let shown = show(id).await.unwrap();
        let draft = if state.is_null() {
            Value::Null
        } else {
            json!(false)
        };
        // Nothing read the merge queue here, so it is known only for an ended pull request.
        let queued = if state == "open" {
            Value::Null
        } else {
            draft.clone()
        };
        assert_eq!(
            shown["pull_request"],
            json!({"number": pull, "url": format!("https://github.com/acme/shop/pull/{pull}"),
                   "commit": HEAD, "state": state, "checks": checks,
                   "is_draft": draft, "in_merge_queue": queued})
        );
        assert_eq!(shown["line_diff"], lines, "#{pull}");
    }
    // Another Project's observation of the same pull request is not this Project's.
    let other = created(2).await;
    publication(other, "acme/shop", 1).await;
    let shown = show(other).await.unwrap();
    assert_eq!(shown["pull_request"]["number"], 1);
    assert_eq!(shown["pull_request"]["state"], Value::Null);
    let none = show(created(1).await).await.unwrap();
    assert_eq!(none["pull_request"], Value::Null);
    assert_eq!(none["line_diff"], Value::Null);
}

/// The observer updates the source only after a switch, and a failed sync leaves it on the old repository.
#[laravel::test(app = app)]
async fn a_switched_repository_hides_the_old_observation_at_once(_app: Application) {
    projects().await;
    run("INSERT INTO pr_sources (project_id, repository_id, repository) VALUES (1, 500, 'acme/shop')").await;
    run("INSERT INTO pull_requests (project_id, repository_id, number, url, state, checks_state, additions, deletions) VALUES
        (1, 500, 1, 'https://github.com/acme/shop/pull/1', 'closed', 'failing', 12, 3),
        (1, 500, 2, 'https://github.com/acme/shop/pull/2', 'open', 'passing', 4, 0)").await;
    let mut tasks = Vec::new();
    for pull in [1, 2] {
        let id = created(1).await;
        publication(id, "acme/shop", pull).await;
        tasks.push(id);
    }
    run("UPDATE tasks SET merged_at = '2026-12-01 10:00:00+00:00' WHERE number = 2").await;
    let before = show(tasks[0]).await.unwrap();
    assert_eq!(before["pull_request"]["state"], "closed");
    assert_eq!(before["line_diff"]["additions"], 12);

    run("UPDATE projects SET repository_identity = 'github.com/acme/new' WHERE id = 1").await;
    let host = fake("awake").await;
    let reader = Reader {
        host: &*host,
        caller: &orbit_extension::testing::caller("operator"),
    };
    let full = page(reader, json!({})).await;
    let summary = page(reader, json!({"view": "summary"})).await;
    for (index, state) in [(0, Value::Null), (1, json!("merged"))] {
        let show = read(reader, tasks[index]).await.unwrap();
        for shown in [&show, &full["data"][1 - index], &summary["data"][1 - index]] {
            let number = index + 1;
            let ended = if state.is_null() {
                Value::Null
            } else {
                json!(false)
            };
            assert_eq!(
                shown["pull_request"],
                json!({"number": number, "url": format!("https://github.com/acme/shop/pull/{number}"),
                       "commit": HEAD, "state": state, "checks": null,
                       "is_draft": ended, "in_merge_queue": ended})
            );
            assert_eq!(shown["line_diff"], Value::Null);
        }
    }
}

/// `state`, `is_draft` and `in_merge_queue` of each task, which the list, the summary and the task read must agree on.
async fn flags(reader: Reader<'_>, tasks: &[i64]) -> Vec<Value> {
    let full = page(reader, json!({})).await;
    let summary = page(reader, json!({"view": "summary"})).await;
    let mut all = Vec::new();
    for id in tasks {
        let shown = read(reader, *id).await.unwrap()["pull_request"].clone();
        for list in [&full, &summary] {
            let rows = list["data"].as_array().unwrap();
            let row = rows.iter().find(|row| row["id"] == *id).unwrap();
            assert_eq!(row["pull_request"], shown, "task {id}");
        }
        let fields = shown.as_object().unwrap();
        assert!(fields.contains_key("is_draft") && fields.contains_key("in_merge_queue"));
        all.push(json!([
            shown["state"],
            shown["is_draft"],
            shown["in_merge_queue"]
        ]));
    }
    all
}

#[laravel::test(app = app)]
async fn every_read_shows_the_observed_draft_and_merge_queue_state(_app: Application) {
    projects().await;
    run("INSERT INTO pr_sources (project_id, repository_id, repository) VALUES (1, 500, 'acme/shop')").await;
    // #3 was never read, #4 and #5 keep what was known before a failed read. The rows of #6 to #8 are behind.
    run("INSERT INTO pull_requests (project_id, repository_id, number, url, state, checks_state, is_draft, in_merge_queue, merge_queue_error, synced_at) VALUES
        (1, 500, 1, 'https://github.com/acme/shop/pull/1', 'open', 'passing', 1, 0, NULL, '2026-12-02'),
        (1, 500, 2, 'https://github.com/acme/shop/pull/2', 'open', 'pending', 0, 1, NULL, '2026-12-04'),
        (1, 500, 3, 'https://github.com/acme/shop/pull/3', 'open', 'pending', 0, NULL, NULL, '2026-12-02'),
        (1, 500, 4, 'https://github.com/acme/shop/pull/4', 'open', 'passing', 0, 1, 'refused', '2026-12-02'),
        (1, 500, 5, 'https://github.com/acme/shop/pull/5', 'open', 'passing', 1, 0, 'refused', '2026-12-02'),
        (1, 500, 6, 'https://github.com/acme/shop/pull/6', 'merged', 'passing', 1, 1, NULL, '2026-12-02'),
        (1, 500, 7, 'https://github.com/acme/shop/pull/7', 'closed', 'passing', 1, NULL, 'refused', '2026-12-02'),
        (1, 500, 8, 'https://github.com/acme/shop/pull/8', 'open', 'passing', 1, 1, NULL, '2026-12-02')").await;
    let mut tasks = Vec::new();
    // Nothing observed #9 and #10.
    for pull in 1..=10 {
        let id = created(1).await;
        publication(id, "acme/shop", pull).await;
        tasks.push(id);
    }
    run("UPDATE tasks SET merged_at = '2026-12-01 10:00:00+00:00' WHERE number IN (8, 10)").await;
    let host = fake("awake").await;
    let reader = Reader {
        host: &*host,
        caller: &orbit_extension::testing::caller("operator"),
    };
    let mut expected = vec![
        json!(["open", true, false]),
        json!(["open", false, true]),
        json!(["open", false, null]),
        json!(["open", false, null]),
        json!(["open", true, null]),
        json!(["merged", false, false]),
        json!(["closed", false, false]),
        json!(["merged", false, false]),
        json!([null, null, null]),
        json!(["merged", false, false]),
    ];
    assert_eq!(flags(reader, &tasks).await, expected);

    // An error about other pull requests makes no row unknown. A list refused as a whole does, for the rows read before it.
    run("UPDATE pr_sources SET merge_queue_error = 'left out'").await;
    assert_eq!(flags(reader, &tasks).await, expected);
    run("UPDATE pr_sources SET merge_queue_refused_at = '2026-12-03'").await;
    expected[0] = json!(["open", true, null]);
    assert_eq!(flags(reader, &tasks).await, expected);
}

#[laravel::test(app = app)]
async fn a_switched_repository_shares_no_draft_or_merge_queue_state(_app: Application) {
    projects().await;
    run("INSERT INTO pr_sources (project_id, repository_id, repository) VALUES (1, 500, 'acme/shop')").await;
    run("INSERT INTO pull_requests (project_id, repository_id, number, url, state, is_draft, in_merge_queue) VALUES
        (1, 500, 1, 'https://github.com/acme/shop/pull/1', 'open', 1, 1)").await;
    let old = created(1).await;
    publication(old, "acme/shop", 1).await;
    let new = created(1).await;
    publication(new, "acme/new", 1).await;
    let host = fake("awake").await;
    let reader = Reader {
        host: &*host,
        caller: &orbit_extension::testing::caller("operator"),
    };
    let unknown = json!([null, null, null]);
    let read = async || flags(reader, &[old, new]).await;
    assert_eq!(read().await, [json!(["open", true, true]), unknown.clone()]);

    // The source still names the old repository.
    run("UPDATE projects SET repository_identity = 'github.com/acme/new' WHERE id = 1").await;
    assert_eq!(read().await, [unknown.clone(), unknown.clone()]);

    // The new repository's own #1 is observed, and the old row is still there.
    run("UPDATE pr_sources SET repository_id = 600, repository = 'acme/new' WHERE project_id = 1")
        .await;
    assert_eq!(read().await, [unknown.clone(), unknown.clone()]);
    run("INSERT INTO pull_requests (project_id, repository_id, number, url, state, is_draft, in_merge_queue) VALUES
        (1, 600, 1, 'https://github.com/acme/new/pull/1', 'open', 0, 0)").await;
    assert_eq!(read().await, [unknown, json!(["open", false, false])]);
}

/// 1237 tokens, with 600 cached input tokens inside the 1000.
fn usage(missing: u64) -> String {
    json!({"threadId": "t", "models": [], "turnsWithoutUsage": missing, "costUsd": null, "costSource": "unreported",
        "totals": {"inputTokens": 1000, "cachedInputTokens": 600, "cacheCreationTokens": 100, "outputTokens": 200,
            "reasoningTokens": 50, "otherInputTokens": 30, "otherOutputTokens": 7, "turns": 2}})
    .to_string()
}

/// Usage of a conversation whose first turn has reported nothing yet.
fn unstarted() -> String {
    let mut usage: Value = serde_json::from_str(&usage(1)).unwrap();
    for (_, count) in usage["totals"].as_object_mut().unwrap() {
        *count = json!(0);
    }
    usage.to_string()
}

async fn agent(task: i64, role: &str, own: Option<String>, conversations: &[Option<String>]) {
    let agent: i64 = store::sql(
        "INSERT INTO task_agents (task_id, scope_id, role, scope, provider, model, effort, state, created_at, usage)
         VALUES (?1, ?1, ?2, 'per_task_group', 'codex', 'm', 'high', 'done', 't0', ?3) RETURNING id",
    )
    .unwrap()
    .bind(task)
    .bind(role)
    .bind(own)
    .scalar()
    .await
    .unwrap()
    .unwrap();
    for (index, usage) in conversations.iter().enumerate() {
        store::sql(
            "INSERT INTO task_agent_conversations (agent_id, environment_id, conversation_id, provider, model, usage)
             VALUES (?1, 'env', ?2, 'codex', 'm', ?3)",
        )
        .unwrap()
        .bind(agent)
        .bind(index.to_string())
        .bind(usage.clone())
        .statement()
        .await
        .unwrap();
    }
}

#[laravel::test(app = app)]
async fn a_task_sums_its_known_usage_and_counts_its_objectives(_app: Application) {
    projects().await;
    let id = created(1).await;
    store::reserve_instance(id, "copy").await.unwrap();
    store::provisioned(id, 41, Utc::now()).await.unwrap();
    let shown = show(id).await.unwrap();
    assert_eq!(shown["tokens"], Value::Null);
    assert_eq!(shown["objective_counts"], json!({"checked": 0, "total": 1}));
    agent(
        id,
        "starting",
        Some(unstarted()),
        &[Some(unstarted()), None],
    )
    .await;
    assert_eq!(show(id).await.unwrap()["tokens"], Value::Null);
    // Its kept conversations replace the agent's own snapshot, and an agent without one counts its own.
    agent(
        id,
        "reviewer",
        Some(usage(0)),
        &[Some(usage(0)), Some(unstarted()), Some(usage(0))],
    )
    .await;
    agent(id, "fixer", Some(usage(0)), &[]).await;
    assert_eq!(show(id).await.unwrap()["tokens"], 3 * 1237);

    let mut second = crate::objective::review("second", "Verify too");
    second.position = 2;
    second.checked = true;
    let mut row = find(id).await.unwrap();
    row.objectives.as_mut().unwrap().push(second);
    store::save(&row, Utc::now()).await.unwrap();
    // The end removes the Instance and keeps the recorded values, also in the summary of an ended task.
    store::end(id, TaskStatus::Completed, Utc::now())
        .await
        .unwrap();
    let host = fake("awake").await;
    let reader = Reader {
        host: &*host,
        caller: &orbit_extension::testing::caller("operator"),
    };
    let summary = page(reader, json!({"view": "summary"})).await;
    for shown in [&show(id).await.unwrap(), &summary["data"][0]] {
        assert_eq!(shown["tokens"], 3 * 1237);
        assert_eq!(shown["objective_counts"], json!({"checked": 1, "total": 2}));
    }
    // A task from before objectives has no counts.
    run("UPDATE tasks SET objectives = NULL").await;
    assert_eq!(show(id).await.unwrap()["objective_counts"], Value::Null);
}

/// `tokens` and `line_diff` of task `id`, which the list, the summary and the task read must agree on.
async fn live(reader: Reader<'_>, id: i64) -> [Value; 2] {
    let shown = read(reader, id).await.unwrap();
    let full = page(reader, json!({})).await;
    let summary = page(reader, json!({"view": "summary"})).await;
    for list in [&full, &summary] {
        let rows = list["data"].as_array().unwrap();
        let row = rows.iter().find(|row| row["id"] == id).unwrap();
        for field in ["tokens", "line_diff"] {
            assert_eq!(row[field], shown[field], "{field}");
        }
    }
    ["tokens", "line_diff"].map(|field| shown[field].clone())
}

/// Stores what conversation `thread` of the implementer reported, `minute` minutes into the hour.
async fn reported(thread: i64, minute: u32, usage: Option<String>, lines: (u64, u64)) {
    store::sql(
        "UPDATE task_agent_conversations SET usage = ?2, line_diff = ?3, metrics_updated_at = ?4
         WHERE conversation_id = ?1 AND agent_id = (SELECT id FROM task_agents WHERE role = 'implementer')",
    )
    .unwrap()
    .bind(thread.to_string())
    .bind(usage)
    .bind(
        json!({"threadId": "t", "turns": 0, "files": 1, "additions": lines.0, "deletions": lines.1})
            .to_string(),
    )
    .bind(format!("2026-12-02 10:{minute:02}:00+00:00"))
    .statement()
    .await
    .unwrap();
}

#[laravel::test(app = app)]
async fn a_running_task_shows_its_live_tokens_and_lines_until_its_pull_request_is_observed(
    _app: Application,
) {
    projects().await;
    let host = fake("awake").await;
    let reader = Reader {
        host: &*host,
        caller: &orbit_extension::testing::caller("operator"),
    };
    let id = created(1).await;
    store::reserve_instance(id, "copy").await.unwrap();
    store::provisioned(id, 41, Utc::now()).await.unwrap();
    let lines =
        |additions: u64, deletions: u64| json!({"additions": additions, "deletions": deletions});
    agent(id, "implementer", None, &[None, None]).await;
    assert_eq!(live(reader, id).await, [Value::Null, Value::Null]);
    // Nothing changed in the checkout yet: null, never 0.
    reported(0, 1, Some(usage(0)), (0, 0)).await;
    assert_eq!(live(reader, id).await, [json!(1237), Value::Null]);
    reported(0, 2, Some(usage(0)), (0, 4)).await;
    assert_eq!(live(reader, id).await, [json!(1237), lines(0, 4)]);
    // A follow-up turn starts in the same conversation: its own usage is missing, what is known stays.
    reported(0, 3, Some(usage(1)), (7, 4)).await;
    assert_eq!(live(reader, id).await, [json!(1237), lines(7, 4)]);
    // A new conversation adds its tokens. Both read the same checkout, so its lines replace the earlier ones.
    reported(1, 4, Some(unstarted()), (8, 4)).await;
    assert_eq!(live(reader, id).await, [json!(1237), lines(8, 4)]);
    reported(1, 5, Some(usage(0)), (9, 4)).await;
    assert_eq!(live(reader, id).await, [json!(2 * 1237), lines(9, 4)]);
    // The newest reading decides, also in the older conversation. A reviewer's changes nothing.
    reported(0, 6, Some(usage(0)), (10, 4)).await;
    agent(id, "reviewer", None, &[Some(usage(1))]).await;
    run(
        "UPDATE task_agent_conversations SET metrics_updated_at = '2026-12-02 11:00:00+00:00',
         line_diff = '{\"threadId\":\"t\",\"turns\":0,\"files\":0,\"additions\":0,\"deletions\":0}'
         WHERE agent_id = (SELECT id FROM task_agents WHERE role = 'reviewer')",
    )
    .await;
    assert_eq!(live(reader, id).await, [json!(3 * 1237), lines(10, 4)]);

    // The published pull request counts from its first observation in the Project's current repository on.
    publication(id, "acme/shop", 1).await;
    run("INSERT INTO pr_sources (project_id, repository_id, repository) VALUES (1, 500, 'acme/shop')").await;
    run("INSERT INTO pull_requests (project_id, repository_id, number, url, state, additions, deletions) VALUES
        (1, 500, 2, 'https://github.com/acme/shop/pull/2', 'open', 90, 90),
        (1, 400, 1, 'https://github.com/acme/shop/pull/1', 'open', 91, 91)").await;
    assert_eq!(live(reader, id).await, [json!(3 * 1237), lines(10, 4)]);
    run("INSERT INTO pull_requests (project_id, repository_id, number, url, state, additions, deletions, is_draft, in_merge_queue)
         VALUES (1, 500, 1, 'https://github.com/acme/shop/pull/1', 'open', 12, 3, 1, 0)").await;
    assert_eq!(live(reader, id).await, [json!(3 * 1237), lines(12, 3)]);
    assert_eq!(
        flags(reader, &[id]).await,
        [json!(["open", true, false])],
        "the pull request keeps its draft and queue state"
    );
    // An observed empty diff is known, and later work in the checkout does not replace it.
    run("UPDATE pull_requests SET additions = 0, deletions = 0 WHERE number = 1").await;
    reported(1, 7, Some(usage(0)), (50, 5)).await;
    assert_eq!(live(reader, id).await, [json!(3 * 1237), lines(0, 0)]);
}

/// `pull-request:list` names the publishing task of each entry through this read.
#[laravel::test(app = app)]
async fn a_pull_request_names_the_task_that_published_it(_app: Application) {
    use orbit_extension::task_pull_requests::{PullRequestRef, TaskPullRequests as _};

    projects().await;
    fake("awake").await;
    run("UPDATE projects SET code = 'SHO' WHERE id = 1").await;
    let mut tasks = Vec::new();
    // #1 has two tasks, #3 is another repository's, #4 is another Project's.
    for (project, repository, pull) in [
        (1, "acme/shop", 1),
        (1, "Acme/Shop", 1),
        (1, "acme/shop", 2),
        (1, "acme/other", 3),
        (2, "acme/shop", 4),
    ] {
        let id = created(project).await;
        publication(id, repository, pull).await;
        tasks.push(id);
    }
    agent(tasks[0], "implementer", None, &[Some(usage(0))]).await;
    agent(
        tasks[1],
        "implementer",
        Some(usage(0)),
        &[Some(usage(0)), Some(usage(0))],
    )
    .await;
    agent(tasks[1], "reviewer", Some(usage(0)), &[]).await;
    agent(tasks[2], "implementer", Some(unstarted()), &[]).await;
    store::end(tasks[1], TaskStatus::Completed, Utc::now())
        .await
        .unwrap();
    run("UPDATE tasks SET archived_at = ended_at").await;

    let wanted = |pull: i64| PullRequestRef {
        project: 1,
        url: format!("https://github.com/acme/shop/pull/{pull}"),
    };
    let read = async || {
        crate::merged::PullRequests
            .published_by((1..=5).map(wanted).collect())
            .await
            .unwrap()
    };
    // The extension is off.
    assert_eq!(read().await, vec![None; 5]);
    run("INSERT INTO extension_switches (slug, enabled_at) VALUES ('tasks', 't')").await;
    let named = read().await;
    let first = named[0].as_ref().unwrap();
    let card = show(tasks[1]).await.unwrap();
    assert_eq!((first.id, first.number), (tasks[1], 2));
    assert_eq!(first.project_code, "SHO");
    assert_eq!(first.tokens, Some(3 * 1237));
    assert_eq!(json!(first.tokens), card["tokens"]);
    let second = named[1].as_ref().unwrap();
    assert_eq!((second.id, second.tokens), (tasks[2], None));
    assert_eq!(named[2..], [None, None, None]);
}
