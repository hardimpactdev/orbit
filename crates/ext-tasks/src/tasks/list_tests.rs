use super::*;
use crate::workflow::wake_tests::{HEAD, INSTANCE, NAME, fake};
use laravel::Application;

pub(super) async fn projects() {
    store::sql(
        "INSERT INTO projects (id, name, slug, code, source_access, repository_identity) VALUES
        (1, 'Demo', 'demo', 'DEM', 'github_app', 'github.com/acme/shop'),
        (2, 'Other', 'other', 'OTH', 'github_app', 'github.com/acme/other')",
    )
    .unwrap()
    .statement()
    .await
    .unwrap();
}

async fn seed(project_id: i64, status: &str, parent: Option<(i64, i64)>, mode: TaskMode) -> i64 {
    let now = "2026-01-01T00:00:00Z".parse::<DateTime<Utc>>().unwrap();
    store::insert(
        &New {
            project_id,
            parent,
            title: "Test",
            brief: "Draft.",
            status,
            objectives: Some(&[crate::objective::review("test", "Verify")]),
            issue: Some(12),
            runner: None,
            mode: Some(mode),
            ready_at: None,
        },
        if parent.is_some() {
            now + chrono::Duration::minutes(1)
        } else {
            now
        },
    )
    .await
    .unwrap()
}

pub(super) async fn page(reader: Reader<'_>, query: Value) -> Value {
    list(
        reader,
        &ListArgs::parse(query.as_object().unwrap()).unwrap(),
    )
    .await
    .unwrap()
}

/// The Hub's observation of the task's pull request `number`, 15 tokens of usage and a time in To do.
async fn observed(task: i64, number: i64) {
    let usage = json!({"threadId": "t", "models": [], "turnsWithoutUsage": 0, "costUsd": null, "costSource": "unreported",
        "totals": {"inputTokens": 10, "cachedInputTokens": 4, "cacheCreationTokens": 0, "outputTokens": 5,
            "reasoningTokens": 0, "otherInputTokens": 0, "otherOutputTokens": 0, "turns": 1}});
    for (statement, bind) in [
        (
            "INSERT OR IGNORE INTO pr_sources (project_id, repository_id, repository)
             SELECT p.id, ?2, substr(p.repository_identity, 12) FROM tasks t JOIN projects p ON p.id = t.project_id WHERE t.id = ?1",
            json!(500),
        ),
        (
            "INSERT INTO pull_requests (project_id, repository_id, number, url, state, checks_state, additions)
             SELECT project_id, 500, ?2, 'https://example.test/pull/' || ?2, 'open', 'passing', 4 FROM tasks WHERE id = ?1",
            json!(number),
        ),
        (
            "INSERT INTO task_agents (task_id, scope_id, role, scope, provider, model, effort, state, created_at, usage)
             VALUES (?1, ?1, 'implementer', 'per_task_group', 'codex', 'm', 'high', 'done', 't0', ?2)",
            json!(usage.to_string()),
        ),
        (
            "UPDATE tasks SET todo_since = ?2 WHERE id = ?1",
            json!("2026-01-01T00:00:00Z"),
        ),
    ] {
        let query = store::sql(statement).unwrap().bind(task);
        match bind.as_i64() {
            Some(n) => query.bind(n),
            None => query.bind(bind.as_str().unwrap().to_owned()),
        }
        .statement()
        .await
        .unwrap();
    }
}

/// Every query of a page is the same for no, 1 and 100 rows, ended and running ones. The Hub's `tasks_page_tests` prove
/// it with the real Host's queries.
#[laravel::test(app = crate::workflow::wake_tests::app)]
async fn a_page_runs_the_same_queries_for_0_1_and_100_rows(_app: Application) {
    projects().await;
    let host = fake("asleep").await;
    *host.instance_override.lock().unwrap() = Some(Box::new(|facts| {
        facts.name = format!("copy-{}", facts.id);
    }));
    let reader = Reader {
        host: &*host,
        caller: &orbit_extension::testing::caller("operator"),
    };
    for number in 1..=100 {
        let running = seed(1, "todo", None, TaskMode::Automated).await;
        let done = seed(1, "completed", None, TaskMode::Automated).await;
        store::reserve_instance(running, &format!("copy-{number}"))
            .await
            .unwrap();
        store::provisioned(running, number, Utc::now())
            .await
            .unwrap();
        seed(1, "completed", Some((running, 1)), TaskMode::Automated).await;
        for (task, number) in [(done, number), (running, 1000 + number)] {
            store::sql("INSERT INTO task_publications (task_id,pull_request) VALUES (?1,?2)")
                .unwrap()
                .bind(task)
                .bind(json!({"number":number,"url":format!("https://example.test/pull/{number}"),"commit":HEAD}).to_string())
                .statement()
                .await
                .unwrap();
            observed(task, number).await;
        }
    }
    let queries = async |mut query: Value, limit: usize, rows: usize| {
        query["limit"] = json!(limit);
        store::QUERIES
            .scope(std::cell::RefCell::default(), async {
                let data = page(reader, query).await["data"].clone();
                let data = data.as_array().unwrap();
                assert_eq!(data.len(), rows);
                for row in data {
                    assert_eq!(row["tokens"], 15);
                    assert_eq!(row["pull_request"]["state"], "open");
                    assert_eq!(row["objective_counts"]["total"], 1);
                }
                store::QUERIES.with(|queries| queries.borrow().clone())
            })
            .await
    };
    // The whole board's newest task is completed, so only the larger page holds running ones.
    for filter in [
        json!({"lane": "done"}),
        json!({"lane": "in_progress"}),
        json!({}),
    ] {
        let mut summary = filter.clone();
        summary["view"] = json!("summary");
        for query in [filter, summary] {
            let one = queries(query.clone(), 1, 1).await;
            assert!(one.iter().any(|sql| sql.contains("pull_requests")));
            assert_eq!(one, queries(query.clone(), 100, 100).await, "{query}");
            let mut empty = query.clone();
            empty["project_id"] = json!(2);
            assert_eq!(one, queries(empty, 100, 0).await, "{query}");
        }
    }
}

#[laravel::test(app = crate::workflow::wake_tests::app)]
async fn linux_capacity_prioritizes_nested_fleets_then_fifo_in_both_views(_app: Application) {
    projects().await;
    let host = fake("asleep").await;
    store::sql("INSERT INTO project_nested_fleets (project_id) VALUES (2)")
        .unwrap()
        .statement()
        .await
        .unwrap();
    let now = Utc::now();
    let mut ids = Vec::new();
    for (n, project) in [1, 2, 1, 2].into_iter().enumerate() {
        let task = seed(project, "todo", None, TaskMode::Automated).await;
        let at = now + chrono::Duration::seconds(n as i64);
        store::reserve_instance(task, &format!("queued-{n}"))
            .await
            .unwrap();
        store::request_start(task, at).await.unwrap();
        store::wait_linux_capacity(
            task,
            orbit_extension::INSTANCE_TASK_CAPACITY_REACHED,
            "Queued",
            at,
        )
        .await
        .unwrap();
        ids.push(task);
    }
    let expected = [ids[1], ids[3], ids[0], ids[2]];
    assert_eq!(store::linux_queued_starts().await.unwrap(), expected);
    let caller = orbit_extension::testing::caller("operator");
    let reader = Reader {
        host: &*host,
        caller: &caller,
    };
    for rows in [
        page(reader, json!({})).await,
        page(reader, json!({"view":"summary"})).await,
    ] {
        for (i, id) in expected.iter().enumerate() {
            let item = rows["data"]
                .as_array()
                .unwrap()
                .iter()
                .find(|item| item["id"] == *id)
                .unwrap();
            assert_eq!(item["start_waiting"]["position"], i + 1, "{item}");
            assert_eq!(store::position(*id).await.unwrap(), Some((i + 1) as i64));
        }
    }
}

#[laravel::test(app = crate::workflow::wake_tests::app)]
async fn summaries_match_full_rows_for_both_access_levels(_app: Application) {
    projects().await;
    let host = fake("asleep").await;
    let now = "2026-01-01T00:00:00Z".parse().unwrap();
    let running = seed(1, "todo", None, TaskMode::Automated).await;
    store::reserve_instance(running, NAME).await.unwrap();
    store::provisioned(running, INSTANCE, now).await.unwrap();
    store::flag(
        running,
        crate::model::AttentionReason::TurnFailed,
        Some("Stopped"),
        now,
    )
    .await
    .unwrap();
    seed(1, "reviewing", Some((running, 1)), TaskMode::Automated).await;
    seed(1, "completed", Some((running, 2)), TaskMode::Automated).await;
    let draft = seed(1, "backlog", None, TaskMode::Interactive).await;
    store::enqueue(draft, "draft", now).await.unwrap();
    let todo = seed(1, "todo", None, TaskMode::Automated).await;
    store::reserve_instance(todo, "queued").await.unwrap();
    store::request_start(todo, now).await.unwrap();
    store::wait_linux_capacity(
        todo,
        orbit_extension::INSTANCE_TASK_CAPACITY_REACHED,
        "Queued",
        now,
    )
    .await
    .unwrap();
    let blocked = seed(1, "todo", None, TaskMode::Automated).await;
    store::reserve_instance(blocked, "blocked").await.unwrap();
    store::request_start(blocked, now).await.unwrap();
    store::wait(blocked, dependencies::BLOCKED, "Waiting", now)
        .await
        .unwrap();
    dependencies::set(blocked, &[running], Utc::now())
        .await
        .unwrap();
    let done = seed(2, "completed", None, TaskMode::Automated).await;
    store::sql("INSERT INTO task_publications (task_id,pull_request) VALUES (?1,?2)")
        .unwrap()
        .bind(done)
        .bind(json!({"number":42,"url":"https://example.test/pull/42","commit":HEAD}).to_string())
        .statement()
        .await
        .unwrap();
    observed(done, 42).await;

    for node in ["operator", "stranger"] {
        let caller = orbit_extension::testing::caller(node);
        let reader = Reader {
            host: &*host,
            caller: &caller,
        };
        let full = page(reader, json!({})).await;
        let checks = || {
            host.hub_access_checks
                .load(std::sync::atomic::Ordering::Relaxed)
        };
        let before = checks();
        let summary = page(reader, json!({"view":"summary"})).await;
        assert_eq!(checks() - before, 1);
        let rows = summary["data"].as_array().unwrap();
        assert_eq!(rows.len(), 5);
        assert_eq!(rows[0]["pull_request"]["number"], 42);
        assert_eq!(rows[0]["pull_request"]["state"], "open");
        assert_eq!(rows[0]["pull_request"]["checks"], "passing");
        assert_eq!(
            rows[0]["line_diff"],
            json!({"additions": 4, "deletions": 0})
        );
        assert_eq!(rows[0]["tokens"], 15);
        assert_eq!(rows[0]["todo_since"], "2026-01-01T00:00:00Z");
        assert_eq!(rows[0]["merged_at"], Value::Null);
        assert_eq!(rows[0]["number"], 1);
        assert_eq!(rows[4]["number"], 1);
        assert_eq!(rows[1]["number"], 4);
        assert_eq!(rows[1]["tokens"], Value::Null);
        assert_eq!(
            rows[1]["objective_counts"],
            json!({"checked": 0, "total": 1})
        );
        assert_eq!(rows[1]["start_waiting"]["blocker_ids"], json!([running]));
        assert_eq!(rows[2]["start_waiting"]["position"], 1);
        assert_eq!(
            rows[4]["hub"]["instance_id"],
            if node == "operator" {
                json!(INSTANCE)
            } else {
                Value::Null
            }
        );
        assert_eq!(rows[4]["last_activity_at"], "2026-01-01T00:01:00Z");
        let shown = read(reader, done).await.unwrap();
        for key in [
            "number",
            "todo_since",
            "merged_at",
            "tokens",
            "line_diff",
            "objective_counts",
            "pull_request",
        ] {
            assert_eq!(rows[0][key], shown[key], "{key}");
        }
        for (index, row) in rows.iter().enumerate() {
            let mut expected = full["data"][index].clone();
            for key in [
                "brief",
                "objectives",
                "subtasks",
                "corrections",
                "provenance",
                "deliverables",
                "blocked_by",
                "interactive",
                "runner",
                "brief_review",
            ] {
                assert!(row.get(key).is_none(), "{key}");
                expected.as_object_mut().unwrap().remove(key);
            }
            let n = i64::from(row["id"] == running);
            expected["subtask_counts"] =
                json!({"total":2*n,"todo":0,"running":n,"completed":n,"failed":0,"cancelled":0});
            assert_eq!(row, &expected, "{node}, row {index}");
        }
    }
}

#[laravel::test(app = crate::workflow::wake_tests::app)]
async fn lane_filters_and_counts_share_the_board_scope(_app: Application) {
    projects().await;
    let host = fake("awake").await;
    let reader = Reader {
        host: &*host,
        caller: &orbit_extension::testing::caller("stranger"),
    };
    let lanes = [
        ("backlog", vec!["backlog"]),
        ("todo", vec!["todo", "reserved"]),
        (
            "in_progress",
            vec!["running", "reviewing", "settling", "waiting_for_review"],
        ),
        ("done", vec!["completed", "failed", "cancelled"]),
    ];
    for (_, statuses) in &lanes {
        for status in statuses {
            seed(1, status, None, TaskMode::Automated).await;
        }
    }
    let counts = json!({"backlog":1,"todo":2,"in_progress":4,"done":3});
    let open = lanes[..3]
        .iter()
        .flat_map(|(_, statuses)| statuses.iter().copied())
        .collect();
    for (lane, statuses) in lanes.into_iter().chain([("open", open)]) {
        for query in [json!({"view":"summary","lane":lane}), json!({"lane":lane})] {
            let result = page(reader, query.clone()).await;
            assert_eq!(result["meta"]["lane_counts"], counts);
            let rows = result["data"].as_array().unwrap();
            assert_eq!(
                rows.iter()
                    .rev()
                    .map(|r| r["status"].as_str().unwrap())
                    .collect::<Vec<_>>(),
                statuses
            );
            for row in rows {
                assert_eq!(row.get("brief").is_some(), query.get("view").is_none());
                if matches!(row["status"].as_str(), Some("reserved" | "settling")) {
                    assert_eq!(row["hub"]["available_actions"], json!([]));
                }
            }
        }
    }
    seed(2, "todo", None, TaskMode::Automated).await;
    seed(1, "running", None, TaskMode::Interactive).await;
    let flagged = seed(1, "failed", None, TaskMode::Automated).await;
    store::flag(
        flagged,
        crate::model::AttentionReason::TurnFailed,
        None,
        "2026-01-02T00:00:00Z".parse().unwrap(),
    )
    .await
    .unwrap();
    let mut query = json!({"project_id":1,"mode":"automated","needs_attention":false,"view":"summary","lane":"done","limit":1});
    let first = page(reader, query.clone()).await;
    assert_eq!(first["meta"]["lane_counts"], counts);
    assert_eq!(first["data"][0]["status"], "cancelled");
    query["cursor"] = first["meta"]["next_cursor"].clone();
    let next = page(reader, query).await;
    assert_eq!(next["data"][0]["status"], "failed");
    assert_eq!(next["meta"]["lane_counts"], counts);
    let flagged = page(reader, json!({"needs_attention":true,"lane":"open"})).await;
    assert_eq!(flagged["data"], json!([]));
    assert_eq!(
        flagged["meta"]["lane_counts"],
        json!({"backlog":0,"todo":0,"in_progress":0,"done":1})
    );
}

#[laravel::test(app = crate::workflow::wake_tests::app)]
async fn approved_summaries_reuse_page_records(_app: Application) {
    projects().await;
    let host = fake("asleep").await;
    *host.instance_override.lock().unwrap() = Some(Box::new(|facts| {
        facts.name = format!("copy-{}", facts.id);
    }));
    let reader = Reader {
        host: &*host,
        caller: &orbit_extension::testing::caller("operator"),
    };
    for instance in [41, 42] {
        let task = seed(1, "todo", None, TaskMode::Automated).await;
        store::reserve_instance(task, &format!("copy-{instance}"))
            .await
            .unwrap();
        store::provisioned(task, instance, "2026-01-01T00:00:00Z".parse().unwrap())
            .await
            .unwrap();
        crate::workflow::wake_tests::approved_unpublished(&find(task).await.unwrap(), None).await;
        store::sql("INSERT INTO task_publications (task_id,pull_request) VALUES (?1,?2)")
            .unwrap()
            .bind(task)
            .bind(json!({"number":instance,"url":format!("https://example.test/pull/{instance}"),"commit":HEAD}).to_string())
            .statement().await.unwrap();
    }
    let full = page(reader, json!({"lane":"in_progress"})).await;
    let summary = store::QUERIES
        .scope(std::cell::RefCell::default(), async {
            let summary = page(reader, json!({"view":"summary","lane":"in_progress"})).await;
            store::QUERIES.with(|queries| {
                let queries = queries.borrow();
                for table in [
                    "task_publications",
                    "task_starts",
                    "task_instances",
                    "task_handoffs",
                ] {
                    assert_eq!(
                        queries.iter().filter(|sql| sql.contains(table)).count(),
                        1,
                        "{table}"
                    );
                }
                assert!(
                    !queries
                        .iter()
                        .any(|sql| sql.contains("FROM tasks WHERE id = ?1"))
                );
            });
            summary
        })
        .await;
    let rows = summary["data"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    for (i, row) in rows.iter().enumerate() {
        let hub = &row["hub"];
        assert_eq!(hub, &full["data"][i]["hub"]);
        assert_eq!(hub["head_sha"], HEAD);
        assert!(
            hub["available_actions"]
                .as_array()
                .unwrap()
                .contains(&json!("request_changes"))
        );
    }
    // A bad receipt must fail closed for just its own task, even at a shared commit.
    store::sql("UPDATE task_handoffs SET receipt = '{}' WHERE task_id = ?1")
        .unwrap()
        .bind(rows[0]["id"].as_i64().unwrap())
        .statement()
        .await
        .unwrap();
    let next = page(reader, json!({"view":"summary","lane":"open"})).await;
    assert!(next["data"][0]["hub"]["head_sha"].is_null());
    assert_eq!(next["data"][1]["hub"], rows[1]["hub"]);
}
