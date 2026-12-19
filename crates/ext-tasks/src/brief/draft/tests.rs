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

/// The Fake grants Gateway access to `operator` only.
fn caller(node: &str) -> Caller {
    Caller::Node(node.to_owned())
}

/// An incomplete draft: a one-subtask brief with no sections, which the move to todo would refuse.
fn draft() -> Value {
    json!({
        "project_id": 1,
        "title": "Save drafts",
        "brief": "Draft.",
        "subtasks": [{"title": "Only", "brief": "x"}],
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
    assert!(codes.contains(&"tasks.one_subtask"), "{codes:?}");
    // Nothing asked for a start.
    assert!(store::task_instance(id).await.unwrap().is_none());
    assert_eq!(
        read("operator", id).await["provenance"],
        created["provenance"]
    );
}

#[laravel::test(app = crate::workflow::wake_tests::app)]
async fn only_a_caller_with_gateway_access_reads_the_source_link(_app: Application) {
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
    assert_eq!(count("tasks").await, 2, "the task and its one subtask");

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
            .contains("either subtasks or its own deliverables")
    );

    let mut bad = draft();
    let fields = bad.as_object_mut().unwrap();
    // Two subtasks, so the one-subtask refusal of a todo create does not answer first.
    fields.insert(
        "subtasks".into(),
        json!([{"title": "a", "brief": "x"}, {"title": "b", "brief": "x"}]),
    );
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
    let created = tasks::create(None, &json!({"project_id": 1, "title": "t", "brief": "b"}))
        .await
        .unwrap();
    assert_eq!(created["provenance"], Value::Null);
    assert_eq!(count("task_submissions").await, 0);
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
