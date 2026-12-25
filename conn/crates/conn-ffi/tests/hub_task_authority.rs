//! The phone sees Hub's task actions and review approval exactly as Hub sent them: the real shared
//! decoder reads a fake Gateway, and every iPhone projection (list summary, detail, receipt row,
//! Tasks tab row) carries the same actions and approval identity with no local availability filter.
//!
//! The assertions compare the serialized `hub` value so this file compiles against older bindings.

#![expect(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test helpers panic as the assertion"
)]

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use conn_ffi::{FfiPhoneTasks, FfiTaskDetail, FfiTaskSummary, phone_tasks_view, task_receipt_row};
use conn_orbit::OrbitTasksClient;
use conn_orbit::gateway::{
    GatewayError, GatewayMethod, GatewayRequest, GatewayResponse, GatewayTransport,
};
use conn_orbit::tasks::TasksListQuery;
use futures::executor::block_on;
use futures::future::BoxFuture;
use serde_json::{Value, json};

const FIXTURE: &str = include_str!("../../conn-orbit/testdata/task_hub_review.json");
const APPROVAL: &str = "a4c2e7f1-93b8-4d6a-b5e0-2f71c8d94a3e";
const NOW_MS: i64 = 1_797_000_000_000;

/// A Gateway that answers `/tasks`, `/tasks/{id}` and `/instances`, and records every request.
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
            path if path.ends_with("/agents") => json!({"data": []}),
            path => {
                let id: i64 = path
                    .strip_prefix("/tasks/")
                    .and_then(|id| id.parse().ok())
                    .unwrap_or_else(|| panic!("unexpected path {path}"));
                let task = tasks
                    .into_iter()
                    .find(|task| task["id"] == id)
                    .unwrap_or_else(|| panic!("unknown task {id}"));
                json!({ "data": task })
            }
        }
    }

    fn assert_read_only(&self) {
        for request in self.requests.lock().unwrap().iter() {
            assert_eq!(request.method, GatewayMethod::Get, "{request:?}");
            assert!(request.body.is_none(), "{request:?}");
            assert!(
                request.path == "/tasks"
                    || request.path == "/instances"
                    || request.path.starts_with("/tasks/"),
                "decoding never queries or wakes a task Instance: {request:?}"
            );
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

fn review_task() -> Value {
    let fixture: Value = serde_json::from_str(FIXTURE).expect("fixture JSON");
    fixture["data"].clone()
}

fn task(id: i64, edit: impl FnOnce(&mut Value)) -> Value {
    let mut task = review_task();
    task["id"] = json!(id);
    edit(&mut task);
    task
}

fn expected(actions: &[&str], approval: Option<&str>) -> Value {
    json!({
        "power": "Awake",
        "setup": "Ready",
        "station": "Usable",
        "available_actions": actions,
        "review_approval_id": approval,
    })
}

/// Every phone projection of task `id`, as serialized `hub` values, after checking they agree.
fn phone_hub(client: &OrbitTasksClient, id: i64) -> Value {
    let page = block_on(client.list_tasks(&TasksListQuery::default())).expect("list tasks");
    assert_eq!(page.skipped, 0, "every row decodes");
    let summaries: Vec<FfiTaskSummary> = page.tasks.iter().map(FfiTaskSummary::from).collect();
    let summary = summaries
        .iter()
        .find(|task| task.id == id)
        .expect("listed task")
        .clone();
    let detail = FfiTaskDetail::from(block_on(client.get_task_record(id)).expect("task detail"));
    let receipt = task_receipt_row(summary.clone(), NOW_MS);
    let view = phone_tasks_view(
        FfiPhoneTasks {
            tasks: summaries,
            running_durations_ms: HashMap::new(),
            lane_counts: None,
            done_next_cursor: None,
        },
        summary.lane,
        String::new(),
        NOW_MS,
    );
    let row = view
        .rows
        .iter()
        .find(|row| row.id == id)
        .expect("Tasks tab row");

    let hub = serde_json::to_value(&summary.hub).expect("serialize hub");
    for (name, other) in [
        ("detail", &detail.summary.hub),
        ("receipt row", &receipt.hub),
        ("Tasks tab row", &row.hub),
    ] {
        assert_eq!(
            serde_json::to_value(other).unwrap(),
            hub,
            "{name} of task {id}"
        );
    }
    hub
}

#[test]
fn phone_receives_every_hub_action_and_the_exact_approval() {
    let gateway = FakeGateway::with(vec![review_task()]);
    let client = OrbitTasksClient::new(gateway.clone());
    assert_eq!(
        phone_hub(&client, 7312),
        expected(&["Complete", "Cancel", "RequestChanges"], Some(APPROVAL))
    );

    // Other phone facts survive the projection.
    let detail = FfiTaskDetail::from(block_on(client.get_task_record(7312)).unwrap());
    let summary = serde_json::to_value(&detail.summary).unwrap();
    assert_eq!(summary["status"], "WaitingForReview");
    assert_eq!(summary["status_text"], "Waiting for review");
    assert_eq!(summary["instance_id"], 4188);
    assert_eq!(summary["project"]["code"], "AAB");
    assert_eq!(
        detail.brief,
        "Return 404, not 500, when the Project is missing."
    );
    gateway.assert_read_only();
}

#[test]
fn phone_follows_hub_where_the_old_filter_disagreed() {
    let tasks = vec![
        // Offered by Hub, hidden by the old filter.
        task(7312, |t| {
            t["hub"]["available_actions"] = json!(["start", "cancel"]);
            t["hub"]["review_approval_id"] = Value::Null;
        }),
        task(7320, |t| {
            t["status"] = json!("backlog");
            t["instance_id"] = Value::Null;
            t["todo_readiness"] = json!({
                "ready": false,
                "issues": [{ "code": "tasks.brief_invalid", "message": "Missing section." }]
            });
            t["hub"]["available_actions"] = json!(["move_to_todo", "cancel"]);
            t["hub"]["review_approval_id"] = Value::Null;
        }),
        // Withheld by Hub, allowed by the old filter.
        task(7321, |t| {
            t["hub"]["available_actions"] = json!(["cancel"]);
            t["hub"]["review_approval_id"] = Value::Null;
        }),
    ];
    let gateway = FakeGateway::with(tasks);
    let client = OrbitTasksClient::new(gateway.clone());
    assert_eq!(
        phone_hub(&client, 7312),
        expected(&["Start", "Cancel"], None)
    );
    assert_eq!(
        phone_hub(&client, 7320),
        expected(&["MoveToTodo", "Cancel"], None)
    );
    assert_eq!(phone_hub(&client, 7321), expected(&["Cancel"], None));
    gateway.assert_read_only();
}

#[test]
fn phone_keeps_absent_approval_empty_actions_and_ignores_unknown_ones() {
    let tasks = vec![
        task(7313, |t| {
            t["hub"]
                .as_object_mut()
                .unwrap()
                .remove("review_approval_id");
        }),
        task(7314, |t| t["hub"]["review_approval_id"] = Value::Null),
        task(7315, |t| {
            t["hub"]["available_actions"] = json!([]);
            t["hub"]["review_approval_id"] = Value::Null;
        }),
        task(7330, |t| {
            t["hub"]["available_actions"] = json!([
                "future_action",
                "request_changes",
                "complete",
                "request_changes",
                "cancel"
            ]);
        }),
        task(7331, |t| {
            t["hub"]["available_actions"] = json!(["future_action"]);
            t["hub"]["review_approval_id"] = Value::Null;
        }),
        // An older response, before Hub state.
        task(7340, |t| {
            t.as_object_mut().unwrap().remove("hub");
        }),
        // An older Hub object, before review approvals.
        task(7341, |t| {
            t["hub"] = json!({
                "power": "awake", "setup": "ready", "conn_server": "usable",
                "available_actions": ["complete", "cancel"]
            });
        }),
    ];
    let gateway = FakeGateway::with(tasks);
    let client = OrbitTasksClient::new(gateway.clone());
    let offered = ["Complete", "Cancel", "RequestChanges"];
    assert_eq!(phone_hub(&client, 7313), expected(&offered, None));
    assert_eq!(phone_hub(&client, 7314), expected(&offered, None));
    assert_eq!(phone_hub(&client, 7315), expected(&[], None));
    assert_eq!(
        phone_hub(&client, 7330),
        expected(&["RequestChanges", "Complete", "Cancel"], Some(APPROVAL))
    );
    assert_eq!(phone_hub(&client, 7331), expected(&[], None));
    assert_eq!(phone_hub(&client, 7340), Value::Null);
    assert_eq!(
        phone_hub(&client, 7341),
        expected(&["Complete", "Cancel"], None)
    );
    gateway.assert_read_only();
}

#[test]
fn phone_drops_stale_actions_and_approval_after_hub_changes() {
    let gateway = FakeGateway::with(vec![review_task()]);
    let client = OrbitTasksClient::new(gateway.clone());
    assert_eq!(
        phone_hub(&client, 7312),
        expected(&["Complete", "Cancel", "RequestChanges"], Some(APPROVAL))
    );

    gateway.replace(vec![task(7312, |t| {
        t["hub"]["available_actions"] = json!(["cancel"]);
        t["hub"]["review_approval_id"] = Value::Null;
    })]);
    assert_eq!(phone_hub(&client, 7312), expected(&["Cancel"], None));

    let renewed = "e81d5b3a-0c47-4f29-9a6e-d2b4c7f8a105";
    gateway.replace(vec![task(7312, |t| {
        t["hub"]["review_approval_id"] = json!(renewed);
    })]);
    assert_eq!(
        phone_hub(&client, 7312),
        expected(&["Complete", "Cancel", "RequestChanges"], Some(renewed))
    );
    gateway.assert_read_only();
}
