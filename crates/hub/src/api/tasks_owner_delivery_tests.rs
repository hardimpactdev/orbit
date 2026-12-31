//! A task's events on their way from the Hub's API to the Orbit Agent that serves the owner thread's environment
//! (`task/owner-delivery`): the node's own Conn Server or a running Instance's, and the replay when either returns.

use std::time::Duration;

use tokio::sync::mpsc;

use super::*;
use crate::presence::ConnId;

struct Calls(mpsc::UnboundedReceiver<(String, Value)>);

impl Calls {
    /// The next `task.deliver` call: its node, the Instance it names, and the event.
    async fn next(&mut self) -> (String, Value, Value) {
        let (node, params) = tokio::time::timeout(Duration::from_secs(10), self.0.recv())
            .await
            .expect("no delivery call")
            .unwrap();
        (node, params["instance_id"].clone(), params["event"].clone())
    }
}

/// A Hub whose Agents take a task event unless its thread is in `deaf`, whose Conn Server does not answer.
fn hub(deaf: std::sync::Arc<std::sync::Mutex<Vec<String>>>) -> (Application, Calls) {
    let (tx, rx) = mpsc::unbounded_channel();
    let app = crate::app::testing_builder(move |state| {
        let (tx, deaf) = (tx.clone(), std::sync::Arc::clone(&deaf));
        let agent = crate::bus::fake::Agent::new_with_node(move |node, kind, params| {
            if kind != "task.deliver" {
                return Ok(json!({}));
            }
            tx.send((node.to_owned(), params.clone())).unwrap();
            let event = &params["event"];
            let thread = event["threadId"].as_str().unwrap();
            if deaf.lock().unwrap().iter().any(|deaf| deaf == thread) {
                return Ok(
                    json!({"outcome": "retryable", "code": "conn.unavailable", "message": ""}),
                );
            }
            Ok(json!({"outcome": "delivered", "posted": event["wake"], "synced": true}))
        });
        state.bus = std::sync::Arc::new(
            crate::bus::Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent),
        );
    })
    .create();
    (app, Calls(rx))
}

async fn rows() -> Vec<(i64, String)> {
    db::sql("SELECT sequence, state FROM task_deliveries ORDER BY sequence")
        .unwrap()
        .select()
        .await
        .unwrap()
        .iter()
        .map(|row| (row.try_get(0).unwrap(), row.try_get(1).unwrap()))
        .collect()
}

/// Waits until `count` rows hold and each is in `state`.
async fn settled(count: usize, state: &str) {
    for _ in 0..400 {
        let rows = rows().await;
        if rows.len() == count && rows.iter().all(|row| row.1 == state) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("{:?}", rows().await);
}

async fn owned(s: &TestState, project: i64, environment: &str, thread: &str) -> Value {
    let (status, body) = create(
        s,
        json!({"project_id": project, "title": "Fix", "brief": READY, "objectives": command(),
            "owner": {"environment_id": environment, "thread_id": thread}}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    body["data"].clone()
}

#[tokio::test]
async fn task_events_reach_the_owners_conn_server_and_replay_when_its_node_or_instance_returns() {
    let deaf = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let (app, mut calls) = hub(std::sync::Arc::clone(&deaf));
    app.scope(async || {
        let (s, project) = ready(&app).await;
        let app_state = app.resolve::<crate::AppState>().await;
        let now = chrono::Utc::now();
        db::insert_node("host", "10.44.0.50", &[], now)
            .await
            .unwrap();
        let seal = app_state.bus.agent().unwrap().seal_key("host");
        db::record_seal_key("host", &seal).await.unwrap();
        db::conn::upsert_node_env(
            "host",
            "env-host",
            "host",
            "https://host.test",
            "session",
            None,
            None,
            now,
        )
        .await
        .unwrap();
        let instance =
            orbit_hub_test_support::instance_on("host", "demo", "generic", "active").await;
        db::conn::reserve(instance, "host", "host.test", (8000, 8010), now)
            .await
            .unwrap()
            .unwrap();
        db::conn::set_environment_id(instance, "env-guest", now)
            .await
            .unwrap();

        // The node's own Conn Server, without an Instance.
        let task = owned(&s, project, "env-host", "on-host").await;
        let (node, named, event) = calls.next().await;
        assert_eq!((node.as_str(), named), ("host", Value::Null));
        assert_eq!(event["eventKind"], "state_changed");
        assert_eq!(event["task"]["taskId"], task["id"]);
        assert_eq!(
            event["task"]["taskKey"],
            format!("{}-1", task["project"]["code"].as_str().unwrap())
        );
        settled(1, "delivered").await;

        // Neither owner's Conn Server answers now.
        deaf.lock()
            .unwrap()
            .extend(["on-host".to_owned(), "in-guest".to_owned()]);
        let (status, _) = update(
            &s,
            &task["id"],
            json!({"owner": {"environment_id": "env-guest", "thread_id": "in-guest"}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let mut first = [calls.next().await, calls.next().await];
        first.sort_by_key(|call| call.2["sequence"].as_u64());
        assert_eq!(
            first.clone().map(|(_, named, event)| (
                named,
                event["eventKind"].clone(),
                event["wake"].clone()
            )),
            [
                (Value::Null, json!("owner_unbound"), json!(false)),
                (json!(instance), json!("state_changed"), json!(false)),
            ]
        );

        // The Instance wakes: only what waits for its own Conn Server goes, as it was.
        deaf.lock().unwrap().clear();
        let guest = db::instances::get(instance).await.unwrap().unwrap();
        crate::operations::power::record_awake(&app_state, &guest)
            .await
            .unwrap();
        assert_eq!(calls.next().await, first[1]);
        for _ in 0..400 {
            if rows().await[2].1 == "delivered" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            rows()
                .await
                .into_iter()
                .map(|row| row.1)
                .collect::<Vec<_>>(),
            ["delivered", "pending", "delivered"]
        );
        // The node connects.
        crate::presence::test_connect(&app_state, "host", ConnId::new("S1", 1), now).await;
        assert_eq!(calls.next().await, first[0]);
        settled(3, "delivered").await;
        assert!(calls.0.try_recv().is_err(), "each event was sent once more");
    })
    .await;
}

/// An environment the Hub knows can come back, however long its node is away. One whose Instance was removed never does.
#[tokio::test]
async fn an_environment_that_was_removed_fails_for_good_and_one_that_is_away_waits() {
    let (app, mut calls) = hub(std::sync::Arc::default());
    app.scope(async || {
        let (s, project) = ready(&app).await;
        let now = chrono::Utc::now();
        // The node never connected, so it takes no calls.
        db::insert_node("host", "10.44.0.50", &[], now)
            .await
            .unwrap();
        let instance =
            orbit_hub_test_support::instance_on("host", "demo", "generic", "active").await;
        db::conn::reserve(instance, "host", "host.test", (8000, 8010), now)
            .await
            .unwrap()
            .unwrap();
        db::conn::set_environment_id(instance, "env-guest", now)
            .await
            .unwrap();
        let errors = async || -> Vec<(String, Option<String>)> {
            db::sql("SELECT state, last_error FROM task_deliveries ORDER BY sequence")
                .unwrap()
                .select()
                .await
                .unwrap()
                .iter()
                .map(|row| (row.try_get(0).unwrap(), row.try_get(1).unwrap()))
                .collect()
        };
        let reaches = async |wanted: Vec<(&str, Option<&str>)>| {
            let wanted: Vec<_> = wanted
                .into_iter()
                .map(|(state, error)| (state.to_owned(), error.map(str::to_owned)))
                .collect();
            for _ in 0..400 {
                if errors().await == wanted {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert_eq!(errors().await, wanted);
        };
        let attention = async |task: &Value| {
            let id = task["id"].as_i64().unwrap();
            db::sql("SELECT attention_reason FROM tasks WHERE id = ?1")
                .unwrap()
                .bind(id)
                .scalar::<Option<String>>()
                .await
                .unwrap()
                .flatten()
        };

        let task = owned(&s, project, "env-guest", "in-guest").await;
        reaches(vec![("pending", Some("conn.node_unavailable"))]).await;
        assert_eq!(attention(&task).await, None);

        db::instances::delete(instance).await.unwrap();
        let (status, _) = update(&s, &task["id"], json!({"title": "Fix it"})).await;
        assert_eq!(status, StatusCode::OK);
        // Updating the task coalesces the superseded pending `state_changed` row, leaving the
        // latest state event and the attention flag's own: each fails permanently once.
        reaches(vec![("failed", Some("conn.environment_missing")); 2]).await;
        assert_eq!(
            attention(&task).await.as_deref(),
            Some("owner_environment_missing")
        );
        assert!(calls.0.try_recv().is_err(), "no Agent is called");
    })
    .await;
}
