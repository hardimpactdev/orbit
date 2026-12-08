//! Sleep, wake, runtime activation, transfer, rename and logs against an in-memory database. NATS is not running, so
//! node contact is tested through the offline paths; the end-to-end run covers the agent paths.

use axum::http::{Method, StatusCode};
use chrono::Utc;
use laravel::{Application, testing::MakesHttpRequests};
use orbit_proto::action;
use serde_json::{Value, json};

use super::tests::instance_on;
use crate::api::tests::{TestState, call, state};
use crate::bus::{
    Bus,
    fake::{Agent, old_agent},
};
use crate::db::{self, instances as idb, routes as rdb};
use crate::operations;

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
        db::record_heartbeat(name, "0.1.0", Utc::now())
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

#[laravel::test(app = crate::app::testing)]
async fn only_the_instances_own_node_activates_it_without_a_token(app: Application) {
    let s = state(&app).await;
    dev_node("dev", "10.9.0.5", false).await;
    let id = instance_on("dev", "shop", "laravel-app", "active").await;
    let uri = format!("/api/v1/runtime-activations/app-instance/{id}");

    let res = s
        .app
        .request(Method::GET, &uri)
        .with_ip([10, 9, 0, 6])
        .await;
    assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(res.text().contains("own node"), "{}", res.text());
    assert_eq!(res.headers()["content-type"], "text/plain; charset=UTF-8");

    // The node itself reaches the wake, which fails here: the node is offline.
    let res = s
        .app
        .request(Method::GET, &uri)
        .with_ip([10, 9, 0, 5])
        .await;
    assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(res.text().contains("The wake failed"), "{}", res.text());

    let res = s
        .app
        .request(Method::GET, "/api/v1/runtime-activations/app-instance/99")
        .with_ip([10, 9, 0, 5])
        .await;
    assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE);
}

/// A Gateway whose visits wait 300 ms for other lifecycle work instead of Orbit's 30 s.
fn short_hold() -> Application {
    crate::app::testing_with(|s| s.process_admission_wait = std::time::Duration::from_millis(300))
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

/// Orbit's `InstanceWake::activate`: a visit admits an `instance.wake` Operation, so it never wakes the container beside a
/// transfer, sleep, deploy or other lifecycle Operation; it waits for that Operation and then answers busy.
#[laravel::test(app = short_hold)]
async fn a_visit_waits_for_lifecycle_work_and_records_its_wake(app: Application) {
    let s = state(&app).await;
    dev_node("dev", "10.9.0.5", false).await;
    let id = instance_on("dev", "shop", "laravel-app", "active").await;
    let uri = format!("/api/v1/runtime-activations/app-instance/{id}");
    let visit = || s.app.request(Method::GET, &uri).with_ip([10, 9, 0, 5]);

    let transfer = operations::record("dev", "instance.transfer", json!({"instance_id": id}))
        .await
        .unwrap();
    let res = visit().await;
    assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(
        res.text().contains("busy with other work"),
        "{}",
        res.text()
    );
    assert!(operations_of("instance.wake").await.is_empty());

    // A sleep that ends within the visit's wait, with the Instance asleep: the visit then records its own wake.
    let mut done = transfer.clone();
    done.status = db::Status::Failed;
    done.finished_at = Some(Utc::now());
    db::finish_operation(&done).await.unwrap();
    let sleep = operations::record("dev", "instance.sleep", json!({"instance_id": id}))
        .await
        .unwrap();
    idb::set_power(id, "asleep", Utc::now()).await.unwrap();
    let ended = laravel::task::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let mut done = sleep;
        done.status = db::Status::Succeeded;
        done.finished_at = Some(Utc::now());
        db::finish_operation(&done).await.unwrap();
    });
    let res = visit().await;
    ended.await.unwrap();
    // The node is offline: the recorded wake fails, and the visit says so.
    assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(res.text().contains("The wake failed"), "{}", res.text());
    let wakes = operations_of("instance.wake").await;
    assert_eq!(wakes.len(), 1);
    assert_eq!(wakes[0].status, db::Status::Failed);

    // A wake that another visit started and that ends with the Instance awake lets the waiting visit through.
    let other = operations::record("dev", "instance.wake", json!({"instance_id": id}))
        .await
        .unwrap();
    let ended = laravel::task::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        idb::set_power(id, "awake", Utc::now()).await.unwrap();
        let mut done = other;
        done.status = db::Status::Succeeded;
        done.finished_at = Some(Utc::now());
        db::finish_operation(&done).await.unwrap();
    });
    let res = visit().await;
    ended.await.unwrap();
    assert_eq!(res.status(), StatusCode::NO_CONTENT, "{}", res.text());
    assert_eq!(operations_of("instance.wake").await.len(), 2);
}

#[laravel::test(app = crate::app::testing)]
async fn transfer_admits_a_distinct_online_app_dev_node(app: Application) {
    let s = state(&app).await;
    dev_node("a", "10.9.0.5", true).await;
    dev_node("b", "10.9.0.6", true).await;
    dev_node("off", "10.9.0.7", false).await;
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
    // One transfer at a time.
    let (status, res) = post(&s, &uri, Some(json!({"node": "b"}))).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(code(&res), "instance.lifecycle_busy");
}

/// The destination rewrites the web server's files with `web`, which an agent from before it refuses: a transfer of a
/// web Project to such a node is refused before anything moves.
#[laravel::test(app = transfer_agent_app)]
async fn a_web_transfer_to_an_old_agent_is_refused(app: Application) {
    let s = state(&app).await;
    s.bus.agent().unwrap().as_old_agent();
    dev_node("a", "10.9.0.5", true).await;
    dev_node("b", "10.9.0.6", true).await;
    let id = instance_on("a", "shop", "laravel-app", "active").await;
    let (status, res) = post(
        &s,
        &format!("/api/v1/instances/{id}/transfer"),
        Some(json!({"node": "b"})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{res}");
    assert_eq!(code(&res), "node.agent_outdated");
    assert!(operations_of("instance.transfer").await.is_empty());
}

/// The export moves through both nodes' buckets, which an agent from before them cannot use: a transfer with such an
/// agent on either node is refused before anything moves.
#[laravel::test(app = transfer_agent_app)]
async fn a_transfer_with_an_old_agent_is_refused_for_the_object_buckets(app: Application) {
    let s = state(&app).await;
    s.bus.agent().unwrap().as_old_agent();
    dev_node("a", "10.9.0.5", true).await;
    dev_node("b", "10.9.0.6", true).await;
    let id = instance_on("a", "shop", "laravel-app", "active").await;
    let (status, res) = post(
        &s,
        &format!("/api/v1/instances/{id}/transfer"),
        Some(json!({"node": "b"})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{res}");
    assert_eq!(code(&res), "node.agent_outdated");
    assert!(
        res.to_string()
            .contains(orbit_proto::feature::OBJECT_NODE_BUCKETS),
        "{res}"
    );
    assert!(operations_of("instance.transfer").await.is_empty());
    // An old agent refuses the export's `bucket`.
    assert!(
        crate::bus::fake::old_agent::refusal(
            action::INSTANCE_TRANSFER_EXPORT,
            &json!({"instance_id": 1, "transfer": "t", "bucket": "orbit-out-a"})
        )
        .is_some()
    );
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

fn transfer_agent_app() -> Application {
    crate::app::testing_with(|s| {
        let agent = Agent::new(|kind, _params| match kind {
            action::INSTANCE_TRANSFER_EXPORT => {
                Ok(json!({"transfer": "t", "sha256": "a".repeat(64), "bytes": 1024}))
            }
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
/// re-renders `.env` and network access (database endpoints, websocket listener hosts and CA trust) for the destination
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

    // Without any confirmed websocket listener, transfer is refused at admission (`websocket.registry_pending`).
    let (status, res) = post(
        &s,
        &format!("/api/v1/instances/{id}/transfer"),
        Some(json!({"node": "b"})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{res}");
    assert_eq!(code(&res), "websocket.registry_pending");

    for n in ["a", "b"] {
        db::set_role(n, "websocket", "active", now).await.unwrap();
    }
    db::websockets::record_node(&db::websockets::NodeRecord {
        node: "a".into(),
        epoch: ws_version.epoch.clone(),
        revision: ws_version.revision,
        address: "10.0.0.5".into(),
        bridge_address: Some("10.253.0.1".into()),
        certificate: "-----BEGIN CERTIFICATE-----\nCERT-A\n-----END CERTIFICATE-----\n".into(),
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
        certificate: "-----BEGIN CERTIFICATE-----\nCERT-B\n-----END CERTIFICATE-----\n".into(),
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
    // The export goes into the source's out-bucket; the Gateway hands it to the destination's in-bucket, which the
    // destination reads through the relay, and drops it there once imported.
    let p = &s.subject_prefix;
    let export_at = kinds
        .iter()
        .position(|x| *x == ("a", action::INSTANCE_TRANSFER_EXPORT))
        .unwrap();
    assert_eq!(runs[export_at].params["bucket"], format!("{p}-out-a"));
    assert!(runs[import_at].params.get("bucket").is_none());
    let transfer = runs[export_at].params["transfer"].as_str().unwrap();
    assert_eq!(
        agent.object_moves(),
        vec![
            format!("{p}-out-a -> {p}-in-b: {transfer}"),
            format!("{p}-in-b -> deleted: {transfer}"),
        ]
    );
    // The wake on the destination keeps the address the import reported, not the source's.
    assert_eq!(runs[wake_at].params["address"], "10.253.1.20");
    // The destination writes its own gateway into FrankenPHP's configuration: the import names the web folders.
    assert_eq!(
        runs[import_at].params["web"],
        json!({"root": "/srv/workspace/public", "application": "/srv/workspace"}),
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
    assert_eq!(
        env_run.params["access"]["trust"][0]["certificate"],
        "-----BEGIN CERTIFICATE-----\nCERT-B\n-----END CERTIFICATE-----\n"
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
async fn rename_moves_the_own_route_to_the_new_domain(app: Application) {
    let s = state(&app).await;
    dev_node("dev", "10.9.0.5", true).await;
    let id = instance_on("dev", "shop", "laravel-app", "active").await;
    db::sql("UPDATE instances SET domain = 'shop.orbit' WHERE id = ?1")
        .unwrap()
        .bind(id)
        .update()
        .await
        .unwrap();
    let new = |domain: &str| rdb::NewRoute {
        domain: domain.into(),
        publication: "private".into(),
        node: "dev".into(),
        instance_id: Some(id),
        web_root: None,
        upstream: None,
    };
    let own = rdb::insert(&new("shop.orbit"), Utc::now())
        .await
        .unwrap()
        .unwrap();
    rdb::set_status(own, "active", Utc::now()).await.unwrap();
    rdb::insert(&new("taken.orbit"), Utc::now()).await.unwrap();
    let uri = format!("/api/v1/instances/{id}/rename");
    let (status, res) = post(&s, &uri, Some(json!({"domain": "taken.orbit"}))).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(code(&res), "route.domain_conflict");
    for reserved in [
        "gateway.orbit",
        "reverb.orbit",
        "metrics.orbit",
        "analytics.orbit",
    ] {
        let (status, res) = post(&s, &uri, Some(json!({"domain": reserved}))).await;
        assert_eq!(status, StatusCode::CONFLICT, "{reserved}: {res}");
        assert_eq!(code(&res), "route.domain_conflict", "{reserved}");
    }
    for invalid in ["*.orbit", "*.a.orbit", "localhost"] {
        let (status, res) = post(&s, &uri, Some(json!({"domain": invalid}))).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{invalid}: {res}");
    }
    let (status, res) = post(&s, &uri, Some(json!({"domain": "Shop2.Orbit"}))).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    assert_eq!(res["data"]["kind"], "route.update");
    assert_eq!(res["data"]["input"]["domain"], "shop2.orbit");
    assert_eq!(res["data"]["input"]["previous"]["domain"], "shop.orbit");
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
            action::INSTANCE_WAKE => Ok(json!({"wake": "resumed", "restore": "complete"})),
            action::INSTANCE_DEPLOY => Ok(json!({
                "deployed": true,
                "commit": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "seed": {"snapshot": "seed-1"},
                "steps": [],
                "started": [],
                "cleaned": false,
                "phases": {},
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
    db::record_heartbeat("prod", "0.1.0", Utc::now())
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

    // 1. instance:deploy on sleeping default wakes first and updates power to awake.
    idb::set_power(id, idb::power::ASLEEP, Utc::now())
        .await
        .unwrap();
    let (status, res) = post(&s, &format!("/api/v1/instances/{id}/deploy"), None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    let done = crate::api::tests::finished(&s, res["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(
        idb::get(id).await.unwrap().unwrap().power,
        idb::power::AWAKE
    );
    let sent = agent.runs();
    let wake_at = sent
        .iter()
        .position(|r| {
            r.kind == action::INSTANCE_WAKE
                && r.params["instance_id"] == id
                && r.params["web"] == false
        })
        .expect("deploy must wake sleeping instance first");
    let deploy_at = sent
        .iter()
        .position(|r| r.kind == action::INSTANCE_DEPLOY)
        .unwrap();
    assert!(wake_at < deploy_at);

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
                    Err("instance.transfer_send_failed: the bucket is gone".into())
                }
                action::INSTANCE_TRANSFER_EXPORT => {
                    Ok(json!({"transfer": transfer, "sha256": "a".repeat(64), "bytes": 1024}))
                }
                action::INSTANCE_TRANSFER_IMPORT => {
                    Err("instance.transfer_archive_mismatch: not the one sent".into())
                }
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
/// the Gateway records the Instance `awake`, as the container now is.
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
        let plan = Plan {
            instance_id: id,
            source: "a".into(),
            destination: "b".into(),
            transfer: name.into(),
            container: "instance-1".into(),
            address: "10.253.0.20".into(),
            conn_from: None,
            conn_to: None,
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
        // The wake holds the asleep marker while stale units render, then a second wake releases visitors.
        assert!(
            ran.ends_with(&[
                format!("a:{}", action::INSTANCE_TRANSFER_RESTORE),
                format!("a:{}", action::INSTANCE_WAKE),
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
        let moves = agent.object_moves();
        for gone in [
            format!("{p}-in-b -> deleted: {name}"),
            format!("{p}-out-a -> deleted: {name}"),
        ] {
            assert!(moves.contains(&gone), "{name}: {moves:?}");
        }
        assert_eq!(
            idb::get(id).await.unwrap().unwrap().power,
            "awake",
            "{name}"
        );
    }
}

/// A sleep checks Caddy's wake handler only when an active app Route publishes one: an Instance without a Route (a
/// package, or a copy without a domain) sleeps without it, and a pending Route or a custom proxy does not count.
#[laravel::test(app = crate::app::testing)]
async fn sleep_asks_for_the_wake_check_only_with_an_active_app_route(_app: Application) {
    dev_node("dev", "10.9.0.5", false).await;
    let id = instance_on("dev", "shop", "laravel-app", "active").await;
    idb::set_container(id, "instance-1", "10.253.0.30", "main", "abc", Utc::now())
        .await
        .unwrap();
    let new = crate::heartbeats::Features::all("dev");
    let route = |i: &idb::Instance| {
        let (i, new) = (i.clone(), new.clone());
        async move { operations::power::sleep_params(&new, &i).await.unwrap() }
    };
    let inst = idb::get(id).await.unwrap().unwrap();
    // The recorded upstream goes along: the sleep reserves it on the NIC, and so does a wake that boots.
    assert_eq!(
        route(&inst).await,
        json!({"instance_id": id, "route": false, "address": "10.253.0.30"})
    );
    let wake = operations::power::wake_params(&new, &inst, 30, inst.address.as_deref())
        .await
        .unwrap();
    assert_eq!(wake["address"], "10.253.0.30");
    // An agent from before `route` and `address` checks the wake handler and keeps its NIC as it is: it gets neither.
    let old = crate::heartbeats::Features::of("dev", None);
    let sleep = operations::power::sleep_params(&old, &inst).await.unwrap();
    assert_eq!(sleep, json!({"instance_id": id}));
    assert_eq!(old_agent::refusal(action::INSTANCE_SLEEP, &sleep), None);
    let wake = operations::power::wake_params(&old, &inst, 30, inst.address.as_deref())
        .await
        .unwrap();
    assert!(wake.get("address").is_none(), "{wake}");
    assert_eq!(old_agent::refusal(action::INSTANCE_WAKE, &wake), None);

    let insert = |domain: &str, upstream: Option<&str>| rdb::NewRoute {
        domain: domain.into(),
        publication: "private".into(),
        node: "dev".into(),
        instance_id: Some(id),
        web_root: None,
        upstream: upstream.map(Into::into),
    };
    let proxy = rdb::insert(
        &insert("proxy.orbit", Some("http://10.0.0.9:80")),
        Utc::now(),
    )
    .await
    .unwrap()
    .unwrap();
    rdb::set_status(proxy, "active", Utc::now()).await.unwrap();
    let app_route = rdb::insert(&insert("shop.orbit", None), Utc::now())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        route(&inst).await["route"],
        false,
        "pending and proxy Routes publish no wake site"
    );

    rdb::set_status(app_route, "active", Utc::now())
        .await
        .unwrap();
    // An active app Route: the sleep says nothing, and the agent checks the wake handler.
    assert!(route(&inst).await.get("route").is_none());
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
        db::record_heartbeat(prod, "0.1.0", Utc::now())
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
    db::record_heartbeat("prod", "0.1.0", Utc::now())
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

/// An agent from before `flavor` reads only development containers: a production Instance's log on its node answers
/// `node.agent_outdated` and sends nothing, and a development Instance's read carries no `flavor`, so it still works.
#[laravel::test(app = logs_app)]
async fn logs_on_an_old_agent_send_no_flavor(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    agent.as_old_agent();
    dev_node("dev", "10.9.0.5", true).await;
    db::record_seal_key("dev", &agent.seal_key("dev"))
        .await
        .unwrap();
    let dev = instance_on("dev", "shop", "laravel-app", "active").await;
    idb::set_container(dev, "instance-1", "10.253.0.30", "main", "abc", Utc::now())
        .await
        .unwrap();
    let prod = instance_on("dev", "live", "laravel-app", "active").await;
    idb::set_production(prod, prod, "main", "abc", Utc::now())
        .await
        .unwrap();
    idb::set_container(
        prod,
        "instance-2-0123456789ab",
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
        &format!("/api/v1/instances/{prod}/logs?lines=5"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{res}");
    assert_eq!(res["error"]["code"], "node.agent_outdated");
    assert!(agent.runs().iter().all(|r| r.kind != action::INSTANCE_LOGS));

    // The fake answers a development read with an error; what matters is that the old agent took the params.
    let _ = call(
        &s,
        Method::GET,
        &format!("/api/v1/instances/{dev}/logs?lines=5"),
        None,
    )
    .await;
    let read = agent
        .runs()
        .into_iter()
        .find(|r| r.kind == action::INSTANCE_LOGS)
        .unwrap();
    assert!(read.params.get("flavor").is_none(), "{}", read.params);
    assert_eq!(
        old_agent::refusal(action::INSTANCE_LOGS, &read.params),
        None
    );
}
