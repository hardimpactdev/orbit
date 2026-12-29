use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;
use uuid::Uuid;

use axum::http::{Method, StatusCode};
use laravel::Application;
use serde_json::json;

use crate::api::tests::{call, finished, state};
use crate::{AppState, db, realtime::*};
use chrono::Utc;
use serde_json::Value;

/// A subscribed client: every event published on `<prefix>.events.>`.
#[derive(Clone, Default)]
struct Client(Arc<Mutex<Vec<(String, Value)>>>);

impl Client {
    fn publish(&self) -> impl FnMut(String, Vec<u8>) -> std::future::Ready<bool> + '_ {
        |subject, payload| {
            if subject.starts_with("orbit.events.") {
                let event: Value = serde_json::from_slice(&payload).unwrap();
                self.0.lock().unwrap().push((subject, event));
            }
            std::future::ready(true)
        }
    }

    fn types(&self) -> HashSet<String> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .map(|(_, e)| e["type"].as_str().unwrap().to_owned())
            .collect()
    }

    fn all(&self) -> Vec<(String, Value)> {
        self.0.lock().unwrap().clone()
    }
}

/// An offline app-dev node and a Laravel Project, as the Instance tests set them up.
async fn fleet(s: &crate::api::tests::TestState) {
    db::insert_node("dev", "10.0.0.5", &["app-dev".into()], Utc::now())
        .await
        .unwrap();
    db::set_role("dev", "app-dev", "active", Utc::now())
        .await
        .unwrap();
    let (status, body) = call(
        s,
        Method::POST,
        "/api/v1/projects",
        Some(json!({"slug": "shop", "type": "laravel-app",
            "repository_url": "https://github.com/acme/shop.git", "root": "public", "default_branch": "main"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

/// Operations that change each record kind: instance:create (an Instance and its Route), node:role:add and
/// process:create, each run to its end (the node is offline, so each fails there).
async fn operate(s: &crate::api::tests::TestState) {
    let starts = [
        (
            "/api/v1/instances",
            json!({"project": "shop", "node": "dev", "name": "default", "domain": "shop.orbit"}),
        ),
        ("/api/v1/nodes/dev/roles", json!({"role": "database"})),
        (
            "/api/v1/processes",
            json!({"target_type": "node", "target_id": "dev", "name": "web",
            "runtime": "systemd", "command": ["/usr/bin/sleep", "infinity"],
            "environment": {"API_KEY": "hunter2hunter2"}, "start": true}),
        ),
    ];
    for (path, body) in starts {
        let (status, op) = call(s, Method::POST, path, Some(body)).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{path}: {op}");
        finished(s, op["data"]["id"].as_str().unwrap()).await;
    }
}

#[laravel::test(app = crate::app::testing)]
async fn a_subscribed_client_receives_each_record_kind_an_operation_changes(app: Application) {
    let s = state(&app).await;
    fleet(&s).await;
    // Nothing queued so far goes to this client.
    drain(&s, |_, _| std::future::ready(true)).await;

    operate(&s).await;
    let client = Client::default();
    drain(&s, client.publish()).await;

    let types = client.types();
    for kind in [
        "instance.created",
        "instance.updated",
        "route.created",
        "node.updated",
        "process.created",
        "process.updated",
        "operation.created",
        "operation.updated",
        "activity.created",
    ] {
        assert!(types.contains(kind), "no {kind} in {types:?}");
    }
    for (subject, event) in client.all() {
        assert_eq!(
            subject,
            format!("orbit.events.{}", event["type"].as_str().unwrap())
        );
        assert!(
            event["at"].is_string() && event["data"].is_object(),
            "{event}"
        );
        assert!(
            !event.to_string().contains("hunter2"),
            "a secret was pushed: {event}"
        );
    }
    // The data is the fixed commit-time snapshot: no Process spec/runtime_config, no Operation
    // input/result, and Activity carries request_id without properties.
    let process = client
        .all()
        .into_iter()
        .rev()
        .find(|(_, e)| e["type"] == "process.updated")
        .unwrap()
        .1;
    assert_eq!(process["data"]["status"], "failed");
    assert!(
        process["data"].get("runtime_config").is_none(),
        "process snapshot must omit runtime_config: {process}"
    );
    let operation = client
        .all()
        .into_iter()
        .find(|(_, e)| e["type"] == "operation.created")
        .unwrap()
        .1;
    assert!(
        operation["data"].get("input").is_none() && operation["data"].get("result").is_none(),
        "operation snapshot must omit input and result: {operation}"
    );
    assert_eq!(operation["data"]["status"], "running");
    assert!(operation["data"]["progress"].is_array());
    let activity = client
        .all()
        .into_iter()
        .find(|(_, e)| e["type"] == "activity.created")
        .unwrap()
        .1;
    assert!(activity["data"]["request_id"].is_string(), "{activity}");
    assert!(activity["data"].get("properties").is_none(), "{activity}");
    let node = client
        .all()
        .into_iter()
        .find(|(_, e)| e["type"] == "node.updated")
        .unwrap()
        .1;
    assert_eq!(node["id"], "dev");
    assert_eq!(node["data"]["name"], "dev");
    assert!(node["data"]["roles"].is_array(), "{node}");

    // Every row went out once: a second pass sends nothing.
    let again = Client::default();
    assert_eq!(drain(&s, again.publish()).await, 0);
}

#[laravel::test(app = crate::app::testing)]
async fn snapshots_are_taken_at_commit_and_go_out_in_commit_order(app: Application) {
    let s = state(&app).await;
    fleet(&s).await;
    drain(&s, |_, _| std::future::ready(true)).await;
    db::reenroll_node_with_settings(
        "dev",
        "10.0.0.6",
        &["app-dev".into()],
        &orbit_proto::RoleSettings::default(),
        None,
        Utc::now(),
    )
    .await
    .unwrap();
    assert!(db::node_removal::delete("dev", false).await.unwrap());

    let client = Client::default();
    drain(&s, client.publish()).await;
    let events = client.all();
    let node_events: Vec<_> = events
        .iter()
        .filter(|(_, e)| e["type"].as_str().unwrap().starts_with("node."))
        .collect();
    // The update's snapshot was read when it committed, so the later delete does not lose it.
    assert_eq!(node_events.len(), 2, "{node_events:?}");
    assert_eq!(node_events[0].1["type"], "node.updated");
    assert_eq!(node_events[0].1["data"]["host"], "10.0.0.6");
    assert_eq!(node_events[1].1["type"], "node.deleted");
    assert_eq!(node_events[1].1["data"], json!({"name": "dev"}));
}

#[laravel::test(app = crate::app::testing)]
async fn node_rename_publishes_the_scrubbed_pair_only_after_commit(app: Application) {
    let s = state(&app).await;
    fleet(&s).await;
    db::sql("UPDATE nodes SET wireguard_public_key = 'fixture-node-key' WHERE name = 'dev'")
        .unwrap()
        .update()
        .await
        .unwrap();
    drain(&s, |_, _| std::future::ready(true)).await;

    let rollback: db::Result<()> = db::transaction(async |_| {
        db::node_settings::rename(db::node_ids::require("dev").await?, "rolled-back").await?;
        assert_eq!(drain(&s, |_, _| std::future::ready(true)).await, 0);
        Err(laravel::Error::msg("roll back the rename"))
    })
    .await;
    assert!(rollback.is_err());
    assert_eq!(drain(&s, |_, _| std::future::ready(true)).await, 0);
    assert!(db::get_node("dev").await.unwrap().is_some());

    let (status, body) = call(
        &s,
        Method::PATCH,
        "/api/v1/nodes/dev",
        Some(json!({"name": "renamed"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(db::get_node("renamed").await.unwrap().is_some());
    assert!(db::get_node("dev").await.unwrap().is_none());

    let client = Client::default();
    drain(&s, client.publish()).await;
    let events: Vec<_> = client
        .all()
        .into_iter()
        .filter(|(subject, _)| subject.starts_with("orbit.events.node."))
        .collect();
    assert_eq!(events.len(), 2, "{events:?}");
    assert_eq!(events[0].0, "orbit.events.node.deleted");
    assert_eq!(events[0].1["id"], "dev");
    assert_eq!(events[0].1["data"], json!({"name": "dev"}));
    assert_eq!(events[1].0, "orbit.events.node.updated");
    assert_eq!(events[1].1["id"], "renamed");
    assert_eq!(events[1].1["data"]["name"], "renamed");
    assert!(!events[1].1.to_string().contains("fixture-node-key"));
    assert!(events[1].1["data"].get("wireguard_public_key").is_none());
}

/// The keys of each event type's `data`, as clients read them.
fn shape(kind: &str) -> Vec<&'static str> {
    let mut keys = match kind {
        "node.created" | "node.updated" => vec![
            "name",
            "host",
            "roles",
            "online",
            "possibly_outdated",
            "health",
            "reboot_required",
            "kernel",
            "time",
            "dns",
            "wireguard",
            "broker",
            "dns_resolution",
            "private_route",
            "agent",
            "ai_router_direct_ready",
            "wireguard_ip",
            "lan_ip",
            "last_seen",
            "version",
            "created_at",
            "platform",
        ],
        "node.deleted" => vec!["name"],
        "instance.created" | "instance.updated" => vec![
            "id",
            "project",
            "project_id",
            "node",
            "worker_node",
            "name",
            "status",
            "branch",
            "domain",
            "url",
            "container",
            "kind",
            "power",
            "ip",
            "remote_control",
            "starting_commit",
            "created_at",
            "updated_at",
        ],
        "instance.deleted" => vec!["id", "name", "project_id", "node", "worker_node"],
        "route.created" | "route.updated" => vec![
            "id",
            "domain",
            "publication",
            "node",
            "instance_id",
            "upstream",
            "web_root",
            "status",
            "targets",
            "updated_at",
        ],
        "route.deleted" => vec!["id", "domain", "node"],
        "cluster.created" | "cluster.updated" => vec![
            "id",
            "name",
            "tld",
            "state",
            "mode",
            "router",
            "router_status",
            "retiring_router",
            "nodes",
            "created_at",
            "updated_at",
        ],
        "cluster.deleted" => vec!["id", "name"],
        "process.created" | "process.updated" => vec![
            "id",
            "node",
            "instance_id",
            "name",
            "runtime",
            "desired_state",
            "status",
            "runtime_status",
            "updated_at",
        ],
        "process.deleted" => vec!["id", "name", "node", "instance_id"],
        "schedule.created" | "schedule.updated" => vec![
            "id",
            "instance_id",
            "node",
            "target_type",
            "target_id",
            "project_schedule_id",
            "name",
            "calendar",
            "timeout_seconds",
            "desired_timer_state",
            "status",
            "failed_step",
            "error_code",
            "last_run_at",
            "last_run_status",
            "last_run_exit_code",
            "timer_state",
            "created_at",
            "updated_at",
            "user",
            "working_directory",
        ],
        "schedule.deleted" => vec!["id", "name", "node", "instance_id"],
        "tool.created" | "tool.updated" => vec![
            "id",
            "node",
            "manager",
            "package",
            "display_name",
            "status",
            "installed_version",
            "available_version",
            "needs_quit",
            "updates_checked_at",
            "failed_operation",
            "error_code",
            "repository",
            "desired_version",
            "version_constraint",
            "owned",
            "core",
            "pinned",
            "created_at",
            "updated_at",
        ],
        "tool.deleted" => vec!["id", "node", "manager", "package"],
        "operation.created" | "operation.updated" => vec![
            "id",
            "node",
            "kind",
            "status",
            "error",
            "created_at",
            "finished_at",
            "progress",
        ],
        "activity.created" => vec![
            "id",
            "request_id",
            "command",
            "status",
            "error_code",
            "message",
            "caller_node",
            "target_node",
            "target_type",
            "target_id",
            "operation_id",
            "duration_ms",
            "created_at",
        ],
        "pull_request.invalidated" | "annotation.invalidated" => vec![],
        other => panic!("unknown event type {other}"),
    };
    keys.sort_unstable();
    keys
}

/// Every core record event carries its fixed envelope and snapshot.
#[laravel::test(app = crate::app::testing)]
async fn every_former_trigger_still_sends_its_event_with_the_same_shape(app: Application) {
    use crate::db::{activities, instances, processes, routes, schedules};

    let s = state(&app).await;
    fleet(&s).await;
    drain(&s, |_, _| std::future::ready(true)).await;
    let now = Utc::now();
    let mut expected: Vec<(&str, Value)> = Vec::new();

    // node.* (record_node_created, record_node_updated, record_node_role_*).
    db::insert_node("n2", "10.0.0.7", &[], now).await.unwrap();
    expected.push(("node.created", json!("n2")));
    db::node_settings::set_platform("n2", "linux")
        .await
        .unwrap();
    expected.push(("node.updated", json!("n2")));
    db::set_role("n2", "database", "pending", now)
        .await
        .unwrap();
    db::set_role("n2", "database", "active", now).await.unwrap();
    db::delete_role("n2", "database").await.unwrap();
    for _ in 0..3 {
        expected.push(("node.updated", json!("n2")));
    }

    // instance.*, route.*, process.*.
    let project: i64 = db::sql("SELECT id FROM projects WHERE slug = 'shop'")
        .unwrap()
        .scalar()
        .await
        .unwrap()
        .unwrap();
    let i = instances::insert(
        &instances::NewInstance {
            project_id: project,
            node: "dev".into(),
            worker_node: None,
            name: "feature".into(),
            branch: Some("feature".into()),
            root: None,
            domain: Some("feature.shop.orbit".into()),
            source_instance_id: None,
            environment: Default::default(),
        },
        now,
    )
    .await
    .unwrap();
    expected.push(("instance.created", json!(i.id)));
    instances::set_status(i.id, "active", now).await.unwrap();
    expected.push(("instance.updated", json!(i.id)));
    let route = routes::insert(
        &routes::NewRoute {
            domain: "feature.shop.orbit".into(),
            publication: "private".into(),
            node: "dev".into(),
            instance_id: Some(i.id),
            web_root: None,
            upstream: None,
        },
        now,
    )
    .await
    .unwrap()
    .unwrap();
    expected.push(("route.created", json!(route)));
    routes::set_status(route, "active", now).await.unwrap();
    expected.push(("route.updated", json!(route)));
    let p = processes::insert_process(
        &processes::NewProcess {
            node: "dev".into(),
            instance_id: Some(i.id),
            project_process_id: None,
            name: "queue".into(),
            runtime: "systemd".into(),
            spec: Default::default(),
            desired_state: "running".into(),
        },
        now,
    )
    .await
    .unwrap();
    expected.push(("process.created", json!(p.id)));
    processes::set_state(p.id, "running", None, Some("active"), now)
        .await
        .unwrap();
    expected.push(("process.updated", json!(p.id)));

    let schedule = schedules::Schedule {
        id: Uuid::new_v4().to_string(),
        instance_id: Some(i.id),
        node: None,
        working_directory: None,
        user: None,
        project_schedule_id: None,
        name: "scheduler".into(),
        calendar: "minutely".into(),
        command: "secret schedule command".into(),
        timeout_seconds: 60,
        desired_timer_state: schedules::desired::ENABLED.into(),
        status: schedules::status::ACTIVE.into(),
        failed_step: None,
        error_code: None,
        created_at: now,
        updated_at: now,
        last_run: Default::default(),
    };
    schedules::save(&schedule).await.unwrap();
    schedules::record_run(
        &schedule.id,
        &schedules::LastRun {
            last_run_at: Some(now),
            last_run_status: Some("success".into()),
            last_run_exit_code: Some(0),
            timer_state: Some("enabled".into()),
        },
        now,
    )
    .await
    .unwrap();
    schedules::delete(&schedule.id).await.unwrap();
    expected.extend(
        ["schedule.created", "schedule.updated", "schedule.deleted"]
            .map(|kind| (kind, json!(schedule.id))),
    );

    // tool.* (insert, set_pinned, delete).
    let tool = db::tools::insert(
        &db::tools::NewTool {
            node: "dev",
            manager: "apt",
            package: "ripgrep",
            desired_version: None,
            version_constraint: None,
            apt_repository_id: None,
            release: None,
            status: "installed",
            installed_version: Some("14.1.0"),
            owned: true,
        },
        now,
    )
    .await
    .unwrap();
    db::tools::set_pinned(tool.id, true).await.unwrap();
    db::tools::delete(tool.id).await.unwrap();
    expected.extend(
        ["tool.created", "tool.updated", "tool.deleted"].map(|kind| (kind, json!(tool.id))),
    );

    // operation.* (record_operation_*, record_operation_progress_*) and activity.created.
    let mut op = crate::operations::record("dev", "node.action", json!({"kind": "ping"}))
        .await
        .unwrap();
    expected.push(("operation.created", json!(op.id.to_string())));
    for state in ["running", "done"] {
        let progress = orbit_proto::Progress {
            order: format!("{}.ping.0", op.id),
            phase: "ping".into(),
            state: state.into(),
            seconds: None,
            detail: None,
        };
        assert!(
            crate::operations::progress::record("dev", &progress)
                .await
                .unwrap()
        );
        expected.push(("operation.updated", json!(op.id.to_string())));
    }
    op.status = db::Status::Succeeded;
    op.finished_at = Some(now);
    db::finish_operation(&op).await.unwrap();
    expected.push(("operation.updated", json!(op.id.to_string())));
    let activity = activities::insert(&activities::NewActivity {
        request_id: "r1".into(),
        command: "node:update".into(),
        method: "PATCH".into(),
        path: "/api/v1/nodes/n2".into(),
        status: "succeeded",
        http_status: Some(200),
        error_code: None,
        message: None,
        caller_node: None,
        caller_ip: None,
        target_node: Some("n2".into()),
        target_type: Some("node".into()),
        target_id: Some("n2".into()),
        operation_id: None,
        duration_ms: 3,
        properties: json!({}),
        created_at: now,
    })
    .await
    .unwrap();
    expected.push(("activity.created", json!(activity)));

    use crate::db::clusters;
    let cluster_id = db::transaction(async |_| {
        let id = clusters::insert(
            &clusters::Fields {
                name: "test fleet".into(),
                ..Default::default()
            },
            now,
        )
        .await?;
        cluster_changed(&clusters::get(id).await?.unwrap(), ClusterChange::Created).await?;
        clusters::set_state(id, clusters::State::Active, now).await?;
        let cluster = clusters::get(id).await?.unwrap();
        cluster_changed(&cluster, ClusterChange::Updated).await?;
        clusters::delete(id).await?;
        cluster_changed(&cluster, ClusterChange::Deleted).await?;
        Ok(id)
    })
    .await
    .unwrap();
    expected.extend(
        ["cluster.created", "cluster.updated", "cluster.deleted"]
            .map(|kind| (kind, json!(cluster_id))),
    );

    // pull_request.invalidated (opaque fleet invalidation).
    orbit_hub_core::realtime::pull_request_invalidated()
        .await
        .unwrap();
    expected.push(("pull_request.invalidated", json!("pull-requests")));
    // annotation.invalidated (opaque fleet invalidation).
    orbit_hub_core::realtime::annotation_invalidated()
        .await
        .unwrap();
    expected.push(("annotation.invalidated", json!("annotations")));

    // The deletes (record_*_deleted); an Instance's delete takes its Processes with it.
    routes::delete(route).await.unwrap();
    expected.push(("route.deleted", json!(route)));
    instances::delete(i.id).await.unwrap();
    expected.push(("process.deleted", json!(p.id)));
    expected.push(("instance.deleted", json!(i.id)));
    assert!(db::node_removal::delete("n2", false).await.unwrap());
    expected.push(("node.deleted", json!("n2")));

    let client = Client::default();
    drain(&s, client.publish()).await;
    let got: Vec<(String, Value)> = client
        .all()
        .into_iter()
        .map(|(subject, e)| {
            assert_eq!(
                subject,
                format!("orbit.events.{}", e["type"].as_str().unwrap())
            );
            let mut keys: Vec<String> = e["data"].as_object().unwrap().keys().cloned().collect();
            keys.sort_unstable();
            assert_eq!(keys, shape(e["type"].as_str().unwrap()), "{e}");
            assert!(e["at"].is_string(), "{e}");
            (e["type"].as_str().unwrap().to_owned(), e["id"].clone())
        })
        .collect();
    let expected: Vec<(String, Value)> = expected
        .into_iter()
        .map(|(t, id)| (t.to_owned(), id))
        .collect();
    assert_eq!(got, expected);
    // Every event type a client can receive was sent.
    for kind in EVENT_TYPES {
        assert!(got.iter().any(|(t, _)| t == kind), "no {kind}");
    }
}

#[laravel::test(app = crate::app::testing)]
async fn rolled_back_writes_emit_no_record_events(app: Application) {
    let s = state(&app).await;
    fleet(&s).await;
    drain(&s, |_, _| std::future::ready(true)).await;

    let _: Result<(), laravel::Error> = crate::db::transaction(async |_| {
        let op = crate::operations::record("dev", "node.action", json!({"kind": "ping"})).await?;
        db::sql("UPDATE operations SET status = 'succeeded' WHERE id = ?1")?
            .bind(op.id.to_string())
            .update()
            .await?;
        Err(laravel::Error::msg("rollback"))
    })
    .await;

    let client = Client::default();
    assert_eq!(drain(&s, client.publish()).await, 0);
    assert!(client.all().is_empty(), "{:?}", client.all());
}

/// Every `annotation.invalidated` drained since the last call, checked to be the opaque fleet envelope.
async fn annotation_invalidations(s: &crate::api::tests::TestState, secrets: &[&str]) -> usize {
    let client = Client::default();
    drain(s, client.publish()).await;
    let events = client.all();
    for (subject, event) in &events {
        assert_eq!(subject, "orbit.events.annotation.invalidated", "{event}");
        let mut keys: Vec<&String> = event.as_object().unwrap().keys().collect();
        keys.sort_unstable();
        assert_eq!(keys, ["at", "data", "id", "type"], "{event}");
        assert_eq!(event["type"], "annotation.invalidated");
        assert_eq!(event["id"], "annotations");
        assert_eq!(event["data"], json!({}));
        let text = event.to_string();
        for secret in secrets {
            assert!(!text.contains(secret), "{secret} leaked in {event}");
        }
    }
    events.len()
}

/// Each committed Hub annotation change sends one opaque `annotation.invalidated` after it commits; a reassignment
/// sends one for both owners, a refused or rolled-back change sends none, and the event never carries the annotation
/// change cursor, which stays the read cursor of `GET /api/v1/annotations`.
#[laravel::test(app = crate::app::testing)]
async fn realtime_annotation_changes_send_one_opaque_invalidation_after_commit(app: Application) {
    use db::annotations::{
        Binding, Capture, ClaimCheck, NewAnnotation, NoTasks, Owner, Release, Removal, Status,
        Transition, change_log, claim, complete, intake, reassign, release, remove,
    };

    let s = state(&app).await;
    fleet(&s).await;
    let project = db::projects::get_project("shop").await.unwrap().unwrap().id;
    drain(&s, |_, _| std::future::ready(true)).await;
    let owner = |thread: &str| Owner {
        environment_id: "env-private".into(),
        thread_id: thread.into(),
    };
    let new = |capture_id: &str| NewAnnotation {
        notification: db::annotations::OwnerNotification::None,
        screenshot_expected: false,
        capture: Capture {
            environment_id: "env-private".into(),
            capture_id: capture_id.into(),
            surface: "chrome".into(),
            comment: "private-comment".into(),
            payload: json!({"origin": "https://private.example.com"})
                .as_object()
                .unwrap()
                .clone(),
        },
        created_by: "node:conn-server".into(),
        owner: owner("thread-a"),
        project_id: project,
        instance_id: None,
        binding: Binding::default(),
    };
    let secrets = [
        "env-private",
        "thread-a",
        "thread-b",
        "private-comment",
        "private.example.com",
        "capture-1",
        "agent-1",
    ];
    let now = Utc::now();
    let (a, b) = (owner("thread-a"), owner("thread-b"));

    // A rolled-back intake advances nothing and sends nothing.
    let head = change_log().await.unwrap().head;
    let rolled_back: Result<(), laravel::Error> = db::transaction(async |_| {
        intake(&new("capture-1"), None, &NoTasks, now).await?;
        Err(laravel::Error::msg("rollback"))
    })
    .await;
    assert!(rolled_back.is_err());
    assert_eq!(annotation_invalidations(&s, &secrets).await, 0);
    assert_eq!(change_log().await.unwrap().head, head);

    let created = match intake(&new("capture-1"), None, &NoTasks, now)
        .await
        .unwrap()
    {
        db::annotations::Intake::Created(a) => a,
        other => panic!("expected a created annotation, got {other:?}"),
    };
    assert_eq!(annotation_invalidations(&s, &secrets).await, 1);
    // A replay changes nothing.
    intake(&new("capture-1"), None, &NoTasks, now)
        .await
        .unwrap();
    assert_eq!(annotation_invalidations(&s, &secrets).await, 0);

    let id = created.id;
    assert!(matches!(
        claim(id, &a, "agent-1", &NoTasks, now).await.unwrap(),
        Transition::Done(_)
    ));
    assert_eq!(annotation_invalidations(&s, &secrets).await, 1);
    // The holder's retry changes nothing.
    claim(id, &a, "agent-1", &NoTasks, now).await.unwrap();
    assert_eq!(annotation_invalidations(&s, &secrets).await, 0);
    assert!(matches!(
        release(
            id,
            &a,
            ClaimCheck::HeldBy("agent-1"),
            Release::default(),
            &NoTasks,
            now
        )
        .await
        .unwrap(),
        Transition::Done(_)
    ));
    assert_eq!(annotation_invalidations(&s, &secrets).await, 1);
    claim(id, &a, "agent-1", &NoTasks, now).await.unwrap();
    assert_eq!(annotation_invalidations(&s, &secrets).await, 1);
    let done = match complete(id, &a, ClaimCheck::HeldBy("agent-1"), None, &NoTasks, now)
        .await
        .unwrap()
    {
        Transition::Done(done) => done,
        other => panic!("expected a completed annotation, got {other:?}"),
    };
    assert_eq!(done.status, Status::Done);
    assert_eq!(annotation_invalidations(&s, &secrets).await, 1);

    // One invalidation covers both owners; a stale revision moves nothing and sends nothing.
    let before = change_log().await.unwrap().head;
    reassign(id, &a, done.revision, &b, Binding::default(), &NoTasks, now)
        .await
        .unwrap();
    assert_eq!(annotation_invalidations(&s, &secrets).await, 1);
    assert_eq!(change_log().await.unwrap().head, before + 2);
    reassign(id, &b, done.revision, &a, Binding::default(), &NoTasks, now)
        .await
        .unwrap();
    assert_eq!(annotation_invalidations(&s, &secrets).await, 0);

    assert_eq!(remove(id, &b, now).await.unwrap(), Removal::Removed);
    assert_eq!(annotation_invalidations(&s, &secrets).await, 1);
    assert_eq!(remove(id, &b, now).await.unwrap(), Removal::AlreadyRemoved);
    assert_eq!(annotation_invalidations(&s, &secrets).await, 0);

    // Deleting a Project with several annotations sends one invalidation for all their owners.
    for capture in ["capture-2", "capture-3"] {
        intake(&new(capture), None, &NoTasks, now).await.unwrap();
    }
    assert_eq!(annotation_invalidations(&s, &secrets).await, 2);
    db::projects::delete_project(project).await.unwrap();
    assert_eq!(annotation_invalidations(&s, &secrets).await, 1);
}

#[laravel::test(app = crate::app::testing)]
async fn node_updated_carries_the_presence_view(app: Application) {
    let s = state(&app).await;
    db::insert_node("n1", "h", &[], Utc::now()).await.unwrap();
    crate::presence::test_heartbeat("n1", Utc::now())
        .await
        .unwrap();
    drain(&s, |_, _| std::future::ready(true)).await;

    let report: orbit_proto::state::NodeState = serde_json::from_value(json!({
        "node": "n1", "observed_at": Utc::now(), "roles": {}, "tools": {}, "settings": "",
        "kernel": {"running_release": "6.8.0-85-generic"}, "reboot_required": true,
        "broker": {
            "state": "connected",
            "target": "nats://10.6.0.1:4222",
            "observed_at": Utc::now().to_rfc3339()
        }
    }))
    .unwrap();
    s.node_states.record(report.clone(), Utc::now());
    updated(Record::Node("n1")).await.unwrap();
    let client = Client::default();
    drain(&s, client.publish()).await;
    let events = client.all();
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0].1["type"], "node.updated");
    assert_eq!(events[0].1["data"]["online"], true);
    assert_eq!(events[0].1["data"]["possibly_outdated"], false);
    assert_eq!(events[0].1["data"]["version"], "0.1.0");
    assert_eq!(events[0].1["data"]["kernel"], json!(report.kernel));
    assert_eq!(events[0].1["data"]["reboot_required"], true);
    assert_eq!(events[0].1["data"]["broker"]["status"], "ok");
    assert_eq!(
        events[0].1["data"]["broker"]["target"],
        "nats://10.6.0.1:4222"
    );
    assert_eq!(events[0].1["data"]["wireguard"]["reason"], "not_reported");
    // No DNS probes in this report: unknown, with the intended private destination still shown.
    assert_eq!(
        events[0].1["data"]["dns_resolution"]["private"]["reason"],
        "not_reported"
    );
    assert_eq!(events[0].1["data"]["private_route"]["verified"], false);

    let since = Utc::now() - chrono::TimeDelta::hours(1);
    s.node_states.record(report.clone(), since);
    crate::presence::test_heartbeat("n1", since).await.unwrap();
    updated(Record::Node("n1")).await.unwrap();
    let client = Client::default();
    drain(&s, client.publish()).await;
    let events = client.all();
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0].1["data"]["online"], false);
    assert_eq!(events[0].1["data"]["possibly_outdated"], true);
    assert_eq!(events[0].1["data"]["health"], "offline");
    assert_eq!(events[0].1["data"]["agent"]["state"], "offline");
    assert_eq!(events[0].1["data"]["agent"]["since"], json!(since));
    // While offline, last reported kernel and reboot_required are kept and marked possibly outdated.
    assert_eq!(events[0].1["data"]["kernel"], json!(report.kernel));
    assert_eq!(events[0].1["data"]["reboot_required"], true);
    // Live network health remains unknown while offline, never a false broker failure.
    assert_eq!(events[0].1["data"]["broker"]["status"], "unknown");
    assert_eq!(events[0].1["data"]["broker"]["reason"], "offline");
    assert_eq!(events[0].1["data"]["broker"]["state"], Value::Null);

    // A node that checked in before this Hub started and has no presence now is offline, not unseen.
    s.presence.forget("n1");
    updated(Record::Node("n1")).await.unwrap();
    let client = Client::default();
    drain(&s, client.publish()).await;
    assert_eq!(
        client.all()[0].1["data"]["agent"],
        json!({"state": "offline", "since": null})
    );
}

/// Subscribers hear of a device platform the first time a read shows it, also when a converge receipt saw it before.
#[laravel::test(app = crate::app::testing)]
async fn devices_ready_after_a_converge_receipt_reaches_subscribers_once(app: Application) {
    let s = state(&app).await;
    let start = Utc::now() - chrono::TimeDelta::minutes(1);
    db::insert_node("mini", "h", &[], start).await.unwrap();
    db::node_settings::set_platform("mini", "macos")
        .await
        .unwrap();
    let settings = orbit_proto::RoleSettings {
        devices: Some(true),
        ..Default::default()
    };
    db::node_settings::set_settings("mini", &settings)
        .await
        .unwrap();
    crate::presence::test_heartbeat("mini", Utc::now())
        .await
        .unwrap();
    let mac = |ios: &str, seq: i64| -> (orbit_proto::state::NodeState, _) {
        let at = start + chrono::TimeDelta::seconds(seq);
        let report = json!({
            "node": "mini", "observed_at": at, "roles": {}, "tools": {}, "settings": "",
            "reboot_required": false, "seq": seq, "devices": {"ios": ios}
        });
        (serde_json::from_value(report).unwrap(), at)
    };
    let (starting, at) = mac("starting", 1);
    s.node_states.record(starting, at);
    drain(&s, |_, _| std::future::ready(true)).await;

    let updates = async || {
        let client = Client::default();
        drain(&s, client.publish()).await;
        let mut events = client.all();
        events.retain(|(_, event)| event["type"] == "node.updated" && event["id"] == "mini");
        events
            .into_iter()
            .map(|(_, event)| event["data"]["devices"].clone())
            .collect::<Vec<_>>()
    };
    let (receipt, at) = mac("ready", 2);
    s.node_states.record_receipt(receipt, at);
    assert_eq!(updates().await, Vec::<Value>::new());
    let (ready, at) = mac("ready", 3);
    crate::presence::test_report(&s, ready, at).await.unwrap();
    assert_eq!(updates().await, [json!({"ios": "ready"})]);
    let (keepalive, at) = mac("ready", 4);
    crate::presence::test_report(&s, keepalive, at)
        .await
        .unwrap();
    assert_eq!(updates().await, Vec::<Value>::new());
}

#[laravel::test(app = crate::app::testing)]
async fn operator_node_events_report_agentless_health(app: Application) {
    let s = state(&app).await;
    drain(&s, |_, _| std::future::ready(true)).await;
    db::access::insert_operator_node("laptop", "10.44.0.6", "macos", Utc::now())
        .await
        .unwrap();
    updated(Record::Node("laptop")).await.unwrap();

    let client = Client::default();
    drain(&s, client.publish()).await;
    let events = client.all();
    assert_eq!(events.len(), 2, "{events:?}");
    for ((_, event), kind) in events.iter().zip(["node.created", "node.updated"]) {
        assert_eq!(event["type"], kind);
        assert_eq!(event["data"]["online"], false);
        assert_eq!(
            event["data"]["agent"],
            json!({"state": "agentless", "since": null})
        );
        assert_eq!(event["data"]["health"], "agentless");
    }
}

/// Exercises HTTP minting, the production callout and a real NATS WebSocket over loopback.
#[laravel::test(app = crate::app::testing)]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_a_websocket_grant_only_receives_record_events_and_the_server_expires_it(
    app: Application,
) {
    use async_nats::{ConnectOptions, Event, ServerError};
    use futures::StreamExt as _;
    use laravel::testing::MakesHttpRequests;

    let server = crate::nats_auth::tests::Live::boot().await;
    let s = state(&app).await;
    let url = &server.url;
    let ws_url = &server.websocket_url;
    let mut live = (*s).clone();
    live.nats = server.hub.clone();
    let _pulls = replay::start(&live).await.unwrap();
    let requests = crate::nats_auth::subscribe(&live.nats).await.unwrap();
    laravel::task::spawn(crate::nats_auth::serve(live.clone(), requests));

    let response = s
        .app
        .post("/api/v1/realtime/auth")
        .with_ip(crate::api::tests::SERVING_IP)
        .await;
    assert_eq!(response.status(), axum::http::StatusCode::OK);
    let body: Value = serde_json::from_str(&response.text()).unwrap();
    let http_token = body["data"]["token"].as_str().unwrap();
    // The real NATS socket sees loopback, so use a separate grant scoped to that address.
    let client_node = "realtime-test-client";
    let peer = std::net::Ipv4Addr::LOCALHOST.into();
    crate::db::access::insert_operator_node(client_node, "127.0.0.1", "linux", Utc::now())
        .await
        .unwrap();
    crate::db::access::add_grant(client_node, crate::api::tests::SERVING_NODE, Utc::now())
        .await
        .unwrap();
    let client_id = crate::db::node_ids::require(client_node).await.unwrap();
    let now = Utc::now().timestamp();
    let (token, _) =
        s.nats_keys
            .mint_realtime_grant(client_id, peer, &s.subject_prefix, now, None, None);
    let token = token.as_str();
    let (expired, _) =
        s.nats_keys
            .mint_realtime_grant(client_id, peer, &s.subject_prefix, now - 900, None, None);
    let other_peer = "127.0.0.2".parse().unwrap();
    let (bound_elsewhere, _) =
        s.nats_keys
            .mint_realtime_grant(client_id, other_peer, &s.subject_prefix, now, None, None);
    for options in [
        ConnectOptions::new(),
        ConnectOptions::with_token("api-token".into()),
        ConnectOptions::with_token(expired),
        ConnectOptions::with_token(bound_elsewhere),
    ] {
        assert!(
            options.connect(ws_url).await.is_err(),
            "unauthorized WebSocket admitted"
        );
    }
    assert!(
        ConnectOptions::with_token(token.into())
            .connect(url)
            .await
            .is_err()
    );

    let (send, mut server_errors) = mpsc::unbounded_channel();
    let client = ConnectOptions::with_token(token.into())
        .event_callback(move |event| {
            if let Event::ServerError(ServerError::Other(error)) = event {
                let _ = send.send(error);
            }
            std::future::ready(())
        })
        .connect(ws_url)
        .await
        .unwrap();
    let mut events = client.subscribe("orbit.events.>").await.unwrap();
    let _outside = client.subscribe("orbit.agent.>").await.unwrap();
    client
        .publish("orbit.events.node.updated", "forged".into())
        .await
        .unwrap();
    client.flush().await.unwrap();

    let wait = Duration::from_secs(5);
    for violation in ["Subscription", "Publish"] {
        let error = tokio::time::timeout(wait, server_errors.recv())
            .await
            .expect("NATS reports the permission violation")
            .unwrap();
        assert!(error.contains(violation), "{error}");
    }

    fleet(&s).await;
    let nats = live.nats.clone();
    let fixture = Arc::new(Mutex::new(Vec::new()));
    drain(&live, |subject, payload| {
        let nats = nats.clone();
        if subject.starts_with("orbit.events.") {
            fixture.lock().unwrap().push(subject.clone());
        }
        async move { nats.publish(subject, payload.into()).await.is_ok() }
    })
    .await;
    live.nats.flush().await.unwrap();
    // `flush` only writes the Hub connection's socket: NATS may not have routed every fixture event yet. Read
    // each one here, so the server has routed all of them before the rename subscription below exists. Otherwise a
    // fixture `node.updated` (the roles of `dev`) can reach that subscription ahead of the rename.
    let fixture = fixture.lock().unwrap().clone();
    let mut received = Vec::new();
    for subject in &fixture {
        let message = tokio::time::timeout(wait, events.next())
            .await
            .unwrap_or_else(|_| {
                panic!("fixture event {subject} not delivered; got {received:?} of {fixture:?}")
            })
            .unwrap();
        let event: Value =
            serde_json::from_slice(&message.payload).expect("a committed record event");
        assert_eq!(
            message.subject.as_str(),
            subject,
            "fixture events out of order: {event}"
        );
        let text = event.to_string();
        assert!(!text.contains(token));
        assert!(!text.contains(http_token));
        received.push((
            event["type"].as_str().unwrap_or_default().to_owned(),
            event["id"].clone(),
        ));
    }
    let kinds: Vec<&str> = received.iter().map(|(kind, _)| kind.as_str()).collect();
    assert_eq!(
        kinds.get(..3),
        Some(&["activity.created", "node.created", "node.created"][..]),
        "{received:?}"
    );

    // Subscribe after the fixture events so only the rename reaches this receiver. `flush` does not wait for the
    // server either, so a denied subscription follows as a barrier: NATS handles a connection's operations in
    // order, so its permission error proves the rename subscription is in place before anything is published.
    let mut renamed = client.subscribe("orbit.events.node.*").await.unwrap();
    let barrier = "orbit.agent.barrier";
    let _barrier = client.subscribe(barrier).await.unwrap();
    client.flush().await.unwrap();
    let error = tokio::time::timeout(wait, server_errors.recv())
        .await
        .expect("NATS denies the barrier subscription")
        .unwrap();
    assert!(
        error.contains("Subscription") && error.contains(barrier),
        "{error}"
    );
    // The outbox holds nothing besides what the rename queues, so the publisher sends only the rename's events.
    let stray = Arc::new(Mutex::new(Vec::new()));
    drain(&live, |subject, payload| {
        stray
            .lock()
            .unwrap()
            .push((subject, String::from_utf8_lossy(&payload).into_owned()));
        std::future::ready(true)
    })
    .await;
    let stray = stray.lock().unwrap().clone();
    assert!(
        stray.is_empty(),
        "events queued before the rename: {stray:?}"
    );

    let (status, _) = call(
        &s,
        Method::PATCH,
        "/api/v1/nodes/dev",
        Some(json!({"name": "renamed"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let publisher = tokio::spawn(run(live));
    for (kind, name) in [("node.deleted", "dev"), ("node.updated", "renamed")] {
        let event = tokio::time::timeout(wait, renamed.next())
            .await
            .unwrap_or_else(|_| panic!("no orbit.events.{kind} for {name}"))
            .unwrap();
        let body: Value = serde_json::from_slice(&event.payload).unwrap();
        assert_eq!(
            (event.subject.as_str(), &body["id"]),
            (format!("orbit.events.{kind}").as_str(), &json!(name)),
            "expected {kind} for {name}, got {body}"
        );
        assert_eq!(body["data"]["name"], name);
        assert!(body["data"].get("wireguard_public_key").is_none());
    }
    publisher.abort();
    assert!(publisher.await.unwrap_err().is_cancelled());

    // Backdate a grant so the server reaches the same expiry as the HTTP grant without a 15-minute test.
    let (short, _) = s.nats_keys.mint_realtime_grant(
        client_id,
        peer,
        &s.subject_prefix,
        Utc::now().timestamp() - 897,
        None,
        None,
    );
    let (send, mut disconnected) = mpsc::unbounded_channel();
    let _client = ConnectOptions::with_token(short)
        .max_reconnects(0)
        .event_callback(move |event| {
            if matches!(event, Event::Disconnected) {
                let _ = send.send(());
            }
            std::future::ready(())
        })
        .connect(ws_url)
        .await
        .unwrap();
    tokio::time::timeout(wait, disconnected.recv())
        .await
        .expect("NATS disconnects the client at grant expiry")
        .unwrap();
}

pub(super) fn live_builder(
    websocket_ip: std::net::IpAddr,
) -> laravel::foundation::ApplicationBuilder {
    use crate::nats_auth::tests::Live;

    crate::app::testing_builder(|_| {}).with_services(move |services| {
        services.singleton(move |_| async move { Ok(Live::boot_on(websocket_ip).await) });
        services.singleton(|services| async move {
            crate::api::tests::seed_serving().await?;
            let mut state = AppState::offline().await;
            state.nats = services.resolve::<Live>().await?.hub.clone();
            Ok(crate::app::with_realtime_access_hook(state))
        });
    })
}

fn live_app() -> Application {
    live_builder(std::net::Ipv4Addr::LOCALHOST.into()).create()
}

#[laravel::test(app = live_app)]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_revoked_and_deleted_nodes_lose_open_websockets_and_cannot_reuse_grants(
    app: Application,
) {
    use async_nats::{ConnectOptions, Event};
    use laravel::testing::MakesHttpRequests;

    use crate::{
        api::tests::{SERVING_IP, SERVING_NODE},
        db::access as adb,
        nats_auth,
    };

    let live = app.resolve::<nats_auth::tests::Live>().await;
    let s = state(&app).await;
    adb::insert_operator_node("laptop", "127.0.0.1", "macos", Utc::now())
        .await
        .unwrap();
    let requests = nats_auth::subscribe(&s.nats).await.unwrap();
    s.nats
        .request("$JS.API.INFO", Default::default())
        .await
        .unwrap();
    let callout = laravel::task::spawn(nats_auth::serve((*s).clone(), requests));

    for delete_node in [false, true] {
        assert!(
            adb::add_grant("laptop", SERVING_NODE, Utc::now())
                .await
                .unwrap()
        );
        let (token, _) = s.nats_keys.mint_realtime_grant(
            crate::db::node_ids::require("laptop").await.unwrap(),
            std::net::Ipv4Addr::LOCALHOST.into(),
            &s.subject_prefix,
            Utc::now().timestamp(),
            None,
            None,
        );

        if !delete_node {
            adb::set_address("laptop", Some("127.0.0.3")).await.unwrap();
            let wrong_peer = ConnectOptions::with_token(token.clone())
                .connect(&live.websocket_url)
                .await;
            assert!(
                wrong_peer.is_err(),
                "NATS admitted a grant from a former peer address"
            );
            adb::set_address("laptop", Some("127.0.0.1")).await.unwrap();
        }

        let (send, mut disconnected) = mpsc::unbounded_channel();
        let _client = ConnectOptions::with_token(token.clone())
            .max_reconnects(0)
            .event_callback(move |event| {
                if matches!(event, Event::Disconnected) {
                    let _ = send.send(());
                }
                std::future::ready(())
            })
            .connect(&live.websocket_url)
            .await
            .unwrap();

        if delete_node {
            let response = app
                .delete("/api/v1/nodes/laptop")
                .with_ip(SERVING_IP)
                .json(json!({"offline": true, "force": true}))
                .await;
            assert_eq!(response.status(), StatusCode::ACCEPTED);
            let body: Value = serde_json::from_str(&response.text()).unwrap();
            let id = body["data"]["id"].as_str().unwrap();
            let operation = crate::api::tests::finished(&s, id).await;
            assert_eq!(operation["status"], "succeeded", "{operation}");
        } else {
            let response = app
                .delete(format!("/api/v1/nodes/{SERVING_NODE}/access/laptop"))
                .with_ip(SERVING_IP)
                .await;
            assert_eq!(response.status(), StatusCode::OK, "{}", response.text());
            assert!(db::get_node("laptop").await.unwrap().is_some());
        }

        tokio::time::timeout(Duration::from_secs(5), disconnected.recv())
            .await
            .expect("NATS disconnects the open realtime socket on removal")
            .unwrap();
        if delete_node {
            assert!(db::get_node("laptop").await.unwrap().is_none());
        }
        let reconnect = ConnectOptions::with_token(token)
            .connect(&live.websocket_url)
            .await;
        assert!(reconnect.is_err(), "NATS admitted a grant after removal");
    }
    callout.abort();
    assert!(callout.await.unwrap_err().is_cancelled());
}
