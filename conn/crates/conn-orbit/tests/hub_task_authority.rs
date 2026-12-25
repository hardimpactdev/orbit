//! Hub is authoritative for a task's actions and its review approval: the shared decoder carries
//! `hub.available_actions` and `hub.review_approval_id` exactly as Hub sent them, through list and
//! detail reads over a fake Gateway transport, without a local lifecycle filter.
//!
//! The assertions compare the serialized `hub` value so this file compiles against older models.

#![expect(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test helpers panic as the assertion"
)]

use std::sync::{Arc, Mutex};

use conn_orbit::OrbitTasksClient;
use conn_orbit::gateway::{
    GatewayError, GatewayMethod, GatewayRequest, GatewayResponse, GatewayTransport,
};
use conn_orbit::tasks::{TaskDetail, TaskSummary, TasksListQuery};
use futures::executor::block_on;
use futures::future::BoxFuture;
use serde_json::{Value, json};

const FIXTURE: &str = include_str!("../testdata/task_hub_review.json");
const APPROVAL: &str = "a4c2e7f1-93b8-4d6a-b5e0-2f71c8d94a3e";
const EARLIER_APPROVAL: &str = "0f9e8d7c-6b5a-4f3e-8d2c-1b0a9f8e7d6c";

/// A Gateway that answers `/tasks`, `/tasks/{id}` and `/instances` from the current task objects,
/// and records every request.
#[derive(Default)]
struct FakeGateway {
    tasks: Mutex<Vec<Value>>,
    requests: Mutex<Vec<GatewayRequest>>,
}

impl FakeGateway {
    fn with(tasks: Vec<Value>) -> Arc<Self> {
        Arc::new(Self {
            tasks: Mutex::new(tasks),
            requests: Mutex::default(),
        })
    }

    fn replace(&self, tasks: Vec<Value>) {
        *self.tasks.lock().unwrap() = tasks;
    }

    fn answer(&self, request: &GatewayRequest) -> Value {
        let tasks = self.tasks.lock().unwrap().clone();
        match request.path.as_str() {
            "/tasks" => json!({ "data": tasks, "meta": { "next_cursor": null } }),
            "/instances" => json!({
                "data": [{
                    "id": 4188, "name": "task-7312", "node": "beast", "status": "active",
                    "power": "awake", "conn": { "environment_id": "env-4188" }
                }],
                "meta": { "next_cursor": null }
            }),
            path => {
                let id: i64 = path
                    .strip_prefix("/tasks/")
                    .and_then(|id| id.parse().ok())
                    .unwrap_or_else(|| panic!("unexpected path {path}"));
                let task = tasks
                    .into_iter()
                    .find(|task| task["id"] == id)
                    .unwrap_or_else(|| panic!("unknown task {id}"));
                json!({ "data": task, "meta": { "request_id": "00000000-0000-0000-0000-000000000000" } })
            }
        }
    }
}

impl GatewayTransport for FakeGateway {
    fn send(
        &self,
        request: GatewayRequest,
    ) -> BoxFuture<'_, Result<GatewayResponse, GatewayError>> {
        let body = self.answer(&request).to_string();
        self.requests.lock().unwrap().push(request);
        Box::pin(async move { Ok(GatewayResponse { status: 200, body }) })
    }
}

/// The approved Hub task object from the fixture.
fn review_task() -> Value {
    let fixture: Value = serde_json::from_str(FIXTURE).expect("fixture JSON");
    fixture["data"].clone()
}

fn with_hub(mut task: Value, edit: impl FnOnce(&mut serde_json::Map<String, Value>)) -> Value {
    edit(task["hub"].as_object_mut().expect("hub object"));
    task
}

fn hub_value(summary: &TaskSummary) -> Value {
    serde_json::to_value(&summary.hub).expect("serialize hub")
}

fn expected_hub(actions: &[&str], approval: Option<&str>) -> Value {
    json!({
        "power": "awake",
        "setup": "ready",
        "conn_server": "usable",
        "available_actions": actions,
        "review_approval_id": approval,
    })
}

/// Reads `id` through the list and the detail, checking that both decode the same Hub state.
fn read(client: &OrbitTasksClient, id: i64) -> (TaskSummary, TaskDetail) {
    let page = block_on(client.list_tasks(&TasksListQuery::default())).expect("list tasks");
    assert_eq!(page.skipped, 0, "every row decodes");
    let row = page
        .tasks
        .into_iter()
        .find(|task| task.id == id)
        .expect("listed task");
    let detail = block_on(client.get_task(id)).expect("task detail");
    assert_eq!(
        hub_value(&row),
        hub_value(&detail.summary),
        "list/detail parity"
    );
    (row, detail)
}

fn assert_read_only(gateway: &FakeGateway) {
    let requests = gateway.requests.lock().unwrap();
    assert!(!requests.is_empty(), "the client read the Gateway");
    for request in requests.iter() {
        assert_eq!(request.method, GatewayMethod::Get, "{request:?}");
        assert!(request.body.is_none(), "{request:?}");
        assert!(
            request.path == "/tasks"
                || request.path == "/instances"
                || request
                    .path
                    .strip_prefix("/tasks/")
                    .is_some_and(|id| id.parse::<i64>().is_ok()),
            "decoding never queries or wakes a task Instance: {request:?}"
        );
    }
}

#[test]
fn approved_review_keeps_every_hub_action_and_the_exact_approval() {
    let gateway = FakeGateway::with(vec![review_task()]);
    let client = OrbitTasksClient::new(gateway.clone());
    let (row, detail) = read(&client, 7312);

    let expected = expected_hub(&["complete", "cancel", "request_changes"], Some(APPROVAL));
    assert_eq!(hub_value(&row), expected);
    assert_eq!(hub_value(&detail.summary), expected);
    // The current approval, not an earlier correction round's.
    assert_ne!(
        hub_value(&detail.summary)["review_approval_id"],
        EARLIER_APPROVAL
    );

    // Other facts survive.
    let summary = serde_json::to_value(&detail.summary).expect("serialize summary");
    assert_eq!(summary["id"], 7312);
    assert_eq!(summary["status"], "waiting_for_review");
    assert_eq!(summary["instance_id"], 4188);
    assert_eq!(summary["title"], "Return 404 for a missing Project");
    assert_eq!(summary["project"]["code"], "AAB");
    assert!(!detail.summary.needs_attention);
    assert_eq!(
        detail.brief,
        "Return 404, not 500, when the Project is missing."
    );
    assert_eq!(detail.deliverables.len(), 1);
    assert_read_only(&gateway);
}

#[test]
fn approval_identity_is_exact_and_absent_stays_absent() {
    // An opaque value is kept byte for byte: no trimming or case folding.
    let opaque = " Approval/7F3c:2a9e-ÄÖ ";
    let exact = with_hub(review_task(), |hub| {
        hub.insert("review_approval_id".into(), json!(opaque));
    });
    let missing = {
        let mut task = review_task();
        task["id"] = json!(7313);
        task["hub"]
            .as_object_mut()
            .unwrap()
            .remove("review_approval_id");
        task
    };
    let null = {
        let mut task = review_task();
        task["id"] = json!(7314);
        task["hub"]["review_approval_id"] = Value::Null;
        task
    };
    let gateway = FakeGateway::with(vec![exact, missing, null]);
    let client = OrbitTasksClient::new(gateway.clone());

    let (row, _) = read(&client, 7312);
    assert_eq!(
        hub_value(&row),
        expected_hub(&["complete", "cancel", "request_changes"], Some(opaque))
    );
    for id in [7313, 7314] {
        let (row, detail) = read(&client, id);
        let expected = expected_hub(&["complete", "cancel", "request_changes"], None);
        assert_eq!(hub_value(&row), expected, "task {id}");
        assert_eq!(hub_value(&detail.summary), expected, "task {id}");
    }
    assert_read_only(&gateway);
}

#[test]
fn hub_actions_win_where_the_old_lifecycle_filter_disagreed() {
    // Hub offers what a local lifecycle rule would hide: start on a held review, and move_to_todo
    // on a backlog task whose readiness the list saw as blocked.
    let offered = with_hub(review_task(), |hub| {
        hub.insert("available_actions".into(), json!(["start", "cancel"]));
        hub.insert("review_approval_id".into(), Value::Null);
    });
    let backlog = {
        let mut task = review_task();
        task["id"] = json!(7320);
        task["status"] = json!("backlog");
        task["instance_id"] = Value::Null;
        task["todo_readiness"] = json!({
            "ready": false,
            "issues": [{ "code": "tasks.brief_invalid", "message": "Missing section." }]
        });
        task["hub"]["available_actions"] = json!(["move_to_todo", "cancel"]);
        task["hub"]["review_approval_id"] = Value::Null;
        task
    };
    // Hub withholds what a local lifecycle rule would allow: complete on a task waiting for review.
    let withheld = {
        let mut task = review_task();
        task["id"] = json!(7321);
        task["hub"]["available_actions"] = json!(["cancel"]);
        task["hub"]["review_approval_id"] = Value::Null;
        task
    };
    let gateway = FakeGateway::with(vec![offered, backlog, withheld]);
    let client = OrbitTasksClient::new(gateway.clone());

    let (row, detail) = read(&client, 7312);
    assert_eq!(hub_value(&row), expected_hub(&["start", "cancel"], None));
    assert_eq!(
        hub_value(&detail.summary),
        expected_hub(&["start", "cancel"], None)
    );

    let (row, _) = read(&client, 7320);
    assert_eq!(
        hub_value(&row),
        expected_hub(&["move_to_todo", "cancel"], None)
    );

    let (row, detail) = read(&client, 7321);
    assert_eq!(hub_value(&row), expected_hub(&["cancel"], None));
    assert_eq!(hub_value(&detail.summary), expected_hub(&["cancel"], None));
    assert_read_only(&gateway);
}

#[test]
fn empty_unknown_and_duplicate_actions_grant_nothing_extra() {
    let empty = with_hub(review_task(), |hub| {
        hub.insert("available_actions".into(), json!([]));
        hub.insert("review_approval_id".into(), Value::Null);
    });
    let future = {
        let mut task = review_task();
        task["id"] = json!(7330);
        task["hub"]["available_actions"] = json!([
            "future_action",
            "request_changes",
            "complete",
            "request_changes",
            7,
            null,
            "cancel"
        ]);
        task
    };
    let only_unknown = {
        let mut task = review_task();
        task["id"] = json!(7331);
        task["hub"]["available_actions"] = json!(["future_action"]);
        task["hub"]["review_approval_id"] = Value::Null;
        task
    };
    let absent = {
        let mut task = review_task();
        task["id"] = json!(7332);
        let hub = task["hub"].as_object_mut().unwrap();
        hub.remove("available_actions");
        hub.remove("review_approval_id");
        task
    };
    let gateway = FakeGateway::with(vec![empty, future, only_unknown, absent]);
    let client = OrbitTasksClient::new(gateway.clone());

    let (row, detail) = read(&client, 7312);
    assert_eq!(hub_value(&row), expected_hub(&[], None));
    assert_eq!(hub_value(&detail.summary), expected_hub(&[], None));

    let (row, _) = read(&client, 7330);
    assert_eq!(
        hub_value(&row),
        expected_hub(&["request_changes", "complete", "cancel"], Some(APPROVAL))
    );

    for id in [7331, 7332] {
        let (row, _) = read(&client, id);
        assert_eq!(hub_value(&row), expected_hub(&[], None), "task {id}");
    }
    assert_read_only(&gateway);
}

#[test]
fn older_task_responses_decode_as_before() {
    // Before Hub state: no `hub` object at all.
    let mut no_hub = review_task();
    no_hub.as_object_mut().unwrap().remove("hub");
    // Before review approvals: a Hub object with neither request_changes nor an approval ID.
    let mut no_approval = review_task();
    no_approval["id"] = json!(7340);
    no_approval["hub"] = json!({
        "power": "awake", "setup": "ready", "conn_server": "usable",
        "available_actions": ["complete", "cancel"]
    });
    // Simulate the same running task before Hub state existed.
    let mut live: Value =
        serde_json::from_str(include_str!("../testdata/task_show_6296.json")).unwrap();
    live["data"].as_object_mut().unwrap().remove("hub");
    let gateway = FakeGateway::with(vec![no_hub, no_approval, live["data"].clone()]);
    let client = OrbitTasksClient::new(gateway.clone());

    let (row, detail) = read(&client, 7312);
    assert_eq!(hub_value(&row), Value::Null);
    assert!(detail.summary.hub.is_none());
    assert_eq!(
        serde_json::to_value(&detail.summary).unwrap()["status"],
        "waiting_for_review"
    );

    let (row, _) = read(&client, 7340);
    assert_eq!(hub_value(&row), expected_hub(&["complete", "cancel"], None));

    let (row, detail) = read(&client, 6296);
    assert!(row.hub.is_none());
    assert_eq!(detail.summary.title, "Stabilise flaky browser tests");
    assert_read_only(&gateway);
}

#[test]
fn a_changed_hub_read_carries_no_stale_action_or_approval() {
    let gateway = FakeGateway::with(vec![review_task()]);
    let client = OrbitTasksClient::new(gateway.clone());

    let (before, _) = read(&client, 7312);
    assert_eq!(
        hub_value(&before),
        expected_hub(&["complete", "cancel", "request_changes"], Some(APPROVAL))
    );

    // The correction was requested: Hub no longer offers it and clears the approval.
    gateway.replace(vec![with_hub(review_task(), |hub| {
        hub.insert("available_actions".into(), json!(["cancel"]));
        hub.insert("review_approval_id".into(), Value::Null);
    })]);
    let (after, detail) = read(&client, 7312);
    assert_eq!(hub_value(&after), expected_hub(&["cancel"], None));
    assert_eq!(hub_value(&detail.summary), expected_hub(&["cancel"], None));

    // A new approval of the same commit has a new identity.
    let renewed = "e81d5b3a-0c47-4f29-9a6e-d2b4c7f8a105";
    gateway.replace(vec![with_hub(review_task(), |hub| {
        hub.insert("review_approval_id".into(), json!(renewed));
    })]);
    let (again, _) = read(&client, 7312);
    assert_eq!(
        hub_value(&again),
        expected_hub(&["complete", "cancel", "request_changes"], Some(renewed))
    );
    assert_read_only(&gateway);
}
