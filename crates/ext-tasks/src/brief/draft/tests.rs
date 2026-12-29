use laravel::Application;
use orbit_extension::{Caller, Host};
use serde_json::json;

use super::*;
use crate::tasks::{self, Reader};

const SHA: &str = "0123456789abcdef0123456789abcdef01234567";
const SUBMISSION: &str = "0193f6d2-7a41-7c3e-9a55-3f1c2b7d8e90";

async fn project() {
    sql("INSERT INTO projects (id, name, slug, code, source_access) VALUES (1, 'p', 'p', 'PPP', 'github_app')")
        .unwrap()
        .statement()
        .await
        .unwrap();
}

async fn host() -> std::sync::Arc<dyn Host> {
    laravel::container::resolve::<dyn Host>()
        .await
        .unwrap()
        .into()
}

/// The Fake grants Hub access to `operator` only.
fn caller(node: &str) -> Caller {
    orbit_extension::testing::caller(node)
}

/// An incomplete draft: a brief with no sections, which the move to todo would refuse.
fn draft() -> Value {
    json!({
        "project_id": 1,
        "title": "Save drafts",
        "brief": "Draft.",
        "objectives": [crate::objective::review("check","Inspect checkout")],
        "submission_id": SUBMISSION,
        "repo": "acme/shop",
        "base_ref": "main",
        "base_commit": SHA,
        "excluded_changes": ["Do not touch the checkout pin."],
        "source_link": "conn:thread/0193f6d2-7a41",
    })
}

async fn submit(node: &str, body: &Value) -> Result<Value, Refusal> {
    let host = host().await;
    let caller = caller(node);
    tasks::create(
        Some(Reader {
            host: &*host,
            caller: &caller,
        }),
        body,
    )
    .await
}

async fn count(table: &'static str) -> i64 {
    let query = match table {
        "tasks" => "SELECT COUNT(*) FROM tasks",
        "task_provenance" => "SELECT COUNT(*) FROM task_provenance",
        "task_submissions" => "SELECT COUNT(*) FROM task_submissions",
        "task_start_queue" => "SELECT COUNT(*) FROM task_start_queue",
        "task_instances" => "SELECT COUNT(*) FROM task_instances",
        _ => unreachable!(),
    };
    sql(query).unwrap().scalar::<i64>().await.unwrap().unwrap()
}

async fn read(node: &str, id: i64) -> Value {
    let host = host().await;
    let caller = caller(node);
    tasks::read(
        Reader {
            host: &*host,
            caller: &caller,
        },
        id,
    )
    .await
    .unwrap()
}

#[laravel::test(app = crate::workflow::wake_tests::app)]
async fn an_incomplete_draft_is_saved_in_backlog_with_its_provenance(_app: Application) {
    project().await;
    let created = submit("operator", &draft()).await.unwrap();
    let id = created["id"].as_i64().unwrap();
    assert_eq!(created["status"], "backlog");
    assert_eq!(created["ready_at"], Value::Null);
    assert_eq!(
        created["provenance"],
        json!({
            "repo": "acme/shop",
            "base_ref": "main",
            "base_commit": SHA,
            "excluded_changes": ["Do not touch the checkout pin."],
            "source_link": "conn:thread/0193f6d2-7a41",
        })
    );
    // Readiness is recomputed from the stored brief: the draft is not ready, and says why.
    assert_eq!(created["todo_readiness"]["ready"], false);
    let codes: Vec<&str> = created["todo_readiness"]["issues"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["code"].as_str().unwrap())
        .collect();
    assert!(codes.contains(&"tasks.brief_invalid"), "{codes:?}");
    // Nothing asked for a start.
    assert!(store::start_record(id).await.unwrap().is_none());
    assert_eq!(
        read("operator", id).await["provenance"],
        created["provenance"]
    );
}

#[laravel::test(app = crate::workflow::wake_tests::app)]
async fn only_a_caller_with_hub_access_reads_the_source_link(_app: Application) {
    project().await;
    let id = submit("operator", &draft()).await.unwrap()["id"]
        .as_i64()
        .unwrap();
    let shown = read("stranger", id).await;
    assert_eq!(shown["provenance"]["source_link"], Value::Null);
    assert_eq!(shown["provenance"]["base_commit"], SHA);
    // Broadcast and unread views never carry it either.
    assert_eq!(
        tasks::show(id).await.unwrap()["provenance"]["source_link"],
        Value::Null
    );
    let host = host().await;
    let stranger = caller("stranger");
    let listed = tasks::list(
        Reader {
            host: &*host,
            caller: &stranger,
        },
        &tasks::ListArgs::parse(&Map::new()).unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(listed["data"][0]["provenance"]["source_link"], Value::Null);
}

#[laravel::test(app = crate::workflow::wake_tests::app)]
async fn a_task_instance_caller_cannot_submit_a_private_thread_draft(_app: Application) {
    project().await;
    let refused = submit("task-guest", &draft()).await.unwrap_err();
    assert_eq!(
        (refused.status, refused.code),
        (403, "node_access.required")
    );
    assert_eq!(count("tasks").await, 0);
    assert_eq!(count("task_submissions").await, 0);
    // Without a source link, the same caller saves an ordinary draft.
    let mut plain = draft();
    plain.as_object_mut().unwrap().remove("source_link");
    let saved = submit("task-guest", &plain).await.unwrap();
    assert_eq!(saved["provenance"]["source_link"], Value::Null);
}

#[laravel::test(app = crate::workflow::wake_tests::app)]
async fn a_repository_other_than_the_projects_is_refused(_app: Application) {
    project().await;
    let mut body = draft();
    body["repo"] = json!("acme/other");
    let refused = submit("operator", &body).await.unwrap_err();
    assert_eq!(
        (refused.status, refused.code),
        (422, "tasks.repository_mismatch")
    );
    assert_eq!(count("tasks").await, 0);
    // The comparison ignores case, as GitHub does.
    body["repo"] = json!("Acme/Shop");
    assert!(submit("operator", &body).await.is_ok());
}

#[laravel::test(app = crate::workflow::wake_tests::app)]
async fn a_retry_answers_the_first_task_and_a_changed_request_conflicts(_app: Application) {
    project().await;
    let first = submit("operator", &draft()).await.unwrap()["id"]
        .as_i64()
        .unwrap();
    // The same request, spelled with the defaults, is the same submission.
    let mut spelled = draft();
    spelled["status"] = json!("backlog");
    spelled["mode"] = json!("automated");
    spelled["issue"] = Value::Null;
    let again = submit("operator", &spelled).await.unwrap();
    assert_eq!(again["id"].as_i64(), Some(first));
    assert_eq!(count("tasks").await, 1, "one task");

    let mut changed = draft();
    changed["title"] = json!("Another draft");
    let refused = submit("operator", &changed).await.unwrap_err();
    assert_eq!(
        (refused.status, refused.code),
        (409, "tasks.submission_conflict")
    );
    assert_eq!(refused.details.unwrap()["task_id"], first);

    // A submission ID is the caller's own: another caller's same ID is another draft.
    let mut other = draft();
    other.as_object_mut().unwrap().remove("source_link");
    let theirs = submit("task-guest", &other).await.unwrap()["id"]
        .as_i64()
        .unwrap();
    assert_ne!(theirs, first);
    assert_eq!(count("task_submissions").await, 2);
}

#[laravel::test(app = crate::workflow::wake_tests::app)]
async fn a_failed_record_rolls_the_whole_draft_back(_app: Application) {
    project().await;
    sql("CREATE TRIGGER refuse_submission BEFORE INSERT ON task_submissions BEGIN SELECT RAISE(ABORT, 'refused'); END")
        .unwrap()
        .statement()
        .await
        .unwrap();
    let refused = submit("operator", &draft()).await.unwrap_err();
    assert_eq!(refused.status, 500);
    for table in ["tasks", "task_provenance", "task_submissions"] {
        assert_eq!(count(table).await, 0, "{table}");
    }
    sql("DROP TRIGGER refuse_submission")
        .unwrap()
        .statement()
        .await
        .unwrap();
    // Nothing of the failed attempt holds the submission ID.
    assert!(submit("operator", &draft()).await.is_ok());
}

#[laravel::test(app = crate::workflow::wake_tests::app)]
async fn a_draft_keeps_the_create_rules_and_checks_its_own_fields(_app: Application) {
    project().await;
    let mut both = draft();
    both["deliverables"] = json!([{"id": "look", "type": "review", "description": "Reads well."}]);
    let refused = submit("operator", &both).await.unwrap_err();
    assert!(
        refused
            .message
            .contains("deliverables: is not a task:create field")
    );

    let mut bad = draft();
    let fields = bad.as_object_mut().unwrap();
    fields.insert("status".into(), json!("todo"));
    fields.insert("submission_id".into(), json!(Uuid::nil().to_string()));
    fields.insert("repo".into(), json!("acme"));
    fields.insert("base_commit".into(), json!(SHA.to_uppercase()));
    fields.insert("excluded_changes".into(), json!([" "]));
    fields.insert(
        "source_link".into(),
        json!("https://user:token@example.com/thread?id=1"),
    );
    fields.remove("base_ref");
    let refused = submit("operator", &bad).await.unwrap_err();
    let errors = refused.details.unwrap()["fields"].clone();
    for field in [
        "status",
        "submission_id",
        "repo",
        "base_ref",
        "base_commit",
        "excluded_changes.0",
        "source_link",
    ] {
        assert!(errors[field].is_array(), "{field}: {errors}");
    }
    let mut prose = draft();
    prose["source_link"] = json!("the user said: ship it");
    assert!(submit("operator", &prose).await.is_err());
    assert_eq!(count("tasks").await, 0);
}

#[laravel::test(app = crate::workflow::wake_tests::app)]
async fn an_ordinary_create_is_unchanged(_app: Application) {
    project().await;
    let created = tasks::create(None, &json!({"project_id": 1, "title": "t", "brief": "b","objectives":[crate::objective::review("check","Inspect")]}))
        .await
        .unwrap();
    assert_eq!(created["provenance"], Value::Null);
    assert_eq!(count("task_submissions").await, 0);
}

/// The draft as Save and start sends it.
fn started() -> Value {
    let mut body = draft();
    body["start"] = json!(true);
    body
}

async fn start_requested_at(id: i64) -> Option<chrono::DateTime<Utc>> {
    store::start_record(id)
        .await
        .unwrap()
        .and_then(|binding| binding.requested_at)
}

#[laravel::test(app = crate::workflow::wake_tests::app)]
async fn save_and_start_records_the_start_and_keeps_the_draft_in_backlog(_app: Application) {
    project().await;
    let created = submit("operator", &started()).await.unwrap();
    let id = created["id"].as_i64().unwrap();
    assert_eq!(created["status"], "backlog");
    assert_eq!(created["ready_at"], Value::Null);
    let binding = store::start_record(id).await.unwrap().unwrap();
    assert!(binding.requested && binding.instance_id.is_none());
    assert_eq!(
        created["start_requested_at"],
        crate::tasks::time(binding.requested_at)
    );
    // No resume or queue selects a backlog task: the start waits for the move to todo.
    assert_eq!(
        store::requested_starts(None).await.unwrap(),
        Vec::<i64>::new()
    );
    assert_eq!(store::unqueued_todo().await.unwrap(), Vec::<i64>::new());
    let row = store::get(id).await.unwrap().unwrap();
    assert_eq!((row.status.as_str(), row.ready_at), ("backlog", None));
}

#[laravel::test(app = crate::workflow::wake_tests::app)]
async fn save_then_save_and_start_and_their_retries_are_one_task(_app: Application) {
    project().await;
    // Save first: no start.
    let saved = submit("operator", &draft()).await.unwrap();
    let id = saved["id"].as_i64().unwrap();
    assert_eq!(saved["start_requested_at"], Value::Null);
    assert!(store::start_record(id).await.unwrap().is_none());

    // Save and start of the same submission: the same task, now with its start recorded.
    let started_once = submit("operator", &started()).await.unwrap();
    assert_eq!(started_once["id"].as_i64(), Some(id));
    assert_eq!(started_once["status"], "backlog");
    let first = start_requested_at(id).await.expect("a requested start");

    // A lost-reply retry of Save and start, and a late Save, keep the first request and add nothing.
    for body in [started(), draft()] {
        let again = submit("operator", &body).await.unwrap();
        assert_eq!(again["id"].as_i64(), Some(id));
        assert_eq!(start_requested_at(id).await, Some(first));
    }
    assert_eq!(count("tasks").await, 1, "one task");
    assert_eq!(count("task_submissions").await, 1);
    assert_eq!(count("task_provenance").await, 1);
    assert_eq!(count("task_instances").await, 0);
    assert_eq!(count("task_start_queue").await, 1);

    // Save and start first, then Save: also one task, and the start stays requested.
    let mut other = started();
    other["submission_id"] = json!("0193f6d2-7a41-7c3e-9a55-3f1c2b7d8e99");
    other["title"] = json!("Another draft");
    let second = submit("operator", &other).await.unwrap()["id"]
        .as_i64()
        .unwrap();
    other["start"] = json!(false);
    assert_eq!(
        submit("operator", &other).await.unwrap()["id"].as_i64(),
        Some(second)
    );
    assert!(start_requested_at(second).await.is_some());
    // The replays kept the first task's number and used none up.
    assert_eq!(started_once["number"], 1);
    assert_eq!(tasks::find(id).await.unwrap().number, Some(1));
    assert_eq!(tasks::find(second).await.unwrap().number, Some(2));

    // A changed request under the same ID still conflicts, whichever action it asks for.
    let mut changed = started();
    changed["title"] = json!("Changed");
    let refused = submit("operator", &changed).await.unwrap_err();
    assert_eq!(
        (refused.status, refused.code),
        (409, "tasks.submission_conflict")
    );
}

#[laravel::test(app = crate::workflow::wake_tests::app)]
async fn save_and_start_records_no_start_on_a_task_that_left_backlog(_app: Application) {
    project().await;
    let id = submit("operator", &draft()).await.unwrap()["id"]
        .as_i64()
        .unwrap();
    sql("UPDATE tasks SET status = 'cancelled' WHERE id = ?1")
        .unwrap()
        .bind(id)
        .statement()
        .await
        .unwrap();
    let again = submit("operator", &started()).await.unwrap();
    assert_eq!(again["id"].as_i64(), Some(id));
    assert!(store::start_record(id).await.unwrap().is_none());
}

#[laravel::test(app = crate::workflow::wake_tests::app)]
async fn a_failed_start_request_rolls_the_whole_save_and_start_back(_app: Application) {
    project().await;
    sql("CREATE TRIGGER refuse_start BEFORE INSERT ON task_start_queue BEGIN SELECT RAISE(ABORT, 'refused'); END")
        .unwrap()
        .statement()
        .await
        .unwrap();
    let refused = submit("operator", &started()).await.unwrap_err();
    assert_eq!(refused.status, 500);
    for table in [
        "tasks",
        "task_provenance",
        "task_submissions",
        "task_instances",
    ] {
        assert_eq!(count(table).await, 0, "{table}");
    }
    sql("DROP TRIGGER refuse_start")
        .unwrap()
        .statement()
        .await
        .unwrap();
    let created = submit("operator", &started()).await.unwrap();
    assert!(
        start_requested_at(created["id"].as_i64().unwrap())
            .await
            .is_some()
    );
}

#[laravel::test(app = crate::workflow::wake_tests::app)]
async fn save_and_start_needs_a_submission_id_and_a_boolean(_app: Application) {
    project().await;
    let mut anonymous = started();
    anonymous.as_object_mut().unwrap().remove("submission_id");
    let refused = submit("operator", &anonymous).await.unwrap_err();
    assert!(refused.details.unwrap()["fields"]["start"].is_array());
    let mut text = draft();
    text["start"] = json!("yes");
    let refused = submit("operator", &text).await.unwrap_err();
    assert!(refused.details.unwrap()["fields"]["start"].is_array());
    let mut todo = started();
    todo["status"] = json!("todo");
    let refused = submit("operator", &todo).await.unwrap_err();
    assert!(refused.details.unwrap()["fields"]["status"].is_array());
    assert_eq!(count("tasks").await, 0);
}

#[test]
fn source_links_are_opaque_references() {
    for link in ["conn:thread/0193f6d2", "conn://env-1/thread/abc_def.1~2"] {
        assert!(valid_source_link(link), "{link}");
    }
    for link in [
        "a b",
        "u:p@host/x",
        "x?token=1",
        "x#frag",
        "",
        "line\nbreak",
    ] {
        assert!(!valid_source_link(link), "{link}");
    }
}

/// Seed the original request digest, including an omitted directory that the
/// legacy parser materialized as "." in the task row.
async fn legacy_submission(request: &Value, commands: Value) -> (Value, Value) {
    let saved = submit("operator", request).await.unwrap();
    let mut original = request.clone();
    original.as_object_mut().unwrap().remove("objectives");
    original["deliverables"] = commands;
    let mut stored = original["deliverables"].clone();
    for command in stored.as_array_mut().unwrap() {
        command
            .as_object_mut()
            .unwrap()
            .entry("directory")
            .or_insert(json!("."));
    }
    let id = saved["id"].as_i64().unwrap();
    sql("UPDATE tasks SET objectives=NULL, deliverables=?2 WHERE id=?1")
        .unwrap()
        .bind(id)
        .bind(stored.to_string())
        .statement()
        .await
        .unwrap();
    sql("UPDATE task_submissions SET fingerprint=?2 WHERE task_id=?1")
        .unwrap()
        .bind(id)
        .bind(fingerprint(original.as_object().unwrap()))
        .statement()
        .await
        .unwrap();
    (saved, original)
}

fn converted_request() -> Value {
    let mut request = draft();
    request["objectives"] = json!([{"id":"tests","position":1,"title":"Tests","verify_command":"true","directory":"."}]);
    request
}

#[test]
fn task_objective_replay_accepts_original_directory_spelling_for_large_lists() {
    let mut request = draft();
    let mut commands = Vec::new();
    let mut items = Vec::new();
    for position in 1..=12 {
        let id = format!("test-{position}");
        let mut command = json!({"type":"command","id":id,"description":"Tests","command":"true"});
        let mut item = json!({"id":id,"position":position,"title":"Tests","verify_command":"true"});
        if position % 2 == 0 {
            command["directory"] = json!(".");
            item["directory"] = json!(".");
        }
        commands.push(command);
        items.push(item);
    }
    request.as_object_mut().unwrap().remove("objectives");
    request["deliverables"] = json!(commands);
    let digest = fingerprint(request.as_object().unwrap());
    for command in &mut commands {
        command["directory"] = json!(".");
    }
    let raw = json!(commands).to_string();
    request.as_object_mut().unwrap().remove("deliverables");
    request["objectives"] = json!(items);
    assert!(converted_replay(
        request.as_object().unwrap(),
        &raw,
        &digest
    ));
    request["brief"] = json!("Another brief");
    assert!(!converted_replay(
        request.as_object().unwrap(),
        &raw,
        &digest
    ));
}

#[laravel::test(app = crate::workflow::wake_tests::app)]
async fn task_objective_upgrade_legacy_save_then_save_and_start(_app: Application) {
    project().await;
    let mut request = converted_request();
    request["objectives"].as_array_mut().unwrap().push(json!({
        "id":"lint","position":2,"title":"Lint","verify_command":"check","directory":"."
    }));
    let (saved, original) = legacy_submission(
        &request,
        json!([
            {"type":"command","id":"tests","description":"Tests","command":"true","directory":"."},
            {"type":"command","id":"lint","description":"Lint","command":"check"}
        ]),
    )
    .await;
    let id = saved["id"].as_i64().unwrap();
    for _ in 0..2 {
        crate::objective::run_upgrade().await;
        assert_eq!(submit("operator", &original).await.unwrap_err().status, 422);
        let mut changed = request.clone();
        changed["objectives"][0]["verify_command"] = json!("exit 7");
        assert_eq!(submit("operator", &changed).await.unwrap_err().status, 409);
        changed = request.clone();
        changed["title"] = json!("Different draft");
        assert_eq!(submit("operator", &changed).await.unwrap_err().status, 409);
        assert!(start_requested_at(id).await.is_none());
        assert_eq!(submit("operator", &request).await.unwrap()["id"], id);
    }
    request["start"] = json!(true);
    let started = submit("operator", &request).await.unwrap();
    assert_eq!(started["id"], id);
    assert!(!started["start_requested_at"].is_null());
    assert_eq!(
        submit("operator", &request).await.unwrap()["start_requested_at"],
        started["start_requested_at"]
    );
    assert_eq!(count("tasks").await, 1);
    assert_eq!(count("task_start_queue").await, 1);
    assert_eq!(count("task_submissions").await, 1);
}

#[laravel::test(app = crate::workflow::wake_tests::app)]
async fn task_objective_upgrade_preserves_waiting_start_dependencies_and_replay(_app: Application) {
    project().await;
    let blocker = tasks::create(
        None,
        &json!({
            "project_id":1, "title":"First", "brief":"Draft",
            "objectives":[crate::objective::review("review","Inspect result")]
        }),
    )
    .await
    .unwrap();
    let mut request = converted_request();
    request["start"] = json!(true);
    request["blocked_by"] = json!([blocker["id"]]);
    let (created, _) = legacy_submission(
        &request,
        json!([
            {"type":"command","id":"tests","description":"Tests","command":"true"}
        ]),
    )
    .await;
    for _ in 0..2 {
        crate::objective::run_upgrade().await;
        let replay = submit("operator", &request).await.unwrap();
        for field in [
            "id",
            "blocked_by",
            "start_requested_at",
            "brief_review",
            "provenance",
        ] {
            assert_eq!(replay[field], created[field], "{field}");
        }
        assert_eq!(replay["objectives"][0]["id"], "tests");
        assert_eq!(count("task_start_queue").await, 1);
        assert_eq!(count("task_submissions").await, 1);
    }
}
