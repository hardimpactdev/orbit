//! Process handler tests against an in-memory database. NATS is not running, so agent contact
//! is tested through the offline paths; the local run covers the agent paths.

use laravel::Application;

use axum::http::{Method, StatusCode};
use chrono::Utc;
use serde_json::{Value, json};

use crate::api::tests::{TestState, call, state};
use crate::db;

const P: &str = "/api/v1/processes";

fn code(body: &Value) -> &str {
    body["error"]["code"].as_str().unwrap_or_default()
}

async fn with_node(app: &Application) -> TestState {
    let s = state(app).await;
    db::insert_node("n1", "h", &[], Utc::now()).await.unwrap();
    s
}

fn body() -> Value {
    json!({
        "target_type": "node", "target_id": "n1", "name": "web", "runtime": "systemd",
        "command": ["/usr/bin/sleep", "infinity"], "environment": {"API_KEY": "hunter2hunter2"},
        "start": true
    })
}

/// The Process's spec as the database holds it.
async fn raw_spec(id: i64) -> String {
    db::sql("SELECT spec FROM processes WHERE id = ?1")
        .unwrap()
        .bind(id)
        .scalar::<String>()
        .await
        .unwrap()
        .unwrap()
}

async fn wait(s: &TestState, id: &str) -> Value {
    for _ in 0..100 {
        let (_, b) = call(s, Method::GET, &format!("/api/v1/operations/{id}"), None).await;
        if b["data"]["status"] != "running" {
            return b["data"].clone();
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("operation {id} did not finish");
}

#[laravel::test(app = crate::app::testing)]
async fn create_records_the_process_without_secrets_in_the_operation(app: Application) {
    let s = with_node(&app).await;
    let (status, b) = call(&s, Method::POST, P, Some(body())).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{b}");
    let op = &b["data"];
    assert_eq!(op["kind"], "process.create");
    assert_eq!(op["node"], "n1");
    assert!(!op.to_string().contains("hunter2"));
    crate::api::tests::assert_operations_hold_none_of(&["hunter2"]).await;
    let id = op["input"]["process"].as_i64().unwrap();
    let stored = db::processes::get_process(id).await.unwrap().unwrap();
    assert_eq!(stored.spec["environment"]["API_KEY"], "hunter2hunter2");
    let raw = raw_spec(id).await;
    assert!(
        !raw.contains("hunter2") && !raw.contains("API_KEY"),
        "the stored spec is encrypted"
    );

    // The node never sent a heartbeat, so the create fails and the Process is failed.
    let done = wait(&s, op["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "failed");
    assert!(done["error"].as_str().unwrap().contains("offline"));

    let (status, list) = call(
        &s,
        Method::GET,
        &format!("{P}?target_type=node&target_id=n1"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    let p = &list["data"][0];
    assert_eq!(p["id"], id);
    assert_eq!(p["status"], "failed");
    assert_eq!(p["desired_state"], "running");
    assert_eq!(p["runtime_config"]["environment"]["API_KEY"], "[REDACTED]");
    assert_eq!(
        p["runtime_config"]["command"],
        json!(["/usr/bin/sleep", "infinity"])
    );
    assert!(!list.to_string().contains("hunter2"));

    let (status, b) = call(&s, Method::POST, P, Some(body())).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(code(&b), "process.name_taken");
}

#[laravel::test(app = crate::app::testing)]
async fn create_validates_the_body_and_target(app: Application) {
    let s = with_node(&app).await;
    let mut unstarted = body();
    unstarted.as_object_mut().unwrap().remove("start");
    unstarted["name"] = json!("default-start");
    let (_, res) = call(&s, Method::POST, P, Some(unstarted)).await;
    assert_eq!(res["data"]["input"]["start"], true, "{res}");
    let cases = [
        (json!({"target_type": "vm"}), "target_type"),
        (json!({"name": "Bad"}), "name"),
        (json!({"command": ["sleep"]}), "command.0"),
        (json!({"command": []}), "command"),
        (json!({"image": "redis"}), "image"),
        (json!({"user": "root"}), "user"),
        (json!({"restart_policy": "sometimes"}), "restart_policy"),
        (json!({"environment": {"1A": "x"}}), "environment"),
        (json!({"working_directory": "rel"}), "working_directory"),
        // The agent renders only canonical paths, so the Hub admits no other.
        (
            json!({"working_directory": "/srv/workspace/apps/web/"}),
            "working_directory",
        ),
        (
            json!({"working_directory": "/srv//workspace"}),
            "working_directory",
        ),
        (
            json!({"working_directory": "/srv/./workspace"}),
            "working_directory",
        ),
        (
            json!({"required_mount_paths": ["/a/"]}),
            "required_mount_paths",
        ),
        (json!({"start": "yes"}), "start"),
        (json!({"keep_alive": true}), "keep_alive"),
        // systemd reads it as root: a caller never names one.
        (
            json!({"environment_file": "/etc/orbit/hub.env"}),
            "environment_file",
        ),
    ];
    for (change, field) in cases {
        let mut b = body();
        for (k, v) in change.as_object().unwrap() {
            b[k] = v.clone();
        }
        let (status, res) = call(&s, Method::POST, P, Some(b)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{field}: {res}");
        assert_eq!(res["error"]["code"], "validation.failed", "{field}: {res}");
        assert!(
            res["error"]["details"].as_object().is_some_and(|d| d
                .keys()
                .any(|k| k == field || k.starts_with(&format!("{field}.")))),
            "{field}: {res}"
        );
    }
    let mut docker = body();
    docker["runtime"] = json!("docker");
    docker["command"] = json!([]);
    // A container's command is left out or has arguments, and its image is pinned.
    let (status, res) = call(&s, Method::POST, P, Some(docker)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(res["error"]["code"], "validation.failed");
    assert!(
        res["error"]["details"]["command"].is_array()
            && res["error"]["details"]["image"].is_array(),
        "{res}"
    );

    let mut other = body();
    other["target_id"] = json!("ghost");
    assert_eq!(
        call(&s, Method::POST, P, Some(other)).await.0,
        StatusCode::NOT_FOUND
    );
    // An unknown Instance is 404.
    let mut instance = body();
    instance["target_type"] = json!("instance");
    instance["target_id"] = json!(4);
    let (status, res) = call(&s, Method::POST, P, Some(instance)).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{res}");
    let (status, _) = call(
        &s,
        Method::GET,
        &format!("{P}?target_type=instance&target_id=4"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    // A target takes both parts, and `node` only filters the fleet list.
    let (status, _) = call(&s, Method::GET, &format!("{P}?target_type=node"), None).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (status, _) = call(
        &s,
        Method::GET,
        &format!("{P}?target_type=node&target_id=n1&node=n1"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
}

/// A full report of `node`, of its Processes `(instance, id, state)`, as its agent sends it.
async fn look(s: &TestState, node: &str, seen: &[(Option<i64>, i64, &str)]) {
    orbit_hub_core::process_states::answer_nodes(s);
    let processes: Vec<_> = seen
        .iter()
        .map(|(instance, process, state)| {
            json!({"process": process, "instance": instance, "state": state, "restarts": 2,
                   "since": "2026-12-31T10:00:00Z", "exit_code": (*state != "running").then_some(1)})
        })
        // An agent leaves out what it could not read, as one from before it read any of it does.
        .map(|mut one| {
            if one["state"] == "running" {
                one["cpu_millis"] = json!(1250);
                one["memory_bytes"] = json!(4096);
            }
            one
        })
        .collect();
    // Each look is the first of another run of the agent.
    let now = Utc::now();
    let run = format!(
        "00000000-0000-4000-8000-{:012x}",
        now.timestamp_micros() % (1 << 47)
    );
    let report = json!({"run": run, "seq": 1, "looked_at": now, "changed": processes});
    db::set_nats_key(node, node).await.unwrap();
    let what = orbit_proto::ask::PROCESS_STATES;
    let answer = s.asks.test_ask(what, node, report.to_string()).await;
    assert_eq!(answer.unwrap(), r#"{"ok":true}"#);
}

/// What process:list and process:show both say of Process `id`.
async fn observed(s: &TestState, id: i64) -> Value {
    let (status, one) = call(s, Method::GET, &format!("{P}/{id}"), None).await;
    assert_eq!(status, StatusCode::OK, "{one}");
    let (_, all) = call(s, Method::GET, P, None).await;
    let rows = all["data"].as_array().unwrap();
    let listed = rows.iter().find(|row| row["id"] == id).unwrap();
    assert_eq!(listed, &one["data"]);
    listed["observed"].clone()
}

#[laravel::test(app = with_online_agent)]
async fn a_process_is_observed_or_says_why_it_is_not_known(app: Application) {
    let s = with_node(&app).await;
    with_instance().await;
    let own = recorded_named("web", "docker", json!({})).await;
    let new = db::processes::NewProcess {
        node: "n1".into(),
        instance_id: Some(5),
        project_process_id: None,
        name: "queue".into(),
        runtime: "systemd".into(),
        spec: serde_json::Map::new(),
        desired_state: "running".into(),
    };
    let queue = db::processes::insert_process(&new, Utc::now())
        .await
        .unwrap()
        .id;
    let unknown = async |id: i64, why: &str| {
        let seen = observed(&s, id).await;
        assert_eq!(seen["unknown"], why, "{seen}");
        for field in [
            "state",
            "since",
            "restarts",
            "exit_code",
            "cpu",
            "memory_bytes",
        ] {
            assert_eq!(seen[field], Value::Null, "{field}: {seen}");
        }
        seen["observed_at"].clone()
    };
    let both = |state| [(None, own, state), (Some(5), queue, state)];

    look(&s, "n1", &both("running")).await;
    assert_ne!(unknown(own, "node_offline").await, Value::Null);
    mark_online(&s, "n1").await;
    let seen = observed(&s, own).await;
    assert_eq!(seen["state"], "running");
    assert_eq!(seen["since"], "2026-12-31T10:00:00Z");
    assert_eq!(
        (&seen["restarts"], &seen["exit_code"]),
        (&json!(2), &Value::Null)
    );
    assert_eq!(seen["unknown"], Value::Null);
    assert_eq!(
        (&seen["cpu"], &seen["memory_bytes"]),
        (&json!(1.25), &json!(4096))
    );
    assert_eq!(observed(&s, queue).await["state"], "running");

    // The record of what Orbit wants and did last stays as it is.
    look(&s, "n1", &both("failed")).await;
    let (_, one) = call(&s, Method::GET, &format!("{P}/{own}"), None).await;
    assert_eq!(one["data"]["observed"]["state"], "failed");
    assert_eq!(one["data"]["observed"]["exit_code"], 1);
    for field in ["cpu", "memory_bytes"] {
        assert_eq!(
            one["data"]["observed"].get(field),
            Some(&Value::Null),
            "{field}"
        );
    }
    assert_eq!(one["data"]["desired_state"], "running");
    // A program that ends with an error because Orbit stopped it did not crash.
    let now = Utc::now();
    db::processes::set_state(own, "active", Some("stopped"), Some("exited"), now)
        .await
        .unwrap();
    let (_, one) = call(&s, Method::GET, &format!("{P}/{own}"), None).await;
    assert_eq!(one["data"]["observed"]["state"], "stopped");
    assert_eq!(one["data"]["runtime_status"], "exited");

    // At once, also while the last look still had it running.
    look(&s, "n1", &both("running")).await;
    let power = crate::db::instances::power::ASLEEP;
    crate::db::instances::set_power(5, power, now)
        .await
        .unwrap();
    unknown(queue, "instance_asleep").await;
    let power = crate::db::instances::power::AWAKE;
    crate::db::instances::set_power(5, power, now)
        .await
        .unwrap();

    // Not found at the last look, and said by an Instance that it is not in.
    look(&s, "n1", &[(Some(5), own, "running")]).await;
    assert_ne!(unknown(queue, "not_seen").await, Value::Null);
    unknown(own, "not_seen").await;

    let older = orbit_proto::state::KnownRoles {
        capabilities: vec!["process.startup_check".into()],
        ..Default::default()
    };
    s.node_states.record_known_roles("n1", older);
    unknown(own, "agent_outdated").await;
}

#[laravel::test(app = crate::app::testing)]
async fn the_fleet_list_filters_by_node_and_show_returns_one(app: Application) {
    let s = with_node(&app).await;
    db::insert_node("n2", "h", &[], Utc::now()).await.unwrap();
    for node in ["n1", "n2"] {
        let mut b = body();
        b["target_id"] = json!(node);
        let (status, res) = call(&s, Method::POST, P, Some(b)).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        wait(&s, res["data"]["id"].as_str().unwrap()).await;
    }
    let (status, all) = call(&s, Method::GET, P, None).await;
    assert_eq!(status, StatusCode::OK, "{all}");
    assert_eq!(all["data"].as_array().unwrap().len(), 2);
    let (_, page) = call(&s, Method::GET, &format!("{P}?limit=1"), None).await;
    let cursor = page["meta"]["next_cursor"].as_str().unwrap();
    let (_, rest) = call(
        &s,
        Method::GET,
        &format!("{P}?limit=1&cursor={cursor}"),
        None,
    )
    .await;
    assert_eq!(rest["data"][0]["node"], "n2");
    let (_, n2) = call(&s, Method::GET, &format!("{P}?node=n2"), None).await;
    let rows = n2["data"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["node"], "n2");

    let id = rows[0]["id"].as_i64().unwrap();
    let (status, one) = call(&s, Method::GET, &format!("{P}/{id}"), None).await;
    assert_eq!(status, StatusCode::OK, "{one}");
    assert_eq!(one["data"]["id"], id);
    assert_eq!(
        one["data"]["runtime_config"]["environment"]["API_KEY"],
        "[REDACTED]"
    );
    assert!(!one.to_string().contains("hunter2"));
    for missing in ["999", "x"] {
        let (status, _) = call(&s, Method::GET, &format!("{P}/{missing}"), None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }
}

fn busy_process_app() -> Application {
    crate::app::testing_with(|state| {
        let agent = crate::bus::fake::Agent::new(|_, _| Err("process test".into()));
        agent.hold_kind(orbit_proto::action::PROCESS_CREATE);
        state.bus = std::sync::Arc::new(
            crate::bus::Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent),
        );
    })
}

#[laravel::test(app = busy_process_app)]
async fn controls_refuse_a_busy_process_and_follow_the_outcome(app: Application) {
    let s = with_node(&app).await;
    let agent = s.bus.agent().unwrap();
    db::record_seal_key("n1", &agent.seal_key("n1"))
        .await
        .unwrap();
    crate::presence::test_seen("n1", "0.1.0", Utc::now())
        .await
        .unwrap();
    let (status, b) = call(&s, Method::POST, P, Some(body())).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{b}");
    let id = b["data"]["input"]["process"].as_i64().unwrap();
    agent.wait_for_held_receipt().await;
    // While process.create runs, the Process is busy.
    let (status, res) = call(&s, Method::POST, &format!("{P}/{id}/stop"), None).await;
    assert_eq!(status, StatusCode::CONFLICT, "{res}");
    assert_eq!(code(&res), "operation.target_busy");
    s.bus.release_held();
    let done = wait(&s, b["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "failed");

    for verb in ["start", "stop", "restart"] {
        let (status, res) = call(&s, Method::POST, &format!("{P}/{id}/{verb}"), None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{verb}: {res}");
        assert_eq!(res["data"]["kind"], format!("process.{verb}"));
        let done = wait(&s, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "failed", "{verb}");
    }
    // A failed stop leaves the desired state as it was.
    let p = db::processes::get_process(id).await.unwrap().unwrap();
    assert_eq!(p.desired_state, "running");

    assert_eq!(
        call(&s, Method::POST, &format!("{P}/999/start"), None)
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        call(&s, Method::POST, &format!("{P}/x/start"), None)
            .await
            .0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
}

#[laravel::test(app = crate::app::testing)]
async fn destroy_checks_the_owner_and_keeps_the_record_when_the_agent_fails(app: Application) {
    let s = with_node(&app).await;
    let (_, b) = call(&s, Method::POST, P, Some(body())).await;
    let id = b["data"]["input"]["process"].as_i64().unwrap();
    wait(&s, b["data"]["id"].as_str().unwrap()).await;
    let (status, res) = call(
        &s,
        Method::DELETE,
        &format!("{P}/{id}"),
        Some(json!({"instance_id": 3})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{res}");
    assert_eq!(code(&res), "process.instance_mismatch");

    let (status, res) = call(&s, Method::DELETE, &format!("{P}/{id}"), None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    let done = wait(&s, res["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "failed");
    assert!(db::processes::get_process(id).await.unwrap().is_some());

    // An Instance's Process needs its instance_id.
    crate::db::sql(
        "INSERT INTO projects (id, name, slug, code, type, source_access, created_at, updated_at)
             VALUES (1, 'A', 'a', 'AAA', 'generic', 'none', 't', 't');
             INSERT INTO instances (id, project_id, node, name, status, created_at, updated_at)
             VALUES (5, 1, (SELECT id FROM nodes WHERE name = 'n1'), 'default', 'active', 't', 't');",
    )
    .unwrap()
    .unprepared()
    .await
    .unwrap();
    let p = db::processes::insert_process(
        &db::processes::NewProcess {
            node: "n1".into(),
            instance_id: Some(5),
            project_process_id: None,
            name: "web".into(),
            runtime: "systemd".into(),
            spec: Default::default(),
            desired_state: "running".into(),
        },
        Utc::now(),
    )
    .await
    .unwrap();
    let (status, _) = call(&s, Method::DELETE, &format!("{P}/{}", p.id), None).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (status, _) = call(
        &s,
        Method::DELETE,
        &format!("{P}/{}", p.id),
        Some(json!({"instance_id": 6})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (status, _) = call(
        &s,
        Method::DELETE,
        &format!("{P}/{}", p.id),
        Some(json!({"instance_id": 5})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
}

#[laravel::test(app = crate::app::testing)]
async fn logs_check_lines_and_need_an_online_node(app: Application) {
    let s = with_node(&app).await;
    let (_, b) = call(&s, Method::POST, P, Some(body())).await;
    let id = b["data"]["input"]["process"].as_i64().unwrap();
    for lines in [0, 1001] {
        let (status, _) = call(
            &s,
            Method::GET,
            &format!("{P}/{id}/logs?lines={lines}"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    }
    let (status, res) = call(&s, Method::GET, &format!("{P}/{id}/logs"), None).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{res}");
    assert_eq!(code(&res), "node.unavailable");
    assert_eq!(
        call(&s, Method::GET, &format!("{P}/999/logs"), None)
            .await
            .0,
        StatusCode::NOT_FOUND
    );
}

/// Orbit's `ProcessTargetResolver::ensureLinux`: a Process on a node that does not run Linux is
/// refused on create and update with `422 process.platform_unsupported`, before any Operation.
#[laravel::test(app = crate::app::testing)]
async fn a_node_process_needs_a_linux_node(app: Application) {
    let s = with_node(&app).await;
    let id = recorded(
        "systemd",
        json!({"command": ["/usr/bin/sleep", "infinity"]}),
    )
    .await;
    db::sql("UPDATE nodes SET platform = 'macos' WHERE name = 'n1'")
        .unwrap()
        .update()
        .await
        .unwrap();
    for (method, uri, payload) in [
        (Method::POST, P.to_owned(), body()),
        (
            Method::PATCH,
            format!("{P}/{id}"),
            json!({"command": ["/usr/bin/sleep", "60"]}),
        ),
    ] {
        let (status, res) = call(&s, method.clone(), &uri, Some(payload)).await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{method} {uri}: {res}"
        );
        assert_eq!(
            code(&res),
            "process.platform_unsupported",
            "{method} {uri}: {res}"
        );
    }
    assert!(
        db::processes::find_by_name(&db::processes::Owner::Node("n1".into()), "web")
            .await
            .unwrap()
            .is_none(),
        "a refused create records no Process"
    );
}

/// Instance 5 on node n1, of a Laravel Project whose web root is `public`.
async fn with_instance() {
    crate::db::sql(
        "INSERT INTO projects (id, name, slug, code, type, source_access, root, created_at, updated_at)
         VALUES (1, 'A', 'a', 'AAA', 'laravel-app', 'none', 'public',
                 '2026-12-07T00:00:00Z', '2026-12-07T00:00:00Z');
         INSERT INTO instances (id, project_id, node, name, status, created_at, updated_at)
         VALUES (5, 1, (SELECT id FROM nodes WHERE name = 'n1'), 'default', 'active', '2026-12-07T00:00:00Z', '2026-12-07T00:00:00Z');",
    )
    .unwrap()
    .unprepared()
    .await
    .unwrap();
}

#[laravel::test(app = crate::app::testing)]
async fn an_instance_process_is_recorded_for_its_container(app: Application) {
    let s = with_node(&app).await;
    with_instance().await;
    let mut b = body();
    b["target_type"] = json!("instance");
    b["target_id"] = json!(5);
    b["name"] = json!("queue");
    b["command"] = json!(["php", "artisan", "queue:work"]);
    let (status, res) = call(&s, Method::POST, P, Some(b.clone())).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    assert_eq!(res["data"]["input"]["target_type"], "instance");
    wait(&s, res["data"]["id"].as_str().unwrap()).await;
    let (_, list) = call(
        &s,
        Method::GET,
        &format!("{P}?target_type=instance&target_id=5"),
        None,
    )
    .await;
    let p = &list["data"][0];
    assert_eq!(p["instance_id"], 5);
    assert_eq!(p["node"], "n1");
    // Without a working directory it runs in the application folder.
    assert_eq!(p["runtime_config"]["working_directory"], "/srv/workspace");
    // It reads the application's `.env`, as Orbit's container Processes do.
    assert_eq!(
        p["runtime_config"]["environment_file"],
        "/srv/workspace/.env"
    );

    // It runs as the app account and names none.
    b["name"] = json!("other");
    b["user"] = json!("deploy");
    let (status, res) = call(&s, Method::POST, P, Some(b)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{res}");
    assert_eq!(res["error"]["code"], "validation.failed", "{res}");
    assert!(res["error"]["details"]["user"].is_array(), "{res}");
}

/// Records a Process of `runtime` with `spec` on node n1, as a finished create leaves it.
async fn recorded(runtime: &str, spec: Value) -> i64 {
    recorded_named("svc", runtime, spec).await
}

async fn recorded_named(name: &str, runtime: &str, spec: Value) -> i64 {
    db::processes::insert_process(
        &db::processes::NewProcess {
            node: "n1".into(),
            instance_id: None,
            project_process_id: None,
            name: name.into(),
            runtime: runtime.into(),
            spec: spec.as_object().unwrap().clone(),
            desired_state: "running".into(),
        },
        Utc::now(),
    )
    .await
    .unwrap()
    .id
}

fn with_online_agent() -> Application {
    crate::app::testing_with(|s| {
        let agent = crate::bus::fake::Agent::new(|_, _| Ok(json!({"state": "active"})));
        s.bus = std::sync::Arc::new(
            crate::bus::Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(agent),
        );
    })
}

async fn mark_online(s: &TestState, node: &str) {
    let seal = s.bus.agent().expect("fake agent").seal_key(node);
    db::record_seal_key(node, &seal).await.unwrap();
    crate::presence::test_seen(node, "0.1.0", Utc::now())
        .await
        .unwrap();
}

#[laravel::test(app = with_online_agent)]
async fn update_keeps_the_identity_and_converges_the_whole_systemd_spec(app: Application) {
    let s = with_node(&app).await;
    let id = recorded(
        "systemd",
        json!({"command": ["/usr/bin/sleep", "infinity"], "environment": {"API_KEY": "hunter2hunter2"},
               "environment_file": "/srv/workspace/.env"}),
    )
    .await;
    let uri = format!("{P}/{id}");
    for (body, field) in [
        (json!({}), "body"),
        (json!({"name": "other"}), "name"),
        (json!({"target_id": "n2"}), "target_id"),
        (json!({"start": false}), "start"),
        (json!({"command": ["relative"]}), "command.0"),
        (json!({"image": "redis"}), "image"),
        (json!({"environment": {"1A": "x"}}), "environment"),
    ] {
        let (status, res) = call(&s, Method::PATCH, &uri, Some(body.clone())).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}: {res}");
        assert_eq!(res["error"]["code"], "validation.failed", "{field}: {res}");
        assert!(
            res["error"]["details"].as_object().is_some_and(|d| d
                .keys()
                .any(|k| k == field || k.starts_with(&format!("{field}.")))),
            "{field}: {res}"
        );
    }
    let (status, res) = call(&s, Method::PATCH, &uri, Some(json!({"runtime": "docker"}))).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(code(&res), "process.target_unsupported");

    // While the node is offline, the update fails and keeps the previous spec intact.
    let (status, res) = call(
        &s,
        Method::PATCH,
        &uri,
        Some(json!({"environment": {"API_KEY": "s3cr3t-rotated"}, "restart_policy": "always"})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    let op = &res["data"];
    assert_eq!(op["kind"], "process.update");
    assert_eq!(
        op["input"]["fields"],
        json!(["environment", "restart_policy"])
    );
    let done = wait(&s, op["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "failed");
    let p = db::processes::get_process(id).await.unwrap().unwrap();
    assert_eq!(p.spec["environment"]["API_KEY"], "hunter2hunter2");
    assert!(!p.spec.contains_key("restart_policy"));
    crate::api::tests::assert_operations_hold_none_of(&["hunter2", "s3cr3t"]).await;

    // Once the node is online, the agent confirms the update and the merged spec is recorded.
    mark_online(&s, "n1").await;
    let (status, res) = call(
        &s,
        Method::PATCH,
        &uri,
        Some(json!({"environment": {"API_KEY": "s3cr3t-rotated"}, "restart_policy": "always"})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    let done = wait(&s, res["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    let p = db::processes::get_process(id).await.unwrap().unwrap();
    // Omitted fields stay; the new ones replace theirs; what create placed stays too.
    assert_eq!(p.spec["command"], json!(["/usr/bin/sleep", "infinity"]));
    assert_eq!(p.spec["environment"]["API_KEY"], "s3cr3t-rotated");
    assert_eq!(p.spec["restart_policy"], "always");
    assert_eq!(p.spec["environment_file"], "/srv/workspace/.env");
    // The replaced value stays a secret to redact from logs written before the update, and never shows.
    assert_eq!(p.spec["retired_secrets"], json!(["hunter2hunter2"]));
    let raw = raw_spec(id).await;
    assert!(
        !raw.contains("hunter2") && !raw.contains("s3cr3t"),
        "the stored spec is encrypted"
    );
    let (_, shown) = call(&s, Method::GET, &uri, None).await;
    assert_eq!(
        shown["data"]["runtime_config"]["environment"]["API_KEY"],
        "[REDACTED]"
    );
    assert!(!shown.to_string().contains("s3cr3t"), "{shown}");
    let (_, list) = call(
        &s,
        Method::GET,
        &format!("{P}?target_type=node&target_id=n1"),
        None,
    )
    .await;
    assert!(!list.to_string().contains("s3cr3t"), "{list}");
    assert!(!list.to_string().contains("hunter2"), "{list}");
    assert!(!list.to_string().contains("retired"), "{list}");
    crate::api::tests::assert_operations_hold_none_of(&["hunter2", "s3cr3t"]).await;

    // null clears an optional member once the agent confirms.
    let (status, res) = call(
        &s,
        Method::PATCH,
        &uri,
        Some(json!({"restart_policy": null})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let done = wait(&s, res["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    let p = db::processes::get_process(id).await.unwrap().unwrap();
    assert!(!p.spec.contains_key("restart_policy"));
}

#[laravel::test(app = with_online_agent)]
async fn a_docker_update_needs_a_pinned_image(app: Application) {
    let s = with_node(&app).await;
    mark_online(&s, "n1").await;
    let digest = "a".repeat(64);
    let id = recorded(
        "docker",
        json!({"image": format!("redis@sha256:{digest}"), "environment": {"REDIS_PASSWORD": "hunter2hunter2"},
               "restart_policy": "unless-stopped"}),
    )
    .await;
    let uri = format!("{P}/{id}");
    for body in [
        json!({"image": "redis:8"}),
        json!({"image": "redis@sha256:ABC"}),
        json!({"command": []}),
        json!({"restart_policy": "on-failure"}),
        json!({"health_check": {"command": []}}),
        json!({"ports": "6379"}),
    ] {
        let (status, res) = call(&s, Method::PATCH, &uri, Some(body.clone())).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}: {res}");
    }
    let image = format!("redis@sha256:{}", "b".repeat(64));
    let (status, res) = call(
        &s,
        Method::PATCH,
        &uri,
        Some(json!({"image": image, "health_check": {"command": ["redis-cli", "ping"]}})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    assert_eq!(res["data"]["input"]["runtime"], "docker");
    let done = wait(&s, res["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    let p = db::processes::get_process(id).await.unwrap().unwrap();
    let params = crate::operations::processes::docker_params(&p);
    assert_eq!(params["image"], image);
    assert_eq!(params["runtime"], "docker");
    assert_eq!(params["start"], true);
    assert_eq!(params["restart_policy"], "unless-stopped");
    assert_eq!(
        params["health_check"]["command"],
        json!(["redis-cli", "ping"])
    );
    assert!(params.get("instance_id").is_none());
    // start, stop, restart, destroy and logs name the container with its runtime.
    let target = crate::operations::processes::target(&p);
    assert_eq!(
        target,
        json!({"process_id": id, "name": "svc", "runtime": "docker"})
    );
    crate::api::tests::assert_operations_hold_none_of(&["hunter2"]).await;
}

#[laravel::test(app = with_online_agent)]
async fn an_existing_docker_process_activates_and_revokes_egress_explicitly(app: Application) {
    let state = with_node(&app).await;
    mark_online(&state, "n1").await;
    let id = recorded(
        "docker",
        json!({"image":format!("service@sha256:{}", "a".repeat(64))}),
    )
    .await;
    let uri = format!("{P}/{id}");
    let grants = json!([{"destination":"10.0.0.8","protocol":"tcp","port":443}]);
    for (patch, expected) in [
        (json!({"restart_policy":"never"}), None),
        (json!({"egress":grants}), Some(grants)),
        (json!({"egress":[]}), Some(json!([]))),
    ] {
        let (status, op) = call(&state, Method::PATCH, &uri, Some(patch)).await;
        assert_eq!(status, StatusCode::ACCEPTED);
        assert_eq!(
            wait(&state, op["data"]["id"].as_str().unwrap()).await["status"],
            "succeeded"
        );
        let p = db::processes::get_process(id).await.unwrap().unwrap();
        let params = crate::operations::processes::docker_params(&p);
        assert_eq!(params.get("egress"), expected.as_ref());
        assert_eq!(
            params["runtime"],
            if expected.is_some() {
                orbit_proto::docker::CONFINED_RUNTIME
            } else {
                "docker"
            }
        );
    }
    let (status, _) = call(&state, Method::PATCH, &uri, Some(json!({"egress":null}))).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
}

/// An agent with no container for any docker Process: `process.update` finds none, and
/// `process.create` makes it.
fn without_containers() -> Application {
    crate::app::testing_with(|s| {
        let agent = crate::bus::fake::Agent::new(|kind, _| match kind {
            orbit_proto::action::PROCESS_UPDATE => Err(orbit_proto::ActionError::coded(
                "process.not_found",
                "the Process has no unit (step read)",
            )),
            _ => Ok(json!({"state": "running"})),
        });
        s.bus = std::sync::Arc::new(
            crate::bus::Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(agent),
        );
    })
}

/// An agent that answers a systemd unit by its program: `/bin/refused` fails verify before any change, `/bin/restored`
/// does not start and its previous unit is back, `/bin/broken` leaves the Process without its unit running.
fn judging_units() -> Application {
    crate::app::testing_with(|s| {
        let agent = crate::bus::fake::Agent::new(|_, params| match params["command"][0].as_str() {
            Some("/bin/refused") => Err(orbit_proto::ActionError::coded(
                "process.candidate_invalid",
                "the new unit does not pass systemd-analyze verify (step verify-unit, exit 1)",
            )),
            Some("/bin/restored") => Err(orbit_proto::ActionError::coded(
                "process.activation_failed",
                "the new unit did not take over, and the previous one is back (step start, exit 1)",
            )),
            Some("/bin/broken") => Err(orbit_proto::ActionError::coded(
                "process.start_failed",
                "the Process did not start (step start, exit 1)",
            )),
            _ => Ok(json!({"state": "active"})),
        });
        s.bus = std::sync::Arc::new(
            crate::bus::Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(agent),
        );
    })
}

/// A systemd update the node refuses before any change, or rolls back to the previous unit, keeps the running Process
/// `active` with its previous spec and reports the error on the Operation; one that leaves it broken marks it failed.
#[laravel::test(app = judging_units)]
async fn a_systemd_update_the_node_refuses_or_rolls_back_keeps_the_process_running(
    app: Application,
) {
    let s = with_node(&app).await;
    mark_online(&s, "n1").await;
    let id = recorded(
        "systemd",
        json!({"command": ["/usr/bin/sleep", "infinity"]}),
    )
    .await;
    db::processes::set_state(id, "active", None, Some("active"), Utc::now())
        .await
        .unwrap();
    for (program, status, code) in [
        ("/bin/refused", "active", "process.candidate_invalid"),
        ("/bin/restored", "active", "process.activation_failed"),
        ("/bin/broken", "failed", "process.start_failed"),
    ] {
        let (accepted, res) = call(
            &s,
            Method::PATCH,
            &format!("{P}/{id}"),
            Some(json!({"command": [program]})),
        )
        .await;
        assert_eq!(accepted, StatusCode::ACCEPTED, "{res}");
        let done = wait(&s, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "failed", "{program}: {done}");
        assert!(
            done["error"].as_str().unwrap().contains(code),
            "{program}: {done}"
        );
        let p = db::processes::get_process(id).await.unwrap().unwrap();
        assert_eq!(p.status, status, "{program}");
        assert_eq!(
            p.spec["command"],
            json!(["/usr/bin/sleep", "infinity"]),
            "{program}"
        );
    }
}

/// A docker Process whose create failed has no container to replace: its update makes one, as a
/// systemd Process's update converges its unit.
#[laravel::test(app = without_containers)]
async fn a_failed_docker_process_without_a_container_is_repaired_by_its_update(app: Application) {
    let s = with_node(&app).await;
    mark_online(&s, "n1").await;
    let id = recorded(
        "docker",
        json!({"image": format!("redis@sha256:{}", "a".repeat(64))}),
    )
    .await;
    db::processes::set_state(id, "failed", None, None, Utc::now())
        .await
        .unwrap();
    let image = format!("redis@sha256:{}", "b".repeat(64));
    let (status, res) = call(
        &s,
        Method::PATCH,
        &format!("{P}/{id}"),
        Some(json!({"image": image})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    let done = wait(&s, res["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    let kinds: Vec<String> = s
        .bus
        .agent()
        .unwrap()
        .runs()
        .into_iter()
        .map(|r| r.kind)
        .collect();
    assert_eq!(kinds, [orbit_proto::action::PROCESS_CREATE], "{kinds:?}");
    let p = db::processes::get_process(id).await.unwrap().unwrap();
    assert_eq!(p.status, "active");
    assert_eq!(p.spec["image"], image);
}

#[laravel::test(app = without_containers)]
async fn logs_follow_names_the_instances_container_journal(app: Application) {
    let s = with_node(&app).await;
    mark_online(&s, "n1").await;
    with_instance().await;
    let (_, res) = call(
        &s,
        Method::POST,
        P,
        Some(
            json!({"target_type": "instance", "target_id": 5, "name": "queue", "runtime": "systemd",
                    "command": ["php", "artisan", "queue:work"]}),
        ),
    )
    .await;
    let id = res["data"]["input"]["process"].as_i64().unwrap();
    let response = super::logs(
        app.resolve::<crate::AppState>().await,
        axum::extract::Path(id.to_string()),
        Ok(axum::extract::Query(super::LogsQuery {
            lines: Some(5),
            follow: Some(true),
        })),
    )
    .await
    .unwrap();
    assert_eq!(
        response.headers()[axum::http::header::CONTENT_TYPE],
        "application/x-ndjson"
    );
    let agent = s.bus.agent().unwrap();
    let sent = agent
        .runs()
        .into_iter()
        .find(|r| r.kind == orbit_proto::action::LOG_STREAMS_APPLY)
        .expect("an agent log stream");
    assert_eq!(sent.params["streams"][0]["lines"], 5);
    assert_eq!(
        sent.params["streams"][0]["source"],
        json!({
            "type": "process", "process_id": id, "name": "queue",
            "instance_id": 5, "production": false,
        })
    );
}

fn docker_body() -> Value {
    json!({
        "target_type": "node", "target_id": "n1", "name": "redis", "runtime": "docker",
        "image": format!("redis@sha256:{}", "c".repeat(64)), "environment": {"REDIS_PASSWORD": "hunter2hunter2"},
        "ports": ["6379:6379"], "volumes": [{"source": "redis-data", "target": "/data"}],
        "restart_policy": "unless-stopped", "health_check": {"command": ["redis-cli", "ping"]}
    })
}

#[laravel::test(app = crate::app::testing)]
async fn create_records_a_docker_process_with_orbits_fields(app: Application) {
    let s = with_node(&app).await;
    let (status, res) = call(&s, Method::POST, P, Some(docker_body())).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    let id = res["data"]["input"]["process"].as_i64().unwrap();
    let p = db::processes::get_process(id).await.unwrap().unwrap();
    assert_eq!(p.runtime, "docker");
    // What process.create sends the agent: its docker shape, and no command when none is given.
    let params = crate::operations::processes::docker_params(&p);
    assert_eq!(params["runtime"], orbit_proto::docker::CONFINED_RUNTIME);
    assert_eq!(params["egress"], json!([]));
    assert_eq!(
        params["ports"],
        json!([{"host_ip": "127.0.0.1", "host_port": 6379, "container_port": 6379}])
    );
    assert_eq!(params["mounts"][0]["type"], "volume");
    assert_eq!(params["start"], true);
    assert!(params.get("command").is_none());
    wait(&s, res["data"]["id"].as_str().unwrap()).await;
    crate::api::tests::assert_operations_hold_none_of(&["hunter2"]).await;
    let (_, list) = call(
        &s,
        Method::GET,
        &format!("{P}?target_type=node&target_id=n1"),
        None,
    )
    .await;
    assert!(!list.to_string().contains("hunter2"), "{list}");

    for (change, field) in [
        (json!({"image": "redis:7"}), "image"),
        (json!({"egress": null}), "egress"),
        (
            json!({"egress": [{"destination":"::/0","protocol":"tcp","port":443}]}),
            "egress",
        ),
        (
            json!({"egress": [{"destination":"public","protocol":"tcp","port":0}]}),
            "egress",
        ),
        (json!({"ports": ["53:53/udp"]}), "ports"),
        (
            json!({"volumes": [{"source": "../x", "target": "/d"}]}),
            "volumes",
        ),
        (json!({"restart_policy": "on-failure"}), "restart_policy"),
        (json!({"user": "nobody"}), "user"),
        (json!({"health_check": {"command": []}}), "health_check"),
    ] {
        let mut b = docker_body();
        b["name"] = json!("other");
        for (k, v) in change.as_object().unwrap() {
            b[k] = v.clone();
        }
        let (status, res) = call(&s, Method::POST, P, Some(b)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{field}: {res}");
        assert_eq!(res["error"]["code"], "validation.failed", "{field}: {res}");
        assert!(
            res["error"]["details"].as_object().is_some_and(|d| d
                .keys()
                .any(|k| k == field || k.starts_with(&format!("{field}.")))),
            "{field}: {res}"
        );
    }
    // A docker Process runs on a node.
    with_instance().await;
    let mut b = docker_body();
    b["target_type"] = json!("instance");
    b["target_id"] = json!(5);
    let (status, res) = call(&s, Method::POST, P, Some(b)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{res}");
    // Systemd Processes accept health_check validated by the shared orbit_proto rule.
    let mut b = body();
    b["name"] = json!("checked-systemd");
    b["health_check"] = json!({"command": ["/bin/true"], "timeout_seconds": 15});
    let (status, res) = call(&s, Method::POST, P, Some(b)).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    let checked_id = res["data"]["input"]["process"].as_i64().unwrap();
    let checked = db::processes::get_process(checked_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        checked.spec.get("health_check"),
        Some(&json!({"command": ["/bin/true"], "timeout_seconds": 15}))
    );
    assert!(
        crate::operations::processes::create_params(&checked, true)
            .get("health_check")
            .is_none(),
        "agent CreateInput rejects unknown fields"
    );

    // Invalid health_check on systemd is refused by the shared orbit_proto rule.
    for bad in [
        json!({"command": []}),
        json!({"command": ["bin/check"]}),
        json!({"command": ["/bin/true"], "timeout_seconds": 0}),
        json!({"command": ["/bin/true"], "timeout_seconds": 121}),
        json!({"command": ["/bin/true"], "extra": true}),
    ] {
        let mut b = body();
        b["name"] = json!("bad-hc");
        b["health_check"] = bad.clone();
        let (status, res) = call(&s, Method::POST, P, Some(b)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{bad}: {res}");
        assert!(res["error"]["details"]["health_check"].is_array(), "{res}");
    }
}

#[laravel::test(app = with_online_agent)]
async fn systemd_process_update_sets_and_clears_health_check(app: Application) {
    let s = with_node(&app).await;
    mark_online(&s, "n1").await;
    let id = recorded(
        "systemd",
        json!({"command": ["/usr/bin/sleep", "infinity"]}),
    )
    .await;
    let uri = format!("{P}/{id}");

    // Set health_check via PATCH.
    let hc = json!({"command": ["pgrep", "-f", "sleep"], "timeout_seconds": 20});
    let (status, res) = call(&s, Method::PATCH, &uri, Some(json!({"health_check": hc}))).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    let done = wait(&s, res["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    let p = db::processes::get_process(id).await.unwrap().unwrap();
    assert_eq!(p.spec.get("health_check"), Some(&hc));

    // Clear health_check with null via PATCH.
    let (status, res) = call(&s, Method::PATCH, &uri, Some(json!({"health_check": null}))).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    let done = wait(&s, res["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    let p = db::processes::get_process(id).await.unwrap().unwrap();
    assert!(p.spec.get("health_check").is_none());
}

#[laravel::test(app = with_online_agent)]
async fn metadata_only_process_update_records_without_contacting_agent(app: Application) {
    let s = with_node(&app).await;
    mark_online(&s, "n1").await;
    let id = recorded(
        "systemd",
        json!({"command": ["/usr/bin/sleep", "infinity"]}),
    )
    .await;
    db::processes::set_state(id, "active", Some("running"), Some("active"), Utc::now())
        .await
        .unwrap();
    let tool = db::tools::insert(
        &db::tools::NewTool {
            node: "n1",
            manager: "apt",
            package: "php8.4-cli",
            desired_version: None,
            version_constraint: None,
            apt_repository_id: None,
            release: None,
            status: "active",
            installed_version: Some("8.4.1"),
            owned: true,
        },
        Utc::now(),
    )
    .await
    .unwrap();
    let uri = format!("{P}/{id}");
    let agent = s.bus.agent().unwrap();

    // Hub-only metadata changes on an active systemd Process contact no node.
    for patch in [
        json!({"restart_on_deploy": false}),
        json!({"health_check": {"command": ["/bin/true"], "timeout_seconds": 10}}),
        json!({"tool": tool.id}),
        json!({"tool": null}),
        json!({"health_check": null}),
    ] {
        let (status, res) = call(&s, Method::PATCH, &uri, Some(patch.clone())).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{patch}: {res}");
        let done = wait(&s, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{patch}: {done}");
        assert!(
            agent.runs().is_empty(),
            "metadata-only PATCH {patch} must not contact the node: {:?}",
            agent.runs()
        );
    }
    let p = db::processes::get_process(id).await.unwrap().unwrap();
    assert_eq!(p.spec.get("restart_on_deploy"), Some(&json!(false)));
    assert_eq!(p.status, "active");
    assert_eq!(p.runtime_status.as_deref(), Some("active"));
    assert_eq!(db::tools::process_tool(id).await.unwrap(), None);

    // Hub-only metadata change on an active Docker Process contacts no node either.
    let docker_id = recorded_named(
        "cache",
        "docker",
        json!({"image": format!("redis@sha256:{}", "a".repeat(64))}),
    )
    .await;
    db::processes::set_state(
        docker_id,
        "active",
        Some("running"),
        Some("running"),
        Utc::now(),
    )
    .await
    .unwrap();
    let (status, res) = call(
        &s,
        Method::PATCH,
        &format!("{P}/{docker_id}"),
        Some(
            json!({"restart_on_deploy": false, "health_check": {"command": ["redis-cli", "ping"]}}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    let done = wait(&s, res["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert!(
        agent.runs().is_empty(),
        "docker metadata-only PATCH must not contact the node: {:?}",
        agent.runs()
    );
    let dp = db::processes::get_process(docker_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(dp.spec.get("restart_on_deploy"), Some(&json!(false)));
    assert_eq!(
        dp.spec.get("health_check"),
        Some(&json!({"command": ["redis-cli", "ping"]}))
    );

    // Changing a runtime field (command) still dispatches process.create to the node.
    let (status, res) = call(
        &s,
        Method::PATCH,
        &uri,
        Some(json!({"command": ["/usr/bin/sleep", "30"]})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    let done = wait(&s, res["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(agent.runs().len(), 1, "{:?}", agent.runs());
    assert_eq!(agent.runs()[0].kind, orbit_proto::action::PROCESS_CREATE);
}

#[laravel::test(app = with_online_agent)]
async fn sleeping_or_inactive_instance_refuses_process_actions_with_target_inactive(
    app: Application,
) {
    let s = with_node(&app).await;
    mark_online(&s, "n1").await;
    with_instance().await;

    // Create a Process while Instance 5 is active and awake.
    let mut create_body = body();
    create_body["target_type"] = json!("instance");
    create_body["target_id"] = json!(5);
    create_body["name"] = json!("queue");
    create_body["command"] = json!(["php", "artisan", "queue:work"]);
    let (status, res) = call(&s, Method::POST, P, Some(create_body.clone())).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    let pid = res["data"]["input"]["process"].as_i64().unwrap();
    wait(&s, res["data"]["id"].as_str().unwrap()).await;
    let runs_before = s.bus.agent().unwrap().runs().len();

    // Put Instance 5 to sleep: every Process action on it must refuse with 409 process.target_inactive.
    db::instances::set_power(5, db::instances::power::ASLEEP, Utc::now())
        .await
        .unwrap();

    create_body["name"] = json!("second");
    let cases = [
        (Method::POST, P.to_owned(), Some(create_body.clone())),
        (
            Method::PATCH,
            format!("{P}/{pid}"),
            Some(json!({"command": ["php", "artisan", "horizon"]})),
        ),
        (Method::POST, format!("{P}/{pid}/start"), None),
        (Method::POST, format!("{P}/{pid}/stop"), None),
        (Method::POST, format!("{P}/{pid}/restart"), None),
        (
            Method::DELETE,
            format!("{P}/{pid}"),
            Some(json!({"instance_id": 5})),
        ),
        (Method::GET, format!("{P}/{pid}/logs"), None),
    ];
    for (method, uri, payload) in cases {
        let (status, res) = call(&s, method.clone(), &uri, payload).await;
        assert_eq!(status, StatusCode::CONFLICT, "{method} {uri}: {res}");
        assert_eq!(
            code(&res),
            "process.target_inactive",
            "{method} {uri}: {res}"
        );
    }
    assert_eq!(
        s.bus.agent().unwrap().runs().len(),
        runs_before,
        "refused actions on a sleeping Instance must not contact the node"
    );

    // An Instance that is not active (e.g. failed) also refuses with 409 process.target_inactive.
    db::instances::set_power(5, db::instances::power::AWAKE, Utc::now())
        .await
        .unwrap();
    db::sql("UPDATE instances SET status = 'failed' WHERE id = 5")
        .unwrap()
        .update()
        .await
        .unwrap();
    let (status, res) = call(&s, Method::POST, P, Some(create_body.clone())).await;
    assert_eq!(status, StatusCode::CONFLICT, "{res}");
    assert_eq!(code(&res), "process.target_inactive", "{res}");

    // Once active and awake again, actions succeed.
    db::sql("UPDATE instances SET status = 'active' WHERE id = 5")
        .unwrap()
        .update()
        .await
        .unwrap();
    let (status, res) = call(&s, Method::POST, &format!("{P}/{pid}/restart"), None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    let done = wait(&s, res["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
}

/// Orbit's `forInspection` and `forRemoval`: a `failed` Instance whose container still runs (for
/// example a crash-looping queue worker failed its create) still shows its Process logs and
/// removes its Processes, while every change that admits work refuses.
#[laravel::test(app = with_online_agent)]
async fn a_failed_instance_still_reads_logs_and_destroys_its_processes(app: Application) {
    let s = with_node(&app).await;
    mark_online(&s, "n1").await;
    with_instance().await;
    let mut create_body = body();
    create_body["target_type"] = json!("instance");
    create_body["target_id"] = json!(5);
    create_body["name"] = json!("queue");
    create_body["command"] = json!(["php", "artisan", "queue:work"]);
    let (status, res) = call(&s, Method::POST, P, Some(create_body.clone())).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    let pid = res["data"]["input"]["process"].as_i64().unwrap();
    wait(&s, res["data"]["id"].as_str().unwrap()).await;
    db::sql("UPDATE instances SET status = 'failed' WHERE id = 5")
        .unwrap()
        .update()
        .await
        .unwrap();

    for (method, uri, payload) in [
        (Method::POST, format!("{P}/{pid}/start"), None),
        (
            Method::PATCH,
            format!("{P}/{pid}"),
            Some(json!({"command": ["php", "artisan", "horizon"]})),
        ),
    ] {
        let (status, res) = call(&s, method.clone(), &uri, payload).await;
        assert_eq!(status, StatusCode::CONFLICT, "{method} {uri}: {res}");
        assert_eq!(
            code(&res),
            "process.target_inactive",
            "{method} {uri}: {res}"
        );
    }

    let (status, res) = call(&s, Method::GET, &format!("{P}/{pid}/logs"), None).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let (status, res) = call(
        &s,
        Method::DELETE,
        &format!("{P}/{pid}"),
        Some(json!({"instance_id": 5})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    let done = wait(&s, res["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
}

#[laravel::test(app = with_online_agent)]
async fn update_takes_the_tool_a_systemd_process_runs(app: Application) {
    let s = with_node(&app).await;
    let id = recorded(
        "systemd",
        json!({"command": ["/usr/bin/sleep", "infinity"]}),
    )
    .await;
    let uri = format!("{P}/{id}");
    let (status, res) = call(&s, Method::PATCH, &uri, Some(json!({"tool": 99}))).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{res}");
    assert_eq!(res["error"]["code"], "validation.failed", "{res}");
    assert!(res["error"]["details"]["tool"].is_array(), "{res}");
    // null clears it once the agent confirms.
    mark_online(&s, "n1").await;
    let (status, res) = call(&s, Method::PATCH, &uri, Some(json!({"tool": null}))).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    let done = wait(&s, res["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(db::tools::process_tool(id).await.unwrap(), None);
    // A docker Process upgrades through its image, never a Tool.
    let docker = recorded_named(
        "cache",
        "docker",
        json!({"image": format!("redis@sha256:{}", "a".repeat(64))}),
    )
    .await;
    let (status, res) = call(
        &s,
        Method::PATCH,
        &format!("{P}/{docker}"),
        Some(json!({"tool": 1})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{res}");
    assert_eq!(res["error"]["code"], "validation.failed", "{res}");
    assert!(
        res["error"]["details"]["tool"][0]
            .as_str()
            .unwrap()
            .contains("docker"),
        "{res}"
    );
}

/// Process logs lose the Process's values, its Instance's `.env` values and every secret the
/// shared patterns find.
#[test]
fn logs_redact_the_instance_env_and_secret_patterns() {
    let p = db::processes::Process {
        id: 3,
        node: "n1".into(),
        instance_id: Some(5),
        project_process_id: None,
        project_copy: false,
        name: "queue".into(),
        runtime: "systemd".into(),
        spec: json!({"command": ["/bin/true"], "environment": {"API_KEY": "process-own-secret"}})
            .as_object()
            .unwrap()
            .clone(),
        desired_state: "running".into(),
        status: "active".into(),
        runtime_status: None,
        created_at: Utc::now(),
        updated_at: Utc::now(),
    };
    let instance = json!({"DB_PASSWORD": "instance-db-pass", "REVERB_APP_SECRET": "reverb-secret-xyz",
                          "APP_ENV": "production"});
    let out = json!({"output": "using process-own-secret\n\
        db instance-db-pass ws reverb-secret-xyz env production\n\
        connecting to postgres://app:dsn-password@db:5432/app\n\
        Authorization: Bearer abcdefghijklmnopqrstu\n\
        APP_KEY=base64:c2VjcmV0LWFwcC1rZXk="});
    let values = super::log_secrets(&p, instance.as_object());
    let text = crate::redact::log_text(out["output"].as_str().unwrap(), &values);
    for secret in [
        "process-own-secret",
        "instance-db-pass",
        "reverb-secret-xyz",
        "dsn-password",
        "abcdefghijklmnopqrstu",
        "c2VjcmV0LWFwcC1rZXk",
    ] {
        assert!(!text.contains(secret), "{secret} in {text}");
    }
    assert!(text.contains("env production"), "{text}");
    assert!(text.contains("postgres://[REDACTED]@db:5432/app"), "{text}");
}

/// A Hub whose Process admission waits 300 ms instead of Orbit's 30 s.
fn short_hold() -> Application {
    crate::app::testing_with(|s| s.process_admission_wait = std::time::Duration::from_millis(300))
}

async fn finish(op: &db::Operation) {
    let mut done = op.clone();
    done.status = db::Status::Failed;
    done.finished_at = Some(Utc::now());
    db::finish_operation(&done).await.unwrap();
}

/// Orbit's Process admission lock: a change of an Instance's Process waits while the Instance's deploy runs and answers
/// `process.operation_busy` when the deploy outlasts the wait; it is admitted once the deploy ends within the wait.
#[laravel::test(app = short_hold)]
async fn an_instance_process_change_waits_for_the_instance_deploy(app: Application) {
    let s = with_node(&app).await;
    with_instance().await;
    let deploy = crate::operations::record("n1", "instance.deploy", json!({"instance_id": 5}))
        .await
        .unwrap();
    let mut b = body();
    b["target_type"] = json!("instance");
    b["target_id"] = json!(5);
    b["name"] = json!("monitor");
    let t = std::time::Instant::now();
    let (status, res) = call(&s, Method::POST, P, Some(b.clone())).await;
    assert_eq!(status, StatusCode::CONFLICT, "{res}");
    assert_eq!(code(&res), "process.operation_busy");
    assert!(t.elapsed() >= std::time::Duration::from_millis(300));
    assert!(
        db::processes::find_by_name(&db::processes::Owner::Instance(5), "monitor")
            .await
            .unwrap()
            .is_none(),
        "a refused create recorded its Process"
    );
    // The deploy ends while the create waits: the create goes ahead.
    laravel::task::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        finish(&deploy).await;
    });
    let (status, res) = call(&s, Method::POST, P, Some(b)).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    assert_eq!(res["data"]["input"]["instance_id"], 5);
    wait(&s, res["data"]["id"].as_str().unwrap()).await;
}

/// process:update of an Instance's Process waits for the Instance's deploy like the other Process changes: it answers
/// `process.operation_busy` and keeps the old spec when the deploy outlasts the wait.
#[laravel::test(app = short_hold)]
async fn an_instance_process_update_waits_for_the_instance_deploy(app: Application) {
    let s = with_node(&app).await;
    with_instance().await;
    let p = db::processes::insert_process(
        &db::processes::NewProcess {
            node: "n1".into(),
            instance_id: Some(5),
            project_process_id: None,
            name: "queue".into(),
            runtime: "systemd".into(),
            spec: json!({"command": ["/usr/bin/sleep", "infinity"]})
                .as_object()
                .unwrap()
                .clone(),
            desired_state: "running".into(),
        },
        Utc::now(),
    )
    .await
    .unwrap();
    db::processes::set_state(p.id, "active", None, Some("active"), Utc::now())
        .await
        .unwrap();
    let deploy = crate::operations::record("n1", "instance.deploy", json!({"instance_id": 5}))
        .await
        .unwrap();
    let uri = format!("{P}/{}", p.id);
    let change = json!({"restart_policy": "always"});
    let t = std::time::Instant::now();
    let (status, res) = call(&s, Method::PATCH, &uri, Some(change.clone())).await;
    assert_eq!(status, StatusCode::CONFLICT, "{res}");
    assert_eq!(code(&res), "process.operation_busy");
    assert!(t.elapsed() >= std::time::Duration::from_millis(300));
    let kept = db::processes::get_process(p.id).await.unwrap().unwrap();
    assert_eq!(kept.spec, p.spec, "a refused update changed the spec");
    finish(&deploy).await;
    let (status, res) = call(&s, Method::PATCH, &uri, Some(change)).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    assert_eq!(res["data"]["input"]["instance_id"], 5);
    wait(&s, res["data"]["id"].as_str().unwrap()).await;
}

/// Orbit's `ProcessSpecification`: an Instance Process whose `working_directory` an update clears runs in the
/// application folder again, as on create, and keeps reading the application's `.env`.
#[laravel::test(app = with_online_agent)]
async fn an_instance_process_update_that_clears_its_working_directory_runs_in_the_application(
    app: Application,
) {
    let s = with_node(&app).await;
    mark_online(&s, "n1").await;
    with_instance().await;
    let p = db::processes::insert_process(
        &db::processes::NewProcess {
            node: "n1".into(),
            instance_id: Some(5),
            project_process_id: None,
            name: "queue".into(),
            runtime: "systemd".into(),
            spec: json!({"command": ["/usr/bin/sleep", "infinity"],
                         "working_directory": "/srv/workspace/storage",
                         "environment_file": "/srv/workspace/.env"})
            .as_object()
            .unwrap()
            .clone(),
            desired_state: "running".into(),
        },
        Utc::now(),
    )
    .await
    .unwrap();
    db::processes::set_state(p.id, "active", None, Some("active"), Utc::now())
        .await
        .unwrap();
    let (status, res) = call(
        &s,
        Method::PATCH,
        &format!("{P}/{}", p.id),
        Some(json!({"working_directory": null})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    let done = wait(&s, res["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    let p = db::processes::get_process(p.id).await.unwrap().unwrap();
    assert_eq!(p.spec["working_directory"], "/srv/workspace");
    assert_eq!(p.spec["environment_file"], "/srv/workspace/.env");
}

/// Orbit's `UpdateProcessAction`: an update keeps an Instance Process's own `environment_file`, and a body that names
/// one is refused. systemd reads the file as root, so a named file could hand the Process a node's secrets.
#[laravel::test(app = with_online_agent)]
async fn an_instance_process_update_keeps_its_environment_file(app: Application) {
    let s = with_node(&app).await;
    mark_online(&s, "n1").await;
    with_instance().await;
    let p = db::processes::insert_process(
        &db::processes::NewProcess {
            node: "n1".into(),
            instance_id: Some(5),
            project_process_id: None,
            name: "queue".into(),
            runtime: "systemd".into(),
            spec: json!({"command": ["/usr/bin/sleep", "infinity"],
                         "working_directory": "/srv/workspace",
                         "environment_file": "/srv/workspace/config/worker.env"})
            .as_object()
            .unwrap()
            .clone(),
            desired_state: "running".into(),
        },
        Utc::now(),
    )
    .await
    .unwrap();
    db::processes::set_state(p.id, "active", None, Some("active"), Utc::now())
        .await
        .unwrap();
    let (status, res) = call(
        &s,
        Method::PATCH,
        &format!("{P}/{}", p.id),
        Some(json!({"command": ["/usr/bin/sleep", "1000"]})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    let done = wait(&s, res["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    for file in [
        json!("/etc/orbit/hub.env"),
        json!("/etc/orbit/agent.env"),
        json!("/etc/orbit/processes/9/abc.env"),
        json!("/srv/workspace/config/other.env"),
        json!("/srv/workspace/../etc/env"),
        Value::Null,
    ] {
        let (status, res) = call(
            &s,
            Method::PATCH,
            &format!("{P}/{}", p.id),
            Some(json!({"environment_file": file})),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{file}: {res}");
        assert!(
            res["error"]["details"]["environment_file"].is_array(),
            "{file}: {res}"
        );
    }
    let stored = db::processes::get_process(p.id).await.unwrap().unwrap();
    assert_eq!(
        stored.spec["environment_file"],
        "/srv/workspace/config/worker.env"
    );
}

/// A node Process never takes an environment file: process:update refuses one before it looks the Process up.
#[laravel::test(app = with_online_agent)]
async fn a_node_process_update_refuses_an_environment_file(app: Application) {
    let s = with_node(&app).await;
    mark_online(&s, "n1").await;
    let id = recorded(
        "systemd",
        json!({"command": ["/usr/bin/sleep", "infinity"]}),
    )
    .await;
    let (status, res) = call(
        &s,
        Method::PATCH,
        &format!("{P}/{id}"),
        Some(json!({"environment_file": "/etc/orbit/hub.env"})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{res}");
    assert!(
        res["error"]["details"]["environment_file"].is_array(),
        "{res}"
    );
}

/// Ported from Orbit's UpdateProcessAction (422 process.option_invalid): updating a preset Process
/// is refused so `preset` and `preset_version` (and its `/__orbit/vite` Route) can never be stripped.
#[laravel::test(app = crate::app::testing)]
async fn process_update_refuses_preset_processes(app: Application) {
    let s = with_node(&app).await;
    with_instance().await;
    let p = db::processes::insert_process(
        &db::processes::NewProcess {
            node: "n1".into(),
            instance_id: Some(5),
            project_process_id: None,
            name: "vp-dev".into(),
            runtime: "systemd".into(),
            spec: json!({
                "command": ["vp", "dev", "--host=0.0.0.0", "--port=5173", "--strictPort", "--base=/__orbit/vite/"],
                "preset": "vp-dev",
                "preset_version": 1,
            })
            .as_object()
            .unwrap()
            .clone(),
            desired_state: "running".into(),
        },
        Utc::now(),
    )
    .await
    .unwrap();
    db::processes::set_state(p.id, "active", Some("running"), Some("active"), Utc::now())
        .await
        .unwrap();

    let (status, res) = call(
        &s,
        Method::PATCH,
        &format!("{P}/{}", p.id),
        Some(json!({"restart_policy": "always"})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{res}");
    assert_eq!(code(&res), "process.option_invalid");
    let kept = db::processes::get_process(p.id).await.unwrap().unwrap();
    assert_eq!(kept.spec.get("preset"), Some(&json!("vp-dev")));
    assert_eq!(kept.spec.get("preset_version"), Some(&json!(1)));

    // Creating or updating another Process on the same Instance to use port 5173 is refused with
    // 409 process.container_port_conflict.
    let (status, res) = call(
        &s,
        Method::POST,
        P,
        Some(json!({
            "target_type": "instance",
            "target_id": 5,
            "name": "other-dev",
            "runtime": "systemd",
            "command": ["/usr/bin/node", "srv.js", "--port=5173"],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{res}");
    assert_eq!(code(&res), "process.container_port_conflict");

    // A development Process next to the dev server whose spec holds the reserved
    // ORBIT_DEV_SERVER_PORT binds nothing: Orbit renders that key itself, so an update is no conflict.
    let worker = db::processes::insert_process(
        &db::processes::NewProcess {
            node: "n1".into(),
            instance_id: Some(5),
            project_process_id: None,
            name: "queue".into(),
            runtime: "systemd".into(),
            spec: json!({
                "command": ["/usr/bin/php", "artisan", "queue:work"],
                "environment": {"ORBIT_DEV_SERVER_PORT": "5173"},
            })
            .as_object()
            .unwrap()
            .clone(),
            desired_state: "running".into(),
        },
        Utc::now(),
    )
    .await
    .unwrap();
    db::processes::set_state(
        worker.id,
        "active",
        Some("running"),
        Some("active"),
        Utc::now(),
    )
    .await
    .unwrap();
    let (status, res) = call(
        &s,
        Method::PATCH,
        &format!("{P}/{}", worker.id),
        Some(json!({"restart_policy": "always"})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    wait(&s, res["data"]["id"].as_str().unwrap()).await;
}

const BRIDGE: &str = "10.0.0.1:5435:5432";
const WIREGUARD: &str = "10.0.0.2:5435:5432";
const IN_USE: &str = "process.node_service_endpoint_in_use";

fn service_image(digit: &str) -> String {
    format!("postgres@sha256:{}", digit.repeat(64))
}

/// A Docker Process that publishes `ports`, with Instance 5 attached to `10.0.0.1:5435`.
async fn attached_service(app: &Application, ports: Value) -> (TestState, i64) {
    let s = with_node(app).await;
    mark_online(&s, "n1").await;
    with_instance().await;
    let id = recorded(
        "docker",
        json!({"image": service_image("a"), "environment": {"PGDATA": "/data"}, "ports": ports}),
    )
    .await;
    attach(5, id, [10, 0, 0, 1]).await;
    (s, id)
}

async fn attach(instance: i64, process: i64, address: [u8; 4]) {
    db::node_services::insert(&db::node_services::Target {
        id: 0,
        instance_id: instance,
        process_id: process,
        node: "n1".into(),
        address: address.into(),
        port: 5435,
        host_env_key: "DB_HOST".into(),
        port_env_key: "DB_PORT".into(),
    })
    .await
    .unwrap();
}

async fn operation_count() -> i64 {
    db::sql("SELECT COUNT(*) FROM operations")
        .unwrap()
        .scalar::<i64>()
        .await
        .unwrap()
        .unwrap()
}

async fn stored_spec(id: i64) -> Value {
    json!(db::processes::get_process(id).await.unwrap().unwrap().spec)
}

/// The update is admitted and its Operation succeeds, so the spec it names is the stored one.
async fn updates(s: &TestState, id: i64, patch: Value) {
    let (status, res) = call(s, Method::PATCH, &format!("{P}/{id}"), Some(patch.clone())).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{patch}: {res}");
    let done = wait(s, res["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{patch}: {done}");
    let spec = stored_spec(id).await;
    for (key, value) in patch.as_object().unwrap() {
        assert_eq!(&spec[key], value, "{patch}");
    }
}

/// The request is refused with `expected`, records no Operation, contacts no node and leaves the spec as it was.
async fn refuses(
    s: &TestState,
    id: i64,
    method: Method,
    action: &str,
    patch: Option<Value>,
    expected: (StatusCode, &str),
) {
    let agent = s.bus.agent().unwrap();
    let before = (
        stored_spec(id).await,
        operation_count().await,
        agent.runs().len(),
    );
    let uri = format!("{P}/{id}{action}");
    let (status, res) = call(s, method.clone(), &uri, patch.clone()).await;
    assert_eq!(
        (status, code(&res)),
        expected,
        "{method} {action} {patch:?}: {res}"
    );
    let after = (
        stored_spec(id).await,
        operation_count().await,
        agent.runs().len(),
    );
    assert_eq!(after, before, "{method} {action} {patch:?}");
}

async fn refuses_ports(s: &TestState, id: i64, ports: Value) {
    let patch = Some(json!({"ports": ports}));
    refuses(
        s,
        id,
        Method::PATCH,
        "",
        patch,
        (StatusCode::CONFLICT, IN_USE),
    )
    .await;
}

#[laravel::test(app = with_online_agent)]
async fn withdrawing_an_unattached_sibling_binding_succeeds(app: Application) {
    let (s, id) = attached_service(&app, json!([BRIDGE, WIREGUARD])).await;
    updates(&s, id, json!({"image": service_image("b")})).await;
    updates(&s, id, json!({"ports": [BRIDGE]})).await;
}

#[laravel::test(app = with_online_agent)]
async fn an_update_that_stops_serving_an_attached_endpoint_is_refused(app: Application) {
    let (s, id) = attached_service(&app, json!([BRIDGE, WIREGUARD])).await;
    for ports in [
        json!([WIREGUARD]),
        json!(["10.0.0.3:5435:5432", WIREGUARD]),
        json!(["10.0.0.1:5436:5432", WIREGUARD]),
        json!(["10.0.0.1:5435:5433", WIREGUARD]),
        json!(null),
        json!([BRIDGE, "10.0.0.1:5435:5433", WIREGUARD]),
    ] {
        refuses_ports(&s, id, ports).await;
    }
    // Only TCP can be published, so this never reaches the guard.
    refuses(
        &s,
        id,
        Method::PATCH,
        "",
        Some(json!({"ports": ["10.0.0.1:5435:5432/udp", WIREGUARD]})),
        (StatusCode::UNPROCESSABLE_ENTITY, "validation.failed"),
    )
    .await;
}

#[laravel::test(app = with_online_agent)]
async fn a_wildcard_binding_serves_an_attached_endpoint(app: Application) {
    let (s, id) = attached_service(&app, json!([BRIDGE])).await;
    updates(&s, id, json!({"ports": ["0.0.0.0:5435:5432"]})).await;
    refuses_ports(&s, id, json!(["0.0.0.0:5435:5433"])).await;
    // Without a host address the port is published on loopback only.
    refuses_ports(&s, id, json!(["5435:5432"])).await;
    updates(&s, id, json!({"ports": [BRIDGE]})).await;
}

#[laravel::test(app = with_online_agent)]
async fn every_attachment_on_a_port_is_checked(app: Application) {
    let (s, id) = attached_service(&app, json!([BRIDGE, WIREGUARD])).await;
    db::sql(
        "INSERT INTO instances (id, project_id, node, name, status, created_at, updated_at)
         VALUES (6, 1, (SELECT id FROM nodes WHERE name = 'n1'), 'second', 'active', '2026-12-07T00:00:00Z', '2026-12-07T00:00:00Z')",
    )
    .unwrap()
    .statement()
    .await
    .unwrap();
    attach(6, id, [10, 0, 0, 2]).await;
    refuses_ports(&s, id, json!([BRIDGE])).await;
    refuses_ports(&s, id, json!([WIREGUARD])).await;
}

#[laravel::test(app = with_online_agent)]
async fn an_endpoint_already_unserved_does_not_block_an_update(app: Application) {
    let (s, id) = attached_service(&app, json!([WIREGUARD])).await;
    updates(&s, id, json!({"image": service_image("b")})).await;
    updates(&s, id, json!({"ports": [BRIDGE, WIREGUARD]})).await;
}

#[laravel::test(app = with_online_agent)]
async fn stop_and_destroy_refuse_while_attached(app: Application) {
    let (s, served) = attached_service(&app, json!([BRIDGE])).await;
    let unserved = recorded_named(
        "unserved",
        "docker",
        json!({"image": service_image("a"), "ports": [WIREGUARD]}),
    )
    .await;
    // One Instance names each pair of keys once.
    db::sql("UPDATE instance_node_service_targets SET host_env_key = 'OTHER_HOST'")
        .unwrap()
        .statement()
        .await
        .unwrap();
    attach(5, unserved, [10, 0, 0, 1]).await;
    for id in [served, unserved] {
        let stop = (StatusCode::CONFLICT, IN_USE);
        refuses(&s, id, Method::POST, "/stop", None, stop).await;
        let destroy = (
            StatusCode::CONFLICT,
            "process.required_by_instance_node_service",
        );
        refuses(&s, id, Method::DELETE, "", None, destroy).await;
    }
}

/// Whether `node`'s agent says it runs a docker `command`.
fn runs_commands(s: &TestState, node: &str, yes: bool) {
    let capability = orbit_proto::PROCESS_DOCKER_COMMAND_CAPABILITY;
    s.node_states.record_known_roles(
        node,
        orbit_proto::state::KnownRoles {
            capabilities: orbit_proto::CAPABILITIES
                .iter()
                .filter(|c| yes || **c != capability)
                .map(|c| (*c).to_owned())
                .collect(),
            ..Default::default()
        },
    );
}

#[laravel::test(app = with_online_agent)]
async fn a_docker_process_takes_replaces_and_clears_its_command(app: Application) {
    let s = with_node(&app).await;
    mark_online(&s, "n1").await;
    runs_commands(&s, "n1", true);
    let agent = s.bus.agent().unwrap();
    let make = async |name: &str, command: Option<Value>| {
        let mut b = docker_body();
        b["name"] = json!(name);
        if let Some(command) = command {
            b["command"] = command;
        }
        call(&s, Method::POST, P, Some(b)).await
    };

    // Left out or null, the image's CMD runs and nothing is stored.
    for (name, command) in [("absent", None), ("null", Some(json!(null)))] {
        let (status, res) = make(name, command).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let done = wait(&s, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        let spec = stored_spec(res["data"]["input"]["process"].as_i64().unwrap()).await;
        assert!(spec.get("command").is_none(), "{name}");
        assert!(agent.runs().last().unwrap().params.get("command").is_none());
    }
    let recorded = operation_count().await;
    for bad in [
        json!([]),
        json!([""]),
        json!(["serve", "a\nb"]),
        json!("serve"),
    ] {
        let (status, res) = make("bad", Some(bad.clone())).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{bad}: {res}");
        assert_eq!(code(&res), "validation.failed");
        assert!(
            res["error"]["details"]["command"].is_array(),
            "{bad}: {res}"
        );
    }
    assert_eq!(operation_count().await, recorded);

    let serve = json!(["serve", "--name=a b"]);
    let (status, res) = make("served", Some(serve.clone())).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    assert_eq!(
        wait(&s, res["data"]["id"].as_str().unwrap()).await["status"],
        "succeeded"
    );
    let id = res["data"]["input"]["process"].as_i64().unwrap();
    assert_eq!(agent.runs().last().unwrap().params["command"], serve);
    let uri = format!("{P}/{id}");
    let (_, shown) = call(&s, Method::GET, &uri, None).await;
    let config = &shown["data"]["runtime_config"];
    assert_eq!(config["command"], serve);
    assert_eq!(config["environment"]["REDIS_PASSWORD"], "[REDACTED]");

    // Each update: the patch, the command stored after it, and whether the node gets an order.
    let other = json!(["bin/other"]);
    for (patch, stored, sent) in [
        (json!({"restart_on_deploy": false}), Some(&serve), false),
        (json!({"command": serve}), Some(&serve), false),
        (json!({"restart_policy": "never"}), Some(&serve), true),
        (json!({"command": other}), Some(&other), true),
        (json!({"command": null}), None, true),
        (json!({"command": null}), None, false),
    ] {
        let before = agent.runs().len();
        updates(&s, id, patch.clone()).await;
        assert_eq!(stored_spec(id).await.get("command"), stored, "{patch}");
        let runs = agent.runs();
        assert_eq!(runs.len() - before, usize::from(sent), "{patch}");
        if sent {
            let run = runs.last().unwrap();
            assert_eq!(run.kind, orbit_proto::action::PROCESS_UPDATE);
            assert_eq!(run.params.get("command"), stored, "{patch}");
        }
    }
    let (status, res) = call(&s, Method::PATCH, &uri, Some(json!({"command": []}))).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{res}");
    crate::api::tests::assert_operations_hold_none_of(&["hunter2"]).await;
}

#[laravel::test(app = with_online_agent)]
async fn a_docker_command_is_refused_unchanged_for_an_agent_that_cannot_run_it(app: Application) {
    let s = with_node(&app).await;
    mark_online(&s, "n1").await;
    let agent = s.bus.agent().unwrap();
    let id = recorded(
        "docker",
        json!({"image": service_image("a"), "command": ["serve"]}),
    )
    .await;
    db::processes::set_state(id, "active", None, Some("running"), Utc::now())
        .await
        .unwrap();
    let uri = format!("{P}/{id}");
    let mut create = docker_body();
    create["command"] = json!(["serve"]);
    let before = (stored_spec(id).await, operation_count().await);

    // An agent that never reported is refused as one that reported no such capability.
    for reported in [false, true] {
        if reported {
            runs_commands(&s, "n1", false);
        }
        for (method, uri, body) in [
            (Method::POST, P, create.clone()),
            (Method::PATCH, uri.as_str(), json!({"command": ["other"]})),
            (
                Method::PATCH,
                uri.as_str(),
                json!({"image": service_image("b")}),
            ),
        ] {
            let (status, res) = call(&s, method, uri, Some(body.clone())).await;
            assert_eq!(status, StatusCode::CONFLICT, "{body}: {res}");
            assert_eq!(code(&res), "process.docker_command_unsupported");
            let message = res["error"]["message"].as_str().unwrap();
            assert!(message.starts_with("node n1's orbit-agent"), "{message}");
        }
    }
    assert_eq!((stored_spec(id).await, operation_count().await), before);
    let owner = db::processes::Owner::Node("n1".into());
    assert!(
        db::processes::find_by_name(&owner, "redis")
            .await
            .unwrap()
            .is_none()
    );

    // The order itself is held back too, when the agent changed after the request was admitted.
    let mut spec = before.0.clone();
    spec["command"] = json!(["other"]);
    let state = app.resolve::<crate::AppState>().await;
    let refused = crate::operations::processes::update((*state).clone(), json!({"spec": spec}), id)
        .await
        .unwrap_err();
    assert_eq!(refused.code(), "process.docker_command_unsupported");
    let p = db::processes::get_process(id).await.unwrap().unwrap();
    assert_eq!(
        (Value::Object(p.spec), p.status.as_str()),
        (before.0, "active")
    );
    assert!(agent.runs().is_empty(), "{:?}", agent.runs());

    // What sends no command still works: metadata alone, and back to the image's CMD.
    updates(
        &s,
        id,
        json!({"restart_on_deploy": false, "command": ["serve"]}),
    )
    .await;
    assert!(agent.runs().is_empty());
    updates(&s, id, json!({"command": null})).await;
    assert_eq!(agent.runs().len(), 1);
    // A systemd Process always has a command, and every agent runs it.
    let (status, res) = call(&s, Method::POST, P, Some(body())).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    let done = wait(&s, res["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
}

#[laravel::test(app = with_online_agent)]
async fn an_extension_managed_container_refuses_a_command(app: Application) {
    let s = with_node(&app).await;
    mark_online(&s, "n1").await;
    runs_commands(&s, "n1", true);
    let id = recorded(
        "docker",
        json!({"image": service_image("a"),
               "startup": {"command": ["--managed"], "files": {}, "host_network": false}}),
    )
    .await;
    let before = (stored_spec(id).await, operation_count().await);
    for command in [json!(["serve"]), json!(null)] {
        let uri = format!("{P}/{id}");
        let (status, res) = call(&s, Method::PATCH, &uri, Some(json!({"command": command}))).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{res}");
        assert!(res["error"]["details"]["command"].is_array(), "{res}");
    }
    assert_eq!((stored_spec(id).await, operation_count().await), before);
}

/// The Process's spec as the database holds it, decrypted but not read as a [`db::processes::Process`].
async fn persisted_spec(id: i64) -> Value {
    let row = db::sql("SELECT spec FROM processes WHERE id = ?1")
        .unwrap()
        .bind(id)
        .select_one()
        .await
        .unwrap()
        .unwrap();
    Value::Object(db::secret_map(&row, 0).unwrap())
}

/// A stored docker spec can hold `command: null`, from when a create kept the members it was sent as null. It means the
/// same as no command everywhere, for an agent that runs no command too.
/// The same for files that the image checks first: an agent that would leave the check out never gets the order, also when that
/// comes to light only after the change was admitted.
#[laravel::test(app = with_online_agent)]
async fn a_startup_check_is_refused_unchanged_for_an_agent_that_would_skip_it(app: Application) {
    let s = with_node(&app).await;
    mark_online(&s, "n1").await;
    let agent = s.bus.agent().unwrap();
    let reports_only = |capability: &str| {
        let known = orbit_proto::state::KnownRoles {
            capabilities: vec![capability.into()],
            ..Default::default()
        };
        s.node_states.record_known_roles("n1", known);
    };
    let startup = |config: &str| {
        json!({
            "command": null, "files": {"/etc/app.yml": config}, "host_network": true,
            "check_command": ["/bin/tool", "check"],
        })
    };
    let id = recorded(
        "docker",
        json!({"image": service_image("a"), "startup": startup("one")}),
    )
    .await;
    let mut spec = stored_spec(id).await;
    spec["startup"] = startup("two");
    let state = app.resolve::<crate::AppState>().await;
    // A failed Process gets the order as a create, and is refused as well.
    for status in ["active", "failed"] {
        db::processes::set_state(id, status, None, Some("running"), Utc::now())
            .await
            .unwrap();
        // It runs commands, and knows no check.
        reports_only(orbit_proto::PROCESS_DOCKER_COMMAND_CAPABILITY);
        let before = stored_spec(id).await;
        let update = || {
            let payload = json!({"spec": spec});
            crate::operations::processes::update((*state).clone(), payload, id)
        };
        let refused = update().await.unwrap_err();
        assert_eq!(refused.code(), "process.startup_check_unsupported");
        assert_eq!(stored_spec(id).await, before);
        let process = db::processes::get_process(id).await.unwrap().unwrap();
        assert_eq!(process.status, status);
        assert!(agent.runs().is_empty(), "{:?}", agent.runs());
    }

    reports_only(orbit_proto::PROCESS_STARTUP_CHECK_CAPABILITY);
    let payload = json!({"spec": spec});
    crate::operations::processes::update((*state).clone(), payload, id)
        .await
        .unwrap();
    assert_eq!(agent.runs().len(), 1);
    assert_eq!(stored_spec(id).await["startup"], startup("two"));
}

#[laravel::test(app = with_online_agent)]
async fn a_stored_null_docker_command_is_no_command(app: Application) {
    let s = with_node(&app).await;
    mark_online(&s, "n1").await;
    runs_commands(&s, "n1", false);
    let agent = s.bus.agent().unwrap();
    let make = async |name: &str| {
        let spec = json!({"image": service_image("a"), "egress": [], "command": null});
        let id = recorded_named(name, "docker", spec).await;
        db::processes::set_state(id, "active", None, Some("running"), Utc::now())
            .await
            .unwrap();
        assert_eq!(persisted_spec(id).await.get("command"), Some(&json!(null)));
        id
    };
    let (kept, cleared) = (make("kept").await, make("cleared").await);

    let (_, shown) = call(&s, Method::GET, &format!("{P}/{kept}"), None).await;
    let (_, listed) = call(&s, Method::GET, P, None).await;
    for process in [&shown["data"], &listed["data"][0], &listed["data"][1]] {
        let config = process["runtime_config"].as_object().unwrap();
        assert!(!config.contains_key("command"), "{process}");
    }

    // Metadata alone, or clearing what is already clear, contacts no node, and the null is gone from the record.
    for (id, patch) in [
        (kept, json!({"restart_on_deploy": false})),
        (cleared, json!({"command": null})),
    ] {
        updates(&s, id, patch.clone()).await;
        assert!(agent.runs().is_empty(), "{patch}: {:?}", agent.runs());
        let spec = persisted_spec(id).await;
        assert!(spec.get("command").is_none(), "{patch}: {spec}");
    }

    // A new image reaches a node whose agent runs no command, and carries none.
    let upgraded = make("upgraded").await;
    updates(&s, upgraded, json!({"image": service_image("b")})).await;
    let runs = agent.runs();
    assert_eq!(runs.len(), 1, "{runs:?}");
    assert_eq!(runs[0].kind, orbit_proto::action::PROCESS_UPDATE);
    assert_eq!(runs[0].params["image"], service_image("b"));
    assert!(runs[0].params.get("command").is_none());
    assert!(persisted_spec(upgraded).await.get("command").is_none());

    // Only null means no command.
    let refused = make("refused").await;
    for bad in [json!([]), json!([""]), json!("serve"), json!([null])] {
        let patch = Some(json!({"command": bad}));
        let expected = (StatusCode::UNPROCESSABLE_ENTITY, "validation.failed");
        refuses(&s, refused, Method::PATCH, "", patch, expected).await;
    }
}
