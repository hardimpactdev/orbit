use std::collections::HashSet;
use uuid::Uuid;

use axum::http::{Method, StatusCode};
use laravel::Application;
use serde_json::json;

use crate::api::tests::{call, finished, state};
use crate::{db, realtime::*};
use chrono::Utc;
use serde_json::Value;

fn types(events: &[Value]) -> HashSet<String> {
    events
        .iter()
        .map(|event| event["type"].as_str().unwrap().to_owned())
        .collect()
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
    drain(&s);

    operate(&s).await;
    let events = drain(&s);

    let types = types(&events);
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
    for event in &events {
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
    let process = events
        .iter()
        .rev()
        .find(|e| e["type"] == "process.updated")
        .unwrap();
    assert_eq!(process["data"]["status"], "failed");
    assert!(
        process["data"].get("runtime_config").is_none(),
        "process snapshot must omit runtime_config: {process}"
    );
    let operation = events
        .iter()
        .find(|e| e["type"] == "operation.created")
        .unwrap();
    assert!(
        operation["data"].get("input").is_none() && operation["data"].get("result").is_none(),
        "operation snapshot must omit input and result: {operation}"
    );
    assert_eq!(operation["data"]["status"], "running");
    assert!(operation["data"]["progress"].is_array());
    let activity = events
        .iter()
        .find(|e| e["type"] == "activity.created")
        .unwrap();
    assert!(activity["data"]["request_id"].is_string(), "{activity}");
    assert!(activity["data"].get("properties").is_none(), "{activity}");
    let node = events.iter().find(|e| e["type"] == "node.updated").unwrap();
    assert_eq!(node["id"], "dev");
    assert_eq!(node["data"]["name"], "dev");
    assert!(node["data"]["roles"].is_array(), "{node}");

    // Every row went out once: a second pass sends nothing.
    assert!(drain(&s).is_empty());
}

#[laravel::test(app = crate::app::testing)]
async fn snapshots_are_taken_at_commit_and_go_out_in_commit_order(app: Application) {
    let s = state(&app).await;
    fleet(&s).await;
    drain(&s);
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

    let events = drain(&s);
    let node_events: Vec<_> = events
        .iter()
        .filter(|e| e["type"].as_str().unwrap().starts_with("node."))
        .collect();
    // The update's snapshot was read when it committed, so the later delete does not lose it.
    assert_eq!(node_events.len(), 2, "{node_events:?}");
    assert_eq!(node_events[0]["type"], "node.updated");
    assert_eq!(node_events[0]["data"]["host"], "10.0.0.6");
    assert_eq!(node_events[1]["type"], "node.deleted");
    assert_eq!(node_events[1]["data"], json!({"name": "dev"}));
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
    drain(&s);

    let rollback: db::Result<()> = db::transaction(async |_| {
        db::node_settings::rename("dev", "rolled-back").await?;
        assert!(drain(&s).is_empty());
        Err(laravel::Error::msg("roll back the rename"))
    })
    .await;
    assert!(rollback.is_err());
    assert!(drain(&s).is_empty());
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

    let events = drain(&s);
    let events: Vec<_> = events
        .iter()
        .filter(|e| e["type"].as_str().unwrap().starts_with("node."))
        .collect();
    assert_eq!(events.len(), 2, "{events:?}");
    assert_eq!(events[0]["type"], "node.deleted");
    assert_eq!(events[0]["id"], "dev");
    assert_eq!(events[0]["data"], json!({"name": "dev"}));
    assert_eq!(events[1]["type"], "node.updated");
    assert_eq!(events[1]["id"], "renamed");
    assert_eq!(events[1]["data"]["name"], "renamed");
    assert!(!events[1].to_string().contains("fixture-node-key"));
    assert!(events[1]["data"].get("wireguard_public_key").is_none());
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
            "dns_resolution",
            "private_route",
            "agent",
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
    drain(&s);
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

    let events = drain(&s);
    let got: Vec<(String, Value)> = events
        .iter()
        .map(|e| {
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
    drain(&s);

    let _: Result<(), laravel::Error> = crate::db::transaction(async |_| {
        let op = crate::operations::record("dev", "node.action", json!({"kind": "ping"})).await?;
        db::sql("UPDATE operations SET status = 'succeeded' WHERE id = ?1")?
            .bind(op.id.to_string())
            .update()
            .await?;
        Err(laravel::Error::msg("rollback"))
    })
    .await;

    let events = drain(&s);
    assert!(events.is_empty(), "{events:?}");
}

/// Every `annotation.invalidated` drained since the last call, checked to be the opaque fleet envelope.
async fn annotation_invalidations(s: &crate::api::tests::TestState, secrets: &[&str]) -> usize {
    let events = drain(s);
    for event in &events {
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
    drain(&s);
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
        created_by: "node:station".into(),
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
    drain(&s);

    let report: orbit_proto::state::NodeState = serde_json::from_value(json!({
        "node": "n1", "observed_at": Utc::now(), "roles": {}, "tools": {}, "settings": "",
        "kernel": {"running_release": "6.8.0-85-generic"}, "reboot_required": true
    }))
    .unwrap();
    s.node_states.record(report.clone(), Utc::now());
    updated(Record::Node("n1")).await.unwrap();
    let events = drain(&s);
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0]["type"], "node.updated");
    assert_eq!(events[0]["data"]["online"], true);
    assert_eq!(events[0]["data"]["possibly_outdated"], false);
    assert_eq!(events[0]["data"]["version"], "0.1.0");
    assert_eq!(events[0]["data"]["kernel"], json!(report.kernel));
    assert_eq!(events[0]["data"]["reboot_required"], true);
    assert_eq!(events[0]["data"]["wireguard"]["reason"], "not_reported");
    // No DNS probes in this report: unknown, with the intended private destination still shown.
    assert_eq!(
        events[0]["data"]["dns_resolution"]["private"]["reason"],
        "not_reported"
    );
    assert_eq!(events[0]["data"]["private_route"]["verified"], false);

    let since = Utc::now() - chrono::TimeDelta::hours(1);
    s.node_states.record(report.clone(), since);
    crate::presence::test_heartbeat("n1", since).await.unwrap();
    updated(Record::Node("n1")).await.unwrap();
    let events = drain(&s);
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0]["data"]["online"], false);
    assert_eq!(events[0]["data"]["possibly_outdated"], true);
    assert_eq!(events[0]["data"]["health"], "offline");
    assert_eq!(events[0]["data"]["agent"]["state"], "offline");
    assert_eq!(events[0]["data"]["agent"]["since"], json!(since));
    // While offline, last reported kernel and reboot_required are kept and marked possibly outdated.
    assert_eq!(events[0]["data"]["kernel"], json!(report.kernel));
    assert_eq!(events[0]["data"]["reboot_required"], true);
    // Live network health remains unknown while offline, never a false failure.
    assert_eq!(events[0]["data"]["wireguard"]["status"], "unknown");
    assert_eq!(events[0]["data"]["wireguard"]["reason"], "offline");

    // A node that checked in before this Hub started and has no presence now is offline, not unseen.
    s.presence.forget("n1");
    updated(Record::Node("n1")).await.unwrap();
    let events = drain(&s);
    assert_eq!(
        events[0]["data"]["agent"],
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
    drain(&s);

    let updates = async || {
        let mut events = drain(&s);
        events.retain(|event| event["type"] == "node.updated" && event["id"] == "mini");
        events
            .into_iter()
            .map(|event| event["data"]["devices"].clone())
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
    drain(&s);
    db::access::insert_operator_node("laptop", "10.44.0.6", "macos", Utc::now())
        .await
        .unwrap();
    updated(Record::Node("laptop")).await.unwrap();

    let events = drain(&s);
    assert_eq!(events.len(), 2, "{events:?}");
    for (event, kind) in events.iter().zip(["node.created", "node.updated"]) {
        assert_eq!(event["type"], kind);
        assert_eq!(event["data"]["online"], false);
        assert_eq!(
            event["data"]["agent"],
            json!({"state": "agentless", "since": null})
        );
        assert_eq!(event["data"]["health"], "agentless");
    }
}
