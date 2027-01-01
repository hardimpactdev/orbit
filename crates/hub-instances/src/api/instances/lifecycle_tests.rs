//! Sleep, wake, transfer, rename and logs against an in-memory database. NATS is not running, so
//! node contact is tested through the offline paths; the end-to-end run covers the agent paths.

use axum::http::{Method, StatusCode};
use chrono::Utc;
use laravel::Application;
use orbit_proto::{ActionError, action, instance::AgentHomeFile};
use serde_json::{Value, json};

use super::tests::instance_on;
use crate::api::tests::{TestState, call, finished, online_node, state};
use crate::bus::{Bus, fake::Agent};
use crate::db::{self, instances as idb, routes as rdb};
use crate::operations;
use orbit_hub_core::testing::wire;

fn code(body: &Value) -> &str {
    body["error"]["code"].as_str().unwrap_or_default()
}

/// An app-dev node with an active role, online when `online`, reachable at `host`.
async fn dev_node(name: &str, host: &str, online: bool) {
    db::insert_node(name, host, &["app-dev".into()], Utc::now())
        .await
        .unwrap();
    db::set_role(name, "app-dev", "active", Utc::now())
        .await
        .unwrap();
    if online {
        crate::presence::test_seen(name, "0.1.0", Utc::now())
            .await
            .unwrap();
    }
}

async fn post(s: &TestState, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
    call(s, Method::POST, uri, body).await
}

#[laravel::test(app = crate::app::testing)]
async fn sleep_and_wake_start_operations_on_a_settled_instance(app: Application) {
    let s = state(&app).await;
    dev_node("dev", "10.9.0.5", false).await;
    let id = instance_on("dev", "shop", "laravel-app", "active").await;
    let (_, shown) = call(&s, Method::GET, &format!("/api/v1/instances/{id}"), None).await;
    assert_eq!(shown["data"]["power"], "awake");

    let (status, res) = post(&s, &format!("/api/v1/instances/{id}/sleep"), None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    assert_eq!(res["data"]["kind"], "instance.sleep");
    assert_eq!(res["data"]["input"], json!({"instance_id": id}));
    // The node is offline: the sleep fails and the Instance stays awake.
    super::tests::settle(&s, &res["data"]).await;
    assert_eq!(idb::get(id).await.unwrap().unwrap().power, "awake");

    let (status, res) = post(&s, &format!("/api/v1/instances/{id}/wake"), None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    assert_eq!(res["data"]["kind"], "instance.wake");
    super::tests::settle(&s, &res["data"]).await;

    // Another lifecycle Operation holds the Instance.
    operations::record("dev", "instance.transfer", json!({"instance_id": id}))
        .await
        .unwrap();
    for verb in ["sleep", "wake"] {
        let (status, res) = post(&s, &format!("/api/v1/instances/{id}/{verb}"), None).await;
        assert_eq!(status, StatusCode::CONFLICT, "{res}");
        assert_eq!(code(&res), "instance.lifecycle_busy");
    }
    // A transfer holds the Instance against a destroy too.
    let (status, res) = call(&s, Method::DELETE, &format!("/api/v1/instances/{id}"), None).await;
    assert_eq!(status, StatusCode::CONFLICT, "{res}");

    let other = instance_on("dev", "blog", "laravel-app", "failed").await;
    let (status, res) = post(&s, &format!("/api/v1/instances/{other}/sleep"), None).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(code(&res), "instance.lifecycle_conflict");
    let (status, _) = post(&s, "/api/v1/instances/99/sleep", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

fn sleeping_agent() -> Application {
    crate::app::testing_with(|state| {
        let agent = Agent::new_with_node(|node, _, _| match node {
            "dev" => Ok(json!({"state": "frozen"})),
            _ => Err(ActionError::coded(
                "instance.sleep_failed",
                "the freeze failed",
            )),
        });
        state.bus = std::sync::Arc::new(
            Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent),
        );
    })
}

/// Exactly the phases `names`, each a full entry.
fn assert_entries(phases: &Value, names: &[&str]) {
    let mut found: Vec<_> = phases.as_object().unwrap().keys().collect();
    let mut names = names.to_vec();
    found.sort_unstable();
    names.sort_unstable();
    assert_eq!(found, names);
    for (name, entry) in phases.as_object().unwrap() {
        assert!(entry["state"].is_string(), "{name}: {entry}");
        assert!(entry["seconds"].is_number(), "{name}: {entry}");
        assert!(entry["ms"].is_u64(), "{name}: {entry}");
    }
}

fn phased_power_agent() -> Application {
    crate::app::testing_with(|state| {
        let agent = Agent::new_with_node(|node, kind, _| {
            let (key, phase) = match kind {
                action::INSTANCE_SLEEP => ("sleep", "power_sleep"),
                action::INSTANCE_WAKE => ("wake", "power_lock"),
                _ => return Ok(json!({})),
            };
            let mut answer = json!({(key): "frozen"});
            if node == "new" {
                answer["phases"] = json!({(phase): {"state": "done", "seconds": 0.2, "ms": 210}});
            }
            Ok(answer)
        });
        state.bus = std::sync::Arc::new(
            Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent),
        );
    })
}

/// The Hub's phases stand around the agent's own, whether the agent answers any (an older agent and a Mac do not).
#[laravel::test(app = phased_power_agent)]
async fn power_results_carry_phases_with_and_without_the_agents(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap().clone();
    for (node, slug, vm) in [
        ("new", "shop", false),
        ("old", "blog", false),
        ("mac", "app", true),
    ] {
        online_node(&agent, node, &["app-dev"]).await;
        let id = instance_on(node, slug, "laravel-app", "active").await;
        if vm {
            idb::set_vm_template(id, "mac-base").await.unwrap();
        }
        for (verb, own) in [("sleep", "power_sleep"), ("wake", "power_lock")] {
            let (status, res) = post(&s, &format!("/api/v1/instances/{id}/{verb}"), None).await;
            assert_eq!(status, StatusCode::ACCEPTED, "{res}");
            let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
            assert_eq!(done["status"], "succeeded", "{done}");
            let result = &done["result"];
            let mut names = vec!["prep", "agent", "post_agent"];
            if node == "new" {
                names.push(own);
                assert_eq!(result["phases"][own]["ms"], 210);
            }
            assert_entries(&result["phases"], &names);
            assert!(result["seconds"].is_number(), "{result}");
            assert_eq!(result[verb], json!({(verb): "frozen"}));
        }
    }
}

/// The agent's receipt decides the power: asleep once it slept, still awake when it could not.
#[laravel::test(app = sleeping_agent)]
async fn sleep_records_the_power_the_agent_confirms(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap().clone();
    for (node, slug) in [("dev", "shop"), ("broken", "blog")] {
        online_node(&agent, node, &["app-dev"]).await;
        let id = instance_on(node, slug, "laravel-app", "active").await;
        let (status, res) = post(&s, &format!("/api/v1/instances/{id}/sleep"), None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
        let i = idb::get(id).await.unwrap().unwrap();
        if node == "dev" {
            assert_eq!(done["status"], "succeeded", "{done}");
            let mut result = done["result"].clone();
            let result = result.as_object_mut().unwrap();
            assert_entries(
                &result.remove("phases").unwrap(),
                &["prep", "agent", "post_agent"],
            );
            assert!(result.remove("seconds").unwrap().is_number());
            assert_eq!(
                json!(result),
                json!({"instance_id": id, "power": "asleep", "sleep": {"state": "frozen"}})
            );
            assert_eq!(i.power, "asleep");
        } else {
            assert_eq!(done["status"], "failed", "{done}");
            assert_eq!(done["error_code"], "instance.sleep_failed", "{done}");
            assert_eq!(i.power, "awake");
        }
        let run = agent.runs().pop().unwrap();
        assert_eq!(
            (run.node.as_str(), run.kind.as_str()),
            (node, action::INSTANCE_SLEEP)
        );
        assert_eq!(run.params, crate::operations::power::sleep_params(&i));
    }
    assert_eq!(agent.runs().len(), 2);
}

async fn operations_of(kind: &str) -> Vec<db::OperationSummary> {
    let filter = db::OperationFilter {
        node: None,
        kind: Some(kind),
        status: None,
        before: None,
    };
    db::list_operations(&filter, 50)
        .await
        .unwrap()
        .into_iter()
        .map(|(_, op)| op)
        .collect()
}

fn transfer_admission_app() -> Application {
    crate::app::testing_with(|state| {
        let agent = Agent::new(|_, _| Err("transfer test".into()));
        agent.hold_kind(action::INSTANCE_TRANSFER_EXPORT);
        state.bus = std::sync::Arc::new(
            Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent),
        );
    })
}

#[laravel::test(app = transfer_admission_app)]
async fn transfer_admits_a_distinct_online_app_dev_node(app: Application) {
    let s = state(&app).await;
    dev_node("a", "10.9.0.5", true).await;
    dev_node("b", "10.9.0.6", true).await;
    dev_node("off", "10.9.0.7", false).await;
    let agent = s.bus.agent().unwrap();
    db::record_seal_key("a", &agent.seal_key("a"))
        .await
        .unwrap();
    db::insert_node("db", "h", &["database".into()], Utc::now())
        .await
        .unwrap();
    let id = instance_on("a", "shop", "laravel-app", "active").await;
    // Its Conn Server has port 3800 on a; b already serves another Instance's on 3800.
    let ports = (3800, 3999);
    db::conn::reserve(id, "a", "10.9.0.5", ports, Utc::now())
        .await
        .unwrap();
    let other = instance_on("b", "blog", "laravel-app", "active").await;
    db::conn::reserve(other, "b", "10.9.0.6", ports, Utc::now())
        .await
        .unwrap();
    let uri = format!("/api/v1/instances/{id}/transfer");
    for (node, status, expected) in [
        ("a", StatusCode::CONFLICT, "instance.same_node"),
        ("db", StatusCode::CONFLICT, "instance.node_not_app_dev"),
        ("off", StatusCode::CONFLICT, "instance.node_inactive"),
        (
            "ghost",
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation.failed",
        ),
    ] {
        let (got, res) = post(&s, &uri, Some(json!({"node": node}))).await;
        assert_eq!(got, status, "{node}: {res}");
        assert_eq!(code(&res), expected, "{node}");
    }
    let (status, _) = post(&s, &uri, Some(json!({"node": "b", "name": "x"}))).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    let (status, res) = post(&s, &uri, Some(json!({"node": "b"}))).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    let input = &res["data"]["input"];
    assert_eq!(res["data"]["kind"], "instance.transfer");
    assert_eq!(res["data"]["node"], "a");
    assert_eq!(input["source"], "a");
    assert_eq!(input["destination"], "b");
    assert_eq!(input["container"], "instance-1");
    assert_eq!(input["transfer"].as_str().unwrap().len(), 32);
    // The Conn Server moves with it: a free port on the destination, its source port kept for a rollback.
    assert_eq!(input["conn_from"], 3800);
    assert_eq!(input["conn_to"], 3801);
    agent.wait_for_held_receipt().await;
    // The first export receipt is held, so the Operation still owns the Instance.
    let (status, busy) = post(&s, &uri, Some(json!({"node": "b"}))).await;
    assert_eq!(status, StatusCode::CONFLICT, "{busy}");
    assert_eq!(code(&busy), "instance.lifecycle_busy");
    s.bus.release_held();
    super::tests::settle(&s, &res["data"]).await;
}

#[laravel::test(app = transfer_admission_app)]
async fn transfer_refuses_unknown_instances_and_missing_node_without_changes(app: Application) {
    let s = state(&app).await;
    dev_node("a", "10.9.0.5", true).await;
    dev_node("b", "10.9.0.6", true).await;
    let id = instance_on("a", "shop", "laravel-app", "active").await;
    let before = idb::list(&idb::Filter::default(), 50).await.unwrap();
    let operations = crate::api::tests::operation_count().await;
    for (target, body, status, expected) in [
        (
            999999,
            json!({"node":"b"}),
            StatusCode::NOT_FOUND,
            "not_found",
        ),
        (
            id,
            json!({}),
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation.failed",
        ),
    ] {
        let (got, res) = post(
            &s,
            &format!("/api/v1/instances/{target}/transfer"),
            Some(body),
        )
        .await;
        assert_eq!(got, status, "{res}");
        assert_eq!(code(&res), expected);
        assert_eq!(
            idb::list(&idb::Filter::default(), 50).await.unwrap(),
            before
        );
        assert_eq!(crate::api::tests::operation_count().await, operations);
        assert!(s.bus.agent().unwrap().runs().is_empty());
    }
}

/// A database server the Instance attaches is moving (`database:server:transfer`): the Instance stays where it is until
/// the server settles, also when the transfer no longer holds it.
#[laravel::test(app = crate::app::testing)]
async fn an_instance_with_a_transferring_server_does_not_transfer(app: Application) {
    let s = state(&app).await;
    dev_node("a", "10.9.0.5", true).await;
    dev_node("b", "10.9.0.6", true).await;
    let id = instance_on("a", "shop", "laravel-app", "active").await;
    let now = Utc::now();
    let server = db::databases::upsert_server("pg", "pgsql", "a", "18", 5432, now)
        .await
        .unwrap()
        .unwrap();
    db::databases::set_server_active(server, "10.9.0.5", None, now)
        .await
        .unwrap();
    let database = db::databases::insert_database(
        &db::databases::NewDatabase {
            slug: "shop",
            driver: "pgsql",
            server_id: server,
            database: "shop",
            locale: None,
            username: "shop",
            password: "shop-secret",
            acl_rules: None,
        },
        now,
    )
    .await
    .unwrap()
    .unwrap();
    db::databases::set_database_status(database, "active", now)
        .await
        .unwrap();
    db::databases::set_target(id, "DB", database, now)
        .await
        .unwrap();
    db::databases::begin_server_transfer(server, now)
        .await
        .unwrap()
        .unwrap();
    let (status, res) = post(
        &s,
        &format!("/api/v1/instances/{id}/transfer"),
        Some(json!({"node": "b"})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{res}");
    assert_eq!(code(&res), "database.server_busy");
    // Nor does another Instance attach a database on the moving server: the move rebinds only those attached before.
    let other = instance_on("a", "blog", "laravel-app", "active").await;
    let (status, res) = call(
        &s,
        Method::PUT,
        &format!("/api/v1/instances/{other}/database-connections/shop"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{res}");
    assert_eq!(code(&res), "database.server_busy");
}

#[laravel::test(app = crate::app::testing)]
async fn a_default_with_copies_does_not_transfer(app: Application) {
    let s = state(&app).await;
    dev_node("a", "10.9.0.5", true).await;
    dev_node("b", "10.9.0.6", true).await;
    let id = instance_on("a", "shop", "laravel-app", "active").await;
    let d = idb::get(id).await.unwrap().unwrap();
    idb::insert(
        &idb::NewInstance {
            project_id: d.project_id,
            node: "a".into(),
            worker_node: None,
            name: "feature".into(),
            branch: Some("feature".into()),
            root: None,
            domain: None,
            source_instance_id: Some(id),
            environment: serde_json::Map::new(),
        },
        Utc::now(),
    )
    .await
    .unwrap();
    let (status, res) = post(
        &s,
        &format!("/api/v1/instances/{id}/transfer"),
        Some(json!({"node": "b"})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(code(&res), "instance.default_has_copies");
}

/// An export carries the container only, so a nested-fleet Instance, whose fleet lives on its inner volume, stays.
#[laravel::test(app = crate::app::testing)]
async fn a_nested_fleet_instance_does_not_transfer(app: Application) {
    let s = state(&app).await;
    dev_node("a", "10.9.0.5", true).await;
    dev_node("b", "10.9.0.6", true).await;
    let id = instance_on("a", "shop", "laravel-app", "active").await;
    let d = idb::get(id).await.unwrap().unwrap();
    db::nested_fleets::mark(d.id, false).await.unwrap();
    let (status, res) = post(
        &s,
        &format!("/api/v1/instances/{id}/transfer"),
        Some(json!({"node": "b"})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{res}");
    assert_eq!(code(&res), "instance.nested_fleet_transfer_unsupported");
}

#[laravel::test(app = transfer_admission_app)]
async fn task_copy_transfer_enforces_destination_task_instances_and_task_slots(app: Application) {
    use idb::RestrictedGuestOwner::{self, Caller, ScheduleRun, Task};

    let s = state(&app).await;
    let agent = s.bus.agent().unwrap().clone();
    dev_node("a", "10.9.0.5", true).await;
    dev_node("b", "10.9.0.6", true).await;
    db::record_seal_key("a", &agent.seal_key("a"))
        .await
        .unwrap();
    let def_id = instance_on("a", "shop", "laravel-app", "active").await;
    let def = idb::get(def_id).await.unwrap().unwrap();
    let now = Utc::now();

    let make_copy = |node: &str, name: &str, owner: Option<RestrictedGuestOwner>| {
        let project_id = def.project_id;
        let node = node.to_owned();
        let name = name.to_owned();
        async move {
            let copy = idb::insert(
                &idb::NewInstance {
                    project_id,
                    node: node.clone(),
                    worker_node: None,
                    name: name.clone(),
                    branch: Some(name),
                    root: None,
                    domain: None,
                    source_instance_id: Some(def_id),
                    environment: serde_json::Map::from_iter([("APP_KEY".into(), json!("k"))]),
                },
                now,
            )
            .await
            .unwrap();
            if let Some(owner) = owner {
                idb::restrict_guest(copy.id, owner).await.unwrap();
            }
            idb::set_container(
                copy.id,
                &format!("instance-{}", copy.id),
                "10.253.0.12",
                "main",
                &"1".repeat(40),
                now,
            )
            .await
            .unwrap();
            idb::set_status(copy.id, "active", now).await.unwrap();
            copy.id
        }
    };

    let task_a = make_copy("a", "task-1-a", Some(Task)).await;
    let task_a2 = make_copy("a", "sched-2-a", Some(ScheduleRun)).await;
    let feature_a = make_copy("a", "feat-a", None).await;
    let caller_a = make_copy("a", "probe-a", Some(Caller)).await;
    let caller_a2 = make_copy("a", "task-demo", Some(Caller)).await;

    // 1. Destination `b` is not opted in (`task_instances = None`): task copy transfer is refused
    //    with `409 instance.no_eligible_task_node`.
    let (status, res) = post(
        &s,
        &format!("/api/v1/instances/{task_a}/transfer"),
        Some(json!({"node": "b"})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{res}");
    assert_eq!(
        code(&res),
        orbit_proto::instance::INSTANCE_NO_ELIGIBLE_TASK_NODE
    );

    // A restricted copy that a caller created moves as a feature Instance: no opt-in, no slot held on the way.
    let moves = async |id: i64| {
        agent.hold_kind(action::INSTANCE_TRANSFER_EXPORT);
        let uri = format!("/api/v1/instances/{id}/transfer");
        let (status, op) = post(&s, &uri, Some(json!({"node": "b"}))).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{op}");
        agent.wait_for_held_receipt().await;
        assert_eq!(idb::incoming_linux_task_slots("b").await.unwrap(), 0);
        s.bus.release_held();
        super::tests::settle(&s, &op["data"]).await;
    };
    moves(caller_a).await;

    // Explicitly opted in without `task_slots` is also refused with `409 instance.no_eligible_task_node`.
    let mut b_settings = db::get_node("b").await.unwrap().unwrap().settings;
    b_settings.task_instances = Some(true);
    b_settings.task_slots = None;
    db::node_settings::set_settings("b", &b_settings)
        .await
        .unwrap();
    let (status, res) = post(
        &s,
        &format!("/api/v1/instances/{task_a}/transfer"),
        Some(json!({"node": "b"})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{res}");
    assert_eq!(
        code(&res),
        orbit_proto::instance::INSTANCE_NO_ELIGIBLE_TASK_NODE
    );

    // 2. Destination `b` has `task_instances = true, task_slots = 1` and already holds 1 awake
    //    task copy: task copy transfer is refused with `429 instance.task_capacity_reached`.
    b_settings.task_slots = Some(1);
    db::node_settings::set_settings("b", &b_settings)
        .await
        .unwrap();
    let holder_b = make_copy("b", "task-3-b", Some(Task)).await;
    let (status, res) = post(
        &s,
        &format!("/api/v1/instances/{task_a}/transfer"),
        Some(json!({"node": "b"})),
    )
    .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{res}");
    assert_eq!(
        code(&res),
        orbit_proto::instance::INSTANCE_TASK_CAPACITY_REACHED
    );

    // 3. Ordinary feature Instance transfer is NOT blocked by `task_slots` on `b`, and neither is a caller's.
    moves(caller_a2).await;
    agent.hold_kind(action::INSTANCE_TRANSFER_EXPORT);
    let (status, feat_op) = post(
        &s,
        &format!("/api/v1/instances/{feature_a}/transfer"),
        Some(json!({"node": "b"})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{feat_op}");
    agent.wait_for_held_receipt().await;
    s.bus.release_held();
    super::tests::settle(&s, &feat_op["data"]).await;

    // 4. Sleeping the holder on `b` frees its slot: `task_a` now admits, and while `task_a`'s
    //    transfer is in flight, a second task copy (`task_a2`) targeting `b` sees the in-flight
    //    slot and is refused with `429 instance.task_capacity_reached`.
    idb::set_power(holder_b, "asleep", now).await.unwrap();
    agent.hold_kind(action::INSTANCE_TRANSFER_EXPORT);
    let (status, task_op) = post(
        &s,
        &format!("/api/v1/instances/{task_a}/transfer"),
        Some(json!({"node": "b"})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{task_op}");
    agent.wait_for_held_receipt().await;

    let (status, res) = post(
        &s,
        &format!("/api/v1/instances/{task_a2}/transfer"),
        Some(json!({"node": "b"})),
    )
    .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{res}");
    assert_eq!(
        code(&res),
        orbit_proto::instance::INSTANCE_TASK_CAPACITY_REACHED
    );

    s.bus.release_held();
    super::tests::settle(&s, &task_op["data"]).await;

    // 5. A pending wake on `b` holds its slot before its Instance is awake.
    let mut transfer = async |slots: u16| {
        b_settings.task_slots = Some(slots);
        db::node_settings::set_settings("b", &b_settings)
            .await
            .unwrap();
        post(
            &s,
            &format!("/api/v1/instances/{task_a2}/transfer"),
            Some(json!({"node": "b"})),
        )
        .await
    };
    crate::operations::record(
        "b",
        crate::operations::kinds::INSTANCE_WAKE,
        json!({"instance_id": holder_b}),
    )
    .await
    .unwrap();
    let full = (
        StatusCode::TOO_MANY_REQUESTS,
        orbit_proto::instance::INSTANCE_TASK_CAPACITY_REACHED,
    );
    let (status, res) = transfer(1).await;
    assert_eq!((status, code(&res)), full, "{res}");

    // 6. With a `nested_fleet` on the Project the wake holds two slots and the copy needs two.
    let fleet =
        serde_json::from_value(json!({"api": "http://10.0.0.1:8080", "nodes": ["n"]})).unwrap();
    db::nested_fleets::set(def.project_id, Some(&fleet))
        .await
        .unwrap();
    let (status, res) = transfer(3).await;
    assert_eq!((status, code(&res)), full, "{res}");
    // A nested copy never moves, whether the destination is full or not.
    db::nested_fleets::mark(task_a2, false).await.unwrap();
    for slots in [3, 4] {
        let (status, res) = transfer(slots).await;
        assert_eq!(status, StatusCode::CONFLICT, "{res}");
        assert_eq!(code(&res), "instance.nested_fleet_transfer_unsupported");
    }
    db::sql("DELETE FROM instance_nested")
        .unwrap()
        .statement()
        .await
        .unwrap();
    agent.hold_kind(action::INSTANCE_TRANSFER_EXPORT);
    let (status, op) = transfer(4).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{op}");
    agent.wait_for_held_receipt().await;
    assert_eq!(idb::incoming_linux_task_slots("b").await.unwrap(), 2);
    s.bus.release_held();
    super::tests::settle(&s, &op["data"]).await;
}

/// The receipt of an export, which names the bulk lane when it was staged there.
fn exported(params: &Value) -> Value {
    let mut receipt =
        json!({"transfer": params["transfer"], "sha256": "a".repeat(64), "bytes": 1024});
    if params["carrier"] == "bulk" {
        receipt["carrier"] = json!("bulk");
    }
    receipt
}

fn transfer_agent_app() -> Application {
    crate::app::testing_with(|s| {
        let agent = Agent::new(|kind, params| match kind {
            // As the agent: a new export that nobody could read is refused.
            action::INSTANCE_TRANSFER_EXPORT if params["peer_path"] == json!(false) => Err(
                orbit_proto::ActionError::coded("bulk.no_path", "no private address"),
            ),
            action::INSTANCE_TRANSFER_EXPORT => Ok(exported(params)),
            action::INSTANCE_TRANSFER_IMPORT => {
                Ok(json!({"container": "instance-1", "address": "10.253.1.20"}))
            }
            action::INSTANCE_CONNECTION_ENVIRONMENT => Ok(json!({
                "environment": {"status": "changed"},
                "access": {"changed": true},
                "restarted": [],
            })),
            _ => Ok(json!({})),
        });
        s.bus = std::sync::Arc::new(Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(agent));
    })
}

/// Ported from `php:NativeInstanceTransferIntent.php:33-52`: transfer refuses without stored `.env` configuration and
/// re-renders `.env` and network access (database endpoints, websocket listener hosts) for the destination
/// node before waking and cutting over.
#[laravel::test(app = transfer_agent_app)]
async fn transfer_rerenders_env_and_network_access_for_the_destination(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap().clone();
    dev_node("a", "10.0.0.5", true).await;
    dev_node("b", "10.0.0.6", true).await;
    for node in ["a", "b"] {
        db::record_seal_key(node, &agent.seal_key(node))
            .await
            .unwrap();
    }
    let id = instance_on("a", "shop", "laravel-app", "active").await;

    // Empty environment configuration is refused at admission (`env.configuration_missing`).
    idb::set_environment(id, &serde_json::Map::new(), Utc::now())
        .await
        .unwrap();
    let (status, res) = post(
        &s,
        &format!("/api/v1/instances/{id}/transfer"),
        Some(json!({"node": "b"})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{res}");
    assert_eq!(code(&res), "env.configuration_missing");

    // Attach a PostgreSQL database on node `a` (local bridge on `a`, private address `10.0.0.5` from `b`) and a
    // websocket app with Reverb listeners on both `a` and `b`.
    let now = Utc::now();
    let sid = db::databases::upsert_server("pg", "pgsql", "a", "18", 5433, now)
        .await
        .unwrap()
        .unwrap();
    db::databases::set_server_active(sid, "10.0.0.5", Some("10.253.0.1"), now)
        .await
        .unwrap();
    let db_id = db::databases::insert_database(
        &db::databases::NewDatabase {
            slug: "shop-dev",
            driver: "pgsql",
            server_id: sid,
            database: "shop_dev",
            locale: None,
            username: "shop_dev",
            password: "pw-transfer-secret",
            acl_rules: None,
        },
        now,
    )
    .await
    .unwrap()
    .unwrap();
    db::databases::set_database_status(db_id, "active", now)
        .await
        .unwrap();
    db::databases::set_target(id, "DB", db_id, now)
        .await
        .unwrap();

    let ws_version =
        db::websockets::create("shop-ws", "app1", "key1", "reverb-transfer-secret", now)
            .await
            .unwrap()
            .unwrap();
    let ws_app = db::websockets::get("shop-ws").await.unwrap().unwrap();
    db::websockets::set_target(id, ws_app.id, now)
        .await
        .unwrap();

    let initial_env: serde_json::Map<String, Value> = serde_json::from_value(json!({
        "APP_KEY": "base64:keep",
        "DB_CONNECTION": "pgsql",
        "DB_HOST": "10.253.0.1",
        "DB_PORT": "5433",
        "DB_DATABASE": "shop_dev",
        "DB_USERNAME": "shop_dev",
        "DB_PASSWORD": "pw-transfer-secret",
    }))
    .unwrap();
    idb::set_environment(id, &initial_env, now).await.unwrap();

    // Without an active websocket listener, transfer is refused at admission (`websocket.runtime_unavailable`).
    let (status, res) = post(
        &s,
        &format!("/api/v1/instances/{id}/transfer"),
        Some(json!({"node": "b"})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{res}");
    assert_eq!(code(&res), "websocket.runtime_unavailable");

    for n in ["a", "b"] {
        db::set_role(n, "websocket", "active", now).await.unwrap();
    }
    db::websockets::record_node(&db::websockets::NodeRecord {
        node: "a".into(),
        epoch: ws_version.epoch.clone(),
        revision: ws_version.revision,
        address: "10.0.0.5".into(),
        bridge_address: Some("10.253.0.1".into()),
        applied_at: now,
    })
    .await
    .unwrap();
    db::websockets::record_node(&db::websockets::NodeRecord {
        node: "b".into(),
        epoch: ws_version.epoch,
        revision: ws_version.revision,
        address: "10.0.0.6".into(),
        bridge_address: Some("10.253.1.1".into()),
        applied_at: now,
    })
    .await
    .unwrap();

    let (status, res) = post(
        &s,
        &format!("/api/v1/instances/{id}/transfer"),
        Some(json!({"node": "b"})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    super::tests::settle(&s, &res["data"]).await;

    let (_, op) = call(
        &s,
        Method::GET,
        &format!("/api/v1/operations/{}", res["data"]["id"].as_str().unwrap()),
        None,
    )
    .await;
    assert_eq!(op["data"]["status"], "succeeded", "{op}");

    let bound =
        "SELECT (SELECT name FROM nodes WHERE id = listener_node) FROM websocket_app_targets";
    let bound = db::sql(bound).unwrap().scalar::<String>().await.unwrap();
    assert_eq!(bound.as_deref(), Some("b"), "its own listener there");

    // Verify action order and destination `.env` + network access payload.
    let runs = agent.runs();
    let kinds: Vec<(&str, &str)> = runs
        .iter()
        .map(|r| (r.node.as_str(), r.kind.as_str()))
        .collect();
    let import_at = kinds
        .iter()
        .position(|x| *x == ("b", action::INSTANCE_TRANSFER_IMPORT))
        .unwrap();
    let env_at = kinds
        .iter()
        .position(|x| *x == ("b", action::INSTANCE_CONNECTION_ENVIRONMENT))
        .unwrap();
    let wake_at = kinds
        .iter()
        .position(|x| *x == ("b", action::INSTANCE_WAKE))
        .unwrap();
    assert!(import_at < env_at && env_at < wake_at, "{kinds:?}");
    // The export goes into the source's out-bucket; the Hub copies it to the destination's in-bucket, which the
    // destination reads through the relay. The source's copy goes only once the copy is recorded, and the destination's
    // once imported.
    let p = &s.subject_prefix;
    let (a, b) = (wire("a").await, wire("b").await);
    let export_at = kinds
        .iter()
        .position(|x| *x == ("a", action::INSTANCE_TRANSFER_EXPORT))
        .unwrap();
    assert_eq!(runs[export_at].params["bucket"], format!("{p}-out-{a}"));
    assert!(runs[import_at].params.get("bucket").is_none());
    let transfer = runs[export_at].params["transfer"].as_str().unwrap();
    assert_eq!(
        agent.object_moves(),
        vec![
            format!("{p}-out-{a} -> {p}-in-{b} (kept): {transfer}"),
            format!("{p}-out-{a} -> deleted: {transfer}"),
            format!("{p}-in-{b} -> deleted: {transfer}"),
        ]
    );
    // The wake on the destination keeps the address the import reported, not the source's.
    assert_eq!(runs[wake_at].params["address"], "10.253.1.20");
    // The destination writes its own gateway into FrankenPHP's configuration: the import names the web folders.
    assert_eq!(
        runs[import_at].params["web"],
        json!({"root": "/srv/workspace/public", "application": "/srv/workspace", "serve": "php"}),
        "{}",
        runs[import_at].params
    );

    let env_run = &runs[env_at];
    let set = env_run.params["environment"]["set"].as_array().unwrap();
    let db_host = set
        .iter()
        .find(|e| e["key"] == "DB_HOST")
        .map(|e| e["value"].as_str().unwrap());
    // On destination `b`, the PostgreSQL server on `a` is reached via `a`'s private address, not `a`'s bridge.
    assert_eq!(db_host, Some("10.0.0.5"));
    assert_eq!(
        env_run.params["access"]["endpoints"],
        json!([
            {"address": "10.0.0.5", "port": 5433},
            {"address": "10.253.1.1", "port": 8443},
        ])
    );
    assert_eq!(
        env_run.params["access"]["hosts"],
        json!([{"address": "10.253.1.1", "name": "reverb.orbit"}])
    );

    // Stored environment reflects the destination host as well, and no secret leaked into Operations.
    let moved = idb::get(id).await.unwrap().unwrap();
    assert_eq!(moved.node, "b");
    assert_eq!(moved.environment["DB_HOST"], "10.0.0.5");
    crate::api::tests::assert_operations_hold_none_of(&[
        "pw-transfer-secret",
        "reverb-transfer-secret",
    ])
    .await;
}

#[laravel::test(app = crate::app::testing)]
async fn move_to_takes_the_processes_and_routes_along(app: Application) {
    let _ = state(&app).await;
    dev_node("a", "10.9.0.5", true).await;
    dev_node("b", "10.9.0.6", true).await;
    let id = instance_on("a", "shop", "laravel-app", "active").await;
    idb::set_seed(id, "seed-abc", "abc", Utc::now())
        .await
        .unwrap();
    idb::set_power(id, idb::power::ASLEEP, Utc::now())
        .await
        .unwrap();
    let route = rdb::insert(
        &rdb::NewRoute {
            domain: "shop.orbit".into(),
            publication: "private".into(),
            node: "a".into(),
            instance_id: Some(id),
            web_root: None,
            upstream: None,
        },
        Utc::now(),
    )
    .await
    .unwrap()
    .unwrap();
    let p = db::processes::insert_process(
        &db::processes::NewProcess {
            node: "a".into(),
            instance_id: Some(id),
            project_process_id: None,
            name: "queue".into(),
            runtime: "systemd".into(),
            spec: serde_json::Map::new(),
            desired_state: "running".into(),
        },
        Utc::now(),
    )
    .await
    .unwrap();
    idb::move_to(id, "b", "instance-9", "10.253.1.9", Utc::now())
        .await
        .unwrap();
    let i = idb::get(id).await.unwrap().unwrap();
    assert_eq!(
        (
            i.node.as_str(),
            i.container.as_deref(),
            i.address.as_deref()
        ),
        ("b", Some("instance-9"), Some("10.253.1.9"))
    );
    assert_eq!(i.power, "awake");
    // The seed snapshot stayed on the source.
    assert_eq!(i.seed_snapshot, None);
    assert_eq!(rdb::get(route).await.unwrap().unwrap().node, "b");
    assert_eq!(
        db::processes::get_process(p.id)
            .await
            .unwrap()
            .unwrap()
            .node,
        "b"
    );
}

fn rename_agent_app() -> Application {
    crate::app::testing_with(|s| {
        let agent = Agent::new(|kind, params| match kind {
            action::INSTANCE_SOURCE_READ => {
                let branch = if params["instance_id"] == 1 {
                    json!("feature/x")
                } else {
                    Value::Null
                };
                Ok(json!({"branch": branch, "commit": "abc1234", "dirty": false}))
            }
            _ => Ok(json!({})),
        });
        s.bus = std::sync::Arc::new(Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(agent));
    })
}

#[laravel::test(app = rename_agent_app)]
async fn rename_records_the_branch_and_checks_the_body(app: Application) {
    let s = state(&app).await;
    dev_node("dev", "10.9.0.5", true).await;
    db::record_seal_key("dev", &s.bus.agent().unwrap().seal_key("dev"))
        .await
        .unwrap();
    let id = instance_on("dev", "shop", "laravel-app", "active").await;
    let uri = format!("/api/v1/instances/{id}/rename");
    for body in [
        json!({}),
        json!({"branch": ""}),
        json!({"branch": "bad..name"}),
        json!({"domain": "a b"}),
        json!({"name": "x"}),
    ] {
        let (status, res) = post(&s, &uri, Some(body.clone())).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}: {res}");
    }
    // Checkout is on `feature/x`, so renaming to another branch is refused.
    let (status, res) = post(&s, &uri, Some(json!({"branch": "other"}))).await;
    assert_eq!(status, StatusCode::CONFLICT, "{res}");
    assert_eq!(code(&res), "instance.branch_not_checked_out");
    assert_eq!(
        idb::get(id).await.unwrap().unwrap().branch.as_deref(),
        Some("main")
    );

    let (status, res) = post(&s, &uri, Some(json!({"branch": "feature/x"}))).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["data"]["branch"], "feature/x");
    assert_eq!(
        idb::get(id).await.unwrap().unwrap().branch.as_deref(),
        Some("feature/x")
    );
    // Detached HEAD refuses rename with branch_not_checked_out.
    let detached = instance_on("dev", "detached", "laravel-app", "active").await;
    let (status, res) = post(
        &s,
        &format!("/api/v1/instances/{detached}/rename"),
        Some(json!({"branch": "feature/x"})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{res}");
    assert_eq!(code(&res), "instance.branch_not_checked_out");

    // Offline node cannot verify the checkout.
    dev_node("off", "10.9.0.8", false).await;
    let offline = instance_on("off", "offline", "laravel-app", "active").await;
    let (status, res) = post(
        &s,
        &format!("/api/v1/instances/{offline}/rename"),
        Some(json!({"branch": "feature/x"})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{res}");
    assert_eq!(code(&res), "instance.branch_not_checked_out");

    // Production Instance is refused before checkout verification.
    let prod = instance_on("dev", "prodapp", "laravel-app", "active").await;
    db::sql("UPDATE instances SET kind = 'production' WHERE id = ?1")
        .unwrap()
        .bind(prod)
        .update()
        .await
        .unwrap();
    let (status, res) = post(
        &s,
        &format!("/api/v1/instances/{prod}/rename"),
        Some(json!({"branch": "feature/x"})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{res}");
    assert_eq!(code(&res), "instance.production_refused");

    // No Route domain to replace.
    let (status, res) = post(&s, &uri, Some(json!({"domain": "new.orbit"}))).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(code(&res), "instance.rename_unsupported");

    let other = instance_on("dev", "blog", "laravel-app", "creating").await;
    let (status, res) = post(
        &s,
        &format!("/api/v1/instances/{other}/rename"),
        Some(json!({"branch": "x"})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(code(&res), "instance.rename_inactive");
}

#[laravel::test(app = crate::app::testing)]
async fn logs_check_lines_and_need_the_node(app: Application) {
    let s = state(&app).await;
    dev_node("dev", "10.9.0.5", false).await;
    let id = instance_on("dev", "shop", "laravel-app", "active").await;
    for q in ["lines=0", "lines=1001", "follow=maybe"] {
        let (status, _) = call(
            &s,
            Method::GET,
            &format!("/api/v1/instances/{id}/logs?{q}"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{q}");
    }
    for q in ["lines=5", "follow=true"] {
        let (status, res) = call(
            &s,
            Method::GET,
            &format!("/api/v1/instances/{id}/logs?{q}"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{q}");
        assert_eq!(code(&res), "node.unavailable");
    }
    assert_eq!(
        call(&s, Method::GET, "/api/v1/instances/9/logs", None)
            .await
            .0,
        StatusCode::NOT_FOUND
    );
}

fn sleeping_lifecycle_app() -> Application {
    crate::app::testing_with(|s| {
        let agent = Agent::new(|kind, params| match kind {
            action::INSTANCE_WAKE => Ok(json!({
                "wake": "resumed",
                "restore": "complete",
                "automatic_sleep": true,
            })),
            action::INSTANCE_DEPLOY => Ok(json!({
                "deployed": true,
                "commit": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "seed": {"snapshot": "seed-1"},
                "steps": [],
                "started": [],
                "cleaned": false,
                "phases": {},
                "automatic_sleep": true,
            })),
            action::INSTANCE_SETUP => Ok(json!({"steps": [], "seconds": 0.1})),
            action::INSTANCE_SOURCE_READ => Ok(json!({
                "branch": "feature/awake",
                "commit": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                "dirty": false,
            })),
            action::INSTANCE_CREATE if params["flavor"] == "production" => {
                Ok(json!({"volume": "vol-1"}))
            }
            action::INSTANCE_DESTROY => Ok(json!({"container": "instance", "removed": true})),
            action::ROUTE_CADDY_CONVERGE => Ok(json!({})),
            _ => Ok(json!({})),
        });
        s.bus = std::sync::Arc::new(Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(agent));
    })
}

#[laravel::test(app = sleeping_lifecycle_app)]
async fn destroy_retry_withdraws_routes_after_hub_restart(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    dev_node("dev", "10.9.0.5", true).await;
    db::record_seal_key("dev", &agent.seal_key("dev"))
        .await
        .unwrap();
    for (slug, domain, recover) in [("shop", "shop.orbit", true), ("blog", "blog.orbit", false)] {
        let id = instance_on("dev", slug, "laravel-app", idb::status::ACTIVE).await;
        let now = Utc::now();
        let route = rdb::insert(
            &rdb::NewRoute {
                domain: domain.into(),
                publication: "private".into(),
                node: "dev".into(),
                instance_id: Some(id),
                web_root: None,
                upstream: None,
            },
            now,
        )
        .await
        .unwrap()
        .unwrap();
        // The stopping Hub marked the Route before sending its updated site list to Caddy.
        rdb::set_status(route, "removing", now).await.unwrap();
        if recover {
            idb::set_status(id, idb::status::DESTROYING, now)
                .await
                .unwrap();
            let interrupted =
                operations::record("dev", "instance.destroy", json!({"instance_id": id}))
                    .await
                    .unwrap();
            operations::resume(&s, |s, op| operations::resumable(s, op).map(Into::into))
                .await
                .unwrap();
            let interrupted = db::get_operation(interrupted.id).await.unwrap().unwrap();
            assert_eq!(interrupted.status, db::Status::Failed);
            assert_eq!(
                interrupted.error.as_deref(),
                Some(operations::interrupt::ERROR)
            );
            assert_eq!(rdb::get(route).await.unwrap().unwrap().status, "active");
        } else {
            // A Route left in removing by an earlier interruption also needs Caddy withdrawal.
            idb::set_status(id, idb::status::FAILED, now).await.unwrap();
        }

        let before = agent.runs().len();
        let (status, res) =
            call(&s, Method::DELETE, &format!("/api/v1/instances/{id}"), None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let done = crate::api::tests::finished(&s, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        let runs = agent.runs();
        let sent = &runs[before..];
        assert_eq!(sent[0].kind, action::ROUTE_CADDY_CONVERGE);
        assert_eq!(sent[0].params, json!({"sites": [], "keep": []}));
        assert_eq!(sent[1].kind, action::INSTANCE_DESTROY);
        assert!(rdb::get(route).await.unwrap().is_none());
    }
}

#[laravel::test(app = sleeping_lifecycle_app)]
async fn sleeping_dev_instance_wakes_through_power_for_deploy_setup_rename_clone_and_destroy(
    app: Application,
) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    dev_node("dev", "10.9.0.5", true).await;
    db::record_seal_key("dev", &agent.seal_key("dev"))
        .await
        .unwrap();
    db::insert_node("prod", "10.9.0.6", &["app-prod".into()], Utc::now())
        .await
        .unwrap();
    db::set_role("prod", "app-prod", "active", Utc::now())
        .await
        .unwrap();
    crate::presence::test_seen("prod", "0.1.0", Utc::now())
        .await
        .unwrap();
    db::record_seal_key("prod", &agent.seal_key("prod"))
        .await
        .unwrap();

    let id = instance_on("dev", "shop", "laravel-app", "active").await;
    let project_id = idb::get(id).await.unwrap().unwrap().project_id;
    db::sql("UPDATE instances SET container = 'instance-1' WHERE id = ?1")
        .unwrap()
        .bind(id)
        .update()
        .await
        .unwrap();
    db::steps::save_teardown_steps(
        project_id,
        &[db::steps::TeardownStep {
            name: "cleanup".into(),
            command: "true".into(),
            timeout_seconds: 30,
        }],
    )
    .await
    .unwrap();

    // 1. instance:deploy on sleeping default wakes first, refreshes, and returns to sleep.
    idb::set_power(id, idb::power::ASLEEP, Utc::now())
        .await
        .unwrap();
    let (status, res) = post(&s, &format!("/api/v1/instances/{id}/deploy"), None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    let done = crate::api::tests::finished(&s, res["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(
        idb::get(id).await.unwrap().unwrap().power,
        idb::power::ASLEEP
    );
    let sent = agent.runs();
    let wake_at = sent
        .iter()
        .position(|r| {
            r.kind == action::INSTANCE_WAKE
                && r.params["instance_id"] == id
                && r.params["web"] == false
                && r.params["internal"] == true
        })
        .expect("deploy must wake sleeping instance first");
    let deploy_at = sent
        .iter()
        .position(|r| r.kind == action::INSTANCE_DEPLOY)
        .unwrap();
    let sleep_at = sent
        .iter()
        .position(|r| {
            r.kind == action::INSTANCE_SLEEP
                && r.params["instance_id"] == id
                && r.params["automatic"] == true
                && r.params["disable_autostart"] == true
                && r.params["respect_recent_activity"] == false
        })
        .expect("deploy must return sleeping default to sleep");
    assert!(wake_at < deploy_at && deploy_at < sleep_at);

    // 2. instance:setup on sleeping dev Instance wakes first and updates power to awake.
    let before = agent.runs().len();
    idb::set_power(id, idb::power::ASLEEP, Utc::now())
        .await
        .unwrap();
    let (status, res) = post(&s, &format!("/api/v1/instances/{id}/setup"), None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    let done = crate::api::tests::finished(&s, res["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(
        idb::get(id).await.unwrap().unwrap().power,
        idb::power::AWAKE
    );
    let runs = agent.runs();
    let sent = &runs[before..];
    let wake_at = sent
        .iter()
        .position(|r| r.kind == action::INSTANCE_WAKE && r.params["instance_id"] == id)
        .expect("setup must wake sleeping instance first");
    let setup_at = sent
        .iter()
        .position(|r| r.kind == action::INSTANCE_SETUP)
        .unwrap();
    assert!(wake_at < setup_at);

    // 3. instance:rename on sleeping dev Instance wakes first, through an `instance.wake` Operation that holds the
    // Instance so no sleep or visit runs beside it, and updates power to awake.
    let before = agent.runs().len();
    let wakes_before = operations_of("instance.wake").await.len();
    idb::set_power(id, idb::power::ASLEEP, Utc::now())
        .await
        .unwrap();
    let (status, res) = post(
        &s,
        &format!("/api/v1/instances/{id}/rename"),
        Some(json!({"branch": "feature/awake"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(
        idb::get(id).await.unwrap().unwrap().power,
        idb::power::AWAKE
    );
    let runs = agent.runs();
    let sent = &runs[before..];
    let wake_at = sent
        .iter()
        .position(|r| r.kind == action::INSTANCE_WAKE && r.params["instance_id"] == id)
        .expect("rename must wake sleeping instance first");
    let wakes = operations_of("instance.wake").await;
    assert_eq!(wakes.len(), wakes_before + 1, "{wakes:?}");
    let read_at = sent
        .iter()
        .position(|r| r.kind == action::INSTANCE_SOURCE_READ)
        .unwrap();
    assert!(wake_at < read_at);

    // 4. instance:clone from sleeping dev candidate wakes candidate first and updates power.
    let before = agent.runs().len();
    idb::set_power(id, idb::power::ASLEEP, Utc::now())
        .await
        .unwrap();
    let (status, res) = post(
        &s,
        &format!("/api/v1/instances/{id}/clone"),
        Some(json!({"node": "prod", "name": "live", "domain": "shop-prod.orbit"})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    let done = crate::api::tests::finished(&s, res["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(
        idb::get(id).await.unwrap().unwrap().power,
        idb::power::AWAKE
    );
    let runs = agent.runs();
    let sent = &runs[before..];
    let wake_at = sent
        .iter()
        .position(|r| r.kind == action::INSTANCE_WAKE && r.params["instance_id"] == id)
        .expect("clone must wake sleeping candidate first");
    let read_at = sent
        .iter()
        .position(|r| r.kind == action::INSTANCE_SOURCE_READ)
        .unwrap();
    assert!(wake_at < read_at);

    // 5. instance:destroy with teardown steps recovers a failed, asleep Instance.
    let before = agent.runs().len();
    idb::set_power(id, idb::power::ASLEEP, Utc::now())
        .await
        .unwrap();
    idb::set_status(id, idb::status::FAILED, Utc::now())
        .await
        .unwrap();
    let (status, res) = call(&s, Method::DELETE, &format!("/api/v1/instances/{id}"), None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    let done = crate::api::tests::finished(&s, res["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert!(idb::get(id).await.unwrap().is_none());
    let runs = agent.runs();
    let sent = &runs[before..];
    let wake_at = sent
        .iter()
        .position(|r| r.kind == action::INSTANCE_WAKE && r.params["instance_id"] == id)
        .expect("destroy with teardown must wake failed asleep instance first");
    let destroy_at = sent
        .iter()
        .position(|r| r.kind == action::INSTANCE_DESTROY)
        .unwrap();
    assert!(wake_at < destroy_at);
}

fn failing_transfer_app() -> Application {
    crate::app::testing_with(|s| {
        let agent = Agent::new(|kind, params| {
            let transfer = params["transfer"].as_str().unwrap_or_default();
            match kind {
                action::INSTANCE_TRANSFER_EXPORT if transfer.starts_with("fail-export") => {
                    Err(orbit_proto::ActionError::coded(
                        "instance.transfer_send_failed",
                        "the bucket is gone",
                    ))
                }
                action::INSTANCE_TRANSFER_EXPORT => {
                    Ok(json!({"transfer": transfer, "sha256": "a".repeat(64), "bytes": 1024}))
                }
                action::INSTANCE_TRANSFER_IMPORT => Err(orbit_proto::ActionError::coded(
                    "instance.transfer_archive_mismatch",
                    "not the one sent",
                )),
                action::INSTANCE_TRANSFER_RESTORE => {
                    Ok(json!({"container": "instance-1", "address": "10.253.0.20"}))
                }
                _ => Ok(json!({})),
            }
        });
        s.bus = std::sync::Arc::new(Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(agent));
    })
}

/// A transfer of a sleeping Instance that fails before or after its export restores and wakes the source container, and
/// the Hub records the Instance `awake`, as the container now is.
#[laravel::test(app = failing_transfer_app)]
async fn a_rolled_back_transfer_records_the_woken_source_awake(app: Application) {
    use crate::operations::transfer::{Plan, TRANSFER, transfer};

    let s = state(&app).await;
    let agent = s.bus.agent().unwrap().clone();
    dev_node("a", "10.0.0.5", true).await;
    dev_node("b", "10.0.0.6", true).await;
    for node in ["a", "b"] {
        db::record_seal_key(node, &agent.seal_key(node))
            .await
            .unwrap();
    }
    let id = instance_on("a", "shop", "laravel-app", "active").await;
    for (name, failed) in [
        ("fail-export-0001", "instance.transfer_send_failed"),
        ("fail-import-0001", "instance.transfer_archive_mismatch"),
    ] {
        idb::set_power(id, "asleep", Utc::now()).await.unwrap();
        // The export that fails had sent its object, and the node's answer names none.
        let out = format!("{}-out-{}", s.subject_prefix, wire("a").await);
        agent.put_object(&out, name, b"export".to_vec());
        let plan = Plan {
            instance_id: id,
            source: "a".into(),
            destination: "b".into(),
            transfer: name.into(),
            container: "instance-1".into(),
            address: "10.253.0.20".into(),
            conn_from: None,
            conn_to: None,
            production: None,
        };
        let op = operations::record("a", TRANSFER, plan.input())
            .await
            .unwrap();
        operations::run(&s, op.clone(), move |st| transfer(st, plan));
        super::tests::settle(&s, &json!({"id": op.id.to_string()})).await;
        let done = db::get_operation(op.id).await.unwrap().unwrap();
        assert_eq!(done.status, db::Status::Failed, "{name}");
        assert!(
            done.error
                .as_deref()
                .unwrap_or_default()
                .starts_with(failed),
            "{name}: {:?}",
            done.error
        );
        let ran: Vec<String> = agent
            .runs()
            .into_iter()
            .filter(|r| {
                r.params["transfer"] == name
                    || (r.kind == action::INSTANCE_WAKE && r.order.starts_with(&op.id.to_string()))
            })
            .map(|r| format!("{}:{}", r.node, r.kind))
            .collect();
        // One wake writes the source's instance.env while the sites still point at the agent's wake.sock, then releases them.
        assert!(
            ran.ends_with(&[
                format!("a:{}", action::INSTANCE_TRANSFER_RESTORE),
                format!("a:{}", action::INSTANCE_WAKE),
            ]),
            "{name}: {ran:?}"
        );
        // The export dropped the source NIC's reservation: the restore carries the recorded address to reserve again.
        let restore = agent
            .runs()
            .into_iter()
            .find(|r| r.kind == action::INSTANCE_TRANSFER_RESTORE && r.params["transfer"] == name)
            .unwrap();
        assert_eq!(restore.params["address"], "10.253.0.20", "{name}");
        // The export leaves both nodes' buckets.
        let p = &s.subject_prefix;
        let source = wire("a").await;
        let moves = agent.object_moves();
        assert!(
            moves.contains(&format!("{p}-out-{source} -> deleted: {name}")),
            "{name}: {moves:?}"
        );
        assert_eq!(agent.stored_object_count(), 0, "{name}");
        assert_eq!(
            idb::get(id).await.unwrap().unwrap().power,
            "awake",
            "{name}"
        );
    }
}

/// Instance 1 on node `a`, and node `b` to move it to.
async fn movable(s: &TestState) {
    let agent = s.bus.agent().unwrap().clone();
    dev_node("a", "10.0.0.5", true).await;
    dev_node("b", "10.0.0.6", true).await;
    for node in ["a", "b"] {
        db::record_seal_key(node, &agent.seal_key(node))
            .await
            .unwrap();
    }
    assert_eq!(instance_on("a", "shop", "laravel-app", "active").await, 1);
}

/// What a transfer named `name` of Instance 1 from `a` to `b` did: its Operation, and the orders it sent.
async fn transferred(s: &TestState, name: &str) -> (db::Operation, Vec<crate::bus::fake::Run>) {
    use crate::operations::transfer::{Plan, TRANSFER, transfer};

    let agent = s.bus.agent().unwrap().clone();
    let id = 1;
    let plan = Plan {
        instance_id: id,
        source: "a".into(),
        destination: "b".into(),
        transfer: name.into(),
        container: "instance-1".into(),
        address: "10.253.0.20".into(),
        conn_from: None,
        conn_to: None,
        production: None,
    };
    let op = operations::record("a", TRANSFER, plan.input())
        .await
        .unwrap();
    operations::run(s, op.clone(), move |st| transfer(st, plan));
    super::tests::settle(s, &json!({"id": op.id.to_string()})).await;
    let done = db::get_operation(op.id).await.unwrap().unwrap();
    let runs = agent.runs().into_iter();
    let own = runs.filter(|r| r.order.starts_with(&op.id.to_string()));
    (done, own.collect())
}

fn kinds(runs: &[crate::bus::fake::Run]) -> Vec<(&str, &str)> {
    runs.iter()
        .map(|r| (r.node.as_str(), r.kind.as_str()))
        .collect()
}

/// Between two nodes that are ready for it the export moves over the bulk lane, and nothing touches an object bucket. The
/// signed ticket goes to the two nodes alone.
#[laravel::test(app = transfer_agent_app)]
async fn a_transfer_between_ready_nodes_uses_the_bulk_lane(app: Application) {
    let s = state(&app).await;
    movable(&s).await;
    crate::bulk::test_ready(&s, &["a", "b"]).await;
    let (op, runs) = transferred(&s, "bulk-transfer-1").await;
    assert_eq!(op.status, db::Status::Succeeded, "{:?}", op.error);
    assert_eq!(
        kinds(&runs)[..5],
        [
            ("a", action::INSTANCE_TRANSFER_EXPORT),
            ("a", action::BULK_OFFER),
            ("b", action::BULK_FETCH),
            ("a", action::BULK_RELEASE),
            ("b", action::INSTANCE_TRANSFER_IMPORT),
        ]
    );
    let (export, offer, fetch, import) = (&runs[0], &runs[1], &runs[2], &runs[4]);
    assert_eq!(export.params["carrier"], "bulk");
    assert!(export.params.get("bucket").is_none());
    let ticket = offer.params["ticket"].as_str().unwrap();
    assert_eq!(fetch.params["ticket"], ticket);
    assert_eq!(import.params["ticket"], ticket);
    assert_eq!(import.params["carrier"], "bulk");
    assert_eq!(runs[3].params, json!({"artifact": "bulk-transfer-1"}));
    assert!(s.bus.agent().unwrap().object_moves().is_empty());
    assert!(!format!("{op:?}").contains(ticket), "{op:?}");
}

/// An upgraded node reports the lane before its next converge pins the key: the transfer goes over NATS as before.
#[laravel::test(app = transfer_agent_app)]
async fn a_transfer_with_an_unpinned_node_falls_back_to_nats(app: Application) {
    let s = state(&app).await;
    movable(&s).await;
    let key = db::hub_key::public_key().await.unwrap();
    for (n, (a, b)) in [(Some(&*key), None), (None, Some(&*key))]
        .into_iter()
        .enumerate()
    {
        if n == 1 {
            idb::move_to(1, "a", "instance-1", "10.253.0.20", Utc::now())
                .await
                .unwrap();
        }
        crate::bulk::test_report(&s, "a", true, a);
        crate::bulk::test_report(&s, "b", true, b);
        let name = format!("nats-transfer-{n}");
        let (op, runs) = transferred(&s, &name).await;
        assert_eq!(op.status, db::Status::Succeeded, "{:?}", op.error);
        assert!(
            !kinds(&runs)
                .iter()
                .any(|(_, kind)| kind.starts_with("bulk."))
        );
        assert!(runs[0].params["bucket"].is_string() && runs[0].params.get("carrier").is_none());
        let p = &s.subject_prefix;
        let (a, b) = (wire("a").await, wire("b").await);
        let copied = format!("{p}-out-{a} -> {p}-in-{b} (kept): {name}");
        assert!(s.bus.agent().unwrap().object_moves().contains(&copied));
    }
}

/// A node that pinned another Hub's key ends the transfer before anything is exported, on either end, and nothing goes
/// over NATS instead.
#[laravel::test(app = transfer_agent_app)]
async fn a_transfer_with_a_conflicting_pin_moves_nothing(app: Application) {
    let s = state(&app).await;
    movable(&s).await;
    let other = "A".repeat(43);
    for (n, (conflicting, fine)) in [("a", "b"), ("b", "a")].into_iter().enumerate() {
        for (m, other_end_ready) in [true, false].into_iter().enumerate() {
            if other_end_ready {
                crate::bulk::test_ready(&s, &[fine]).await;
            } else {
                crate::bulk::test_report(&s, fine, false, None);
            }
            crate::bulk::test_report(&s, conflicting, true, Some(&other));
            let (op, runs) = transferred(&s, &format!("refused-transfer-{n}{m}")).await;
            assert_eq!(op.status, db::Status::Failed);
            assert_eq!(op.error_code.as_deref(), Some(crate::bulk::PIN_MISMATCH));
            assert!(!kinds(&runs).iter().any(|(_, kind)| {
                kind.starts_with("bulk.")
                    || matches!(
                        *kind,
                        action::INSTANCE_TRANSFER_EXPORT | action::INSTANCE_TRANSFER_IMPORT
                    )
            }));
            assert!(s.bus.agent().unwrap().object_moves().is_empty());
            assert_eq!(idb::get(1).await.unwrap().unwrap().node, "a");
        }
    }
}

/// A Hub that restarts while an earlier release's export is under way over NATS, or finds it in the node's journal,
/// ends that transfer over NATS, though both nodes are ready for the lane by now: one export, no offer. It needs no
/// private address of the source for the destination either.
#[laravel::test(app = transfer_agent_app)]
async fn a_transfer_whose_export_began_over_nats_ends_over_nats(app: Application) {
    use crate::operations::transfer::{Plan, TRANSFER};

    let s = state(&app).await;
    movable(&s).await;
    crate::bulk::test_ready(&s, &["a", "b"]).await;
    without_private_address(&["a", "b"]).await;
    let agent = s.bus.agent().unwrap().clone();
    let export = action::INSTANCE_TRANSFER_EXPORT;
    let p = s.subject_prefix.clone();
    for (n, outstanding) in [true, false].into_iter().enumerate() {
        let (source, destination) = [("a", "b"), ("b", "a")][n];
        let name = format!("former-transfer-{n}");
        let plan = Plan {
            instance_id: 1,
            source: source.into(),
            destination: destination.into(),
            transfer: name.clone(),
            container: "instance-1".into(),
            address: "10.253.0.20".into(),
            conn_from: None,
            conn_to: None,
            production: None,
        };
        let op = operations::record(source, TRANSFER, plan.input())
            .await
            .unwrap();
        let order = format!("{}.instance.transfer-export.export", op.id);
        let (ran, moved) = (agent.runs().len(), agent.object_moves().len());
        if outstanding {
            agent.hold_kind(export);
            let params = json!({"instance_id": 1, "transfer": name, "bucket": format!("{p}-out-{}", wire(source).await)});
            let state = (*s).clone();
            let former = laravel::task::spawn(async move {
                operations::send_order(&state, source, export, params, order).await
            });
            agent.wait_for_held_receipt().await;
            former.abort();
        } else {
            let answer = exported(&json!({"transfer": name}));
            let result = orbit_proto::ActionResult::success(op.id, answer);
            agent.restore_receipt(orbit_proto::Receipt { order, result }, export);
        }
        operations::resume(&s, |s, op| operations::resumable(s, op).map(Into::into))
            .await
            .unwrap();
        if outstanding {
            agent.wait_for_held_receipt().await;
            s.bus.release_held();
        }
        let done = finished(&s, &op.id.to_string()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        let sent = agent.runs().split_off(ran);
        let exports = sent.iter().filter(|r| r.kind == export).count();
        assert_eq!(exports, usize::from(outstanding));
        assert!(
            !kinds(&sent)
                .iter()
                .any(|(_, kind)| kind.starts_with("bulk."))
        );
        let (from, to) = (wire(source).await, wire(destination).await);
        let (out, copy) = (format!("{p}-out-{from}"), format!("{p}-in-{to}"));
        assert_eq!(
            agent.object_moves()[moved..],
            [
                format!("{out} -> {copy} (kept): {name}"),
                format!("{out} -> deleted: {name}"),
                format!("{copy} -> deleted: {name}"),
            ]
        );
    }
}

/// Leaves `nodes` without an address that another node could read from.
async fn without_private_address(nodes: &[&str]) {
    for node in nodes {
        db::sql(
            "UPDATE nodes SET host = '203.0.113.7', wireguard_ip = NULL, lan_ip = NULL WHERE name = ?1",
        )
        .unwrap()
        .bind(*node)
        .statement()
        .await
        .unwrap();
    }
}

/// A restarted Hub starts no export that the destination could not read. A transfer that still waited in the queue had no
/// job, so the Hub refuses it before any order. One whose job ran may have sent its export: the source, which knows its
/// orders, refuses to begin it.
#[laravel::test(app = transfer_agent_app)]
async fn a_resumed_transfer_without_a_path_stops_nothing(app: Application) {
    use crate::operations::transfer::{Plan, TRANSFER};

    let s = state(&app).await;
    movable(&s).await;
    crate::bulk::test_ready(&s, &["a", "b"]).await;
    without_private_address(&["a"]).await;
    let agent = s.bus.agent().unwrap().clone();
    for (n, queued) in [true, false].into_iter().enumerate() {
        let plan = Plan {
            instance_id: 1,
            source: "a".into(),
            destination: "b".into(),
            transfer: format!("pathless-{n}"),
            container: "instance-1".into(),
            address: "10.253.0.20".into(),
            conn_from: None,
            conn_to: None,
            production: None,
        };
        let op = if queued {
            operations::record_waiting("a", TRANSFER, plan.input()).await
        } else {
            operations::record("a", TRANSFER, plan.input()).await
        }
        .unwrap();
        let ran = agent.runs().len();
        operations::resume(&s, |s, op| operations::resumable(s, op).map(Into::into))
            .await
            .unwrap();
        let done = finished(&s, &op.id.to_string()).await;
        assert_eq!(done["error_code"], crate::bulk::NO_PATH, "{done}");
        let sent = agent.runs().split_off(ran);
        let exports: Vec<_> = sent
            .iter()
            .filter(|r| r.kind == action::INSTANCE_TRANSFER_EXPORT)
            .map(|r| &r.params["peer_path"])
            .collect();
        let expected: &[&Value] = if queued { &[] } else { &[&json!(false)] };
        assert_eq!(exports, expected);
        assert!(agent.object_moves().is_empty());
        assert_eq!(idb::get(1).await.unwrap().unwrap().node, "a");
    }
}

fn failing_fetch_app() -> Application {
    crate::app::testing_with(|s| {
        let agent = Agent::new(|kind, params| match kind {
            action::INSTANCE_TRANSFER_EXPORT => Ok(exported(params)),
            // The node checks the ticket itself. Its refusal is final, as is a connection that never came back.
            action::BULK_OFFER if params["ticket"].is_string() => Ok(json!({})),
            action::BULK_FETCH => Err(orbit_proto::ActionError::from_parts(
                "bulk.ticket_invalid: another key signed the ticket".into(),
                Some("bulk.ticket_invalid".into()),
                None,
            )),
            action::INSTANCE_TRANSFER_RESTORE => {
                Ok(json!({"container": "instance-1", "address": "10.253.0.20"}))
            }
            _ => Ok(json!({})),
        });
        s.bus = std::sync::Arc::new(Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(agent));
    })
}

/// A refused or interrupted fetch fails the transfer: both nodes drop what they hold, the source comes back, and NATS
/// carries nothing.
#[laravel::test(app = failing_fetch_app)]
async fn a_failed_fetch_releases_both_nodes_and_never_uses_nats(app: Application) {
    let s = state(&app).await;
    movable(&s).await;
    crate::bulk::test_ready(&s, &["a", "b"]).await;
    let (op, runs) = transferred(&s, "bulk-transfer-1").await;
    assert_eq!(op.status, db::Status::Failed);
    let error = op.error.unwrap();
    assert!(
        error.starts_with("instance.transfer_receive_failed: ")
            && error.contains("bulk.ticket_invalid"),
        "{error}"
    );
    assert!(!error.contains(runs[1].params["ticket"].as_str().unwrap()));
    assert_eq!(
        kinds(&runs),
        [
            ("a", action::INSTANCE_TRANSFER_EXPORT),
            ("a", action::BULK_OFFER),
            ("b", action::BULK_FETCH),
            ("b", action::BULK_RELEASE),
            ("a", action::BULK_RELEASE),
            ("a", action::INSTANCE_TRANSFER_RESTORE),
            ("a", action::INSTANCE_WAKE),
        ]
    );
    assert!(s.bus.agent().unwrap().object_moves().is_empty());
}

/// A sleep sends the recorded upstream along: the agent reserves it on the NIC, and so does a wake that boots.
#[laravel::test(app = crate::app::testing)]
async fn sleep_and_wake_carry_the_recorded_address(_app: Application) {
    dev_node("dev", "10.9.0.5", false).await;
    let id = instance_on("dev", "shop", "laravel-app", "active").await;
    idb::set_container(id, "instance-1", "10.253.0.30", "main", "abc", Utc::now())
        .await
        .unwrap();
    let inst = idb::get(id).await.unwrap().unwrap();
    assert_eq!(
        operations::power::sleep_params(&inst),
        json!({"instance_id": id, "address": "10.253.0.30", "disable_autostart": true})
    );
    let wake = operations::power::wake_params(&inst, "orbit", 30, inst.address.as_deref())
        .await
        .unwrap();
    assert_eq!(wake["address"], "10.253.0.30");
    assert!(wake.get("restore_autostart").is_none());

    // Exempting the default via never_sleep drops disable_autostart on sleep and asks wake to restore autostart.
    idb::set_never_sleep(id, Some(true), Utc::now())
        .await
        .unwrap();
    let exempt = idb::get(id).await.unwrap().unwrap();
    assert_eq!(
        operations::power::sleep_params(&exempt),
        json!({"instance_id": id, "address": "10.253.0.30"})
    );
    let exempt_wake =
        operations::power::wake_params(&exempt, "orbit", 30, exempt.address.as_deref())
            .await
            .unwrap();
    assert_eq!(exempt_wake["restore_autostart"], true);
}

/// A running clone holds its candidate: destroy answers Orbit's `instance.clone_in_progress`, and sleep, wake,
/// transfer and a second clone are refused. A clone is refused while another Operation holds the candidate.
#[laravel::test(app = clone_hold_app)]
async fn a_running_clone_holds_its_candidate(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap().clone();
    dev_node("a", "10.9.0.5", true).await;
    dev_node("b", "10.9.0.6", true).await;
    db::record_seal_key("a", &agent.seal_key("a"))
        .await
        .unwrap();
    for prod in ["p1", "p2"] {
        db::insert_node(prod, "10.9.0.7", &["app-prod".into()], Utc::now())
            .await
            .unwrap();
        db::set_role(prod, "app-prod", "active", Utc::now())
            .await
            .unwrap();
        crate::presence::test_seen(prod, "0.1.0", Utc::now())
            .await
            .unwrap();
        db::record_seal_key(prod, &agent.seal_key(prod))
            .await
            .unwrap();
    }
    let id = instance_on("a", "shop", "laravel-app", "active").await;
    idb::set_container(id, "instance-1", "10.240.0.2", "main", "abc", Utc::now())
        .await
        .unwrap();

    // Another Operation holds the candidate: the clone is refused.
    let held = operations::record("a", "instance.sleep", json!({"instance_id": id}))
        .await
        .unwrap();
    let clone = json!({"node": "p1", "name": "live", "domain": "shop-live.orbit"});
    let uri = format!("/api/v1/instances/{id}/clone");
    let (status, res) = post(&s, &uri, Some(clone.clone())).await;
    assert_eq!(status, StatusCode::CONFLICT, "{res}");
    assert_eq!(code(&res), "instance.lifecycle_busy");
    let mut done = held;
    done.status = db::Status::Failed;
    done.finished_at = Some(Utc::now());
    db::finish_operation(&done).await.unwrap();

    // A real clone request runs; its source read waits on the agent, so the clone holds the candidate.
    agent.hold_kind(action::INSTANCE_SOURCE_READ);
    let (status, res) = post(&s, &uri, Some(clone)).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    assert_eq!(res["data"]["input"]["candidate_instance_id"], id, "{res}");
    let (status, res) = call(&s, Method::DELETE, &format!("/api/v1/instances/{id}"), None).await;
    assert_eq!(status, StatusCode::CONFLICT, "{res}");
    assert_eq!(code(&res), "instance.clone_in_progress");
    for verb in ["sleep", "wake"] {
        let (status, res) = post(&s, &format!("/api/v1/instances/{id}/{verb}"), None).await;
        assert_eq!(status, StatusCode::CONFLICT, "{verb}: {res}");
        assert_eq!(code(&res), "instance.lifecycle_busy", "{verb}");
    }
    let (status, res) = post(
        &s,
        &format!("/api/v1/instances/{id}/transfer"),
        Some(json!({"node": "b"})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{res}");
    let second = json!({"node": "p2", "name": "again", "domain": "shop-again.orbit"});
    let (status, res) = post(&s, &uri, Some(second)).await;
    assert_eq!(status, StatusCode::CONFLICT, "{res}");
    assert_eq!(code(&res), "instance.lifecycle_busy");
    agent.hold(false);
}

fn clone_hold_app() -> Application {
    crate::app::testing_with(|s| {
        let agent = Agent::new(|kind, _| match kind {
            action::INSTANCE_SOURCE_READ => Ok(json!({
                "branch": "main",
                "commit": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "dirty": false,
            })),
            _ => Ok(json!({})),
        });
        s.bus = std::sync::Arc::new(Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(agent));
    })
}

fn logs_app() -> Application {
    crate::app::testing_with(|s| {
        let agent = Agent::new(|kind, params| match kind {
            action::INSTANCE_LOGS if params["flavor"] == "production" => {
                Ok(json!({"lines": params["lines"], "logs": "release line\n"}))
            }
            action::INSTANCE_LOGS => Err("container instance-1 not found".into()),
            _ => Ok(json!({})),
        });
        s.bus = std::sync::Arc::new(Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(agent));
    })
}

#[laravel::test(app = logs_app)]
async fn logs_refuse_mac_vms_before_checking_for_a_container(app: Application) {
    let s = state(&app).await;
    dev_node("dev", "10.9.0.5", true).await;
    let id = instance_on("dev", "shop", "laravel-app", "creating").await;
    db::sql("UPDATE instances SET container = NULL WHERE id = ?1")
        .unwrap()
        .bind(id)
        .statement()
        .await
        .unwrap();
    let check = async |expected: &str| {
        for follow in [false, true] {
            let (status, res) = call(
                &s,
                Method::GET,
                &format!("/api/v1/instances/{id}/logs?follow={follow}"),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::CONFLICT, "{res}");
            assert_eq!(code(&res), expected, "{res}");
        }
    };
    check("instance.lifecycle_conflict").await;
    idb::set_vm_template(id, "mac-base").await.unwrap();
    check("instance.logs_unsupported").await;
    let id = instance_on("dev", "tools", "laravel-app", "active").await;
    db::sql("UPDATE nodes SET platform = 'macos' WHERE name = 'dev'")
        .unwrap()
        .statement()
        .await
        .unwrap();
    let (status, res) = call(
        &s,
        Method::GET,
        &format!("/api/v1/instances/{id}/logs"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(code(&res), "instance.logs_unsupported");
    assert!(s.bus.agent().unwrap().runs().is_empty());
}

/// A deployed production Instance's log is read from its live release: the agent learns the flavor, so it does not
/// look for a development container.
#[laravel::test(app = logs_app)]
async fn logs_of_a_production_instance_name_its_flavor(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    db::insert_node("prod", "10.9.0.6", &["app-prod".into()], Utc::now())
        .await
        .unwrap();
    db::set_role("prod", "app-prod", "active", Utc::now())
        .await
        .unwrap();
    crate::presence::test_seen("prod", "0.1.0", Utc::now())
        .await
        .unwrap();
    db::record_seal_key("prod", &agent.seal_key("prod"))
        .await
        .unwrap();
    let id = instance_on("prod", "shop", "laravel-app", "active").await;
    idb::set_production(id, id, "main", "abc", Utc::now())
        .await
        .unwrap();
    idb::set_container(
        id,
        &format!("instance-{id}-0123456789ab"),
        "10.241.0.2",
        "main",
        "abc",
        Utc::now(),
    )
    .await
    .unwrap();

    let (status, res) = call(
        &s,
        Method::GET,
        &format!("/api/v1/instances/{id}/logs?lines=5"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["data"]["logs"], "release line\n");
    let read = agent
        .runs()
        .into_iter()
        .find(|r| r.kind == action::INSTANCE_LOGS)
        .unwrap();
    assert_eq!(read.params["flavor"], "production");
    assert_eq!(read.params["instance_id"], id);
}

/// When `instance.transfer_import` fails (or times out / loses its reply) after `STEP_IMPORT_STARTED`
/// was recorded — before `STEP_IMPORT` is written — rollback MUST run idempotent `instance.destroy`
/// on destination BEFORE restoring and waking the source, preventing active-active split-brain.
/// A failure before `STEP_IMPORT_STARTED` (e.g. export failure) skips destination destroy.
#[laravel::test(app = failing_transfer_app)]
async fn transfer_import_failure_after_start_destroys_destination_before_waking_source(
    app: Application,
) {
    use crate::operations::transfer::{Plan, TRANSFER, transfer};

    let s = state(&app).await;
    let agent = s.bus.agent().unwrap().clone();
    dev_node("a", "10.0.0.5", true).await;
    dev_node("b", "10.0.0.6", true).await;
    for node in ["a", "b"] {
        db::record_seal_key(node, &agent.seal_key(node))
            .await
            .unwrap();
    }
    let id = instance_on("a", "shop", "laravel-app", "active").await;

    // Case 1: export fails before STEP_IMPORT_STARTED -> no destination INSTANCE_DESTROY.
    let before = agent.runs().len();
    let export_plan = Plan {
        instance_id: id,
        source: "a".into(),
        destination: "b".into(),
        transfer: "fail-export-split".into(),
        container: "instance-1".into(),
        address: "10.253.0.20".into(),
        conn_from: None,
        conn_to: None,
        production: None,
    };
    let op_export = operations::record("a", TRANSFER, export_plan.input())
        .await
        .unwrap();
    operations::run(&s, op_export.clone(), move |st| transfer(st, export_plan));
    super::tests::settle(&s, &json!({"id": op_export.id.to_string()})).await;
    let runs = agent.runs();
    let export_runs = &runs[before..];
    assert!(
        !export_runs
            .iter()
            .any(|r| r.node == "b" && r.kind == action::INSTANCE_DESTROY),
        "export failure before STEP_IMPORT_STARTED should not destroy destination: {export_runs:?}"
    );

    // Case 2: import fails after STEP_IMPORT_STARTED (before STEP_IMPORT) -> destination
    // INSTANCE_DESTROY MUST run strictly before source restore and wake.
    let before = agent.runs().len();
    let import_plan = Plan {
        instance_id: id,
        source: "a".into(),
        destination: "b".into(),
        transfer: "fail-import-split".into(),
        container: "instance-1".into(),
        address: "10.253.0.20".into(),
        conn_from: None,
        conn_to: None,
        production: None,
    };
    let op_import = operations::record("a", TRANSFER, import_plan.input())
        .await
        .unwrap();
    operations::run(&s, op_import.clone(), move |st| transfer(st, import_plan));
    super::tests::settle(&s, &json!({"id": op_import.id.to_string()})).await;
    let done = db::get_operation(op_import.id).await.unwrap().unwrap();
    assert_eq!(done.status, db::Status::Failed);
    let runs = agent.runs();
    let import_runs = &runs[before..];
    let destroy_at = import_runs
        .iter()
        .position(|r| r.node == "b" && r.kind == action::INSTANCE_DESTROY)
        .expect("rollback must send idempotent INSTANCE_DESTROY to destination");
    let restore_at = import_runs
        .iter()
        .position(|r| r.node == "a" && r.kind == action::INSTANCE_TRANSFER_RESTORE)
        .expect("rollback must restore source");
    let wake_at = import_runs
        .iter()
        .position(|r| r.node == "a" && r.kind == action::INSTANCE_WAKE)
        .expect("rollback must wake source");
    assert!(
        destroy_at < restore_at && restore_at < wake_at,
        "expected b:destroy ({destroy_at}) < a:restore ({restore_at}) < a:wake ({wake_at}): {import_runs:?}"
    );
}

fn failing_restore_transfer_app() -> Application {
    crate::app::testing_with(|s| {
        let agent = Agent::new(|kind, params| {
            let transfer = params["transfer"].as_str().unwrap_or_default();
            match kind {
                action::INSTANCE_TRANSFER_EXPORT => {
                    Ok(json!({"transfer": transfer, "sha256": "a".repeat(64), "bytes": 1024}))
                }
                action::INSTANCE_TRANSFER_IMPORT => Err(orbit_proto::ActionError::coded(
                    "instance.transfer_archive_mismatch",
                    "not the one sent",
                )),
                action::INSTANCE_TRANSFER_RESTORE => Err(orbit_proto::ActionError::coded(
                    "action.failed",
                    "source node failed to restore",
                )),
                _ => Ok(json!({})),
            }
        });
        s.bus = std::sync::Arc::new(Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(agent));
    })
}

/// Even when rollback fails to restore the source after destroying the destination container,
/// the destination's `conn_port_reservations` row is released immediately and never leaked.
#[laravel::test(app = failing_restore_transfer_app)]
async fn transfer_rollback_releases_destination_conn_port_even_when_source_restore_fails(
    app: Application,
) {
    use crate::operations::transfer::{Plan, TRANSFER, transfer};

    let s = state(&app).await;
    let agent = s.bus.agent().unwrap().clone();
    dev_node("a", "10.0.0.5", true).await;
    dev_node("b", "10.0.0.6", true).await;
    for node in ["a", "b"] {
        db::record_seal_key(node, &agent.seal_key(node))
            .await
            .unwrap();
    }
    let id = instance_on("a", "shop", "laravel-app", "active").await;
    let now = Utc::now();
    db::conn::reserve(id, "a", "10.0.0.5", (3800, 3999), now)
        .await
        .unwrap()
        .unwrap();
    assert!(db::conn::hold_port(id, "b", 3802, now).await.unwrap());

    let plan = Plan {
        instance_id: id,
        source: "a".into(),
        destination: "b".into(),
        transfer: "fail-restore-0001".into(),
        container: "instance-1".into(),
        address: "10.253.0.20".into(),
        conn_from: Some(3800),
        conn_to: Some(3802),
        production: None,
    };
    let op = operations::record("a", TRANSFER, plan.input())
        .await
        .unwrap();
    operations::run(&s, op.clone(), move |st| transfer(st, plan));
    super::tests::settle(&s, &json!({"id": op.id.to_string()})).await;
    let done = db::get_operation(op.id).await.unwrap().unwrap();
    assert_eq!(done.status, db::Status::Failed);
    assert!(
        done.error
            .as_deref()
            .unwrap_or_default()
            .contains("the rollback failed too"),
        "{done:?}"
    );
    assert!(
        db::conn::held_ports(id).await.unwrap().is_empty(),
        "destination conn_port_reservations must be released once destination is destroyed"
    );
}

/// A nested Instance's destroy names it nested and carries its Project's fleet, so the agent stops the inner guests and
/// the container before the inner volume comes off; a plain Instance's carries neither.
#[laravel::test(app = sleeping_lifecycle_app)]
async fn a_nested_destroy_carries_the_fleet_for_a_cold_detach(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    dev_node("dev", "10.9.0.5", true).await;
    db::record_seal_key("dev", &agent.seal_key("dev"))
        .await
        .unwrap();
    let fleet: orbit_proto::nested_fleet::NestedFleet = serde_json::from_value(
        json!({"api": "http://10.232.2.11:8080", "nodes": ["app-dev", "app-prod"]}),
    )
    .unwrap();
    for nested in [true, false] {
        let slug = if nested { "nest" } else { "flat" };
        let id = instance_on("dev", slug, "laravel-app", idb::status::ACTIVE).await;
        let i = idb::get(id).await.unwrap().unwrap();
        // A Project fleet alone does not make an existing plain Instance nested.
        db::nested_fleets::set(i.project_id, Some(&fleet))
            .await
            .unwrap();
        if nested {
            db::nested_fleets::mark(id, false).await.unwrap();
        }
        let before = agent.runs().len();
        let (status, res) =
            call(&s, Method::DELETE, &format!("/api/v1/instances/{id}"), None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let done = crate::api::tests::finished(&s, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        // This agent answers no phases.
        let result = &done["result"];
        assert_eq!(result["removed"], true);
        assert!(result["seconds"].is_number(), "{result}");
        let mut names = vec![
            "load",
            "online",
            "routes",
            "steps",
            "membership",
            "agent",
            "records",
        ];
        if nested {
            names.push("fleet");
        }
        assert_entries(&result["phases"], &names);
        let runs = agent.runs();
        let sent = runs[before..]
            .iter()
            .find(|r| r.kind == action::INSTANCE_DESTROY)
            .expect("destroy order");
        assert_eq!(sent.params["nested"], nested, "{slug}");
        if nested {
            // The order names the inner Hub's guest `hub`, whatever the node's Agent announces.
            assert_eq!(sent.params["fleet"]["hub"], fleet.hub);
            assert!(sent.params["fleet"].get("gateway").is_none());
            let sent: orbit_proto::nested_fleet::NestedFleet =
                serde_json::from_value(sent.params["fleet"].clone()).unwrap();
            assert_eq!(sent, fleet);
        } else {
            assert!(sent.params["fleet"].is_null(), "{}", sent.params);
        }
    }
}

fn default_auto_sleep_app() -> Application {
    crate::app::testing_with(|s| {
        let seq = std::sync::atomic::AtomicUsize::new(0);
        let agent = crate::bus::fake::Agent::new(move |kind, params| match kind {
            action::INSTANCE_CREATE => {
                let id = params["instance_id"].as_i64().unwrap_or(1);
                let is_seed = params["seed"].as_bool() == Some(true);
                let commit = "1111111111111111111111111111111111111111";
                Ok(json!({
                    "container": format!("instance-{id}"),
                    "address": format!("10.253.0.{}", 20 + id),
                    "branch": params["branch"].as_str().unwrap_or("main"),
                    "commit": commit,
                    "container_from": if is_seed { "image" } else { "seed" },
                    "seed": if is_seed { json!({"snapshot": format!("seed-{commit}")}) } else { Value::Null },
                    "steps": [],
                    "units": [],
                    "started": [],
                    "conn": {"environment_id": format!("env-{id}")},
                    "mail": {},
                    "phases": {},
                    "automatic_sleep": true,
                }))
            }
            action::INSTANCE_DEPLOY => {
                let n = seq.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if params["commit"].as_str() == Some("ffffffffffffffffffffffffffffffffffffffff") {
                    return Err(orbit_proto::ActionError::coded(
                        "deployment.step_failed",
                        "deploy step exited 1",
                    ));
                }
                let unchanged =
                    params["commit"].as_str() == Some("1111111111111111111111111111111111111111");
                let commit = if unchanged {
                    "1111111111111111111111111111111111111111".to_owned()
                } else {
                    format!("{:040x}", n + 2)
                };
                Ok(json!({
                    "deployed": !unchanged,
                    "commit": commit,
                    "seed": {"snapshot": format!("seed-{commit}")},
                    "started": [],
                    "steps": [],
                    "phases": {},
                    "automatic_sleep": true,
                }))
            }
            action::INSTANCE_SLEEP => {
                if params["address"].as_str() == Some("10.253.0.250") {
                    return Ok(json!({"skipped": true, "reason": "active_use"}));
                }
                if params["address"].as_str() == Some("10.253.0.251") {
                    return Err(orbit_proto::ActionError::coded(
                        "instance.container_sleep_incomplete",
                        "freeze incomplete",
                    ));
                }
                if params["address"].as_str() == Some("10.253.0.252") {
                    return Err(orbit_proto::ActionError::from("incus stop error"));
                }
                Ok(json!({"sleep": "frozen", "plan": "ready"}))
            }
            action::INSTANCE_WAKE => Ok(json!({"wake": "resumed", "automatic_sleep": true})),
            // As systemd: one calendar it does not take fails the whole install.
            action::SCHEDULE_INSTALL_INSTANCE_DEFINITIONS
                if params["schedules"]
                    .as_array()
                    .is_some_and(|all| all.iter().any(|s| s["calendar"] == "not-a-calendar")) =>
            {
                Err(orbit_proto::ActionError::coded(
                    "schedule.calendar_invalid",
                    "systemd refuses the calendar",
                ))
            }
            action::ROUTE_CADDY_CONVERGE | action::SCHEDULE_INSTALL_INSTANCE_DEFINITIONS => {
                Ok(json!({"installed": []}))
            }
            _ => Ok(json!({})),
        });
        s.bus = std::sync::Arc::new(
            crate::bus::Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(agent),
        );
    })
}

/// Creating a routed or headless authoritative development default automatically puts it to sleep once seeded and
/// active; cloning a feature copy from that sleeping default never wakes the default and keeps the copy awake.
#[laravel::test(app = default_auto_sleep_app)]
async fn default_create_sleeps_routed_and_headless_and_copy_does_not_wake_default(
    app: Application,
) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    dev_node("dev", "10.9.0.5", true).await;
    db::record_seal_key("dev", &agent.seal_key("dev"))
        .await
        .unwrap();

    // 1. Headless default (no domain/route, like Orbit #106) sleeps automatically after initial preparation.
    let (status, res) = post(
        &s,
        "/api/v1/projects",
        Some(json!({
            "slug": "headless-app",
            "type": "laravel-package",
            "repository_url": "https://github.com/acme/headless-app.git",
            "default_branch": "main",
            "root": "."
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{res}");
    let (status, res) = post(
        &s,
        "/api/v1/instances",
        Some(json!({"project": "headless-app", "node": "dev", "name": "default"})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    let done = crate::api::tests::finished(&s, res["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(done["result"]["power"], "asleep", "{done}");
    assert_entries(&done["result"]["phases"], &["prep", "schedules", "sleep"]);
    assert_eq!(done["result"]["phases"]["sleep"]["state"], "done");
    assert!(done["result"].get("fleet").is_none(), "{done}");
    let default_id = done["result"]["instance_id"].as_i64().unwrap();
    let default_inst = idb::get(default_id).await.unwrap().unwrap();
    assert_eq!(default_inst.power, idb::power::ASLEEP);
    assert!(default_inst.seed_snapshot.is_some());

    // 2. Creating a feature copy from the sleeping default clones its stateless seed WITHOUT waking the default
    // and leaves the feature copy awake.
    let before_copy = agent.runs().len();
    let (status, res) = post(
        &s,
        "/api/v1/instances",
        Some(json!({"project": "headless-app", "node": "dev", "name": "feat-no-wake"})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    let done = crate::api::tests::finished(&s, res["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_entries(&done["result"]["phases"], &["prep", "schedules"]);
    let copy_id = done["result"]["instance_id"].as_i64().unwrap();
    assert_eq!(
        idb::get(copy_id).await.unwrap().unwrap().power,
        idb::power::AWAKE
    );
    assert_eq!(
        idb::get(default_id).await.unwrap().unwrap().power,
        idb::power::ASLEEP
    );
    let runs = agent.runs();
    let copy_runs = &runs[before_copy..];
    assert!(
        copy_runs.iter().all(|r| r.kind != action::INSTANCE_WAKE),
        "copy must not wake sleeping default: {copy_runs:?}"
    );
    assert!(
        copy_runs.iter().all(|r| r.kind != action::INSTANCE_SLEEP),
        "feature copy must not auto-sleep: {copy_runs:?}"
    );
}

/// Covers refresh -> sleep -> refresh for succeeded (`deployed: true`), unchanged (`deployed: false`), and failed
/// deploys (preserving previous usable seed and never masking the deploy error even when sleep fails), plus
/// `never_sleep`, active-use skip, and `instance.container_sleep_incomplete` rollback wake.
#[laravel::test(app = default_auto_sleep_app)]
async fn default_deploy_auto_sleep_covers_succeeded_unchanged_failed_exempt_and_rollback(
    app: Application,
) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    dev_node("dev", "10.9.0.5", true).await;
    db::record_seal_key("dev", &agent.seal_key("dev"))
        .await
        .unwrap();

    let id = instance_on("dev", "shop", "laravel-app", idb::status::ACTIVE).await;
    let initial_commit = "1111111111111111111111111111111111111111";
    let initial_seed = format!("seed-{initial_commit}");
    idb::set_seed(id, &initial_seed, initial_commit, Utc::now())
        .await
        .unwrap();
    idb::set_power(id, idb::power::ASLEEP, Utc::now())
        .await
        .unwrap();

    // 1. Unchanged refresh (`deployed: false`) from asleep -> wakes, refreshes, returns to sleep.
    let before = agent.runs().len();
    let (status, res) = post(
        &s,
        &format!("/api/v1/instances/{id}/deploy"),
        Some(json!({"commit": initial_commit})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    let done = crate::api::tests::finished(&s, res["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(done["result"]["deployed"], false);
    assert_eq!(done["result"]["power"], "asleep");
    assert_entries(&done["result"]["phases"], &["wake", "sleep"]);
    assert!(done["result"].get("fleet").is_none(), "{done}");
    assert_eq!(
        idb::get(id).await.unwrap().unwrap().power,
        idb::power::ASLEEP
    );
    {
        let runs = agent.runs();
        let sent = &runs[before..];
        let deploy = sent
            .iter()
            .find(|r| r.kind == action::INSTANCE_DEPLOY)
            .unwrap();
        assert_eq!(deploy.params["boot_autostart"], "disable");
        let sleep = sent
            .iter()
            .find(|r| r.kind == action::INSTANCE_SLEEP)
            .unwrap();
        assert_eq!(sleep.params["automatic"], true);
        assert_eq!(sleep.params["respect_recent_activity"], false);
    }

    // 2. Succeeded refresh (`deployed: true`) from asleep -> wakes, updates seed, returns to sleep.
    let (status, res) = post(&s, &format!("/api/v1/instances/{id}/deploy"), None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    let done = crate::api::tests::finished(&s, res["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(done["result"]["deployed"], true);
    assert_eq!(done["result"]["power"], "asleep");
    let updated_seed = idb::get(id).await.unwrap().unwrap().seed_snapshot.unwrap();
    assert_ne!(updated_seed, initial_seed);
    assert_eq!(
        idb::get(id).await.unwrap().unwrap().power,
        idb::power::ASLEEP
    );

    // 3. Failed refresh from asleep -> keeps previous usable seed, returns to sleep, and preserves deploy error.
    let (status, res) = post(
        &s,
        &format!("/api/v1/instances/{id}/deploy"),
        Some(json!({"commit": "ffffffffffffffffffffffffffffffffffffffff"})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    let done = crate::api::tests::finished(&s, res["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "failed", "{done}");
    assert!(
        done["error"]
            .as_str()
            .unwrap_or_default()
            .contains("deploy step exited 1"),
        "{done}"
    );
    let inst = idb::get(id).await.unwrap().unwrap();
    assert_eq!(inst.seed_snapshot.as_deref(), Some(updated_seed.as_str()));
    assert_eq!(inst.power, idb::power::ASLEEP);

    // 4. Failed refresh when post-failure sleep ALSO fails -> original deploy error is NEVER masked.
    idb::set_container(
        id,
        "instance-1",
        "10.253.0.252",
        "main",
        initial_commit,
        Utc::now(),
    )
    .await
    .unwrap();
    idb::set_power(id, idb::power::ASLEEP, Utc::now())
        .await
        .unwrap();
    let (status, res) = post(
        &s,
        &format!("/api/v1/instances/{id}/deploy"),
        Some(json!({"commit": "ffffffffffffffffffffffffffffffffffffffff"})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    let done = crate::api::tests::finished(&s, res["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "failed", "{done}");
    assert!(
        done["error"]
            .as_str()
            .unwrap_or_default()
            .contains("deploy step exited 1"),
        "sleep failure must not mask deploy error: {done}"
    );
    assert_eq!(
        idb::get(id)
            .await
            .unwrap()
            .unwrap()
            .seed_snapshot
            .as_deref(),
        Some(updated_seed.as_str())
    );

    // 5. Already-awake default sends respect_recent_activity=true; node skip (`active_use`) leaves it awake.
    idb::set_container(
        id,
        "instance-1",
        "10.253.0.250",
        "main",
        initial_commit,
        Utc::now(),
    )
    .await
    .unwrap();
    idb::set_power(id, idb::power::AWAKE, Utc::now())
        .await
        .unwrap();
    let before = agent.runs().len();
    let (status, res) = post(&s, &format!("/api/v1/instances/{id}/deploy"), None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    let done = crate::api::tests::finished(&s, res["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(done["result"]["power"], "awake");
    assert_eq!(done["result"]["sleep"]["skipped"], true);
    assert_eq!(done["result"]["sleep"]["reason"], "active_use");
    assert_entries(&done["result"]["phases"], &["sleep"]);
    assert_eq!(done["result"]["phases"]["sleep"]["state"], "skipped");
    assert_eq!(
        idb::get(id).await.unwrap().unwrap().power,
        idb::power::AWAKE
    );
    {
        let runs = agent.runs();
        let sleep = runs[before..]
            .iter()
            .find(|r| r.kind == action::INSTANCE_SLEEP)
            .unwrap();
        assert_eq!(sleep.params["respect_recent_activity"], true);
    }

    // 6. Incomplete auto-sleep triggers rollback INSTANCE_WAKE and preserves committed seed & succeeded deploy.
    idb::set_container(
        id,
        "instance-1",
        "10.253.0.251",
        "main",
        initial_commit,
        Utc::now(),
    )
    .await
    .unwrap();
    let before = agent.runs().len();
    let (status, res) = post(&s, &format!("/api/v1/instances/{id}/deploy"), None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    let done = crate::api::tests::finished(&s, res["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(done["result"]["power"], "awake");
    assert_eq!(done["result"]["sleep"]["rolled_back"], true);
    assert_eq!(done["result"]["phases"]["sleep"]["state"], "failed");
    assert_eq!(
        idb::get(id).await.unwrap().unwrap().power,
        idb::power::AWAKE
    );
    {
        let runs = agent.runs();
        assert!(
            runs[before..]
                .iter()
                .any(|r| r.kind == action::INSTANCE_WAKE),
            "incomplete sleep must roll back with INSTANCE_WAKE"
        );
    }

    // 7. Explicit never_sleep=true exempts default from auto-sleep and sends boot_autostart="default".
    idb::set_never_sleep(id, Some(true), Utc::now())
        .await
        .unwrap();
    let before = agent.runs().len();
    let (status, res) = post(&s, &format!("/api/v1/instances/{id}/deploy"), None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    let done = crate::api::tests::finished(&s, res["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(done["result"]["power"], "awake");
    assert_eq!(done["result"]["sleep"]["reason"], "never_sleep");
    {
        let runs = agent.runs();
        let deploy = runs[before..]
            .iter()
            .find(|r| r.kind == action::INSTANCE_DEPLOY)
            .unwrap();
        assert_eq!(deploy.params["boot_autostart"], "default");
        assert!(
            runs[before..]
                .iter()
                .all(|r| r.kind != action::INSTANCE_SLEEP),
            "never_sleep default must not receive INSTANCE_SLEEP"
        );
    }
}

fn resumable(
    state: &crate::AppState,
    op: &db::Operation,
) -> Option<orbit_hub_core::operations::Resumed> {
    operations::resumable(state, op).map(Into::into)
}

/// The result of an Operation of `kind` that a restarted Hub finds running with `steps` recorded.
async fn resumed_from(s: &TestState, kind: &str, input: Value, steps: &[(&str, Value)]) -> Value {
    let op = operations::record("dev", kind, input).await.unwrap();
    for (step, row) in steps {
        db::put_operation_step(op.id, step, row, Utc::now())
            .await
            .unwrap();
    }
    s.locks.release(op.id);
    orbit_hub_core::operations::resume(s, resumable)
        .await
        .unwrap();
    let ended = operations::wait_settled(s, op.id, std::time::Duration::from_secs(30))
        .await
        .unwrap();
    assert_eq!(ended.status, db::Status::Succeeded, "{:?}", ended.error);
    finished(s, &op.id.to_string()).await["result"].clone()
}

/// A deploy resumed after a checkpoint reports the work before it too, not only what this Hub ran. Rows from before
/// the checkpoints kept their time still resume.
#[laravel::test(app = default_auto_sleep_app)]
async fn a_resumed_deploy_reports_the_work_before_its_checkpoints(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    dev_node("dev", "10.9.0.5", true).await;
    db::record_seal_key("dev", &agent.seal_key("dev"))
        .await
        .unwrap();
    let id = instance_on("dev", "shop", "laravel-app", idb::status::ACTIVE).await;
    let input = json!({"instance_id": id, "commit": null, "origin": "manual"});
    let entry = |ms: u64| json!({"state": "done", "seconds": ms as f64 / 1000.0, "ms": ms});
    let slept = json!({"power": "asleep", "sleep": {"sleep": "frozen"}});
    let mut slept_timed = slept.clone();
    slept_timed["phase"] = entry(5_000);
    let committed = |phases: Value, elapsed: Option<u64>| {
        let mut row = json!({"was_asleep": true, "automatic_sleep": true,
            "result": {"instance_id": id, "deployed": true, "commit": "c", "seed": "s", "phases": phases}});
        if let Some(ms) = elapsed {
            row["elapsed_ms"] = json!(ms);
        }
        ("deploy.committed", row)
    };
    let woke = json!({"woke": true, "automatic_sleep": true});
    let mut woke_timed = woke.clone();
    woke_timed["phase"] = entry(3_000);
    woke_timed["elapsed_ms"] = json!(4_000);
    let measured = json!({"state": "done", "seconds": 60.0, "ms": 60_013});
    let timed = json!({"wake": entry(3_000), "fleet": measured});
    let old = json!({"fleet": {"state": "done", "seconds": 60.5}});
    for (steps, least, phases) in [
        (
            vec![committed(timed.clone(), Some(90_000))],
            90.0,
            vec!["wake", "fleet", "sleep"],
        ),
        // The Hub restarted while the agent worked, so it measured less than the agent.
        (
            vec![committed(timed.clone(), Some(1_000))],
            63.0,
            vec!["wake", "fleet", "sleep"],
        ),
        (
            vec![
                committed(timed, Some(90_000)),
                ("deploy.sleep", slept_timed),
            ],
            95.0,
            vec!["wake", "fleet", "sleep"],
        ),
        (
            vec![("deploy.woke", woke_timed)],
            4.0,
            vec!["wake", "sleep"],
        ),
        // Legacy rows.
        (
            vec![committed(old.clone(), None)],
            60.5,
            vec!["fleet", "sleep"],
        ),
        (vec![committed(Value::Null, None)], 0.0, vec!["sleep"]),
        (
            vec![committed(old, None), ("deploy.sleep", slept)],
            60.5,
            vec!["fleet"],
        ),
        (vec![("deploy.woke", woke)], 0.0, vec!["sleep"]),
    ] {
        let result = resumed_from(&s, operations::instances::DEPLOY, input.clone(), &steps).await;
        let seconds = result["seconds"].as_f64().unwrap();
        assert!(
            (least..least + 20.0).contains(&seconds),
            "{least}: {result}"
        );
        assert_eq!(result["power"], "asleep", "{result}");
        assert_entries(&result["phases"], &phases);
        if let Some(fleet) = result["phases"].get("fleet") {
            // A current agent's measured time stays; an older one's seconds give it.
            let old = json!({"state": "done", "seconds": 60.5, "ms": 60_500});
            assert!(*fleet == measured || *fleet == old, "{result}");
            assert_eq!(*fleet == old, least < 61.0, "{result}");
        }
    }
}

/// As the deploy's: a resumed create keeps the time of the container, Schedules and sleep it finds done.
#[laravel::test(app = default_auto_sleep_app)]
async fn a_resumed_create_reports_the_work_before_its_checkpoints(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    dev_node("dev", "10.9.0.5", true).await;
    db::record_seal_key("dev", &agent.seal_key("dev"))
        .await
        .unwrap();
    let id = instance_on("dev", "shop", "laravel-app", "provisioning").await;
    let entry = |ms: u64| json!({"state": "done", "seconds": ms as f64 / 1000.0, "ms": ms});
    let container = json!({
        "container": "instance-1", "address": "10.253.0.21", "branch": "main", "commit": "c",
        "automatic_sleep": true, "phases": {"container": {"state": "done", "seconds": 40.0}},
    });
    let slept = json!({"power": "asleep", "sleep": {"sleep": "frozen"}});
    let mut container_timed = container.clone();
    container_timed["elapsed_ms"] = json!(50_000);
    let mut slept_timed = slept.clone();
    slept_timed["phase"] = entry(5_000);
    let installed = ("create.schedules", json!({"installed": []}));
    for (steps, least, sleeps) in [
        (
            vec![
                ("create.container", container_timed),
                ("create.route", Value::Null),
                installed.clone(),
                ("create.schedules.phase", entry(2_000)),
                ("create.sleep", slept_timed),
            ],
            57.0,
            true,
        ),
        // Legacy rows.
        (
            vec![
                ("create.container", container),
                ("create.route", Value::Null),
                installed,
                ("create.sleep", slept),
            ],
            40.0,
            false,
        ),
    ] {
        idb::set_status(id, "provisioning", Utc::now())
            .await
            .unwrap();
        let input = json!({"instance_id": id});
        let result = resumed_from(&s, operations::instances::CREATE, input, &steps).await;
        let seconds = result["seconds"].as_f64().unwrap();
        assert!(
            (least..least + 20.0).contains(&seconds),
            "{least}: {result}"
        );
        assert_eq!(result["power"], "asleep", "{result}");
        assert_eq!(result["phases"].get("sleep").is_some(), sleeps, "{result}");
        assert_eq!(result["phases"]["container"], entry(40_000));
        if sleeps {
            assert_eq!(result["phases"]["schedules"], entry(2_000));
        }
    }
}

fn legacy_agent_app() -> Application {
    crate::app::testing_with(|s| {
        let agent = crate::bus::fake::Agent::new(|kind, params| match kind {
            action::INSTANCE_CREATE => {
                let id = params["instance_id"].as_i64().unwrap_or(1);
                let commit = "1111111111111111111111111111111111111111";
                Ok(json!({
                    "container": format!("instance-{id}"),
                    "address": format!("10.253.0.{}", 20 + id),
                    "branch": params["branch"].as_str().unwrap_or("main"),
                    "commit": commit,
                    "container_from": "image",
                    "seed": {"snapshot": format!("seed-{commit}")},
                    "steps": [],
                    "units": [],
                    "started": [],
                    "conn": {"environment_id": format!("env-{id}")},
                    "mail": {},
                    "phases": {},
                }))
            }
            action::INSTANCE_DEPLOY => {
                if params["commit"].as_str() == Some("ffffffffffffffffffffffffffffffffffffffff") {
                    return Err(orbit_proto::ActionError::coded(
                        "deployment.step_failed",
                        "legacy agent deploy failed",
                    ));
                }
                let commit = params["commit"]
                    .as_str()
                    .unwrap_or("2222222222222222222222222222222222222222");
                Ok(json!({
                    "deployed": commit != "1111111111111111111111111111111111111111",
                    "commit": commit,
                    "seed": {"snapshot": format!("seed-{commit}")},
                    "started": [],
                    "steps": [],
                    "phases": {},
                }))
            }
            action::INSTANCE_WAKE => Ok(json!({"wake": "resumed"})),
            action::INSTANCE_SLEEP => panic!(
                "mixed-version safety: Hub must never send automatic INSTANCE_SLEEP to an older agent without automatic_sleep: true"
            ),
            action::ROUTE_CADDY_CONVERGE | action::SCHEDULE_INSTALL_INSTANCE_DEFINITIONS => {
                Ok(json!({"installed": []}))
            }
            _ => Ok(json!({})),
        });
        s.bus = std::sync::Arc::new(
            crate::bus::Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(agent),
        );
    })
}

/// Fleet upgrades Hub first: an older agent that omits `automatic_sleep: true` in its create, deploy, and wake
/// receipts must never receive automatic `instance.sleep` (preventing it from ignoring `respect_recent_activity` or
/// `ORBIT_HIBERNATION_CONTAINER_NEVER_SLEEP` and freezing an actively used default).
#[laravel::test(app = legacy_agent_app)]
async fn mixed_version_old_agent_without_automatic_sleep_indicator_never_receives_auto_sleep(
    app: Application,
) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    dev_node("dev", "10.9.0.5", true).await;
    db::record_seal_key("dev", &agent.seal_key("dev"))
        .await
        .unwrap();

    let (status, res) = post(
        &s,
        "/api/v1/projects",
        Some(json!({
            "slug": "legacy-shop",
            "type": "laravel-package",
            "repository_url": "https://github.com/acme/legacy-shop.git",
            "default_branch": "main",
            "root": "."
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{res}");

    // 1. Create on older agent stays awake and sends no INSTANCE_SLEEP.
    let (status, res) = post(
        &s,
        "/api/v1/instances",
        Some(json!({"project": "legacy-shop", "node": "dev", "name": "default"})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    let done = crate::api::tests::finished(&s, res["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    let id = done["result"]["instance_id"].as_i64().unwrap();
    assert_eq!(
        idb::get(id).await.unwrap().unwrap().power,
        idb::power::AWAKE
    );

    // 2. Succeeded deploy on older agent stays awake and sends no INSTANCE_SLEEP.
    let (status, res) = post(&s, &format!("/api/v1/instances/{id}/deploy"), None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    let done = crate::api::tests::finished(&s, res["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(
        idb::get(id).await.unwrap().unwrap().power,
        idb::power::AWAKE
    );

    // 3. Unchanged deploy on older agent stays awake and sends no INSTANCE_SLEEP.
    let (status, res) = post(
        &s,
        &format!("/api/v1/instances/{id}/deploy"),
        Some(json!({"commit": "1111111111111111111111111111111111111111"})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    let done = crate::api::tests::finished(&s, res["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(
        idb::get(id).await.unwrap().unwrap().power,
        idb::power::AWAKE
    );

    // 4. Failed deploy after waking an asleep default on older agent sends no INSTANCE_SLEEP and preserves error.
    idb::set_power(id, idb::power::ASLEEP, Utc::now())
        .await
        .unwrap();
    let (status, res) = post(
        &s,
        &format!("/api/v1/instances/{id}/deploy"),
        Some(json!({"commit": "ffffffffffffffffffffffffffffffffffffffff"})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    let done = crate::api::tests::finished(&s, res["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "failed", "{done}");
    assert!(
        done["error"]
            .as_str()
            .unwrap_or_default()
            .contains("legacy agent deploy failed"),
        "{done}"
    );
    assert!(
        agent
            .runs()
            .iter()
            .all(|r| r.kind != action::INSTANCE_SLEEP),
        "older agent must never receive automatic INSTANCE_SLEEP"
    );
}

#[laravel::test(app = sleeping_lifecycle_app)]
async fn a_task_wake_waits_for_the_operation_that_holds_the_instance_and_for_conn(
    app: Application,
) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    dev_node("dev", "10.9.0.5", true).await;
    db::record_seal_key("dev", &agent.seal_key("dev"))
        .await
        .unwrap();
    let id = instance_on("dev", "shop", "laravel-app", idb::status::ACTIVE).await;
    let wakes = || {
        agent
            .runs()
            .into_iter()
            .filter(|run| run.kind == action::INSTANCE_WAKE)
            .collect::<Vec<_>>()
    };

    // An awake Instance needs no wake.
    super::wake_for_task(&s, id, Vec::new()).await.unwrap();
    assert!(wakes().is_empty());

    // A deploy holds the sleeping Instance: the task step's wake waits for it instead of refusing.
    idb::set_power(id, idb::power::ASLEEP, Utc::now())
        .await
        .unwrap();
    let deploy = uuid::Uuid::new_v4();
    s.locks.hold(
        deploy,
        operations::instances::DEPLOY,
        &[operations::instances::instance_key(id)],
    );
    let waiting = {
        let s = s.clone();
        // A container's files are not refreshed by a wake: its order names none.
        let files = vec![AgentHomeFile {
            path: ".orbit/orbit-receipt".into(),
            content: "current".into(),
            executable: true,
        }];
        laravel::task::spawn(async move { super::wake_for_task(&s, id, files).await })
    };
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert!(!waiting.is_finished());
    assert!(wakes().is_empty());

    // Once the deploy ends, the wake runs and also waits for the Conn Server.
    s.locks.release(deploy);
    waiting.await.unwrap().unwrap();
    let sent = wakes();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].params["conn"], true);
    assert!(sent[0].params.get("agent_home_files").is_none());
    assert_eq!(idb::get(id).await.unwrap().unwrap().power, "awake");
}

#[laravel::test(app = crate::app::testing)]
async fn a_task_wake_that_fails_answers_the_wakes_error(app: Application) {
    let s = state(&app).await;
    // The node is offline, so the wake fails.
    dev_node("dev", "10.9.0.5", false).await;
    let id = instance_on("dev", "shop", "laravel-app", idb::status::ACTIVE).await;
    idb::set_power(id, idb::power::ASLEEP, Utc::now())
        .await
        .unwrap();
    let error = super::wake_for_task(&s, id, Vec::new()).await.unwrap_err();
    assert_eq!(error.code, "instance.wake_failed");
    assert_eq!(idb::get(id).await.unwrap().unwrap().power, "asleep");
}

#[laravel::test(app = sleeping_lifecycle_app)]
async fn a_task_wake_during_a_running_sleep_waits_for_it_then_wakes(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    dev_node("dev", "10.9.0.5", true).await;
    db::record_seal_key("dev", &agent.seal_key("dev"))
        .await
        .unwrap();
    let id = instance_on("dev", "shop", "laravel-app", idb::status::ACTIVE).await;
    // An operator's sleep holds the Instance; its power reads awake until the sleep ends.
    let sleep = uuid::Uuid::new_v4();
    s.locks.hold(
        sleep,
        operations::power::SLEEP,
        &[operations::instances::instance_key(id)],
    );
    let waiting = {
        let s = s.clone();
        laravel::task::spawn(async move { super::wake_for_task(&s, id, Vec::new()).await })
    };
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert!(!waiting.is_finished());
    idb::set_power(id, idb::power::ASLEEP, Utc::now())
        .await
        .unwrap();
    s.locks.release(sleep);
    waiting.await.unwrap().unwrap();
    assert!(
        agent
            .runs()
            .iter()
            .any(|run| run.kind == action::INSTANCE_WAKE)
    );
    assert_eq!(idb::get(id).await.unwrap().unwrap().power, "awake");
}

/// A node agent for a task instance's freeze-only sleep: Instance 1's container freezes, Instance 2's memory does not
/// fit in swap, and Instance 3's node runs an agent from before `instance.sleep_frozen`, which refuses a kind it does
/// not know as every agent's dispatch does. The ordinary sleep would stop a container; this agent fails the test if it
/// is ever sent.
fn task_sleep_app() -> Application {
    crate::app::testing_with(|s| {
        let agent = Agent::new(|kind, params| match kind {
            action::INSTANCE_SLEEP_FROZEN => match params["instance_id"].as_i64() {
                Some(1) => Ok(json!({"sleep": "frozen", "plan": "ready"})),
                Some(2) => Err(orbit_proto::ActionError::coded(
                    "instance.sleep_would_stop",
                    "instance.sleep_would_stop",
                )),
                _ => Err(
                    orbit_proto::ActionError::from(format!("unknown action kind: {kind}"))
                        .with_code("action.unknown"),
                ),
            },
            action::INSTANCE_SLEEP => {
                panic!("a task instance's sleep must never be the ordinary sleep")
            }
            _ => Ok(json!({})),
        });
        s.bus = std::sync::Arc::new(Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(agent));
    })
}

/// Starts a task instance's freeze-only sleep and waits for its Operation: its outcome and error code.
async fn task_sleep(s: &TestState, id: i64) -> (db::Status, Option<String>) {
    let op = super::sleep_for_task(s, id)
        .await
        .unwrap()
        .expect("an awake Instance gets a sleep");
    assert_eq!(op.kind, operations::power::SLEEP);
    assert_eq!(op.input["freeze_only"], true);
    let ended = operations::wait_settled(s, op.id, std::time::Duration::from_secs(30))
        .await
        .unwrap();
    (ended.status, ended.error_code)
}

#[laravel::test(app = task_sleep_app)]
async fn a_task_sleep_only_freezes_and_a_refusal_leaves_the_instance_awake(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    dev_node("dev", "10.9.0.5", true).await;
    db::record_seal_key("dev", &agent.seal_key("dev"))
        .await
        .unwrap();
    let frozen = instance_on("dev", "shop", "laravel-app", idb::status::ACTIVE).await;
    let full = instance_on("dev", "full", "laravel-app", idb::status::ACTIVE).await;
    let old = instance_on("dev", "old-agent", "laravel-app", idb::status::ACTIVE).await;
    assert_eq!((frozen, full, old), (1, 2, 3));

    // The container froze: the Instance sleeps, through an `instance.sleep` Operation that asked for freeze only.
    assert_eq!(task_sleep(&s, frozen).await, (db::Status::Succeeded, None));
    assert_eq!(idb::get(frozen).await.unwrap().unwrap().power, "asleep");
    // A sleeping Instance needs no sleep.
    assert!(super::sleep_for_task(&s, frozen).await.unwrap().is_none());

    // The memory did not fit and the old agent does not know the action: both fail, and the Instance stays awake.
    assert_eq!(
        task_sleep(&s, full).await,
        (db::Status::Failed, Some("instance.sleep_would_stop".into()))
    );
    assert_eq!(idb::get(full).await.unwrap().unwrap().power, "awake");
    assert_eq!(
        task_sleep(&s, old).await,
        (db::Status::Failed, Some("action.unknown".into()))
    );
    assert_eq!(idb::get(old).await.unwrap().unwrap().power, "awake");

    // Another Operation holds the Instance: refused at once, nothing sent.
    let deploy = uuid::Uuid::new_v4();
    s.locks.hold(
        deploy,
        operations::instances::DEPLOY,
        &[operations::instances::instance_key(full)],
    );
    let sent = agent.runs().len();
    let error = super::sleep_for_task(&s, full).await.unwrap_err();
    assert_eq!(error.code, "instance.lifecycle_busy");
    assert_eq!(agent.runs().len(), sent);
    s.locks.release(deploy);
    assert!(
        agent
            .runs()
            .iter()
            .all(|run| run.kind == action::INSTANCE_SLEEP_FROZEN)
    );
}

#[laravel::test(app = crate::app::testing)]
async fn a_task_sleep_on_an_offline_node_leaves_the_instance_awake(app: Application) {
    let s = state(&app).await;
    dev_node("dev", "10.9.0.5", false).await;
    let id = instance_on("dev", "shop", "laravel-app", idb::status::ACTIVE).await;
    let (status, _) = task_sleep(&s, id).await;
    assert_eq!(status, db::Status::Failed);
    assert_eq!(idb::get(id).await.unwrap().unwrap().power, "awake");
}

/// A Hub restart while a task instance's freeze-only sleep runs resumes it: the Instance stays held, so a task step
/// that comes first goes through the wake; the node answers the same order and the Instance is recorded asleep. Any
/// other sleep still ends interrupted.
#[laravel::test(app = task_sleep_app)]
async fn a_restart_during_a_task_sleep_resumes_it_and_keeps_the_instance_held(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    dev_node("dev", "10.9.0.5", true).await;
    db::record_seal_key("dev", &agent.seal_key("dev"))
        .await
        .unwrap();
    let id = instance_on("dev", "shop", "laravel-app", idb::status::ACTIVE).await;
    // The sleep was recorded and running when the Hub stopped.
    let parked = operations::record(
        "dev",
        operations::power::SLEEP,
        operations::power::frozen_input(id),
    )
    .await
    .unwrap();
    let other = instance_on("dev", "plain", "laravel-app", idb::status::ACTIVE).await;
    let plain = operations::record(
        "dev",
        operations::power::SLEEP,
        json!({"instance_id": other}),
    )
    .await
    .unwrap();
    s.locks.release(parked.id);
    s.locks.release(plain.id);
    agent.hold_kind(action::INSTANCE_SLEEP_FROZEN);

    orbit_hub_core::operations::resume(&s, resumable)
        .await
        .unwrap();
    // Until the node answers, the Instance is held: a task step's readiness check sends it to the wake.
    agent.wait_for_held_receipt().await;
    assert!(operations::instances::busy(id, &operations::instances::busy_kinds()).await);
    assert_eq!(idb::get(id).await.unwrap().unwrap().power, "awake");
    s.bus.release_held();
    let ended = operations::wait_settled(&s, parked.id, std::time::Duration::from_secs(30))
        .await
        .unwrap();
    assert_eq!(ended.status, db::Status::Succeeded);
    assert_eq!(idb::get(id).await.unwrap().unwrap().power, "asleep");
    // The plain sleep was not resumed.
    let plain = db::get_operation(plain.id).await.unwrap().unwrap();
    assert_eq!(plain.status, db::Status::Failed);
}

/// An app-prod node with an active role, online when `online`, with the fake agent's seal key.
async fn prod_node(name: &str, host: &str, online: bool, agent: &Agent) {
    let now = Utc::now();
    db::insert_node(name, host, &["app-prod".into()], now)
        .await
        .unwrap();
    db::set_role(name, "app-prod", "active", now).await.unwrap();
    db::record_seal_key(name, &agent.seal_key(name))
        .await
        .unwrap();
    if online {
        crate::presence::test_seen(name, "0.1.0", now)
            .await
            .unwrap();
    }
}

const LIVE: &str = "1111111111111111111111111111111111111111";
const OLD: &str = "0000000000000000000000000000000000000000";

fn artifact() -> String {
    format!("sha256:{}", "c".repeat(64))
}

/// A single-node production Instance of Project `slug` on `node` with a live and an old release, its recorded artifact
/// and an active public Route.
async fn production_on(node: &str, slug: &str) -> i64 {
    let now = Utc::now();
    let id = instance_on(node, slug, "laravel-app", "active").await;
    idb::set_production(id, id, "main", LIVE, now)
        .await
        .unwrap();
    let artifact = artifact();
    idb::set_release(
        id,
        &idb::Release {
            container: Some("instance-1-111111111111"),
            address: Some("10.253.0.9"),
            live: Some(LIVE),
            old: Some(OLD),
            artifact: Some(&artifact),
        },
        now,
    )
    .await
    .unwrap();
    let route = rdb::insert(
        &rdb::NewRoute {
            domain: format!("{slug}.example.com"),
            publication: "public".into(),
            node: node.into(),
            instance_id: Some(id),
            web_root: None,
            upstream: None,
        },
        now,
    )
    .await
    .unwrap()
    .unwrap();
    rdb::set_status(route, "active", now).await.unwrap();
    id
}

fn production_transfer_answer(
    kind: &str,
    params: &Value,
) -> Result<Value, orbit_proto::ActionError> {
    let transfer = params["transfer"].as_str().unwrap_or_default();
    match kind {
        action::INSTANCE_TRANSFER_EXPORT => {
            Ok(json!({"transfer": transfer, "sha256": "a".repeat(64), "bytes": 4096}))
        }
        action::INSTANCE_TRANSFER_IMPORT if transfer.starts_with("fail-import") => Err(
            orbit_proto::ActionError::coded("deployment.not_ready", "/up answered 500"),
        ),
        action::INSTANCE_TRANSFER_IMPORT => Ok(json!({
            "container": "instance-1-111111111111",
            "address": "10.253.1.9",
            "artifact": params["artifact"],
        })),
        action::INSTANCE_TRANSFER_RESTORE => Ok(json!({
            "container": "instance-1-111111111111",
            "address": params["address"],
        })),
        _ => Ok(json!({})),
    }
}

fn production_transfer_app() -> Application {
    crate::app::testing_with(|s| {
        let agent = Agent::new(production_transfer_answer);
        s.bus = std::sync::Arc::new(Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(agent));
    })
}

/// A production Instance transfers only between online app-prod nodes, when it runs on one node, the destination holds
/// no production Instance of its Project, and its live release is settled.
#[laravel::test(app = production_transfer_app)]
async fn production_transfer_admission_refuses_split_conflicts_and_busy_instances(
    app: Application,
) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap().clone();
    prod_node("p1", "10.9.0.11", true, &agent).await;
    prod_node("p2", "10.9.0.12", true, &agent).await;
    prod_node("p3", "10.9.0.13", true, &agent).await;
    prod_node("off", "10.9.0.14", false, &agent).await;
    dev_node("dev", "10.9.0.15", true).await;
    let id = production_on("p1", "shop").await;
    let uri = format!("/api/v1/instances/{id}/transfer");
    let refuse = async |uri: &str, node: &str, expected: StatusCode, want: &str| {
        let (got, res) = post(&s, uri, Some(json!({"node": node}))).await;
        assert_eq!(got, expected, "{node}: {res}");
        assert_eq!(code(&res), want, "{node}: {res}");
    };
    refuse(&uri, "p1", StatusCode::CONFLICT, "instance.same_node").await;
    refuse(
        &uri,
        "dev",
        StatusCode::CONFLICT,
        "instance.host_unavailable",
    )
    .await;
    refuse(&uri, "off", StatusCode::CONFLICT, "instance.node_inactive").await;
    refuse(
        &uri,
        "ghost",
        StatusCode::UNPROCESSABLE_ENTITY,
        "validation.failed",
    )
    .await;

    // A node holds at most one production Instance of a Project.
    let project = idb::get(id).await.unwrap().unwrap().project_id;
    let sibling = idb::insert(
        &idb::NewInstance {
            project_id: project,
            node: "p2".into(),
            worker_node: None,
            name: "production-2".into(),
            branch: Some("main".into()),
            root: None,
            domain: None,
            source_instance_id: None,
            environment: serde_json::Map::from_iter([("APP_KEY".into(), json!("k"))]),
        },
        Utc::now(),
    )
    .await
    .unwrap();
    idb::set_production(sibling.id, sibling.id, "main", LIVE, Utc::now())
        .await
        .unwrap();
    refuse(
        &uri,
        "p2",
        StatusCode::CONFLICT,
        "instance.production_exists",
    )
    .await;

    // A split production Instance moves only its web release: never onto its worker node (no consolidation), and
    // only while the retained worker is an online app-prod node that reaches the destination.
    idb::set_worker_node(id, Some("p3"), Utc::now())
        .await
        .unwrap();
    refuse(
        &uri,
        "p3",
        StatusCode::CONFLICT,
        "instance.transfer_split_unsupported",
    )
    .await;
    idb::set_worker_node(id, Some("off"), Utc::now())
        .await
        .unwrap();
    refuse(&uri, "p3", StatusCode::CONFLICT, "instance.node_inactive").await;
    idb::set_worker_node(id, Some("dev"), Utc::now())
        .await
        .unwrap();
    refuse(
        &uri,
        "p3",
        StatusCode::CONFLICT,
        "instance.host_unavailable",
    )
    .await;
    // p2 hosts no LAN or WireGuard address p3 could reach.
    let split_shop = production_on("p1", "split-shop").await;
    idb::set_worker_node(split_shop, Some("p2"), Utc::now())
        .await
        .unwrap();
    refuse(
        &format!("/api/v1/instances/{split_shop}/transfer"),
        "p3",
        StatusCode::CONFLICT,
        "deployment.peer_unreachable",
    )
    .await;
    idb::set_worker_node(id, None, Utc::now()).await.unwrap();

    // No live release, or not active: nothing to move.
    let bare = production_on("p1", "blog").await;
    let none = idb::Release {
        container: None,
        address: None,
        live: None,
        old: None,
        artifact: None,
    };
    idb::set_release(bare, &none, Utc::now()).await.unwrap();
    refuse(
        &format!("/api/v1/instances/{bare}/transfer"),
        "p3",
        StatusCode::CONFLICT,
        "instance.lifecycle_conflict",
    )
    .await;
    let failed = production_on("p1", "docs").await;
    idb::set_status(failed, "failed", Utc::now()).await.unwrap();
    refuse(
        &format!("/api/v1/instances/{failed}/transfer"),
        "p3",
        StatusCode::CONFLICT,
        "instance.lifecycle_conflict",
    )
    .await;

    // A queued deploy, or a running rollback, holds the Instance.
    let queued = production_on("p1", "wiki").await;
    operations::record_queued_deploy(
        "p1",
        json!({"instance_id": queued, "commit": "3".repeat(40)}),
    )
    .await
    .unwrap();
    refuse(
        &format!("/api/v1/instances/{queued}/transfer"),
        "p3",
        StatusCode::CONFLICT,
        "instance.lifecycle_busy",
    )
    .await;
    let rolling = production_on("p1", "mail").await;
    operations::record("p1", "instance.rollback", json!({"instance_id": rolling}))
        .await
        .unwrap();
    refuse(
        &format!("/api/v1/instances/{rolling}/transfer"),
        "p3",
        StatusCode::CONFLICT,
        "instance.lifecycle_busy",
    )
    .await;

    // Admitted: the Operation records the live release it moves, and no Conn port.
    agent.hold_kind(action::INSTANCE_TRANSFER_EXPORT);
    let (status, res) = post(&s, &uri, Some(json!({"node": "p3"}))).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    let input = &res["data"]["input"];
    assert_eq!(res["data"]["kind"], "instance.transfer");
    assert_eq!(res["data"]["node"], "p1");
    assert_eq!(input["flavor"], "production");
    assert_eq!(input["destination"], "p3");
    assert_eq!(input["container"], "instance-1-111111111111");
    assert_eq!(input["address"], "10.253.0.9");
    assert_eq!(input["commit"], LIVE);
    assert_eq!(input["artifact"], artifact());
    assert_eq!(input["conn_to"], Value::Null);
    agent.wait_for_held_receipt().await;
    let (status, busy) = post(&s, &uri, Some(json!({"node": "p3"}))).await;
    assert_eq!(status, StatusCode::CONFLICT, "{busy}");
    assert_eq!(code(&busy), "instance.lifecycle_busy");
    s.bus.release_held();
    super::tests::settle(&s, &res["data"]).await;
}

/// A static panel's production transfer imports its release with the same `web` its deploys send: rooted at `dist/`,
/// served statically, the application folder outside the root.
#[laravel::test(app = production_transfer_app)]
async fn a_static_panel_transfer_imports_its_dist_root_served_statically(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap().clone();
    prod_node("p1", "10.9.0.11", true, &agent).await;
    prod_node("p2", "10.9.0.12", true, &agent).await;
    let id = production_on("p1", "panel").await;
    let i = idb::get(id).await.unwrap().unwrap();
    let p = db::projects::get_project_by_id(i.project_id)
        .await
        .unwrap()
        .unwrap();
    let mut f = db::projects::ProjectFields::from(&p);
    f.root = Some("panels/pull-request/dist".into());
    db::projects::update_project(p.id, &f, Utc::now())
        .await
        .unwrap();

    let (status, res) = post(
        &s,
        &format!("/api/v1/instances/{id}/transfer"),
        Some(json!({"node": "p2"})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    super::tests::settle(&s, &res["data"]).await;
    let op_id = res["data"]["id"].as_str().unwrap().to_owned();
    let op = db::get_operation(op_id.parse().unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(op.status, db::Status::Succeeded, "{:?}", op.error);
    let import = agent
        .runs()
        .into_iter()
        .find(|r| r.order.starts_with(&op_id) && r.kind == action::INSTANCE_TRANSFER_IMPORT)
        .expect("the import")
        .params;
    assert_eq!(import["application"], "/srv/workspace/panels/pull-request");
    assert_eq!(
        import["web"],
        json!({
            "root": "/srv/workspace/panels/pull-request/dist",
            "application": "/srv/workspace/panels/pull-request",
            "serve": "static",
        })
    );
}

/// A single-node production transfer drains and exports the live release on the source, imports it with the
/// destination's `.env`, Routes, Processes and Schedules, cuts the records over with no `old`, publishes the Routes on
/// the destination before withdrawing them on the source, then removes the source's release state.
#[laravel::test(app = production_transfer_app)]
async fn a_production_transfer_moves_the_live_release_routes_and_work(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap().clone();
    prod_node("p1", "10.9.0.11", true, &agent).await;
    prod_node("p2", "10.9.0.12", true, &agent).await;
    let id = production_on("p1", "shop").await;
    let mut env = idb::get(id).await.unwrap().unwrap().environment;
    env.insert("APP_SECRET".into(), json!("prod-transfer-secret"));
    idb::set_environment(id, &env, Utc::now()).await.unwrap();
    db::processes::insert_process(
        &db::processes::NewProcess {
            node: "p1".into(),
            instance_id: Some(id),
            project_process_id: None,
            name: "queue".into(),
            runtime: "systemd".into(),
            spec: json!({"command": ["php", "artisan", "queue:work"]})
                .as_object()
                .unwrap()
                .clone(),
            desired_state: "running".into(),
        },
        Utc::now(),
    )
    .await
    .unwrap();
    let now = Utc::now();
    db::schedules::save(&db::schedules::Schedule {
        id: uuid::Uuid::new_v4().to_string(),
        instance_id: Some(id),
        node: None,
        working_directory: None,
        user: None,
        project_schedule_id: None,
        name: "scheduler".into(),
        calendar: "minutely".into(),
        command: "php artisan schedule:run".into(),
        timeout_seconds: 60,
        desired_timer_state: db::schedules::desired::ENABLED.into(),
        status: db::schedules::status::ACTIVE.into(),
        failed_step: None,
        error_code: None,
        last_run: db::schedules::LastRun::default(),
        created_at: now,
        updated_at: now,
    })
    .await
    .unwrap();

    let (status, res) = post(
        &s,
        &format!("/api/v1/instances/{id}/transfer"),
        Some(json!({"node": "p2"})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    super::tests::settle(&s, &res["data"]).await;
    let op = db::get_operation(res["data"]["id"].as_str().unwrap().parse().unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(op.status, db::Status::Succeeded, "{:?}", op.error);
    let result = op.result.unwrap();
    assert_eq!(result["flavor"], "production");
    assert_eq!(result["live"], LIVE);

    let runs = agent.runs();
    let order: Vec<(String, String)> = runs
        .iter()
        .filter(|r| r.order.starts_with(&op.id.to_string()))
        .map(|r| (r.node.clone(), r.kind.clone()))
        .collect();
    let at = |node: &str, kind: &str| {
        order
            .iter()
            .position(|(n, k)| n == node && k == kind)
            .unwrap_or_else(|| panic!("{node} {kind}: {order:?}"))
    };
    let export = at("p1", action::INSTANCE_TRANSFER_EXPORT);
    let import = at("p2", action::INSTANCE_TRANSFER_IMPORT);
    let publish = at("p2", action::ROUTE_CADDY_CONVERGE);
    let withdraw = at("p1", action::ROUTE_CADDY_CONVERGE);
    let destroy = at("p1", action::INSTANCE_DESTROY);
    assert!(export < import && import < publish && publish < withdraw && withdraw < destroy);
    // The import checks readiness and starts the work itself: no environment order, no wake, no restore.
    for kind in [
        action::INSTANCE_CONNECTION_ENVIRONMENT,
        action::INSTANCE_WAKE,
        action::INSTANCE_TRANSFER_RESTORE,
    ] {
        assert!(order.iter().all(|(_, k)| k != kind), "{kind}: {order:?}");
    }
    assert!(
        order
            .iter()
            .all(|(n, k)| !(n == "p2" && k == action::INSTANCE_DESTROY)),
        "{order:?}"
    );
    let params = |i: usize| {
        &runs
            .iter()
            .filter(|r| r.order.starts_with(&op.id.to_string()))
            .nth(i)
            .unwrap()
            .params
    };
    assert_eq!(params(export)["flavor"], "production");
    assert_eq!(params(destroy)["flavor"], "production");
    let import = params(import);
    assert_eq!(import["flavor"], "production");
    assert_eq!(import["commit"], LIVE);
    assert_eq!(import["artifact"], artifact());
    assert_eq!(import["health_path"], "/up");
    assert_eq!(import["application"], "/srv/workspace");
    assert_eq!(
        import["web"],
        json!({"root": "/srv/workspace/public", "application": "/srv/workspace", "serve": "php"})
    );
    assert_eq!(
        import["routes"],
        json!([{"domain": "shop.example.com", "publication": "public"}])
    );
    assert!(
        import["environment"]
            .as_str()
            .unwrap()
            .contains("APP_SECRET=prod-transfer-secret"),
        "{import}"
    );
    assert_eq!(import["processes"].as_array().unwrap().len(), 1, "{import}");
    assert_eq!(import["schedules"][0]["calendar"], "minutely", "{import}");
    assert_eq!(import["schedules"][0]["desired"], "enabled", "{import}");
    assert!(import.get("conn").is_none());

    // The records moved: only the live release, no old until the next deploy.
    let moved = idb::get(id).await.unwrap().unwrap();
    assert_eq!(moved.node, "p2");
    assert_eq!(moved.container.as_deref(), Some("instance-1-111111111111"));
    assert_eq!(moved.address.as_deref(), Some("10.253.1.9"));
    assert_eq!(moved.release_live.as_deref(), Some(LIVE));
    assert_eq!(moved.release_old, None);
    assert_eq!(moved.release_artifact, Some(artifact()));
    assert!(
        rdb::for_instance(id)
            .await
            .unwrap()
            .iter()
            .all(|r| r.node == "p2")
    );
    let processes =
        db::processes::list_processes(&db::processes::Owner::Instance(id), None, usize::MAX >> 1)
            .await
            .unwrap();
    assert!(processes.iter().all(|p| p.node == "p2"), "{processes:?}");
    crate::api::tests::assert_operations_hold_none_of(&["prod-transfer-secret"]).await;
}

/// A production transfer whose destination import fails removes what the destination made and starts the source's
/// live release again at its recorded address, with its routes: the Instance and its retained `old` stay on the source.
#[laravel::test(app = production_transfer_app)]
async fn a_failed_production_transfer_restores_the_source_release(app: Application) {
    use crate::operations::transfer::{Plan, Production, TRANSFER, transfer};

    let s = state(&app).await;
    let agent = s.bus.agent().unwrap().clone();
    prod_node("p1", "10.9.0.11", true, &agent).await;
    prod_node("p2", "10.9.0.12", true, &agent).await;
    let id = production_on("p1", "shop").await;
    let name = "fail-import-0001";
    let plan = Plan {
        instance_id: id,
        source: "p1".into(),
        destination: "p2".into(),
        transfer: name.into(),
        container: "instance-1-111111111111".into(),
        address: "10.253.0.9".into(),
        conn_from: None,
        conn_to: None,
        production: Some(Production {
            commit: LIVE.into(),
            artifact: artifact(),
            worker_node: None,
        }),
    };
    let op = operations::record("p1", TRANSFER, plan.input())
        .await
        .unwrap();
    operations::run(&s, op.clone(), move |st| transfer(st, plan));
    super::tests::settle(&s, &json!({"id": op.id.to_string()})).await;
    let done = db::get_operation(op.id).await.unwrap().unwrap();
    assert_eq!(done.status, db::Status::Failed);
    assert_eq!(done.error_code.as_deref(), Some("deployment.not_ready"));

    let ran: Vec<(String, String, Value)> = agent
        .runs()
        .into_iter()
        .filter(|r| r.order.starts_with(&op.id.to_string()))
        .map(|r| (r.node, r.kind, r.params))
        .collect();
    let kinds: Vec<(&str, &str)> = ran
        .iter()
        .map(|(n, k, _)| (n.as_str(), k.as_str()))
        .collect();
    assert_eq!(
        kinds,
        [
            ("p1", action::INSTANCE_TRANSFER_EXPORT),
            ("p2", action::INSTANCE_TRANSFER_IMPORT),
            ("p2", action::INSTANCE_DESTROY),
            ("p1", action::INSTANCE_TRANSFER_RESTORE),
        ],
        "{kinds:?}"
    );
    assert_eq!(ran[2].2["flavor"], "production");
    let restore = &ran[3].2;
    assert_eq!(restore["flavor"], "production");
    assert_eq!(restore["transfer"], name);
    assert_eq!(restore["address"], "10.253.0.9");
    assert_eq!(restore["health_path"], "/up");
    assert_eq!(restore["application"], "/srv/workspace");
    assert_eq!(
        restore["routes"],
        json!([{"domain": "shop.example.com", "publication": "public"}])
    );
    // The export leaves both nodes' buckets.
    let p = &s.subject_prefix;
    let moves = agent.object_moves();
    for gone in [
        format!("{p}-in-{} -> deleted: {name}", wire("p2").await),
        format!("{p}-out-{} -> deleted: {name}", wire("p1").await),
    ] {
        assert!(moves.contains(&gone), "{moves:?}");
    }
    let kept = idb::get(id).await.unwrap().unwrap();
    assert_eq!(kept.node, "p1");
    assert_eq!(kept.container.as_deref(), Some("instance-1-111111111111"));
    assert_eq!(kept.address.as_deref(), Some("10.253.0.9"));
    assert_eq!(kept.release_live.as_deref(), Some(LIVE));
    assert_eq!(kept.release_old.as_deref(), Some(OLD));
    assert!(
        rdb::for_instance(id)
            .await
            .unwrap()
            .iter()
            .all(|r| r.node == "p1")
    );
}

const SRC_LAN: std::net::Ipv4Addr = std::net::Ipv4Addr::new(192, 168, 6, 11);
const DEST_LAN: std::net::Ipv4Addr = std::net::Ipv4Addr::new(192, 168, 6, 12);
const WORKER_LAN: std::net::Ipv4Addr = std::net::Ipv4Addr::new(192, 168, 6, 10);

/// The retained worker's SSR service as its live release records it, bound to web node `web`.
fn worker_ssr(web: std::net::Ipv4Addr) -> Value {
    json!({"kind": "ssr", "unit_name": "orbit-process-9-ssr.service", "listen_ip": WORKER_LAN.to_string(),
        "host_port": 20_002, "container_port": 13_714, "web_peer_ip": web.to_string()})
}

/// The `fail-restore` transfers whose worker refused its first `restore_quiesced`.
static REFUSED_RESTORES: std::sync::Mutex<std::collections::BTreeSet<String>> =
    std::sync::Mutex::new(std::collections::BTreeSet::new());

/// The production transfer agent, with a retained worker that serves `LIVE` and an SSR service bound to the source web
/// node, and Incus peer trust. A `fail-restore` transfer's worker refuses its first `restore_quiesced`.
fn split_transfer_answer(kind: &str, params: &Value) -> Result<Value, orbit_proto::ActionError> {
    let transfer = params["transfer"].as_str().unwrap_or_default();
    match kind {
        action::INSTANCE_RELEASE_READ => Ok(json!({
            "live": LIVE, "old": OLD, "artifact": artifact(), "exposed_services": [worker_ssr(SRC_LAN)],
        })),
        action::INCUS_PEER_CLIENT_IDENTITY => Ok(json!({
            "certificate_pem": "-----BEGIN CERTIFICATE-----\nWORKER\n-----END CERTIFICATE-----\n",
        })),
        action::INCUS_PEER_TRUST_ENSURE => Ok(json!({
            "server_cert_pem": "-----BEGIN CERTIFICATE-----\nWEB\n-----END CERTIFICATE-----\n",
            "server_cert_fingerprint": "b".repeat(64),
        })),
        action::INSTANCE_SPLIT_WORKER_CUTOVER
            if params["phase"] == "restore_quiesced"
                && transfer.starts_with("fail-restore")
                && REFUSED_RESTORES.lock().unwrap().insert(transfer.to_owned()) =>
        {
            Err(orbit_proto::ActionError::coded(
                "deployment.not_ready",
                "the worker did not answer",
            ))
        }
        _ => production_transfer_answer(kind, params),
    }
}

fn split_transfer_app() -> Application {
    crate::app::testing_with(|s| {
        let agent = Agent::new(split_transfer_answer);
        s.bus = std::sync::Arc::new(Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(agent));
    })
}

/// The worker's agent keeps grants, as its first report says.
fn worker_keeps_grants(s: &crate::AppState) {
    let known = orbit_proto::state::KnownRoles {
        capabilities: vec![orbit_proto::FIREWALL_GRANTS_CAPABILITY.into()],
        ..Default::default()
    };
    s.node_states.record_known_roles("w1", known);
}

/// Three app-prod nodes on one LAN: source web `p1`, destination `p2` and worker `w1`; a split production Instance
/// on `p1` with its worker on `w1`, a worker Process and a Schedule. Answers the Instance's id and its Process id.
async fn split_production(agent: &Agent) -> (i64, i64) {
    for (node, lan) in [("p1", SRC_LAN), ("p2", DEST_LAN), ("w1", WORKER_LAN)] {
        prod_node(node, &lan.to_string(), true, agent).await;
        db::node_settings::set_lan_ip(node, Some(lan))
            .await
            .unwrap();
    }
    let id = production_on("p1", "shop").await;
    idb::set_worker_node(id, Some("w1"), Utc::now())
        .await
        .unwrap();
    let process = db::processes::insert_process(
        &db::processes::NewProcess {
            node: "w1".into(),
            instance_id: Some(id),
            project_process_id: None,
            name: "horizon".into(),
            runtime: "systemd".into(),
            spec: json!({"command": ["php", "artisan", "horizon"]})
                .as_object()
                .unwrap()
                .clone(),
            desired_state: "running".into(),
        },
        Utc::now(),
    )
    .await
    .unwrap();
    let now = Utc::now();
    db::schedules::save(&db::schedules::Schedule {
        id: uuid::Uuid::new_v4().to_string(),
        instance_id: Some(id),
        node: None,
        working_directory: None,
        user: None,
        project_schedule_id: None,
        name: "scheduler".into(),
        calendar: "minutely".into(),
        command: "php artisan schedule:run".into(),
        timeout_seconds: 60,
        desired_timer_state: db::schedules::desired::ENABLED.into(),
        status: db::schedules::status::ACTIVE.into(),
        failed_step: None,
        error_code: None,
        last_run: db::schedules::LastRun::default(),
        created_at: now,
        updated_at: now,
    })
    .await
    .unwrap();
    (id, process.id)
}

/// The orders of Operation `op`: node, kind and params, in the order they ran.
fn orders_of(agent: &Agent, op: &db::Operation) -> Vec<(String, String, Value)> {
    agent
        .runs()
        .into_iter()
        .filter(|r| r.order.starts_with(&op.id.to_string()))
        .map(|r| (r.node, r.kind, r.params))
        .collect()
}

/// The position of the first order matching `node`, `kind` and `pred` in `orders`.
fn position(
    orders: &[(String, String, Value)],
    node: &str,
    kind: &str,
    pred: impl Fn(&Value) -> bool,
) -> usize {
    orders
        .iter()
        .position(|(n, k, p)| n == node && k == kind && pred(p))
        .unwrap_or_else(|| panic!("{node} {kind}: {orders:?}"))
}

/// A public Route whose creation failed is on no Caddy. It moves with a development Instance and opens nothing, on neither
/// node. The same Route once it serves opens the destination before the import.
#[laravel::test(app = transfer_agent_app)]
async fn a_failed_public_route_opens_nothing_when_its_instance_moves(app: Application) {
    use orbit_hub_core::firewall::{exposures::refresh, fake};

    let s = state(&app).await;
    let agent = s.bus.agent().unwrap().clone();
    for (node, host) in [("a", "10.44.0.21"), ("b", "10.44.0.22")] {
        dev_node(node, host, true).await;
        db::record_seal_key(node, &agent.seal_key(node))
            .await
            .unwrap();
        db::access::set_address(node, Some(host)).await.unwrap();
        agent.keep_firewall(node, fake::Node::default());
        fake::announce_strict(&s, node).await;
    }
    let id = instance_on("a", "shop", "laravel-app", "active").await;
    let now = Utc::now();
    let route = db::routes::NewRoute {
        domain: "shop.example.test".into(),
        node: "a".into(),
        publication: "public".into(),
        upstream: None,
        instance_id: Some(id),
        web_root: None,
    };
    let route = db::routes::insert(&route, now).await.unwrap().unwrap();
    db::routes::set_status(route, "failed", now).await.unwrap();
    refresh(&s).await;
    let transfer = async |to: &str| {
        let before = agent.runs().len();
        let uri = format!("/api/v1/instances/{id}/transfer");
        let (status, res) = post(&s, &uri, Some(json!({"node": to}))).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let done = crate::api::tests::finished(&s, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        refresh(&s).await;
        agent.runs().split_off(before)
    };
    let public = |run: &crate::bus::fake::Run| {
        run.kind == action::FIREWALL_APPLY && run.params["snapshot"].to_string().contains("-wan")
    };
    let ran = transfer("b").await;
    assert!(!ran.iter().any(public));

    let moved = db::routes::get(route).await.unwrap().unwrap();
    assert_eq!(
        (moved.node.as_str(), moved.status.as_str()),
        ("b", "failed")
    );
    db::routes::set_status(route, "active", now).await.unwrap();
    refresh(&s).await;
    let ran = transfer("a").await;
    let opened = ran.iter().position(|run| run.node == "a" && public(run));
    let imported = ran
        .iter()
        .position(|run| run.kind == action::INSTANCE_TRANSFER_IMPORT);
    assert!(opened.unwrap() < imported.unwrap());
}

/// The first public Route a strict node is to serve itself: it opens its web ports to everyone before anything moves there,
/// and the former node keeps its own until its Caddy let go.
#[laravel::test(app = production_transfer_app)]
async fn a_transfer_opens_the_public_ports_of_a_strict_destination_first(app: Application) {
    use orbit_hub_core::firewall::{exposures::refresh, fake, paths};

    let s = state(&app).await;
    let agent = s.bus.agent().unwrap().clone();
    for (node, host) in [("p1", "10.44.0.21"), ("p2", "10.44.0.22")] {
        prod_node(node, host, true, &agent).await;
        db::access::set_address(node, Some(host)).await.unwrap();
        agent.keep_firewall(node, fake::Node::default());
        fake::announce_strict(&s, node).await;
    }
    let id = production_on("p1", "shop").await;
    refresh(&s).await;
    let public = |node: &str| {
        let held = agent.firewall(node, |f| f.held.clone()).unwrap();
        held.exposures
            .iter()
            .filter(|e| e.name.ends_with("-wan"))
            .count()
    };
    assert_eq!((public("p1"), public("p2")), (3, 0));
    let transfer = async || {
        let uri = format!("/api/v1/instances/{id}/transfer");
        let (status, res) = post(&s, &uri, Some(json!({"node": "p2"}))).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        crate::api::tests::finished(&s, res["data"]["id"].as_str().unwrap()).await
    };
    agent.firewall("p2", |f| f.fails = Some("firewall.apply_failed"));
    let done = transfer().await;
    assert_eq!(done["error_code"], paths::NOT_OPEN, "{done}");
    assert_eq!(idb::get(id).await.unwrap().unwrap().node, "p1");
    let kinds = || {
        agent
            .runs()
            .into_iter()
            .map(|r| (r.node, r.kind, r.params))
            .collect::<Vec<_>>()
    };
    assert!(
        kinds()
            .iter()
            .all(|(_, kind, _)| kind != action::INSTANCE_TRANSFER_IMPORT)
    );

    agent.firewall("p2", |f| f.fails = None);
    refresh(&s).await;
    assert_eq!((public("p1"), public("p2")), (3, 0));
    let before = kinds().len();
    let done = transfer().await;
    assert_eq!(done["status"], "succeeded", "{done}");
    let ran = &kinds()[before..];
    let wan = |params: &Value| params["snapshot"].to_string().contains("-wan");
    let opened = position(ran, "p2", action::FIREWALL_APPLY, wan);
    assert!(opened < position(ran, "p2", action::INSTANCE_TRANSFER_IMPORT, |_| true));
    let let_go = position(ran, "p1", action::ROUTE_CADDY_CONVERGE, |_| true);
    let closed = |(node, kind, params): &(String, String, Value)| {
        node == "p1" && kind == action::FIREWALL_APPLY && !wan(params)
    };
    assert!(ran[..let_go].iter().all(|run| !closed(run)), "{ran:?}");
    refresh(&s).await;
    assert_eq!((public("p1"), public("p2")), (0, 3));
}

/// Development nodes `a` and `b`, node `other` and the strict node `data`, all on WireGuard, and Instance 1 on `a`, which attaches the
/// database `shop` on `data`.
async fn with_strict_database(s: &TestState) {
    use super::strict_path_tests::{admitted, database};
    use orbit_hub_core::firewall::{exposures::refresh, fake};

    movable(s).await;
    let agent = s.bus.agent().unwrap();
    for node in ["data", "other"] {
        let database = node == "data";
        let host = if database { "10.44.0.10" } else { "10.44.0.23" };
        db::insert_node(node, host, &[], Utc::now()).await.unwrap();
        crate::presence::test_seen(node, "0.1.0", Utc::now())
            .await
            .unwrap();
        db::record_seal_key(node, &agent.seal_key(node))
            .await
            .unwrap();
    }
    for (node, last) in [("a", 21), ("b", 22), ("other", 23), ("data", 10)] {
        let address = format!("10.44.0.{last}");
        db::access::set_address(node, Some(&address)).await.unwrap();
    }
    agent.keep_firewall("data", fake::Node::default());
    fake::announce_strict(s, "data").await;
    let shop = database("shop", "data", 5432, "10.44.0.10", None).await;
    attach_shop(1, shop).await;
    refresh(s).await;
    assert_eq!(admitted(s), ["10.44.0.21"]);
}

async fn attach_shop(id: i64, shop: i64) {
    let now = Utc::now();
    db::databases::set_target(id, "DB", shop, now)
        .await
        .unwrap();
    let env = json!({"DB_CONNECTION": "pgsql", "DB_HOST": "10.44.0.10", "DB_PORT": "5432",
        "DB_DATABASE": "shop", "DB_USERNAME": "shop", "DB_PASSWORD": "synthetic"});
    let env = env.as_object().unwrap();
    idb::set_environment(id, env, now).await.unwrap();
}

/// The database's node takes no firewall, or its operator denies the destination: the transfer stops before the export, the source
/// keeps serving with its own path, and none is left for the destination.
#[laravel::test(app = transfer_agent_app)]
async fn a_transfer_to_a_node_that_a_strict_database_denies_stops_nothing(app: Application) {
    use super::strict_path_tests::{admitted, deny_on};
    use orbit_hub_core::firewall::{exposures::refresh, paths};

    let s = state(&app).await;
    with_strict_database(&s).await;
    let agent = s.bus.agent().unwrap().clone();
    let refused = async |name: &str| {
        let (op, runs) = transferred(&s, name).await;
        assert_eq!(op.error_code.as_deref(), Some(paths::NOT_OPEN), "{op:?}");
        let moved = [
            action::INSTANCE_TRANSFER_EXPORT,
            action::INSTANCE_TRANSFER_IMPORT,
        ];
        assert!(!runs.iter().any(|run| moved.contains(&run.kind.as_str())));
        assert!(!runs.iter().any(|run| run.node == "b"), "{runs:?}");
        let i = idb::get(1).await.unwrap().unwrap();
        assert_eq!((i.node.as_str(), i.power.as_str()), ("a", "awake"));
        assert_eq!(db::held_paths::list().await.unwrap(), []);
        refresh(&s).await;
        assert_eq!(admitted(&s), ["10.44.0.21"]);
    };
    agent.firewall("data", |f| f.fails = Some("firewall.apply_failed"));
    refused("closed-0").await;
    agent.firewall("data", |f| f.fails = None);
    deny_on(&s, "data", "5432", "10.44.0.22").await;
    refused("closed-1").await;
}

/// The database admits the destination before the source stops, and the source until the transfer ended. Then only the destination is
/// left. A node without the attachment never gets in.
#[laravel::test(app = transfer_agent_app)]
async fn a_transfer_opens_a_strict_database_to_the_destination_first(app: Application) {
    use super::strict_path_tests::admitted;
    use orbit_hub_core::firewall::exposures::refresh;

    let s = state(&app).await;
    with_strict_database(&s).await;
    let agent = s.bus.agent().unwrap().clone();
    let both = ["10.44.0.21", "10.44.0.22"];
    agent.hold_kind(action::INSTANCE_DESTROY);
    let uri = "/api/v1/instances/1/transfer";
    let (status, res) = post(&s, uri, Some(json!({"node": "b"}))).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    agent.wait_for_held_receipt().await;
    let runs = agent.runs();
    let at = |kind: &str| runs.iter().position(|run| run.kind == kind).unwrap();
    let opened = runs[..at(action::INSTANCE_TRANSFER_EXPORT)]
        .iter()
        .rfind(|run| run.node == "data" && run.kind == action::FIREWALL_APPLY)
        .unwrap();
    let opened = opened.params["snapshot"].to_string();
    assert!(both.iter().all(|address| opened.contains(address)));
    assert!(!opened.contains("10.44.0.23"), "{opened}");
    assert_eq!(idb::get(1).await.unwrap().unwrap().node, "b");
    refresh(&s).await;
    assert_eq!(admitted(&s), both, "until the transfer ends");
    s.bus.release_held();
    let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(db::held_paths::list().await.unwrap(), []);
    refresh(&s).await;
    assert_eq!(admitted(&s), ["10.44.0.22"]);
}

/// The Hub restarts while a transfer has its path open. Whether the transfer goes on or ends there, its paths end with it. That of
/// another Instance's unfinished environment stays.
#[laravel::test(app = transfer_agent_app)]
async fn a_hub_restart_during_a_transfer_leaves_no_path_behind(app: Application) {
    use super::strict_path_tests::{admitted, host, way};
    use crate::operations::transfer::{Plan, TRANSFER};
    use orbit_hub_core::firewall::exposures::refresh;

    let s = state(&app).await;
    with_strict_database(&s).await;
    let other = instance_on("other", "blog", "laravel-app", "active").await;
    let openings = way(&s, "other").await;
    let attach = uuid::Uuid::new_v4();
    db::held_paths::begin(attach, other, None, &host(), &openings)
        .await
        .unwrap();
    for (goes_on, node, left) in [
        (false, "a", ["10.44.0.21", "10.44.0.23"]),
        (true, "b", ["10.44.0.22", "10.44.0.23"]),
    ] {
        let plan = Plan {
            instance_id: 1,
            source: "a".into(),
            destination: "b".into(),
            transfer: format!("restarted-{goes_on}"),
            container: "instance-1".into(),
            address: "10.253.0.20".into(),
            conn_from: None,
            conn_to: None,
            production: None,
        };
        let op = operations::record("a", TRANSFER, plan.input())
            .await
            .unwrap();
        db::held_paths::hold(op.id, &way(&s, "b").await)
            .await
            .unwrap();
        refresh(&s).await;
        assert_eq!(admitted(&s).len(), 3);
        s.locks.release(op.id);
        let resumed = if goes_on {
            operations::resume(&s, resumable).await
        } else {
            operations::resume(&s, |_, _| None).await
        };
        resumed.unwrap();
        let done = finished(&s, &op.id.to_string()).await;
        assert_eq!(done["status"] == "succeeded", goes_on, "{done}");
        assert_eq!(idb::get(1).await.unwrap().unwrap().node, node);
        let paths = db::held_paths::list().await.unwrap();
        assert_eq!((paths.len(), paths[0].unfinished), (1, Some(other)));
        refresh(&s).await;
        assert_eq!(admitted(&s), left);
    }
}

/// A transfer writes every stored key on the destination, so nothing unfinished is left of those. What a failed attachment left beside
/// them moves along in the file, and its path leads from the destination then.
#[laravel::test(app = transfer_agent_app)]
async fn an_unfinished_environment_moves_with_its_instance(app: Application) {
    use super::strict_path_tests::{admitted, host, way};
    use orbit_hub_core::firewall::exposures::refresh;

    let s = state(&app).await;
    with_strict_database(&s).await;
    let openings = way(&s, "a").await;
    let stored = host();
    let mut beside = host();
    beside[0].values = json!({"CACHE_HOST": "10.44.0.10", "CACHE_PORT": "5432"})
        .as_object()
        .unwrap()
        .clone();
    let shop = db::databases::get_database("shop").await.unwrap().unwrap();
    let shop = db::held_paths::Attached::Database(shop.id);
    for (attached, written) in [(None, stored), (Some(shop), beside)] {
        let attach = uuid::Uuid::new_v4();
        db::held_paths::begin(attach, 1, attached, &written, &openings)
            .await
            .unwrap();
    }
    let (op, _) = transferred(&s, "unfinished-0").await;
    assert_eq!(op.status, db::Status::Succeeded, "{:?}", op.error);
    let left = db::held_paths::unfinished(1).await.unwrap();
    assert_eq!(left.len(), 1);
    assert!(left[0].written[0].values.contains_key("CACHE_HOST"));
    let paths = db::held_paths::list().await.unwrap();
    assert_eq!(paths.len(), 1);
    assert_eq!(paths[0].opening.consumer.as_deref(), Some("b"));
    refresh(&s).await;
    assert_eq!(admitted(&s), ["10.44.0.22"]);
}

/// Whether the next `instance.connection_environment` of [`late_failing_app`] `N` fails after it may have written. Tests run side by
/// side, so each has its own.
static LATE_FAILURE: [std::sync::atomic::AtomicBool; 6] =
    [const { std::sync::atomic::AtomicBool::new(false) }; 6];

/// [`transfer_agent_app`], where an attachment can fail late.
fn late_failing_app<const N: usize>() -> Application {
    crate::app::testing_with(|s| {
        let agent = Agent::new(|kind, params| match kind {
            action::INSTANCE_TRANSFER_EXPORT => Ok(exported(params)),
            action::INSTANCE_TRANSFER_IMPORT => {
                Ok(json!({"container": "instance-1", "address": "10.253.1.20"}))
            }
            action::INSTANCE_CONNECTION_ENVIRONMENT
                if LATE_FAILURE[N].swap(false, std::sync::atomic::Ordering::SeqCst) =>
            {
                Err(ActionError::coded("instance.environment_failed", "late"))
            }
            action::INSTANCE_CONNECTION_ENVIRONMENT => Ok(json!({
                "environment": {"status": "changed"}, "access": {"changed": true},
            })),
            _ => Ok(json!({})),
        });
        s.bus = std::sync::Arc::new(Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(agent));
    })
}

/// Whom `node` lets in to `port`, in the snapshot it applied last.
fn admitted_to(s: &TestState, node: &str, port: u16) -> Vec<String> {
    use orbit_proto::firewall::exposure::Source;

    let agent = s.bus.agent().unwrap();
    let held = agent.firewall(node, |f| f.held.clone()).unwrap();
    let on_port = held.exposures.iter().filter(|e| e.port.get() == port);
    let sets = on_port.map(|e| match &e.source {
        Source::Set(set) => &held.source_sets[set],
        Source::Any => panic!("{node} opens {port} to everyone"),
    });
    sets.flatten().map(ToString::to_string).collect()
}

/// Attaches the database `cache` under `CACHE` to Instance 1. `late` has it fail after it may have written.
async fn attach_cache<const N: usize>(s: &TestState, late: bool) {
    LATE_FAILURE[N].store(late, std::sync::atomic::Ordering::SeqCst);
    let uri = "/api/v1/instances/1/database-connections/cache";
    let body = Some(json!({"prefix": "CACHE", "replace": true}));
    let (status, res) = call(s, Method::PUT, uri, body).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    let done = finished(s, res["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"] == "failed", late, "{done}");
    let left = db::held_paths::unfinished(1).await.unwrap();
    assert_eq!(left.len(), usize::from(late));
}

const FROM: &str = "10.44.0.21";
const TO: &str = "10.44.0.22";

/// A first attachment under a new prefix failed late, so the file that moves along can have its lines. The destination gets in to that
/// server too before the source stops, or nothing moves. Its container gets the access, and the path is its own until the write settles.
#[laravel::test(app = late_failing_app::<0>)]
async fn a_moved_file_keeps_the_access_of_an_unfinished_attachment(app: Application) {
    use super::strict_path_tests::{database, deny_on};
    use orbit_hub_core::firewall::{exposures::refresh, paths, snapshot};

    let s = state(&app).await;
    with_strict_database(&s).await;
    database("cache", "data", 5433, "10.44.0.10", None).await;
    attach_cache::<0>(&s, true).await;
    refresh(&s).await;
    assert_eq!(admitted_to(&s, "data", 5433), [FROM]);

    let deny = deny_on(&s, "data", "5433", TO).await;
    let before = db::held_paths::list().await.unwrap();
    let (op, runs) = transferred(&s, "denied-0").await;
    assert_eq!(op.error_code.as_deref(), Some(paths::NOT_OPEN), "{op:?}");
    assert!(op.error.unwrap().contains("node data"));
    assert!(
        !runs
            .iter()
            .any(|run| { run.node == "b" || run.kind == action::INSTANCE_TRANSFER_EXPORT })
    );
    assert_eq!(idb::get(1).await.unwrap().unwrap().node, "a");
    assert_eq!(db::held_paths::list().await.unwrap(), before);
    refresh(&s).await;
    assert_eq!(admitted_to(&s, "data", 5433), [FROM]);
    db::firewall::delete(deny).await.unwrap();
    snapshot::deliver(&s, "data").await.unwrap();

    let agent = s.bus.agent().unwrap().clone();
    let skip = agent.runs().len();
    agent.hold_kind(action::INSTANCE_DESTROY);
    let uri = "/api/v1/instances/1/transfer";
    let (status, res) = post(&s, uri, Some(json!({"node": "b"}))).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    agent.wait_for_held_receipt().await;
    let runs = agent.runs().split_off(skip);
    let at = |kind: &str| runs.iter().position(|run| run.kind == kind).unwrap();
    let opened = runs[..at(action::INSTANCE_TRANSFER_EXPORT)]
        .iter()
        .rfind(|run| run.kind == action::FIREWALL_APPLY)
        .unwrap();
    let opened: orbit_proto::firewall::Snapshot =
        serde_json::from_value(opened.params["snapshot"].clone()).unwrap();
    for port in [5432, 5433] {
        let exposure = opened.exposures.iter().find(|e| e.port.get() == port);
        let orbit_proto::firewall::exposure::Source::Set(set) = &exposure.unwrap().source else {
            panic!("{port} is open to everyone");
        };
        assert!(opened.source_sets[set].contains(&TO.parse().unwrap()));
    }
    let order = &runs[at(action::INSTANCE_CONNECTION_ENVIRONMENT)].params;
    let endpoints = [5432, 5433].map(|port| json!({"address": "10.44.0.10", "port": port}));
    assert_eq!(order["access"]["endpoints"], json!(endpoints));
    assert_eq!(order["environment"]["remove"], json!([]));
    refresh(&s).await;
    for port in [5432, 5433] {
        assert_eq!(admitted_to(&s, "data", port), [FROM, TO], "until it ends");
    }
    s.bus.release_held();
    let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    refresh(&s).await;
    for port in [5432, 5433] {
        assert_eq!(admitted_to(&s, "data", port), [TO]);
    }
    let left = db::held_paths::list().await.unwrap();
    assert_eq!((left.len(), left[0].unfinished), (1, Some(1)));

    // The same attach settles it there.
    attach_cache::<0>(&s, false).await;
    assert_eq!(db::held_paths::list().await.unwrap(), []);
    refresh(&s).await;
    assert_eq!(admitted_to(&s, "data", 5433), [TO]);
}

/// The unfinished attachment was of a server on the source itself, which its file reaches over the source's bridge. On the destination
/// that line leads to the source's private address, where Orbit wrote it, and the source lets the destination in.
#[laravel::test(app = late_failing_app::<1>)]
async fn a_moved_file_reaches_what_was_local_to_the_source(app: Application) {
    use super::strict_path_tests::database;
    use orbit_hub_core::firewall::{exposures::refresh, fake};
    use orbit_hub_core::operations::attach::fingerprint;

    let s = state(&app).await;
    with_strict_database(&s).await;
    s.bus
        .agent()
        .unwrap()
        .keep_firewall("a", fake::Node::default());
    fake::announce_strict(&s, "a").await;
    database("cache", "a", 5433, FROM, None).await;
    let server = db::databases::get_server("cache").await.unwrap().unwrap();
    let bridge = Some("10.253.0.1");
    db::databases::set_server_bindings(server.id, FROM, bridge, None, Utc::now())
        .await
        .unwrap();
    attach_cache::<1>(&s, true).await;
    refresh(&s).await;
    assert_eq!(db::held_paths::list().await.unwrap(), []);

    let (op, runs) = transferred(&s, "local-0").await;
    assert_eq!(op.status, db::Status::Succeeded, "{:?}", op.error);
    let order = runs
        .iter()
        .find(|run| run.kind == action::INSTANCE_CONNECTION_ENVIRONMENT);
    let order = &order.unwrap().params;
    let line = json!({"key": "CACHE_HOST", "value": FROM});
    let set = order["environment"]["set"].as_array().unwrap();
    assert!(set.contains(&line), "{set:?}");
    let was = fingerprint("CACHE_HOST", "10.253.0.1");
    assert_eq!(
        order["environment"]["remove"],
        json!([{"key": "CACHE_HOST", "fingerprint": was}])
    );
    let endpoints = order["access"]["endpoints"].as_array().unwrap();
    assert!(endpoints.contains(&json!({"address": FROM, "port": 5433})));
    let left = db::held_paths::unfinished(1).await.unwrap();
    assert_eq!(left[0].written[0].values["CACHE_HOST"], FROM);
    refresh(&s).await;
    assert_eq!(admitted_to(&s, "a", 5433), [TO]);
}

/// Stores `values` of the Instance's own beside those of its attachments.
async fn store(values: Value) {
    let mut env = idb::get(1).await.unwrap().unwrap().environment;
    env.extend(values.as_object().unwrap().clone());
    idb::set_environment(1, &env, Utc::now()).await.unwrap();
}

/// The snapshots among `runs` that let the destination in to `port` of `node`.
fn lets_in(runs: &[crate::bus::fake::Run], node: &str, port: u16) -> usize {
    let applied = runs
        .iter()
        .filter(|run| run.node == node && run.kind == action::FIREWALL_APPLY);
    let snapshots = applied.map(|run| {
        let snapshot = run.params["snapshot"].clone();
        serde_json::from_value::<orbit_proto::firewall::Snapshot>(snapshot).unwrap()
    });
    let lets_in = snapshots.filter(|snapshot| {
        let mut on_port = snapshot.exposures.iter().filter(|e| e.port.get() == port);
        on_port.any(|e| match &e.source {
            orbit_proto::firewall::exposure::Source::Set(set) => {
                snapshot.source_sets[set].contains(&TO.parse().unwrap())
            }
            orbit_proto::firewall::exposure::Source::Any => true,
        })
    });
    lets_in.count()
}

/// The environment order among `runs`: its access, the keys it sets with their values, and those it takes out.
fn environment_order(
    runs: &[crate::bus::fake::Run],
) -> (Value, serde_json::Map<String, Value>, Value) {
    let mut runs = runs.iter();
    let order = runs.find(|run| run.kind == action::INSTANCE_CONNECTION_ENVIRONMENT);
    let params = &order.unwrap().params;
    let set = params["environment"]["set"].as_array().unwrap().iter();
    let set = set.map(|line| (line["key"].as_str().unwrap().into(), line["value"].clone()));
    (
        params["access"]["endpoints"].clone(),
        set.collect(),
        params["environment"]["remove"].clone(),
    )
}

/// The Instance stored a port of its own before the attachment failed late. The host and port of that one stay together in the file, so
/// the destination needs, asks for and gets its server, and never whatever is on the stored port.
#[laravel::test(app = late_failing_app::<3>)]
async fn a_stored_port_does_not_part_an_unfinished_endpoint(app: Application) {
    use super::strict_path_tests::{database, deny_on};
    use orbit_hub_core::firewall::{exposures::refresh, paths, snapshot};

    let s = state(&app).await;
    with_strict_database(&s).await;
    database("cache", "data", 5433, "10.44.0.10", None).await;
    database("stranger", "data", 5434, "10.44.0.10", None).await;
    store(json!({"CACHE_PORT": "5434"})).await;
    attach_cache::<3>(&s, true).await;
    let deny = deny_on(&s, "data", "5433", TO).await;
    let before = db::held_paths::list().await.unwrap();
    let (op, runs) = transferred(&s, "half-0").await;
    assert_eq!(op.error_code.as_deref(), Some(paths::NOT_OPEN), "{op:?}");
    assert!(!kinds(&runs).contains(&("a", action::INSTANCE_TRANSFER_EXPORT)));
    assert_eq!(db::held_paths::list().await.unwrap(), before);
    db::firewall::delete(deny).await.unwrap();
    snapshot::deliver(&s, "data").await.unwrap();

    let (op, runs) = transferred(&s, "half-1").await;
    assert_eq!(op.status, db::Status::Succeeded, "{:?}", op.error);
    let (endpoints, set, removed) = environment_order(&runs);
    let expected = [5432, 5433].map(|port| json!({"address": "10.44.0.10", "port": port}));
    assert_eq!(endpoints, json!(expected));
    assert!(!set.keys().any(|key| key.starts_with("CACHE_")), "{set:?}");
    assert_eq!(removed, json!([]));
    let left = db::held_paths::unfinished(1).await.unwrap();
    assert_eq!(left[0].written[0].values["CACHE_PORT"], "5433");
    let stored = idb::get(1).await.unwrap().unwrap().environment;
    assert_eq!(stored["CACHE_PORT"], "5434");
    refresh(&s).await;
    assert_eq!(admitted_to(&s, "data", 5433), [TO]);
    let all = s.bus.agent().unwrap().runs();
    assert_eq!(lets_in(&all, "data", 5434), 0);
}

/// The same with both servers on the source, on one bridge: the line leads to the one that was attached, at its private address, and
/// nothing ever opens the other one.
#[laravel::test(app = late_failing_app::<4>)]
async fn a_translated_line_never_leads_to_another_server_on_the_bridge(app: Application) {
    use super::strict_path_tests::database;
    use orbit_hub_core::firewall::{exposures::refresh, fake};

    let s = state(&app).await;
    with_strict_database(&s).await;
    let agent = s.bus.agent().unwrap().clone();
    agent.keep_firewall("a", fake::Node::default());
    fake::announce_strict(&s, "a").await;
    for (slug, port) in [("stranger", 5432), ("cache", 5433)] {
        database(slug, "a", port, FROM, None).await;
        let server = db::databases::get_server(slug).await.unwrap().unwrap();
        let bridge = Some("10.253.0.1");
        db::databases::set_server_bindings(server.id, FROM, bridge, None, Utc::now())
            .await
            .unwrap();
    }
    store(json!({"CACHE_PORT": "5432"})).await;
    attach_cache::<4>(&s, true).await;
    let (op, runs) = transferred(&s, "bridge-0").await;
    assert_eq!(op.status, db::Status::Succeeded, "{:?}", op.error);
    let (endpoints, set, _) = environment_order(&runs);
    let endpoints = endpoints.as_array().unwrap();
    assert!(endpoints.contains(&json!({"address": FROM, "port": 5433})));
    assert!(!endpoints.contains(&json!({"address": FROM, "port": 5432})));
    assert_eq!(set["CACHE_HOST"], FROM);
    assert!(!set.contains_key("CACHE_PORT"));
    let held = db::held_paths::list().await.unwrap();
    let held: Vec<_> = held.iter().map(|held| held.opening.port).collect();
    assert_eq!(held, [5433]);
    refresh(&s).await;
    assert_eq!(admitted_to(&s, "a", 5433), [TO]);
    assert!(lets_in(&agent.runs(), "a", 5433) > 0);
    assert_eq!(lets_in(&agent.runs(), "a", 5432), 0);
}

/// The stored host and port are written again and lead elsewhere, so the file no longer leads to the server of the failed attachment. A
/// deny there is no reason to stop, and nothing asks for that path. The lines beside them stay on record for the detach.
#[laravel::test(app = late_failing_app::<5>)]
async fn a_restored_endpoint_needs_no_path_to_the_one_it_replaces(app: Application) {
    use super::strict_path_tests::{database, deny_on};
    use orbit_hub_core::firewall::exposures::refresh;

    let s = state(&app).await;
    with_strict_database(&s).await;
    database("cache", "data", 5433, "10.44.0.10", None).await;
    store(json!({"CACHE_HOST": "192.0.2.10", "CACHE_PORT": "6000"})).await;
    attach_cache::<5>(&s, true).await;
    refresh(&s).await;
    assert_eq!(admitted_to(&s, "data", 5433), [FROM]);
    deny_on(&s, "data", "5433", TO).await;

    let (op, runs) = transferred(&s, "restored-0").await;
    assert_eq!(op.status, db::Status::Succeeded, "{:?}", op.error);
    let (endpoints, set, removed) = environment_order(&runs);
    assert_eq!(endpoints, json!([{"address": "10.44.0.10", "port": 5432}]));
    assert_eq!(set["CACHE_HOST"], "192.0.2.10");
    assert_eq!(set["CACHE_PORT"], "6000");
    assert_eq!(removed, json!([]));
    assert_eq!(db::held_paths::list().await.unwrap(), []);
    let left = db::held_paths::unfinished(1).await.unwrap();
    let keys: Vec<_> = left[0].written[0].values.keys().cloned().collect();
    let beside = ["CONNECTION", "DATABASE", "USERNAME", "PASSWORD"];
    assert_eq!(keys, beside.map(|key| format!("CACHE_{key}")));
    refresh(&s).await;
    assert_eq!(admitted_to(&s, "data", 5433), Vec::<String>::new());
    let all = s.bus.agent().unwrap().runs();
    assert_eq!(lets_in(&all, "data", 5433), 0);
    // The detach still finds them.
    let uri = "/api/v1/instances/1/database-connections/cache";
    let body = Some(json!({"prefix": "CACHE"}));
    let (status, res) = call(&s, Method::DELETE, uri, body).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert!(db::held_paths::unfinished(1).await.unwrap().is_empty());
}

/// A WebSocket app of which the first attachment failed late moves along too. The destination's container reaches Reverb at the listener
/// that its node picks, and has the way there. The source loses its own to the former one once the transfer ended.
#[laravel::test(app = late_failing_app::<2>)]
async fn a_moved_file_with_an_unfinished_websocket_app_gets_a_listener(app: Application) {
    use super::strict_path_tests::listener;
    use orbit_hub_core::firewall::{exposures::refresh, fake};

    let s = state(&app).await;
    with_strict_database(&s).await;
    let agent = s.bus.agent().unwrap().clone();
    agent.keep_firewall("other", fake::Node::default());
    fake::announce_strict(&s, "other").await;
    listener("other", "10.44.0.23").await;
    LATE_FAILURE[2].store(true, std::sync::atomic::Ordering::SeqCst);
    let uri = "/api/v1/instances/1/websocket-apps/chat";
    let (status, res) = call(&s, Method::PUT, uri, None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "failed", "{done}");
    listener("data", "10.44.0.10").await;
    refresh(&s).await;
    assert_eq!(admitted_to(&s, "other", 8443), [FROM]);

    let (op, runs) = transferred(&s, "websocket-0").await;
    assert_eq!(op.status, db::Status::Succeeded, "{:?}", op.error);
    let mut runs = runs.iter();
    let order = runs.find(|run| run.kind == action::INSTANCE_CONNECTION_ENVIRONMENT);
    let access = &order.unwrap().params["access"];
    assert_eq!(
        access["hosts"],
        json!([{"address": "10.44.0.10", "name": "reverb.orbit"}])
    );
    let endpoint = json!({"address": "10.44.0.10", "port": 8443});
    assert!(access["endpoints"].as_array().unwrap().contains(&endpoint));
    let left = db::held_paths::unfinished(1).await.unwrap();
    let written = &left[0].written[0];
    assert_eq!(written.listener.as_deref(), Some("10.44.0.10"));
    refresh(&s).await;
    assert_eq!(admitted_to(&s, "other", 8443), Vec::<String>::new());
    assert_eq!(admitted_to(&s, "data", 8443), [TO]);
}

/// Node `data` with strict access, the database `shop` that `id` attaches and `cache` that it does not, and what a late failed first
/// attach of `cache` leaves on each of `sides`.
async fn with_unfinished_cache(s: &TestState, id: i64, sides: &[(db::websockets::Side, &str)]) {
    use super::strict_path_tests::database;
    use orbit_hub_core::firewall::exposures::{Opening, refresh};
    use orbit_hub_core::firewall::fake;
    use orbit_proto::firewall::exposure::{Path, Protocol, Zone};

    prod_node("data", "10.44.0.10", true, s.bus.agent().unwrap()).await;
    let nodes = [("data", 10), ("p1", 21), ("p2", 22), ("w1", 23)];
    for (node, last) in nodes {
        if db::get_node(node).await.unwrap().is_some() {
            let address = format!("10.44.0.{last}");
            db::access::set_address(node, Some(&address)).await.unwrap();
        }
    }
    let agent = s.bus.agent().unwrap();
    agent.keep_firewall("data", fake::Node::default());
    fake::announce_strict(s, "data").await;
    let shop = database("shop", "data", 5432, "10.44.0.10", None).await;
    attach_shop(id, shop).await;
    let cache = database("cache", "data", 5433, "10.44.0.10", None).await;
    let values = json!({"CACHE_HOST": "10.44.0.10", "CACHE_PORT": "5433"});
    let written = sides.iter().map(|(side, _)| db::held_paths::Written {
        side: *side,
        values: values.as_object().unwrap().clone(),
        listener: None,
    });
    let openings = sides.iter().map(|(_, consumer)| Opening {
        node: "data".into(),
        consumer: Some((*consumer).into()),
        service: "database".into(),
        zone: Zone::Wireguard,
        port: 5433,
        protocol: Protocol::Tcp,
        path: Path::Docker,
        at: None,
    });
    let (written, openings): (Vec<_>, Vec<_>) = (written.collect(), openings.collect());
    let attached = Some(db::held_paths::Attached::Database(cache));
    db::held_paths::begin(uuid::Uuid::new_v4(), id, attached, &written, &openings)
        .await
        .unwrap();
    refresh(s).await;
}

async fn move_to_p2(s: &TestState, id: i64) {
    let uri = format!("/api/v1/instances/{id}/transfer");
    let (status, res) = post(s, &uri, Some(json!({"node": "p2"}))).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    let done = finished(s, res["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    orbit_hub_core::firewall::exposures::refresh(s).await;
}

/// The import of a production release writes its whole `.env`, so an unfinished attachment is gone with the move, and so is its path,
/// from both nodes. What is attached stays reachable.
#[laravel::test(app = production_transfer_app)]
async fn a_production_move_ends_what_its_new_file_does_not_have(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap().clone();
    prod_node("p1", "10.44.0.21", true, &agent).await;
    prod_node("p2", "10.44.0.22", true, &agent).await;
    let id = production_on("p1", "shop").await;
    with_unfinished_cache(&s, id, &[(db::websockets::Side::Web, "p1")]).await;
    assert_eq!(admitted_to(&s, "data", 5433), [FROM]);
    move_to_p2(&s, id).await;
    assert_eq!(admitted_to(&s, "data", 5432), [TO]);
    assert_eq!(admitted_to(&s, "data", 5433), Vec::<String>::new());
    assert!(db::held_paths::unfinished(id).await.unwrap().is_empty());
    assert_eq!(db::held_paths::list().await.unwrap(), []);
}

/// The worker of a split Instance keeps its file, so it keeps what is unfinished in that, and its path. The web side keeps neither.
#[laravel::test(app = split_transfer_app)]
async fn a_split_move_keeps_only_what_is_unfinished_on_the_worker(app: Application) {
    use db::websockets::Side;

    const ON_WORKER: &str = "10.44.0.23";
    let s = state(&app).await;
    let (id, _) = split_production(s.bus.agent().unwrap()).await;
    worker_keeps_grants(&s);
    with_unfinished_cache(&s, id, &[(Side::Web, "p1"), (Side::Worker, "w1")]).await;
    assert_eq!(admitted_to(&s, "data", 5433), [FROM, ON_WORKER]);
    move_to_p2(&s, id).await;
    assert_eq!(admitted_to(&s, "data", 5432), [TO, ON_WORKER]);
    assert_eq!(admitted_to(&s, "data", 5433), [ON_WORKER]);
    let left = db::held_paths::unfinished(id).await.unwrap();
    assert_eq!(left.len(), 1);
    let sides: Vec<_> = left[0].written.iter().map(|w| w.side).collect();
    assert_eq!(sides, [Side::Worker]);
    assert_eq!(left[0].written[0].values["CACHE_PORT"], "5433");
}

/// The Instance has the listener on `other` since before the one on `data` came, which comes first by name. The source keeps its way to
/// the one it has until the transfer ends, and the destination has its way to the one it gets before the import.
#[laravel::test(app = transfer_agent_app)]
async fn the_source_keeps_the_listener_that_it_has(app: Application) {
    use super::strict_path_tests::listener;
    use orbit_hub_core::firewall::{exposures::refresh, fake};

    let s = state(&app).await;
    with_strict_database(&s).await;
    let agent = s.bus.agent().unwrap().clone();
    agent.keep_firewall("other", fake::Node::default());
    fake::announce_strict(&s, "other").await;
    listener("other", "10.44.0.23").await;
    let uri = "/api/v1/instances/1/websocket-apps/chat";
    let (status, res) = call(&s, Method::PUT, uri, None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    listener("data", "10.44.0.10").await;
    refresh(&s).await;
    let none = Vec::<String>::new();
    assert_eq!(admitted_to(&s, "other", 8443), [FROM]);
    assert_eq!(admitted_to(&s, "data", 8443), none);

    agent.hold_kind(action::INSTANCE_TRANSFER_IMPORT);
    agent.hold_kind(action::INSTANCE_DESTROY);
    let uri = "/api/v1/instances/1/transfer";
    let (status, res) = post(&s, uri, Some(json!({"node": "b"}))).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    agent.wait_for_held_receipt().await;
    assert_eq!(
        admitted_to(&s, "data", 8443),
        [TO],
        "before the import ends"
    );
    let mut import = agent.runs().into_iter();
    let import = import.rfind(|run| run.kind == action::INSTANCE_TRANSFER_IMPORT);
    assert!(s.bus.release_order(&import.unwrap().order));
    agent.wait_for_held_receipt().await;
    assert_eq!(idb::get(1).await.unwrap().unwrap().node, "b");
    refresh(&s).await;
    assert_eq!(admitted_to(&s, "other", 8443), [FROM], "until it ends");
    assert_eq!(admitted_to(&s, "data", 8443), [TO]);
    s.bus.release_held();
    let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    refresh(&s).await;
    assert_eq!(admitted_to(&s, "other", 8443), none);
    assert_eq!(admitted_to(&s, "data", 8443), [TO]);
    assert_eq!(db::held_paths::list().await.unwrap(), []);
}

/// Has `side` of Instance `id`, on the node `consumer`, lose the answer about a move of its listener from `other` to `data`.
async fn lose_listener(s: &TestState, id: i64, side: db::websockets::Side, consumer: &'static str) {
    use db::websockets::{Binding, bind, doubt_keeping};
    use orbit_hub_core::firewall::exposures::Opening;
    use orbit_proto::firewall::exposure::{Path, Protocol, Zone};

    let [former, next] = ["other", "data"].map(|node| Binding::To(node.into()));
    bind(id, side, &former).await.unwrap();
    let op = operations::record("other", "proof.moves", json!({})).await;
    let moved = operations::run_and_wait(s, op.unwrap(), move |_| async move {
        let ways = ["other", "data"].map(|node| Opening {
            node: node.into(),
            consumer: Some(consumer.into()),
            service: "reverb".into(),
            zone: Zone::Wireguard,
            port: 8443,
            protocol: Protocol::Tcp,
            path: Path::Host,
            at: None,
        });
        doubt_keeping(id, side, &next, &ways).await.unwrap();
        Ok(json!({}))
    });
    assert_eq!(moved.await.unwrap().status, db::Status::Succeeded);
}

/// `other` at `address` and `data` both serve Reverb with strict access, and Instance `id` has the app.
async fn with_two_listeners(s: &TestState, id: i64, address: &str) {
    use super::strict_path_tests::listener;
    use orbit_hub_core::firewall::fake;

    s.bus
        .agent()
        .unwrap()
        .keep_firewall("other", fake::Node::default());
    fake::announce_strict(s, "other").await;
    for (node, address) in [("other", address), ("data", "10.44.0.10")] {
        listener(node, address).await;
    }
    let chat = db::websockets::get("chat").await.unwrap().unwrap();
    db::websockets::set_target(id, chat.id, Utc::now())
        .await
        .unwrap();
}

/// Nobody knows which of two listeners the Instance has when it moves. The source keeps its way to both until the transfer ended. The
/// new container surely has the one that it was given, so nothing is in doubt any more.
#[laravel::test(app = transfer_agent_app)]
async fn a_move_ends_the_doubt_about_a_listener_and_keeps_both_until_then(app: Application) {
    use orbit_hub_core::firewall::exposures::refresh;

    let s = state(&app).await;
    with_strict_database(&s).await;
    with_two_listeners(&s, 1, "10.44.0.23").await;
    lose_listener(&s, 1, db::websockets::Side::Web, "a").await;
    refresh(&s).await;
    let admits = || ["other", "data"].map(|node| admitted_to(&s, node, 8443));
    let who = |other: &[&str], data: &[&str]| {
        [other, data].map(|list| list.iter().map(ToString::to_string).collect::<Vec<_>>())
    };
    assert_eq!(admits(), who(&[FROM], &[FROM]));

    let agent = s.bus.agent().unwrap().clone();
    agent.hold_kind(action::INSTANCE_DESTROY);
    let uri = "/api/v1/instances/1/transfer";
    let (status, res) = post(&s, uri, Some(json!({"node": "b"}))).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    agent.wait_for_held_receipt().await;
    assert_eq!(idb::get(1).await.unwrap().unwrap().node, "b");
    refresh(&s).await;
    assert_eq!(admits(), who(&[FROM], &[FROM, TO]), "until it ends");
    let unresolved = db::websockets::unresolved_listeners().await.unwrap();
    assert_eq!(unresolved, []);
    s.bus.release_held();
    let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    refresh(&s).await;
    assert_eq!(admits(), who(&[], &[TO]));
    assert_eq!(db::held_paths::list().await.unwrap(), []);
}

/// Both sides of a split Instance are in doubt when its web side moves. That settles the web side alone: the worker keeps its container,
/// and its ways to both listeners.
#[laravel::test(app = split_transfer_app)]
async fn a_split_move_keeps_the_doubt_about_the_listener_of_its_worker(app: Application) {
    use db::websockets::Side;
    use orbit_hub_core::firewall::exposures::refresh;

    const ON_WORKER: &str = "10.44.0.23";
    let s = state(&app).await;
    let (id, _) = split_production(s.bus.agent().unwrap()).await;
    worker_keeps_grants(&s);
    with_unfinished_cache(&s, id, &[]).await;
    prod_node("other", "10.44.0.25", true, s.bus.agent().unwrap()).await;
    db::access::set_address("other", Some("10.44.0.25"))
        .await
        .unwrap();
    with_two_listeners(&s, id, "10.44.0.25").await;
    lose_listener(&s, id, Side::Web, "p1").await;
    lose_listener(&s, id, Side::Worker, "w1").await;
    refresh(&s).await;
    for node in ["other", "data"] {
        assert_eq!(admitted_to(&s, node, 8443), [FROM, ON_WORKER], "{node}");
    }
    move_to_p2(&s, id).await;
    assert_eq!(admitted_to(&s, "other", 8443), [ON_WORKER]);
    assert_eq!(admitted_to(&s, "data", 8443), [TO, ON_WORKER]);
    let unresolved = db::websockets::unresolved_listeners().await.unwrap();
    let sides = unresolved
        .iter()
        .map(|side| (side.side.as_str(), side.consumer.as_str()));
    assert_eq!(sides.collect::<Vec<_>>(), [("worker", "w1")]);
    let kept = db::held_paths::list().await.unwrap();
    let kept: Vec<_> = kept
        .iter()
        .map(|held| (held.opening.node.as_str(), held.side))
        .collect();
    assert_eq!(
        kept,
        [("other", Some(Side::Worker)), ("data", Some(Side::Worker))]
    );
}

/// A split production transfer moves only the web release: the retained worker is checked, trusts the destination,
/// quiesces before the export, rebinds its services to the destination (same ports) before the import, and restores its
/// work after the destination publishes the Routes. The import carries no Processes or Schedules; the worker's
/// Processes and Schedules stay on `worker_node`, and no `old` remains for a paired rollback.
#[laravel::test(app = split_transfer_app)]
async fn a_split_production_transfer_moves_only_the_web_release(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap().clone();
    let (id, worker_process) = split_production(&agent).await;
    worker_keeps_grants(&s);

    let (status, res) = post(
        &s,
        &format!("/api/v1/instances/{id}/transfer"),
        Some(json!({"node": "p2"})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    assert_eq!(res["data"]["input"]["worker_node"], "w1");
    super::tests::settle(&s, &res["data"]).await;
    let op = db::get_operation(res["data"]["id"].as_str().unwrap().parse().unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(op.status, db::Status::Succeeded, "{:?}", op.error);
    let result = op.result.clone().unwrap();
    assert_eq!(result["worker_node"], "w1");

    let orders = orders_of(&agent, &op);
    let any = |_: &Value| true;
    let phase = |want: &'static str| move |p: &Value| p["phase"] == want;
    let read = position(&orders, "w1", action::INSTANCE_RELEASE_READ, any);
    let identity = position(&orders, "w1", action::INCUS_PEER_CLIENT_IDENTITY, any);
    let trust = position(&orders, "p2", action::INCUS_PEER_TRUST_ENSURE, any);
    let cutover = action::INSTANCE_SPLIT_WORKER_CUTOVER;
    let quiesce = position(&orders, "w1", cutover, |p| {
        p["phase"] == "quiesce_previous" && p.get("exposed_services").is_none()
    });
    let export = position(&orders, "p1", action::INSTANCE_TRANSFER_EXPORT, any);
    let rebind = position(&orders, "w1", cutover, |p| {
        p["phase"] == "quiesce_previous" && p.get("exposed_services").is_some()
    });
    let import = position(&orders, "p2", action::INSTANCE_TRANSFER_IMPORT, any);
    let publish = position(&orders, "p2", action::ROUTE_CADDY_CONVERGE, any);
    let withdraw = position(&orders, "p1", action::ROUTE_CADDY_CONVERGE, any);
    let restore = position(&orders, "w1", cutover, phase("restore_quiesced"));
    // The destination serves: its grants become permanent, and the source's end.
    let settle = position(&orders, "w1", cutover, phase("settle_grants"));
    let settled = json!({
        "phase": "settle_grants", "instance_id": id, "live": LIVE, "web_peer": DEST_LAN,
    });
    assert_eq!(orders[settle].2, settled);
    assert!(restore < settle, "{orders:?}");
    let destroy = position(&orders, "p1", action::INSTANCE_DESTROY, any);
    assert!(
        read < identity
            && identity < trust
            && trust < quiesce
            && quiesce < export
            && export < rebind
            && rebind < import
            && import < publish
            && publish < withdraw
            && withdraw < restore
            && restore < destroy,
        "{orders:?}"
    );
    // Nothing leaves, is imported on or is destroyed on the worker; the source restores nothing.
    for (n, k, _) in &orders {
        assert!(
            !(n == "w1"
                && [
                    action::INSTANCE_TRANSFER_EXPORT,
                    action::INSTANCE_TRANSFER_IMPORT,
                    action::INSTANCE_DESTROY
                ]
                .contains(&k.as_str())),
            "{orders:?}"
        );
        assert_ne!(k, action::INSTANCE_TRANSFER_RESTORE, "{orders:?}");
    }
    assert_eq!(orders[quiesce].2["transfer"], orders[export].2["transfer"]);
    assert_eq!(orders[quiesce].2["commit"], LIVE);
    assert_eq!(orders[export].2["split_web"], true);
    assert_eq!(
        orders[trust].2["peer_source_ip"],
        WORKER_LAN.to_string(),
        "the destination trusts the worker"
    );
    // The worker keeps its port and admits only the destination.
    let rebound = &orders[rebind].2["exposed_services"];
    assert_eq!(rebound, &json!([worker_ssr(DEST_LAN)]));
    assert_eq!(orders[restore].2["exposed_services"], *rebound);
    let import = &orders[import].2;
    assert_eq!(import["split_web"], true);
    assert_eq!(import["processes"], json!([]));
    assert_eq!(import["schedules"], json!([]));
    let env = import["environment"].as_str().unwrap();
    assert!(
        env.contains(&format!("worker-{id}.")) && env.contains(":20002"),
        "{env}"
    );
    let access = import["access"].to_string();
    assert!(
        access.contains(&WORKER_LAN.to_string()) && access.contains("20002"),
        "{access}"
    );

    let moved = idb::get(id).await.unwrap().unwrap();
    assert_eq!(moved.node, "p2");
    assert_eq!(moved.worker_node.as_deref(), Some("w1"));
    assert_eq!(moved.release_live.as_deref(), Some(LIVE));
    assert_eq!(moved.release_old, None, "no old release for either half");
    assert_eq!(moved.address.as_deref(), Some("10.253.1.9"));
    assert!(
        rdb::for_instance(id)
            .await
            .unwrap()
            .iter()
            .all(|r| r.node == "p2")
    );
    let process = db::processes::get_process(worker_process)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(process.node, "w1");
    let schedules = db::schedules::for_instance(id).await.unwrap();
    assert!(!schedules.is_empty());
    assert!(schedules.iter().all(|s| s.node.is_none()), "{schedules:?}");
}

/// A split transfer that fails before cutover destroys the destination's import, restarts the source web release,
/// then binds the worker's services to the source again and restores the worker's quiesced work: everything stays.
#[laravel::test(app = split_transfer_app)]
async fn a_failed_split_production_transfer_restores_the_source_and_the_worker(app: Application) {
    use crate::operations::transfer::{Plan, Production, TRANSFER, transfer};

    let s = state(&app).await;
    let agent = s.bus.agent().unwrap().clone();
    let (id, worker_process) = split_production(&agent).await;
    worker_keeps_grants(&s);
    let plan = Plan {
        instance_id: id,
        source: "p1".into(),
        destination: "p2".into(),
        transfer: "fail-import-split-1".into(),
        container: "instance-1-111111111111".into(),
        address: "10.253.0.9".into(),
        conn_from: None,
        conn_to: None,
        production: Some(Production {
            commit: LIVE.into(),
            artifact: artifact(),
            worker_node: Some("w1".into()),
        }),
    };
    let op = operations::record("p1", TRANSFER, plan.input())
        .await
        .unwrap();
    operations::run(&s, op.clone(), move |st| transfer(st, plan));
    super::tests::settle(&s, &json!({"id": op.id.to_string()})).await;
    let done = db::get_operation(op.id).await.unwrap().unwrap();
    assert_eq!(done.status, db::Status::Failed);
    assert_eq!(done.error_code.as_deref(), Some("deployment.not_ready"));

    let orders = orders_of(&agent, &done);
    let any = |_: &Value| true;
    let import = position(&orders, "p2", action::INSTANCE_TRANSFER_IMPORT, any);
    let destroy = position(&orders, "p2", action::INSTANCE_DESTROY, any);
    let source = position(&orders, "p1", action::INSTANCE_TRANSFER_RESTORE, any);
    let worker = position(&orders, "w1", action::INSTANCE_SPLIT_WORKER_CUTOVER, |p| {
        p["phase"] == "restore_quiesced"
    });
    assert!(
        import < destroy && destroy < source && source < worker,
        "{orders:?}"
    );
    assert_eq!(
        orders[worker].2["exposed_services"],
        json!([worker_ssr(SRC_LAN)]),
        "the worker admits the source web node again"
    );
    assert_eq!(orders[worker].2["transfer"], "fail-import-split-1");
    let settle = position(&orders, "w1", action::INSTANCE_SPLIT_WORKER_CUTOVER, |p| {
        p["phase"] == "settle_grants"
    });
    assert!(worker < settle, "{orders:?}");
    assert_eq!(
        orders[settle].2["web_peer"],
        json!(SRC_LAN),
        "the source still serves"
    );
    assert!(
        orders
            .iter()
            .all(|(n, k, _)| !(n == "w1" && k == action::INSTANCE_DESTROY)),
        "{orders:?}"
    );
    let kept = idb::get(id).await.unwrap().unwrap();
    assert_eq!(kept.node, "p1");
    assert_eq!(kept.worker_node.as_deref(), Some("w1"));
    assert_eq!(kept.release_old.as_deref(), Some(OLD));
    let process = db::processes::get_process(worker_process)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(process.node, "w1");
}

/// After cutover a split transfer only goes forward: a refused worker restore is tried again with a fresh order, and
/// the source web release is never restored.
#[laravel::test(app = split_transfer_app)]
async fn a_split_production_transfer_rolls_the_worker_restore_forward(app: Application) {
    use crate::operations::transfer::{Plan, Production, TRANSFER, transfer};

    let s = state(&app).await;
    let agent = s.bus.agent().unwrap().clone();
    let (id, _) = split_production(&agent).await;
    worker_keeps_grants(&s);
    let plan = Plan {
        instance_id: id,
        source: "p1".into(),
        destination: "p2".into(),
        transfer: "fail-restore-split-1".into(),
        container: "instance-1-111111111111".into(),
        address: "10.253.0.9".into(),
        conn_from: None,
        conn_to: None,
        production: Some(Production {
            commit: LIVE.into(),
            artifact: artifact(),
            worker_node: Some("w1".into()),
        }),
    };
    let op = operations::record("p1", TRANSFER, plan.input())
        .await
        .unwrap();
    operations::run(&s, op.clone(), move |st| transfer(st, plan));
    super::tests::settle(&s, &json!({"id": op.id.to_string()})).await;
    let done = db::get_operation(op.id).await.unwrap().unwrap();
    assert_eq!(done.status, db::Status::Succeeded, "{:?}", done.error);

    let orders = orders_of(&agent, &done);
    let restores = orders
        .iter()
        .filter(|(n, k, p)| {
            n == "w1"
                && k == action::INSTANCE_SPLIT_WORKER_CUTOVER
                && p["phase"] == "restore_quiesced"
        })
        .count();
    assert_eq!(restores, 2, "{orders:?}");
    assert!(
        orders
            .iter()
            .all(|(_, k, _)| k != action::INSTANCE_TRANSFER_RESTORE),
        "{orders:?}"
    );
    let moved = idb::get(id).await.unwrap().unwrap();
    assert_eq!(moved.node, "p2");
    assert_eq!(moved.worker_node.as_deref(), Some("w1"));
}

/// A Project schedule whose calendar systemd refuses fails the create. Disabling it, or taking the environment from it,
/// lets a retry of the same Instance complete with the other Schedules.
#[laravel::test(app = default_auto_sleep_app)]
async fn a_create_retry_drops_the_schedule_whose_template_was_disabled(app: Application) {
    use db::schedules::{self as sdb, desired};
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    dev_node("dev", "10.9.0.5", true).await;
    db::record_seal_key("dev", &agent.seal_key("dev"))
        .await
        .unwrap();
    for (slug, retire) in [
        ("disabled", json!({"enabled": false})),
        ("rescoped", json!({"environments": ["production"]})),
    ] {
        let (status, res) = post(
            &s,
            "/api/v1/projects",
            Some(json!({
                "slug": slug, "type": "laravel-package", "root": ".", "default_branch": "main",
                "repository_url": format!("https://github.com/acme/{slug}.git"),
            })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{res}");
        let url = format!("/api/v1/projects/{slug}/schedules");
        let template = |name: &str, calendar: &str| {
            json!({"name": name, "environments": ["development"],
                "spec": {"command": "true", "calendar": calendar, "timeout_seconds": 60}})
        };
        for (name, calendar) in [("broken", "not-a-calendar"), ("good", "daily")] {
            let (status, res) = post(&s, &url, Some(template(name, calendar))).await;
            assert_eq!(status, StatusCode::CREATED, "{res}");
        }
        let create = async || {
            let (status, res) = post(
                &s,
                "/api/v1/instances",
                Some(json!({"project": slug, "node": "dev", "name": "default"})),
            )
            .await;
            assert_eq!(status, StatusCode::ACCEPTED, "{res}");
            let id = res["data"]["input"]["instance_id"].as_i64().unwrap();
            let done = crate::api::tests::finished(&s, res["data"]["id"].as_str().unwrap()).await;
            (id, done)
        };

        let (id, failed) = create().await;
        assert_eq!(failed["status"], "failed", "{failed}");
        assert_eq!(failed["error_code"], "schedule.calendar_invalid");
        let copies = sdb::for_instance(id).await.unwrap();
        assert_eq!(copies.len(), 2);
        let good = copies.iter().find(|s| s.name == "good").unwrap();
        // A Schedule of the Instance itself has no template.
        let own = sdb::Schedule {
            id: uuid::Uuid::new_v4().to_string(),
            name: "own".into(),
            project_schedule_id: None,
            ..good.clone()
        };
        sdb::save(&own).await.unwrap();

        let mut changed = template("broken", "not-a-calendar");
        for (field, value) in retire.as_object().unwrap() {
            changed[field] = value.clone();
        }
        let (status, res) = call(&s, Method::PUT, &format!("{url}/broken"), Some(changed)).await;
        assert_eq!(status, StatusCode::OK, "{res}");
        let (again, done) = create().await;
        assert_eq!(again, id, "the retry keeps the Instance");
        assert_eq!(done["status"], "succeeded", "{done}");

        let install = agent
            .runs()
            .into_iter()
            .rfind(|run| run.kind == action::SCHEDULE_INSTALL_INSTANCE_DEFINITIONS)
            .unwrap();
        let sent: Vec<_> = install.params["schedules"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["schedule_id"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(sent, [good.id.clone(), own.id.clone()], "{slug}");
        let kept = sdb::for_instance(id).await.unwrap();
        let ids: Vec<_> = kept.iter().map(|s| s.id.clone()).collect();
        assert_eq!(ids, sent, "{slug}");
        assert!(kept.iter().all(|s| {
            s.status == sdb::status::ACTIVE && s.desired_timer_state == desired::DISABLED
        }));
    }
}

/// A split transfer that a restarted Hub goes on with had sent no export while its worker's quiesce is not recorded: without
/// a path it is refused before that quiesce, also when its job ran before.
#[laravel::test(app = split_transfer_app)]
async fn a_resumed_split_transfer_without_a_path_quiesces_no_worker(app: Application) {
    use crate::operations::transfer::{Plan, Production, TRANSFER};

    let s = state(&app).await;
    let agent = s.bus.agent().unwrap().clone();
    let (id, _) = split_production(&agent).await;
    worker_keeps_grants(&s);
    crate::bulk::test_ready(&s, &["p1", "p2"]).await;
    without_private_address(&["p1"]).await;
    for (n, queued) in [true, false].into_iter().enumerate() {
        let plan = Plan {
            instance_id: id,
            source: "p1".into(),
            destination: "p2".into(),
            transfer: format!("pathless-{n}"),
            container: "instance-1-111111111111".into(),
            address: "10.253.0.9".into(),
            conn_from: None,
            conn_to: None,
            production: Some(Production {
                commit: LIVE.into(),
                artifact: artifact(),
                worker_node: Some("w1".into()),
            }),
        };
        let op = if queued {
            operations::record_waiting("p1", TRANSFER, plan.input()).await
        } else {
            operations::record("p1", TRANSFER, plan.input()).await
        }
        .unwrap();
        operations::resume(&s, |s, op| operations::resumable(s, op).map(Into::into))
            .await
            .unwrap();
        let done = finished(&s, &op.id.to_string()).await;
        assert_eq!(done["error_code"], crate::bulk::NO_PATH, "{done}");
        let orders = orders_of(&agent, &op);
        assert!(
            !orders.iter().any(|(node, kind, _)| {
                node == "w1" || kind == action::INSTANCE_TRANSFER_EXPORT
            }),
            "{orders:?}"
        );
    }
}

/// Gives the online node `name` strict access and an agent that keeps its firewall, which holds what the records give it by now.
async fn make_strict(s: &TestState, name: &str) {
    use orbit_hub_core::firewall::{exposures::refresh, fake};

    let agent = s.bus.agent().unwrap();
    // Only an enrolled node confirms a snapshot.
    db::set_nats_key(name, &format!("synthetic-{name}"))
        .await
        .unwrap();
    db::record_seal_key(name, &agent.seal_key(name))
        .await
        .unwrap();
    agent.keep_firewall(name, fake::Node::default());
    fake::announce_strict(s, name).await;
    crate::presence::test_come_online(s, name, Utc::now())
        .await
        .unwrap();
    refresh(s).await;
}

/// Whether `node` opens anything to the internet now.
async fn is_public(s: &TestState, node: &str) -> bool {
    orbit_hub_core::firewall::exposures::refresh(s).await;
    let held = s.bus.agent().unwrap().firewall(node, |f| f.held.clone());
    let mut exposures = held.unwrap().exposures.into_iter();
    exposures.any(|e| e.zone == orbit_proto::firewall::exposure::Zone::Wan)
}

/// Every site that the Caddy of `node` was sent.
fn sites_sent(agent: &Agent, node: &str) -> Vec<String> {
    let runs = agent.runs().into_iter();
    let sent = runs.filter(|r| r.node == node && r.kind == action::ROUTE_CADDY_CONVERGE);
    sent.flat_map(|r| r.params["sites"].as_array().cloned().unwrap())
        .map(|site| site["domain"].as_str().unwrap().to_owned())
        .collect()
}

/// HTTP/3 stays closed on `node`: an operator denies its port over UDP.
async fn deny_http3(node: &str) -> i64 {
    let rule = db::firewall::NewRule {
        node,
        action: "deny",
        port: "443",
        protocol: "udp",
        source: "any",
        label: None,
    };
    let id = db::firewall::insert(&rule, Utc::now()).await.unwrap();
    db::sql("UPDATE firewall_rules SET status = 'active', held = 1 WHERE id = ?1")
        .unwrap()
        .bind(id)
        .statement()
        .await
        .unwrap();
    id
}

/// Sends one create or clone on strict `node` with `domain` and answers its Operation and the Route.
async fn publishes(s: &TestState, uri: &str, body: Value) -> (Value, rdb::Route) {
    let domain = body["domain"].as_str().unwrap().to_owned();
    let (status, res) = post(s, uri, Some(body)).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    let done = finished(s, res["data"]["id"].as_str().unwrap()).await;
    (done, rdb::by_domain(&domain).await.unwrap().unwrap())
}

fn path_not_open(done: &Value) {
    assert_eq!(done["error_code"], "firewall.path_not_open", "{done}");
    let error = done["error"].as_str().unwrap();
    assert!(error.contains("denies 443/udp"), "{error}");
}

/// A new Instance with a public domain goes live only once its strict node lets everyone in, over UDP too. One with a private
/// domain opens nothing to the internet.
#[laravel::test(app = default_auto_sleep_app)]
async fn a_create_with_a_public_domain_waits_for_the_web_ports(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    dev_node("dev", "10.9.0.5", true).await;
    make_strict(&s, "dev").await;
    let uri = "/api/v1/instances";
    let body = async |slug: &str, domain: &str| {
        let project = json!({"slug": slug, "type": "laravel-app", "default_branch": "main",
            "repository_url": format!("https://github.com/acme/{slug}.git"), "root": "public"});
        let (status, res) = post(&s, "/api/v1/projects", Some(project)).await;
        assert_eq!(status, StatusCode::CREATED, "{res}");
        json!({"project": slug, "node": "dev", "name": "default", "domain": domain})
    };
    let deny = deny_http3("dev").await;
    let private = body("inside", "inside.orbit").await;
    let (done, route) = publishes(&s, uri, private).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!((&*route.publication, &*route.status), ("private", "active"));
    assert!(!is_public(&s, "dev").await);

    let public = body("shop", "shop.example.test").await;
    let (done, route) = publishes(&s, uri, public.clone()).await;
    path_not_open(&done);
    assert_eq!(db::held_paths::list().await.unwrap(), []);
    assert_eq!((&*route.publication, &*route.status), ("public", "failed"));
    assert!(!sites_sent(agent, "dev").contains(&"shop.example.test".to_owned()));
    assert!(!is_public(&s, "dev").await);

    db::firewall::delete(deny).await.unwrap();
    let (done, route) = publishes(&s, uri, public).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(route.status, "active");
    assert!(sites_sent(agent, "dev").contains(&"shop.example.test".to_owned()));
    assert!(is_public(&s, "dev").await);
}

/// The same for the production Instance of a clone.
#[laravel::test(app = clone_hold_app)]
async fn a_clone_with_a_public_domain_waits_for_the_web_ports(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    dev_node("dev", "10.9.0.5", true).await;
    db::record_seal_key("dev", &agent.seal_key("dev"))
        .await
        .unwrap();
    let now = Utc::now();
    for (node, host) in [
        ("one", "10.9.0.6"),
        ("two", "10.9.0.7"),
        ("three", "10.9.0.8"),
    ] {
        db::insert_node(node, host, &["app-prod".into()], now)
            .await
            .unwrap();
        db::set_role(node, "app-prod", "active", now).await.unwrap();
        make_strict(&s, node).await;
        if node != "three" {
            deny_http3(node).await;
        }
    }
    let id = instance_on("dev", "shop", "laravel-app", "active").await;
    idb::set_container(id, "instance-1", "10.240.0.2", "main", "abc", now)
        .await
        .unwrap();
    let uri = format!("/api/v1/instances/{id}/clone");
    let clone = async |node: &str, domain: &str| {
        let body = json!({"node": node, "name": format!("live-{node}"), "domain": domain});
        publishes(&s, &uri, body).await
    };
    let (done, route) = clone("one", "shop.orbit").await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!((&*route.publication, &*route.status), ("private", "active"));
    assert!(!is_public(&s, "one").await);

    let (done, route) = clone("two", "two.example.test").await;
    path_not_open(&done);
    assert_eq!(db::held_paths::list().await.unwrap(), []);
    assert_eq!((&*route.publication, &*route.status), ("public", "failed"));
    assert_eq!(sites_sent(agent, "two"), [""; 0]);
    assert!(!is_public(&s, "two").await);

    let (done, route) = clone("three", "three.example.test").await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(route.status, "active");
    assert_eq!(sites_sent(agent, "three"), ["three.example.test"]);
    assert!(is_public(&s, "three").await);
}

#[path = "transfer_switch_tests.rs"]
mod switch_order;
