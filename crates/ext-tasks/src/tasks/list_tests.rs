use super::*;
use crate::workflow::wake_tests::{HEAD, INSTANCE, NAME, fake};
use laravel::Application;

async fn projects() {
    store::sql(
        "INSERT INTO projects (id, name, slug, code, source_access) VALUES
        (1, 'Demo', 'demo', 'DEM', 'github_app'), (2, 'Other', 'other', 'OTH', 'github_app')",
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

async fn page(reader: Reader<'_>, query: Value) -> Value {
    list(
        reader,
        &ListArgs::parse(query.as_object().unwrap()).unwrap(),
    )
    .await
    .unwrap()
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
        None,
        now,
    )
    .await
    .unwrap();
    let blocked = seed(1, "todo", None, TaskMode::Automated).await;
    store::reserve_instance(blocked, "blocked").await.unwrap();
    store::request_start(blocked, now).await.unwrap();
    store::wait(blocked, dependencies::BLOCKED, "Waiting", None, now)
        .await
        .unwrap();
    dependencies::set(blocked, &[running]).await.unwrap();
    let done = seed(2, "completed", None, TaskMode::Automated).await;
    store::sql("INSERT INTO task_publications (task_id,pull_request) VALUES (?1,?2)")
        .unwrap()
        .bind(done)
        .bind(json!({"number":42,"url":"https://example.test/pull/42","commit":HEAD}).to_string())
        .statement()
        .await
        .unwrap();

    for node in ["operator", "stranger"] {
        let caller = Caller::Node(node.into());
        let reader = Reader {
            host: &*host,
            caller: &caller,
        };
        let full = page(reader, json!({})).await;
        let checks = || {
            host.gateway_access_checks
                .load(std::sync::atomic::Ordering::Relaxed)
        };
        let before = checks();
        let summary = page(reader, json!({"view":"summary"})).await;
        assert_eq!(checks() - before, 1);
        let rows = summary["data"].as_array().unwrap();
        assert_eq!(rows.len(), 5);
        assert_eq!(rows[0]["pull_request"]["number"], 42);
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
        caller: &Caller::Node("stranger".into()),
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
        caller: &Caller::Node("operator".into()),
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
