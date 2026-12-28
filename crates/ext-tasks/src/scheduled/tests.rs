use laravel::Application;

use super::*;
use crate::{lifecycle, teardown, workflow::wake_tests};

const SECRET: &str = "ghp_0123456789abcdefghijklmnopqrstuvwxyz";
const BRIEF: &str = "**Problem:**\n- It drifts.\n\n**Expected outcome:**\n- It is current.\n\n**Guardrails:**\n- Must hold: nothing else changes.";

async fn projects() {
    sql(
        "INSERT INTO projects (id, name, slug, code, source_access) VALUES
         (1, 'a', 'a', 'AAA', 'github_app'), (2, 'b', 'b', 'BBB', 'gh_cli'), (3, 'c', 'c', 'CCC', 'github_app')",
    )
    .unwrap()
    .statement()
    .await
    .unwrap();
}

fn fields(change: &Value) -> Map<String, Value> {
    let mut fields = json!({
        "title": "Weekly refresh",
        "brief": BRIEF,
        "objectives": [
            {"id": "second", "position": 2, "title": "Notes", "verify_note": "Read the notes."},
            {"id": "first", "position": 1, "title": "Refresh", "verify_command": "true"},
        ],
        "excluded_changes": ["Do not touch the lockfile."],
    });
    for (key, value) in change.as_object().unwrap() {
        if value.is_null() {
            fields.as_object_mut().unwrap().remove(key);
        } else {
            fields[key] = value.clone();
        }
    }
    fields.as_object().unwrap().clone()
}

async fn created(run: &str) -> i64 {
    let task = check(1, &fields(&json!({}))).await.unwrap();
    tasks::transaction(create(1, run, &task)).await.unwrap()
}

#[laravel::test(app = wake_tests::app)]
async fn a_scheduled_task_is_an_ordinary_todo_task_that_names_its_run(_app: Application) {
    projects().await;
    let checked = check(1, &fields(&json!({}))).await.unwrap();
    assert_eq!(checked.mode, "automated");
    assert_eq!(checked.objectives[0]["id"], "first");
    // What is stored is admitted again as it is.
    let Value::Object(stored) = json!(checked) else {
        panic!("an object")
    };
    assert_eq!(check(1, &stored).await.unwrap(), checked);

    let (one, two) = (created("run-1").await, created("run-2").await);
    assert_ne!(one, two);
    lifecycle::starts_settled().await;
    for (task, run) in [(one, "run-1"), (two, "run-2")] {
        let shown = tasks::show(task).await.unwrap();
        assert_eq!(shown["status"], "todo", "{shown}");
        assert_eq!(shown["mode"], "automated");
        assert_eq!(shown["title"], "Weekly refresh");
        assert_eq!(shown["subtasks"], json!([]));
        // Its start ran by itself, as far as a Project without a default Instance lets it.
        assert_eq!(shown["attention"]["reason"], "start_failed", "{shown}");
        let provenance = draft::view(task, draft::SourceLink::Shown).await.unwrap();
        assert_eq!(
            provenance["source_link"],
            format!("orbit:schedule-run:{run}")
        );
        assert_eq!(
            provenance["excluded_changes"],
            json!(["Do not touch the lockfile."])
        );
        assert_eq!(find(1, run).await.unwrap(), Some(task));
        assert_eq!(find(3, run).await.unwrap(), None, "another Project's run");
    }
    assert_eq!(find(1, "run").await.unwrap(), None);

    // A transaction that does not commit leaves no task behind.
    let refused = tasks::transaction(async {
        create(1, "run-3", &checked).await?;
        Err::<(), _>(Refusal::conflict("schedule.interrupted", "gone"))
    })
    .await;
    assert_eq!(refused.unwrap_err().code, "schedule.interrupted");
    assert_eq!(find(1, "run-3").await.unwrap(), None);
}

#[laravel::test(app = wake_tests::app)]
async fn a_scheduled_task_that_could_not_enter_todo_is_refused_without_its_secrets(
    _app: Application,
) {
    projects().await;
    let objective = |change: Value| {
        let mut item = json!({"id": "a", "position": 1, "title": "A", "verify_note": "Look."});
        for (key, value) in change.as_object().unwrap() {
            item[key] = value.clone();
        }
        item
    };
    let twice = |change: Value| json!({"objectives": [objective(json!({})), objective(change)]});
    for (change, code) in [
        (json!({"title": null}), "validation_failed"),
        (json!({"title": "t".repeat(161)}), "validation_failed"),
        (json!({"title": {"token": SECRET}}), "validation_failed"),
        (json!({"brief": null}), "validation_failed"),
        (
            json!({"brief": format!("{BRIEF}{}", "x".repeat(8000))}),
            "validation_failed",
        ),
        (
            json!({"brief": format!("**Problem:**\n- token={SECRET}")}),
            "tasks.brief_invalid",
        ),
        (json!({"objectives": null}), "validation_failed"),
        (json!({"objectives": []}), "validation_failed"),
        (twice(json!({"position": 2})), "validation_failed"),
        (twice(json!({"id": "b"})), "validation_failed"),
        (
            json!({"objectives": [objective(json!({"title": " "}))]}),
            "validation_failed",
        ),
        (
            json!({"objectives": [objective(json!({"verify_note": " "}))]}),
            "validation_failed",
        ),
        (
            json!({"objectives": [{"id": "a", "position": 1, "title": SECRET}]}),
            "validation_failed",
        ),
        (json!({"mode": "interactive"}), "validation_failed"),
        (json!({"excluded_changes": SECRET}), "validation_failed"),
        (json!({"runner": {"node": "mini"}}), "validation.failed"),
        (
            json!({"runner": {"node": SECRET, "vm_template": "base"}}),
            "validation.failed",
        ),
    ] {
        let refused = check(1, &fields(&change)).await.unwrap_err();
        assert_eq!((refused.status, refused.code), (422, code), "{change}");
        assert!(!format!("{refused:?}").contains(SECRET), "{refused:?}");
    }

    // The Project is judged when the task is saved and again when it is created.
    let task = check(1, &fields(&json!({}))).await.unwrap();
    for refused in [
        check(2, &fields(&json!({}))).await.unwrap_err(),
        tasks::transaction(create(2, "run-1", &task))
            .await
            .unwrap_err(),
    ] {
        assert_eq!(
            (refused.status, refused.code),
            (422, "tasks.github_app_required")
        );
    }
    assert_eq!(find(2, "run-1").await.unwrap(), None);
}

#[laravel::test(app = wake_tests::app)]
async fn every_end_of_a_task_is_reported_to_the_hub(_app: Application) {
    projects().await;
    let fake = wake_tests::fake("awake").await;
    let task = async |run: &str| {
        let id = created(run).await;
        // Its queued start is not what is tested.
        lifecycle::starts_settled().await;
        store::dequeue(id).await.unwrap();
        sql("DELETE FROM task_instances WHERE task_id = ?1")
            .unwrap()
            .bind(id)
            .statement()
            .await
            .unwrap();
        assert_eq!(ended(id).await.unwrap(), None);
        id
    };
    let (merged, cancelled, deleted) = (task("1").await, task("2").await, task("3").await);
    sql("UPDATE tasks SET status = 'waiting_for_review', merged_at = created_at WHERE id = ?1")
        .unwrap()
        .bind(merged)
        .statement()
        .await
        .unwrap();
    for (id, end) in [
        (merged, lifecycle::End::Complete),
        (cancelled, lifecycle::End::Cancel),
    ] {
        lifecycle::close(&fake.host(), id, end, teardown::Check::Skip)
            .await
            .unwrap();
    }
    tasks::destroy(deleted).await.unwrap();

    let ends = [
        (merged, TaskEnd::Completed),
        (cancelled, TaskEnd::Cancelled),
        (deleted, TaskEnd::Deleted),
    ];
    assert_eq!(*fake.task_ends.lock().unwrap(), ends);
    for (id, end) in ends {
        assert_eq!(ended(id).await.unwrap(), Some(end));
    }
}
