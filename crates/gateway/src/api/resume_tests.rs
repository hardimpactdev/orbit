//! A Gateway restart in the middle of each Operation kind whose job holds params: the first Gateway stops while its
//! order is with the agent, the second one, on the same database file, resumes the Operation from the records. The
//! Operation finishes, and the agent carried out each order once: the order sent again is answered from its journal.

use std::sync::Arc;

use axum::http::{Method, StatusCode};
use chrono::{TimeDelta, Utc};
use laravel::Application;
use laravel::crypt::{Cipher, Encrypter};
use orbit_proto::{ONLINE_WINDOW_SECS, action};
use serde_json::{Map, Value, json};

use crate::api::tests::{FP, TestState, assert_operations_hold_none_of, call, finished, state};
use crate::bus::fake::{Agent, Run};
use crate::db::{
    self, databases as ddb, instances as idb, routes as rdb, tools as tdb, websockets as wdb,
};
use crate::heartbeats::Agents;
use crate::operations;

/// The install id of every agent swap the fake agent starts.
const SWAP: &str = "6f1c2b9e-3a4d-4e5f-8a7b-9c0d1e2f3a4b";

/// The agent's answer to each action, as far as the Gateway reads it.
fn answer(kind: &str, params: &Value) -> Result<Value, String> {
    Ok(match kind {
        action::DATABASE_SERVER_CREATE => {
            json!({"addresses": ["10.0.0.8"], "bridge_address": null})
        }
        action::WEBSOCKET_REGISTRY_APPLY => json!({
            "epoch": "e1", "revision": params["snapshot"]["revision"],
            "listener": {"bridge_address": "10.253.0.1", "certificate": "CERT"},
        }),
        action::WEBSOCKET_APP_ROTATE => json!({"revision": params["snapshot"]["revision"]}),
        action::INSTANCE_CREATE => json!({
            "container": "instance-99",
            "address": "10.253.0.99",
            "branch": "main",
            "commit": "0123456789abcdef0123456789abcdef01234567",
            "conn": {"environment_id": "env-99"},
            "seed": {"snapshot": "seed-0123456"},
            "started": [],
            "timings": {}
        }),
        action::INSTANCE_CONNECTION_ENVIRONMENT => {
            json!({"environment": {"status": "changed"}, "access": {"changed": true}})
        }
        action::DATABASE_TEST_CLEAN => json!({"cleaned": params["databases"]}),
        action::NODE_CONVERGE => {
            let roles: Map<String, Value> = params["roles"]
                .as_array()
                .unwrap()
                .iter()
                .map(|r| {
                    (
                        r.as_str().unwrap().to_owned(),
                        json!({"status": "converged"}),
                    )
                })
                .collect();
            json!({"roles": roles})
        }
        action::TOOL_INSTALL | action::TOOL_UPDATE if params["manager"] == "agent" => {
            json!({"status": "swapping", "install_id": SWAP})
        }
        action::TOOL_INSTALL | action::TOOL_UPDATE => {
            json!({"status": "installed", "installed_version": "1.0"})
        }
        action::TOOL_CONVERGE => json!({"tools": params["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| json!({"id": t["id"], "status": "installed", "installed_version": "1.0"}))
            .collect::<Vec<_>>()}),
        _ => json!({}),
    })
}

/// Runs the request `setup` answers on a Gateway and stops that Gateway while the agent holds the receipt of its
/// order; then starts the Gateway again on the same file, resumes, and hands `check` the finished Operation and every
/// order the agent carried out.
fn restart_during(
    setup: impl AsyncFnOnce(&Agent) -> (Method, String, Option<Value>),
    check: impl AsyncFnOnce(Value, Vec<Run>),
) {
    restart(
        false,
        None,
        async |agent, _| setup(agent).await,
        async |_| {},
        check,
    );
}

/// [`restart_during`] with a Gateway that stays down longer than the online window: every node's `last_seen` is from
/// before the gap, the second Gateway's heartbeat intake has just begun, and each node's next heartbeat comes a moment
/// after the jobs resume.
fn restart_after_gap_during(
    setup: impl AsyncFnOnce(&Agent) -> (Method, String, Option<Value>),
    check: impl AsyncFnOnce(Value, Vec<Run>),
) {
    restart(
        true,
        None,
        async |agent, _| setup(agent).await,
        async |_| {},
        check,
    );
}

/// [`restart_during`], where `setup` also sees the first Gateway's state and `between` the second one's before it
/// resumes: the node reports and heartbeats each Gateway holds in memory.
fn restart_with(
    setup: impl AsyncFnOnce(&Agent, &TestState) -> (Method, String, Option<Value>),
    between: impl AsyncFnOnce(&TestState),
    check: impl AsyncFnOnce(Value, Vec<Run>),
) {
    restart(false, None, setup, between, check);
}

/// The agent holds the receipts of orders of `held` (every receipt when `None`): the first Gateway stops once the
/// agent carried out an order of that kind.
fn restart(
    gap: bool,
    held: Option<&str>,
    setup: impl AsyncFnOnce(&Agent, &TestState) -> (Method, String, Option<Value>),
    between: impl AsyncFnOnce(&TestState),
    check: impl AsyncFnOnce(Value, Vec<Run>),
) {
    let dir = std::env::temp_dir().join(format!("orbit-gateway-resume-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("gateway.db");
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(answer);

    let first = crate::app::testing_on(&path, &key, Arc::clone(&agent));
    let id = laravel::testing::__run(first.scope(async || {
        crate::app::migrate().await.unwrap();
        let state = state(&first).await;
        let (method, uri, body) = setup(&agent, &state).await;
        match held {
            Some(kind) => agent.hold_kind(kind),
            None => agent.hold(true),
        }
        let (status, res) = call(&state, method, &uri, body).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let id = res["data"]["id"].as_str().unwrap().to_owned();
        let reached = || {
            agent
                .runs()
                .iter()
                .any(|r| r.order.starts_with(&id) && held.is_none_or(|k| r.kind == k))
        };
        for _ in 0..200 {
            if reached() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(reached(), "the agent got no order");
        let (_, op) = call(
            &state,
            Method::GET,
            &format!("/api/v1/operations/{id}"),
            None,
        )
        .await;
        assert_eq!(op["data"]["status"], "running");
        id
    }));
    // The first Gateway's runtime is gone, and its job with it: the receipt never reached it.
    agent.hold(false);

    let second = crate::app::testing_on(&path, &key, Arc::clone(&agent));
    laravel::testing::__run(second.scope(async || {
        let state = state(&second).await;
        let mut live = (*state).clone();
        if gap {
            let nodes: Vec<_> = db::list_nodes(None, 200)
                .await
                .unwrap()
                .into_iter()
                .map(|n| n.name)
                .collect();
            let before = Utc::now() - TimeDelta::seconds(4 * ONLINE_WINDOW_SECS);
            for node in &nodes {
                db::record_heartbeat(node, "0.1.0", before).await.unwrap();
            }
            live.agents = Agents::listening_since(Utc::now());
            laravel::task::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
                for node in &nodes {
                    db::record_heartbeat(node, "0.1.0", Utc::now())
                        .await
                        .unwrap();
                }
            });
        }
        between(&state).await;
        crate::operations::resume(&live).await.unwrap();
        let done = finished(&state, &id).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        let runs = agent.runs();
        let mut orders: Vec<_> = runs.iter().map(|r| r.order.clone()).collect();
        orders.sort();
        orders.dedup();
        assert_eq!(orders.len(), runs.len(), "an order ran twice: {runs:?}");
        assert!(
            !agent.resent().is_empty(),
            "the resumed job did not send its order again"
        );
        assert!(
            db::operation_secret(id.parse().unwrap())
                .await
                .unwrap()
                .is_none(),
            "the finished Operation kept its secret"
        );
        assert!(
            db::operation_plan(id.parse().unwrap())
                .await
                .unwrap()
                .is_none(),
            "the finished Operation kept its plan"
        );
        check(done, runs).await;
    }));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Node `n` (10.0.0.7: app-dev, database, websocket, vpn) and node `db2` (10.0.0.8: database), both online with the
/// agent's seal keys; server `pg` on `n` with database `shop` (owner password `owner-secret`); websocket app `chat`
/// (secret `chat-secret`) applied on `n`. Answers an active Instance on `n`.
async fn fleet(agent: &Agent) -> i64 {
    let now = Utc::now();
    for (node, host, roles) in [
        (
            "n",
            "10.0.0.7",
            &["app-dev", "database", "websocket", "vpn"][..],
        ),
        ("db2", "10.0.0.8", &["database"][..]),
    ] {
        db::insert_node(node, host, &[], now).await.unwrap();
        for role in roles {
            db::set_role(node, role, "active", now).await.unwrap();
        }
        db::record_seal_key(node, &agent.seal_key(node))
            .await
            .unwrap();
        db::record_heartbeat(node, "0.1.0", now).await.unwrap();
    }
    let server = ddb::upsert_server("pg", "pgsql", "n", "18", 5432, now)
        .await
        .unwrap()
        .unwrap();
    ddb::root_password(server, "admin-secret").await.unwrap();
    ddb::set_server_active(server, "10.0.0.7", Some("10.253.0.1"), now)
        .await
        .unwrap();
    let database = ddb::insert_database(
        &ddb::NewDatabase {
            slug: "shop",
            driver: "pgsql",
            server_id: server,
            database: "shop",
            locale: None,
            username: "shop",
            password: "owner-secret",
            acl_rules: None,
        },
        now,
    )
    .await
    .unwrap()
    .unwrap();
    ddb::set_database_status(database, "active", now)
        .await
        .unwrap();
    wdb::create("chat", "chat-id", "chat-key", "chat-secret", now)
        .await
        .unwrap()
        .unwrap();
    let registry = wdb::version().await.unwrap();
    wdb::record_node(&wdb::NodeRecord {
        node: "n".into(),
        epoch: registry.epoch,
        revision: registry.revision,
        address: "10.0.0.7".into(),
        bridge_address: Some("10.253.0.1".into()),
        certificate: "CERT".into(),
        applied_at: now,
    })
    .await
    .unwrap();
    crate::api::instances::tests::instance_on("n", "shop", "laravel-app", idb::status::ACTIVE).await
}

/// The orders of `kind` the agent carried out.
fn of(runs: &[Run], kind: &str) -> Vec<Value> {
    runs.iter()
        .filter(|r| r.kind == kind)
        .map(|r| r.params.clone())
        .collect()
}

/// The values the node wrote into `.env`, by key.
fn written(params: &Value) -> Map<String, Value> {
    params["environment"]["set"]
        .as_array()
        .unwrap()
        .iter()
        .map(|kv| (kv["key"].as_str().unwrap().to_owned(), kv["value"].clone()))
        .collect()
}

#[test]
fn database_user_create_resumes_with_the_password_its_operation_kept() {
    restart_during(
        async |agent| {
            fleet(agent).await;
            let body = json!({"username": "reader", "password": "reader-secret"});
            (
                Method::POST,
                "/api/v1/database-connections/shop/users".into(),
                Some(body),
            )
        },
        async |_, runs| {
            let sent = of(&runs, action::DATABASE_USER_CREATE);
            assert_eq!(sent.len(), 1);
            assert_eq!(sent[0]["address"], "10.0.0.7");
            assert_eq!(sent[0]["root_password"], "admin-secret");
            assert_eq!(sent[0]["password"], "reader-secret");
            let d = ddb::get_database("shop").await.unwrap().unwrap();
            let users = ddb::list_users(d.id).await.unwrap();
            assert_eq!(users[0].username, "reader");
            assert_eq!(users[0].password.as_str(), "reader-secret");
            assert_operations_hold_none_of(&["reader-secret", "admin-secret"]).await;
        },
    );
}

#[test]
fn database_server_create_resumes_with_the_stored_admin_password() {
    restart_during(
        async |agent| {
            fleet(agent).await;
            let body = json!({"slug": "pg2", "node": "db2"});
            (Method::POST, "/api/v1/database-servers".into(), Some(body))
        },
        async |_, runs| {
            let server = ddb::get_server("pg2").await.unwrap().unwrap();
            assert_eq!(server.status, "active");
            let password = ddb::admin_password(server.id).await.unwrap().unwrap();
            let sent = of(&runs, action::DATABASE_SERVER_CREATE);
            assert_eq!(sent[0]["password"], password.as_str());
            assert_eq!(sent[0]["slug"], "pg2");
            assert_operations_hold_none_of(&[password.as_str()]).await;
        },
    );
}

#[test]
fn database_create_resumes_with_the_stored_owner_password() {
    restart_during(
        async |agent| {
            fleet(agent).await;
            let body = json!({"slug": "blog", "server": "pg"});
            (
                Method::POST,
                "/api/v1/database-connections".into(),
                Some(body),
            )
        },
        async |_, runs| {
            let d = ddb::get_database("blog").await.unwrap().unwrap();
            assert_eq!(d.status, "active");
            let sent = of(&runs, action::DATABASE_CREATE);
            assert_eq!(sent[0]["address"], "10.0.0.7");
            assert_eq!(sent[0]["root_password"], "admin-secret");
            assert_eq!(sent[0]["password"], d.password.as_str());
            // The create tags the owner with the record's attempt, the same one when it runs again.
            let attempt = d.create_attempt.expect("a create attempt");
            assert_eq!(attempt.len(), 32);
            assert_eq!(sent[0]["attempt"], attempt);
            assert_operations_hold_none_of(&[d.password.as_str(), "admin-secret"]).await;
        },
    );
}

#[test]
fn database_destroy_resumes_and_removes_the_record() {
    restart_during(
        async |agent| {
            fleet(agent).await;
            (
                Method::DELETE,
                "/api/v1/database-connections/shop".into(),
                None,
            )
        },
        async |_, runs| {
            assert!(ddb::get_database("shop").await.unwrap().is_none());
            let sent = &of(&runs, action::DATABASE_DESTROY)[0];
            assert_eq!(sent["address"], "10.0.0.7");
            assert_eq!(sent["root_password"], "admin-secret");
            assert_eq!(sent["owner"], "shop");
            assert_eq!(sent["users"], json!([]));
            assert_eq!(sent["attempt"].as_str().map(str::len), Some(32));
            // The create succeeded: a name Orbit cannot prove it made refuses the removal.
            assert_eq!(sent["strict"], true);
            assert_operations_hold_none_of(&["admin-secret"]).await;
        },
    );
}

#[test]
fn database_destroy_after_a_failed_create_keeps_foreign_names() {
    restart_during(
        async |agent| {
            fleet(agent).await;
            let d = ddb::get_database("shop").await.unwrap().unwrap();
            ddb::set_database_status(d.id, "failed", Utc::now())
                .await
                .unwrap();
            (
                Method::DELETE,
                "/api/v1/database-connections/shop".into(),
                None,
            )
        },
        async |_, runs| {
            assert!(ddb::get_database("shop").await.unwrap().is_none());
            // The create failed (a name the server held, say): the node keeps what Orbit did not make.
            assert_eq!(of(&runs, action::DATABASE_DESTROY)[0]["strict"], false);
        },
    );
}

#[test]
fn websocket_app_create_resumes_with_the_stored_secret() {
    restart_during(
        async |agent| {
            fleet(agent).await;
            let body = json!({"name": "news"});
            (Method::POST, "/api/v1/websocket-apps".into(), Some(body))
        },
        async |done, runs| {
            let app = wdb::get("news").await.unwrap().unwrap();
            let sent = of(&runs, action::WEBSOCKET_REGISTRY_APPLY);
            assert_eq!(sent.len(), 1);
            assert_eq!(sent[0]["check"]["secret"], app.secret.as_str());
            assert_eq!(sent[0]["check"]["present"], true);
            assert_eq!(done["result"]["nodes"][0]["node"], "n");
            assert_operations_hold_none_of(&[app.secret.as_str()]).await;
        },
    );
}

#[test]
fn websocket_app_destroy_resumes_with_the_secret_its_operation_kept() {
    restart_during(
        async |agent| {
            fleet(agent).await;
            (Method::DELETE, "/api/v1/websocket-apps/chat".into(), None)
        },
        async |_, runs| {
            assert!(wdb::get("chat").await.unwrap().is_none());
            let sent = of(&runs, action::WEBSOCKET_REGISTRY_APPLY);
            assert_eq!(
                sent[0]["check"],
                json!({"app_id": "chat-id", "key": "chat-key", "secret": "chat-secret", "present": false})
            );
            assert_operations_hold_none_of(&["chat-secret"]).await;
        },
    );
}

#[test]
fn database_server_destroy_resumes_and_removes_the_server() {
    restart_during(
        async |agent| {
            fleet(agent).await;
            let id = ddb::upsert_server("pg2", "pgsql", "db2", "18", 5432, Utc::now())
                .await
                .unwrap()
                .unwrap();
            ddb::set_server_active(id, "10.0.0.8", None, Utc::now())
                .await
                .unwrap();
            (Method::DELETE, "/api/v1/database-servers/pg2".into(), None)
        },
        async |_, runs| {
            assert!(ddb::get_server("pg2").await.unwrap().is_none());
            assert_eq!(
                of(&runs, action::DATABASE_SERVER_DESTROY)[0],
                json!({"driver": "pgsql", "slug": "pg2"})
            );
        },
    );
}

#[test]
fn websocket_app_rotate_resumes_with_both_secrets() {
    restart_during(
        async |agent| {
            fleet(agent).await;
            (
                Method::POST,
                "/api/v1/websocket-apps/chat/rotate".into(),
                None,
            )
        },
        async |_, runs| {
            let app = wdb::get("chat").await.unwrap().unwrap();
            assert_ne!(app.secret.as_str(), "chat-secret");
            let check = &of(&runs, action::WEBSOCKET_APP_ROTATE)[0]["check"];
            assert_eq!(check["secret"], app.secret.as_str());
            assert_eq!(check["previous_secret"], "chat-secret");
            assert_operations_hold_none_of(&["chat-secret", app.secret.as_str()]).await;
        },
    );
}

/// An active custom proxy Route on `n`.
async fn route() -> i64 {
    let id = rdb::insert(
        &rdb::NewRoute {
            domain: "docs.orbit".into(),
            publication: "private".into(),
            node: "n".into(),
            instance_id: None,
            web_root: None,
            upstream: Some("http://10.0.0.9:8080".into()),
        },
        Utc::now(),
    )
    .await
    .unwrap()
    .unwrap();
    rdb::set_status(id, "active", Utc::now()).await.unwrap();
    id
}

#[test]
fn route_create_resumes_and_activates_the_route() {
    restart_during(
        async |agent| {
            fleet(agent).await;
            let body =
                json!({"domain": "docs.orbit", "node": "n", "upstream": "http://10.0.0.9:8080"});
            (Method::POST, "/api/v1/routes".into(), Some(body))
        },
        async |done, runs| {
            let id = done["input"]["route_id"].as_i64().unwrap();
            assert_eq!(rdb::get(id).await.unwrap().unwrap().status, "active");
            let sites = &of(&runs, action::ROUTE_CADDY_CONVERGE)[0]["sites"];
            assert_eq!(sites[0]["domain"], "docs.orbit");
        },
    );
}

#[test]
fn route_create_for_instance_resumes_and_records_domain_and_app_url() {
    for held in [
        action::ROUTE_CADDY_CONVERGE,
        action::INSTANCE_SYNC_ENVIRONMENT,
    ] {
        restart(
            false,
            Some(held),
            async |agent, _| {
                let i = fleet(agent).await;
                let body = json!({"domain": "shop.orbit", "instance_id": i});
                (Method::POST, "/api/v1/routes".into(), Some(body))
            },
            async |_| {},
            async |done, runs| {
                let route_id = done["input"]["route_id"].as_i64().unwrap();
                let inst_id = done["input"]["instance_id"].as_i64().unwrap();
                assert_eq!(rdb::get(route_id).await.unwrap().unwrap().status, "active");
                let inst = idb::get(inst_id).await.unwrap().unwrap();
                assert_eq!(inst.domain.as_deref(), Some("shop.orbit"), "held={held}");
                assert_eq!(
                    inst.environment.get("APP_URL"),
                    Some(&json!("https://shop.orbit")),
                    "held={held}"
                );
                let syncs = of(&runs, action::INSTANCE_SYNC_ENVIRONMENT);
                assert_eq!(syncs.len(), 1, "held={held}");
                assert_eq!(
                    syncs[0]["set"],
                    json!([{"key": "APP_URL", "value": "https://shop.orbit"}]),
                    "held={held}"
                );
            },
        );
    }
}

#[test]
fn route_create_restart_of_failed_route_resumes_across_gateway_restart() {
    for held in [
        action::ROUTE_CADDY_CONVERGE,
        action::INSTANCE_SYNC_ENVIRONMENT,
    ] {
        restart(
            false,
            Some(held),
            async |agent, _| {
                let i = fleet(agent).await;
                let failed_id = rdb::insert(
                    &rdb::NewRoute {
                        domain: "shop.orbit".into(),
                        publication: "private".into(),
                        node: "n".into(),
                        instance_id: Some(i),
                        web_root: None,
                        upstream: None,
                    },
                    Utc::now(),
                )
                .await
                .unwrap()
                .unwrap();
                rdb::set_status(failed_id, "failed", Utc::now())
                    .await
                    .unwrap();
                let body = json!({"domain": "shop.orbit", "instance_id": i});
                (Method::POST, "/api/v1/routes".into(), Some(body))
            },
            async |_| {},
            async |done, runs| {
                let route_id = done["input"]["route_id"].as_i64().unwrap();
                let inst_id = done["input"]["instance_id"].as_i64().unwrap();
                assert_eq!(
                    rdb::for_instance(inst_id).await.unwrap().len(),
                    1,
                    "held={held}"
                );
                assert_eq!(rdb::get(route_id).await.unwrap().unwrap().status, "active");
                let inst = idb::get(inst_id).await.unwrap().unwrap();
                assert_eq!(inst.domain.as_deref(), Some("shop.orbit"), "held={held}");
                assert_eq!(
                    inst.environment.get("APP_URL"),
                    Some(&json!("https://shop.orbit")),
                    "held={held}"
                );
                let syncs = of(&runs, action::INSTANCE_SYNC_ENVIRONMENT);
                assert_eq!(syncs.len(), 1, "held={held}");
                assert_eq!(
                    syncs[0]["set"],
                    json!([{"key": "APP_URL", "value": "https://shop.orbit"}]),
                    "held={held}"
                );
            },
        );
    }
}

#[test]
fn route_destroy_resumes_and_removes_the_route() {
    restart_during(
        async |agent| {
            fleet(agent).await;
            let id = route().await;
            (Method::DELETE, format!("/api/v1/routes/{id}"), None)
        },
        async |done, runs| {
            let id = done["input"]["route_id"].as_i64().unwrap();
            assert!(rdb::get(id).await.unwrap().is_none());
            assert_eq!(
                of(&runs, action::ROUTE_CADDY_CONVERGE)[0]["sites"],
                json!([])
            );
        },
    );
}

#[test]
fn route_target_set_resumes_and_moves_the_route() {
    restart_during(
        async |agent| {
            let first = fleet(agent).await;
            let i = idb::get(first).await.unwrap().unwrap();
            let second = idb::insert(
                &idb::NewInstance {
                    project_id: i.project_id,
                    node: "n".into(),
                    name: "feature".into(),
                    branch: Some("feature".into()),
                    root: None,
                    domain: None,
                    source_instance_id: None,
                    environment: Map::new(),
                },
                Utc::now(),
            )
            .await
            .unwrap();
            idb::set_container(
                second.id,
                "instance-2",
                "10.253.0.21",
                "feature",
                "abc",
                Utc::now(),
            )
            .await
            .unwrap();
            idb::set_status(first, idb::status::FAILED, Utc::now())
                .await
                .unwrap();
            idb::set_status(second.id, idb::status::ACTIVE, Utc::now())
                .await
                .unwrap();
            let id = rdb::insert(
                &rdb::NewRoute {
                    domain: "shop.orbit".into(),
                    publication: "private".into(),
                    node: "n".into(),
                    instance_id: Some(first),
                    web_root: None,
                    upstream: None,
                },
                Utc::now(),
            )
            .await
            .unwrap()
            .unwrap();
            rdb::set_status(id, "active", Utc::now()).await.unwrap();
            let body = json!({"instance_id": second.id});
            (
                Method::PUT,
                format!("/api/v1/routes/{id}/target"),
                Some(body),
            )
        },
        async |done, runs| {
            let id = done["input"]["route_id"].as_i64().unwrap();
            let target = done["input"]["instance_id"].as_i64().unwrap();
            assert_eq!(
                rdb::get(id).await.unwrap().unwrap().instance_id,
                Some(target)
            );
            let moved = idb::get(target).await.unwrap().unwrap();
            assert_eq!(moved.domain.as_deref(), Some("shop.orbit"));
            assert_eq!(
                moved.environment.get("APP_URL"),
                Some(&json!("https://shop.orbit"))
            );
            let sites = &of(&runs, action::ROUTE_CADDY_CONVERGE)[0]["sites"];
            assert!(
                sites[0]["upstream"]
                    .as_str()
                    .unwrap()
                    .contains("10.253.0.21")
            );
            let syncs = of(&runs, action::INSTANCE_SYNC_ENVIRONMENT);
            assert_eq!(syncs.len(), 1);
            assert_eq!(
                syncs[0]["set"],
                json!([{"key": "APP_URL", "value": "https://shop.orbit"}])
            );
        },
    );
}

#[test]
fn route_converge_resumes() {
    restart_during(
        async |agent| {
            fleet(agent).await;
            route().await;
            (
                Method::POST,
                "/api/v1/routes/converge".into(),
                Some(json!({"node": "n"})),
            )
        },
        async |_, runs| {
            assert_eq!(of(&runs, action::ROUTE_CADDY_CONVERGE).len(), 1);
        },
    );
}

#[test]
fn instance_database_add_resumes_with_the_stored_password() {
    restart_during(
        async |agent| {
            let i = fleet(agent).await;
            (
                Method::PUT,
                format!("/api/v1/instances/{i}/database-connections/shop"),
                None,
            )
        },
        async |done, runs| {
            let i = done["input"]["instance_id"].as_i64().unwrap();
            let sent = of(&runs, action::INSTANCE_CONNECTION_ENVIRONMENT);
            assert_eq!(written(&sent[0])["DB_PASSWORD"], "owner-secret");
            let env = idb::get(i).await.unwrap().unwrap().environment;
            assert_eq!(env["DB_PASSWORD"], "owner-secret");
            assert_eq!(ddb::targets(i).await.unwrap()[0].prefix, "DB");
            assert_operations_hold_none_of(&["owner-secret"]).await;
        },
    );
}

#[test]
fn instance_database_remove_resumes() {
    restart_during(
        async |agent| {
            let i = fleet(agent).await;
            let d = ddb::get_database("shop").await.unwrap().unwrap();
            ddb::set_target(i, "DB", d.id, Utc::now()).await.unwrap();
            let mut env = idb::get(i).await.unwrap().unwrap().environment;
            env.insert("DB_PASSWORD".into(), json!("owner-secret"));
            idb::set_environment(i, &env, Utc::now()).await.unwrap();
            (
                Method::DELETE,
                format!("/api/v1/instances/{i}/database-connections/shop"),
                None,
            )
        },
        async |done, runs| {
            let i = done["input"]["instance_id"].as_i64().unwrap();
            assert_eq!(of(&runs, action::INSTANCE_CONNECTION_ENVIRONMENT).len(), 1);
            assert!(ddb::targets(i).await.unwrap().is_empty());
            let env = idb::get(i).await.unwrap().unwrap().environment;
            assert!(!env.contains_key("DB_PASSWORD"));
        },
    );
}

#[test]
fn instance_websocket_add_resumes_with_the_stored_secret() {
    restart_during(
        async |agent| {
            let i = fleet(agent).await;
            (
                Method::PUT,
                format!("/api/v1/instances/{i}/websocket-apps/chat"),
                None,
            )
        },
        async |done, runs| {
            let i = done["input"]["instance_id"].as_i64().unwrap();
            let sent = of(&runs, action::INSTANCE_CONNECTION_ENVIRONMENT);
            assert_eq!(written(&sent[0])["REVERB_APP_SECRET"], "chat-secret");
            let env = idb::get(i).await.unwrap().unwrap().environment;
            assert_eq!(env["REVERB_APP_SECRET"], "chat-secret");
            assert!(wdb::target(i).await.unwrap().is_some());
            assert_operations_hold_none_of(&["chat-secret"]).await;
        },
    );
}

#[test]
fn instance_websocket_remove_resumes() {
    restart_during(
        async |agent| {
            let i = fleet(agent).await;
            let app = wdb::get("chat").await.unwrap().unwrap();
            wdb::set_target(i, app.id, Utc::now()).await.unwrap();
            (
                Method::DELETE,
                format!("/api/v1/instances/{i}/websocket-apps/chat"),
                None,
            )
        },
        async |done, runs| {
            let i = done["input"]["instance_id"].as_i64().unwrap();
            assert_eq!(of(&runs, action::INSTANCE_CONNECTION_ENVIRONMENT).len(), 1);
            assert!(wdb::target(i).await.unwrap().is_none());
        },
    );
}

#[test]
fn role_remove_resumes_and_deletes_the_role() {
    restart_during(
        async |agent| {
            fleet(agent).await;
            (
                Method::DELETE,
                "/api/v1/nodes/db2/roles/database".into(),
                Some(json!({"force": true})),
            )
        },
        async |_, runs| {
            assert_eq!(of(&runs, action::ROLE_REMOVE)[0]["role"], "database");
            assert!(db::get_role("db2", "database").await.unwrap().is_none());
        },
    );
}

/// Node `lone` (10.0.0.9) with role vpn, online with the agent's seal key; no Instance or server on it.
async fn lone(agent: &Agent) {
    let now = Utc::now();
    db::insert_node("lone", "10.0.0.9", &[], now).await.unwrap();
    db::set_role("lone", "vpn", "active", now).await.unwrap();
    db::record_seal_key("lone", &agent.seal_key("lone"))
        .await
        .unwrap();
    db::record_heartbeat("lone", "0.1.0", now).await.unwrap();
}

#[test]
fn role_add_resumed_after_a_long_gap_waits_for_the_next_heartbeat() {
    restart_after_gap_during(
        async |agent| {
            lone(agent).await;
            (
                Method::POST,
                "/api/v1/nodes/lone/roles".into(),
                Some(json!({"role": "app-prod"})),
            )
        },
        async |_, runs| {
            assert_eq!(of(&runs, action::ROLE_ADD)[0]["role"], "app-prod");
            let role = db::get_role("lone", "app-prod").await.unwrap().unwrap();
            assert_eq!(role.status, "active");
        },
    );
}

#[test]
fn role_remove_resumed_after_a_long_gap_waits_for_the_next_heartbeat() {
    restart_after_gap_during(
        async |agent| {
            lone(agent).await;
            db::set_role("lone", "app-prod", "active", Utc::now())
                .await
                .unwrap();
            (
                Method::DELETE,
                "/api/v1/nodes/lone/roles/app-prod".into(),
                Some(json!({"force": true})),
            )
        },
        async |_, runs| {
            assert_eq!(of(&runs, action::ROLE_REMOVE)[0]["role"], "app-prod");
            assert!(db::get_role("lone", "app-prod").await.unwrap().is_none());
        },
    );
}

#[test]
fn node_remove_resumed_after_a_long_gap_contacts_the_live_agent() {
    restart_after_gap_during(
        async |agent| {
            lone(agent).await;
            // The vpn role refuses a node's removal (node.vpn_removal_forbidden).
            db::delete_role("lone", "vpn").await.unwrap();
            (Method::DELETE, "/api/v1/nodes/lone".into(), None)
        },
        async |done, runs| {
            assert_eq!(done["result"]["contacted"], true, "{done}");
            assert_eq!(of(&runs, action::NODE_REMOVE).len(), 1);
            assert!(db::get_node("lone").await.unwrap().is_none());
        },
    );
}

/// The restart comes after the Routes were withdrawn and deleted, while the agent destroys the container: the resumed
/// job finds no Route and sends no `route.caddy_converge`, and its `instance.destroy` still gets its own result.
#[test]
fn instance_destroy_resumes_after_its_routes_went() {
    restart(
        false,
        Some(action::INSTANCE_DESTROY),
        async |agent, _| {
            let i = fleet(agent).await;
            let route = rdb::insert(
                &rdb::NewRoute {
                    domain: "shop.orbit".into(),
                    publication: "private".into(),
                    node: "n".into(),
                    instance_id: Some(i),
                    web_root: None,
                    upstream: None,
                },
                Utc::now(),
            )
            .await
            .unwrap()
            .unwrap();
            rdb::set_status(route, "active", Utc::now()).await.unwrap();
            (Method::DELETE, format!("/api/v1/instances/{i}"), None)
        },
        async |_| {},
        async |done, runs| {
            let i = done["input"]["instance_id"].as_i64().unwrap();
            assert_eq!(of(&runs, action::ROUTE_CADDY_CONVERGE).len(), 1);
            let destroyed: Vec<_> = runs
                .iter()
                .filter(|r| r.kind == action::INSTANCE_DESTROY)
                .collect();
            assert_eq!(destroyed.len(), 1, "{runs:?}");
            assert_eq!(destroyed[0].params["instance_id"], i);
            assert!(idb::get(i).await.unwrap().is_none());
        },
    );
}

/// A node that stays silent is offline once heartbeat intake has run the online window, and not before.
#[laravel::test(app = crate::app::testing)]
async fn a_silent_node_is_offline_once_heartbeat_intake_has_run_its_window(app: Application) {
    let state = state(&app).await;
    let mut live = (*state).clone();
    live.agents = Agents::listening_since(Utc::now() - TimeDelta::seconds(ONLINE_WINDOW_SECS - 2));
    let before = Utc::now() - TimeDelta::seconds(4 * ONLINE_WINDOW_SECS);
    db::insert_node("lone", "10.0.0.9", &[], before)
        .await
        .unwrap();
    db::set_role("lone", "vpn", "active", before).await.unwrap();
    db::record_heartbeat("lone", "0.1.0", before).await.unwrap();

    let started = std::time::Instant::now();
    let err = operations::role_add(live.clone(), "lone".into(), "app-prod".into())
        .await
        .unwrap_err();
    assert!(err.contains("node lone is offline"), "{err}");
    assert!(
        started.elapsed() >= std::time::Duration::from_secs(1),
        "judged offline before heartbeat intake ran its window"
    );
    let role = db::get_role("lone", "app-prod").await.unwrap().unwrap();
    assert_eq!(role.status, "failed");

    let err = operations::role_remove(
        live.clone(),
        "lone".into(),
        "vpn".into(),
        false,
        "active".into(),
    )
    .await
    .unwrap_err();
    assert!(err.contains("node lone is offline"), "{err}");
    let role = db::get_role("lone", "vpn").await.unwrap().unwrap();
    assert_eq!(role.status, "active");

    // The vpn role refuses a node's removal; without it, an offline node is removed only with offline (and force,
    // which admission checks), else nothing changes.
    let err = operations::node_remove(live.clone(), "lone".into(), true)
        .await
        .unwrap_err();
    assert!(err.starts_with("node.vpn_removal_forbidden"), "{err}");
    db::delete_role("lone", "vpn").await.unwrap();
    let err = operations::node_remove(live.clone(), "lone".into(), false)
        .await
        .unwrap_err();
    assert!(err.starts_with("node.unreachable"), "{err}");
    assert!(db::get_node("lone").await.unwrap().is_some());
    assert!(!db::node_removal::claimed("lone").await.unwrap());
    let out = operations::node_remove(live, "lone".into(), true)
        .await
        .unwrap();
    assert_eq!(out["contacted"], false);
    assert!(db::get_node("lone").await.unwrap().is_none());
}

/// While the heartbeat subscriber is stale (> 30s), a running or resumed job must wait rather than
/// judging the node offline, and proceed once the subscriber recovers and a fresh heartbeat arrives.
#[laravel::test(app = crate::app::testing)]
async fn a_job_waits_while_the_heartbeat_subscriber_is_stale_and_succeeds_after_recovery(
    app: Application,
) {
    let state = state(&app).await;
    let agent = Agent::new(answer);
    let mut live = (*state).clone();
    live.bus = Arc::new(
        crate::bus::Bus::new(live.nats.clone(), &live.subject_prefix)
            .with_agent(Arc::clone(&agent)),
    );
    let now = Utc::now();
    let before = now - TimeDelta::seconds(4 * ONLINE_WINDOW_SECS);
    // Subscriber started long ago (past the 15s startup window) but has been stale for > 30s.
    live.agents = Agents::listening_since(now - TimeDelta::seconds(120));
    live.agents.set_subscriber_updated_at(
        now - TimeDelta::seconds(crate::heartbeats::SUBSCRIBER_STALE_SECS + 5),
    );
    db::insert_node("lone", "10.0.0.9", &[], before)
        .await
        .unwrap();
    db::set_role("lone", "vpn", "active", before).await.unwrap();
    db::record_seal_key("lone", &agent.seal_key("lone"))
        .await
        .unwrap();
    db::record_heartbeat("lone", "0.1.0", before).await.unwrap();

    let agents = live.agents.clone();
    laravel::task::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
        let recovered = Utc::now();
        agents.record_received(recovered);
        db::record_heartbeat("lone", "0.1.0", recovered)
            .await
            .unwrap();
    });

    let started = std::time::Instant::now();
    operations::role_add(live, "lone".into(), "app-prod".into())
        .await
        .expect("job should wait for subscriber recovery and succeed");
    assert!(
        started.elapsed() >= std::time::Duration::from_secs(1),
        "job did not wait while subscriber was stale"
    );
    let role = db::get_role("lone", "app-prod").await.unwrap().unwrap();
    assert_eq!(role.status, "active");
}

/// Node `n` reports its roles in sync, its Instance bridge, and the apt packages `installed`, now.
fn report(state: &TestState, installed: &[&str]) {
    use orbit_proto::state::{NodeState, RoleState};
    let in_sync = RoleState {
        planned: "p".into(),
        applied: Some("p".into()),
        drift: Vec::new(),
    };
    state.node_states.record(
        NodeState {
            node: "n".into(),
            observed_at: Utc::now(),
            roles: ["app-dev", "database", "websocket", "vpn"]
                .map(|r| (r.to_owned(), in_sync.clone()))
                .into(),
            tools: [(
                "apt".to_owned(),
                installed
                    .iter()
                    .map(|p| (p.to_string(), "1.0".to_owned()))
                    .collect(),
            )]
            .into(),
            settings: "s".into(),
            role_settings: Some(orbit_proto::RoleSettings::default().digest()),
            // The bridge its websocket record and database server bind ([`fleet`]).
            bridge_address: Some("10.253.0.1".into()),
            reserved: Default::default(),
        },
        Utc::now(),
    );
}

/// An apt Tool on `n` that should be installed, at any version.
async fn wanted(package: &str) -> i64 {
    tdb::insert(
        &tdb::NewTool {
            node: "n",
            manager: "apt",
            package,
            desired_version: None,
            version_constraint: None,
            apt_repository_id: None,
            release: None,
            status: "installing",
            installed_version: None,
            owned: false,
        },
        Utc::now(),
    )
    .await
    .unwrap()
    .id
}

#[test]
fn node_converge_resumes_with_the_plan_it_stored() {
    restart_with(
        async |agent, state| {
            fleet(agent).await;
            wanted("jq").await;
            wanted("ripgrep").await;
            // Roles in sync, neither Tool installed: the converge sends both Tools.
            report(state, &[]);
            (Method::POST, "/api/v1/nodes/n/converge".into(), None)
        },
        // The new Gateway hears ripgrep installed (by the order in flight). A plan made now would send jq alone, and
        // the agent's journal would answer for both: ripgrep would never be recorded.
        async |state| report(state, &["ripgrep"]),
        async |done, runs| {
            assert!(of(&runs, action::NODE_CONVERGE).is_empty());
            let sent = of(&runs, action::TOOL_CONVERGE);
            assert_eq!(sent.len(), 1);
            assert_eq!(sent[0]["tools"].as_array().unwrap().len(), 2);
            for tool in tdb::list("n").await.unwrap() {
                assert_eq!(tool.status, "installed", "{tool:?}");
            }
            assert_eq!(done["result"]["nodes"]["n"]["status"], "converged");
        },
    );
}

#[test]
fn converge_of_several_nodes_resumes_and_each_node_converges_once() {
    restart_with(
        async |agent, _| {
            fleet(agent).await;
            let body = json!({"nodes": ["n", "db2"]});
            (Method::POST, "/api/v1/nodes/converge".into(), Some(body))
        },
        // The new Gateway hears `n` report, so it compares the bridge its server and listener bind.
        async |state| report(state, &[]),
        async |done, runs| {
            let mut nodes: Vec<_> = runs
                .iter()
                .filter(|r| r.kind == action::NODE_CONVERGE)
                .map(|r| r.node.as_str())
                .collect();
            nodes.sort();
            assert_eq!(nodes, ["db2", "n"]);
            assert_eq!(done["result"]["nodes"]["db2"]["status"], "converged");
            assert_eq!(done["result"]["nodes"]["n"]["status"], "converged");
            assert_eq!(
                db::get_role("db2", "database")
                    .await
                    .unwrap()
                    .unwrap()
                    .status,
                "active"
            );
        },
    );
}

#[test]
fn a_converge_that_stored_no_plan_plans_from_the_next_report() {
    let dir = std::env::temp_dir().join(format!("orbit-gateway-resume-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(answer);
    let app = crate::app::testing_on(&dir.join("gateway.db"), &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let state = state(&app).await;
        fleet(&agent).await;
        // A Gateway that stopped right after it recorded the Operation.
        let op = crate::operations::record(
            "n",
            crate::operations::kind::NODE_CONVERGE,
            json!({"roles": null, "full": false}),
        )
        .await
        .unwrap();
        report(&state, &[]);
        crate::operations::resume(&state).await.unwrap();
        let done = finished(&state, &op.id.to_string()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert_eq!(done["result"]["nodes"]["n"]["status"], "unchanged");
        assert!(agent.runs().is_empty());
    }));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A resumed converge whose stored plan has no work still binds the node's services to its bridge: it waits for the
/// node's next report, which names a bridge the database server does not bind yet, and sends the server again under
/// the step's own order id.
#[test]
fn a_resumed_converge_with_an_empty_plan_rebinds_from_the_next_report() {
    let dir = std::env::temp_dir().join(format!("orbit-gateway-resume-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(answer);
    let app = crate::app::testing_on(&dir.join("gateway.db"), &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let state = state(&app).await;
        fleet(&agent).await;
        let server = ddb::get_server("pg").await.unwrap().unwrap();
        // The server started before the bridge existed.
        ddb::set_server_active(server.id, "10.0.0.7", None, Utc::now())
            .await
            .unwrap();
        // A Gateway that stopped after it stored a plan with no work.
        let op = crate::operations::record(
            "n",
            crate::operations::kind::NODE_CONVERGE,
            json!({"roles": null, "full": false}),
        )
        .await
        .unwrap();
        let empty = json!({"work": {"roles": [], "tools": [], "unchanged": ["role:app-dev"]}, "observed_at": null});
        db::put_operation_plan(op.id, &json!({"nodes": {"n": empty}}))
            .await
            .unwrap();
        crate::operations::resume(&state).await.unwrap();
        // The node's next report reaches the new Gateway a moment later.
        tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
        report(&state, &[]);
        let done = finished(&state, &op.id.to_string()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        let sent: Vec<_> = agent
            .runs()
            .into_iter()
            .filter(|r| r.kind == action::DATABASE_SERVER_CREATE)
            .collect();
        assert_eq!(sent.len(), 1, "{done}");
        assert_eq!(
            sent[0].order,
            format!("{}.database-server.create.rebind-{}", op.id, server.id)
        );
    }));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A resumed converge whose stored plan has no work, on a node that sends no report, fails rather than drop the rebind
/// of a database server whose bridge address it cannot compare.
#[test]
fn a_resumed_converge_without_a_report_fails_rather_than_drop_a_rebind() {
    let dir = std::env::temp_dir().join(format!("orbit-gateway-resume-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(answer);
    let app = crate::app::testing_on(&dir.join("gateway.db"), &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let state = state(&app).await;
        fleet(&agent).await;
        let server = ddb::get_server("pg").await.unwrap().unwrap();
        ddb::set_server_active(server.id, "10.0.0.7", None, Utc::now())
            .await
            .unwrap();
        let op = crate::operations::record(
            "n",
            crate::operations::kind::NODE_CONVERGE,
            json!({"roles": null, "full": false}),
        )
        .await
        .unwrap();
        let empty = json!({"work": {"roles": [], "tools": [], "unchanged": ["role:app-dev"]}, "observed_at": null});
        db::put_operation_plan(op.id, &json!({"nodes": {"n": empty}}))
            .await
            .unwrap();
        crate::operations::resume(&state).await.unwrap();
        let done = finished(&state, &op.id.to_string()).await;
        assert_eq!(done["status"], "failed", "{done}");
        assert!(done.to_string().contains("node.report_missing"), "{done}");
        assert!(of(&agent.runs(), action::DATABASE_SERVER_CREATE).is_empty());
    }));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// `node.converge` names each database server on the node with the Gateway's status, so the agent starts only the
/// containers of active servers again: never one whose create failed.
#[test]
fn node_converge_names_each_database_server_with_its_status() {
    let dir = std::env::temp_dir().join(format!("orbit-gateway-resume-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(answer);
    let app = crate::app::testing_on(&dir.join("gateway.db"), &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let state = state(&app).await;
        fleet(&agent).await;
        let now = Utc::now();
        let broken = ddb::upsert_server("broken", "mysql", "n", "8.4", 3306, now)
            .await
            .unwrap()
            .unwrap();
        ddb::set_server_status(broken, "failed", None, now)
            .await
            .unwrap();
        // The database role drifted: its server container is down.
        report(&state, &[]);
        let mut drifted = state.node_states.fresh("n", Utc::now()).unwrap();
        drifted.roles.get_mut("database").unwrap().drift =
            vec!["database server pg container running".into()];
        state.node_states.record(drifted, Utc::now());
        let (status, body) = call(
            &state,
            Method::POST,
            "/api/v1/nodes/n/converge",
            Some(json!({"roles": ["database"]})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let done = finished(&state, body["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        let sent = of(&agent.runs(), action::NODE_CONVERGE);
        assert_eq!(sent.len(), 1, "{done}");
        assert_eq!(
            sent[0]["database_servers"],
            json!([
                {"slug": "broken", "driver": "mysql", "port": 3306, "status": "failed"},
                {"slug": "pg", "driver": "pgsql", "port": 5432, "status": "active"},
            ])
        );
    }));
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn tool_install_resumes_and_installs_the_tool() {
    restart_during(
        async |agent| {
            fleet(agent).await;
            let body = json!({"node": "n", "manager": "apt", "package": "jq"});
            (Method::POST, "/api/v1/tools".into(), Some(body))
        },
        async |done, runs| {
            let id = done["input"]["tool_id"].as_i64().unwrap();
            assert_eq!(of(&runs, action::TOOL_INSTALL)[0]["package"], "jq");
            let tool = tdb::get(id).await.unwrap().unwrap();
            assert_eq!(tool.status, "installed");
            assert_eq!(tool.installed_version.as_deref(), Some("1.0"));
        },
    );
}

#[test]
fn an_agent_tool_update_resumes_and_waits_for_the_swap_again() {
    let release = json!({"url": "https://example.com/orbit-agent.tar.gz", "sha256": "a".repeat(64),
        "source": "orbit-agent/orbit-agent"});
    restart_with(
        async |agent, _| {
            fleet(agent).await;
            let id = tdb::find("n", "agent", "orbit-agent")
                .await
                .unwrap()
                .unwrap()
                .id;
            let body = json!({"desired_version": "v2", "release": release});
            (
                Method::POST,
                format!("/api/v1/tools/{id}/update"),
                Some(body),
            )
        },
        // The heartbeat after the swap reaches only the new Gateway.
        async |state| {
            state.agents.record(orbit_proto::Heartbeat {
                node: "n".into(),
                version: "0.1.0".into(),
                started_at: Utc::now(),
                sent_at: Utc::now(),
                runtime_version: Some("v2".into()),
                sha256: None,
                install: Some(orbit_proto::InstallRecord {
                    id: SWAP.parse().unwrap(),
                    version: "v2".into(),
                    previous: "v1".into(),
                    outcome: orbit_proto::InstallOutcome::Installed,
                    error: None,
                    at: Utc::now(),
                }),
                seal_key: String::new(),
            })
        },
        async |done, runs| {
            assert_eq!(of(&runs, action::TOOL_UPDATE).len(), 1);
            assert_eq!(done["result"]["installed_version"], "v2");
            let tool = tdb::find("n", "agent", "orbit-agent")
                .await
                .unwrap()
                .unwrap();
            assert_eq!(tool.status, "installed");
            assert_eq!(tool.installed_version.as_deref(), Some("v2"));
        },
    );
}

#[test]
fn tool_remove_resumes_and_deletes_the_tool() {
    restart_during(
        async |agent| {
            fleet(agent).await;
            let id = wanted("jq").await;
            tdb::set_installed(id, Some("1.0"), Utc::now())
                .await
                .unwrap();
            (Method::DELETE, format!("/api/v1/tools/{id}"), None)
        },
        async |done, runs| {
            let id = done["input"]["tool_id"].as_i64().unwrap();
            assert_eq!(of(&runs, action::TOOL_REMOVE)[0]["package"], "jq");
            assert!(tdb::get(id).await.unwrap().is_none());
        },
    );
}

#[test]
fn tool_converge_resumes() {
    restart_during(
        async |agent| {
            fleet(agent).await;
            wanted("jq").await;
            (Method::POST, "/api/v1/nodes/n/tools/converge".into(), None)
        },
        async |_, runs| {
            assert_eq!(of(&runs, action::TOOL_CONVERGE).len(), 1);
            let jq = tdb::find("n", "apt", "jq").await.unwrap().unwrap();
            assert_eq!(jq.status, "installed");
        },
    );
}

#[test]
fn apt_repository_add_resumes_with_the_stored_login() {
    restart_during(
        async |agent| {
            fleet(agent).await;
            let definition = json!({
                "uris": ["https://cli.github.com/packages"],
                "suites": ["stable"],
                "components": ["main"],
                "signing_key": {"url": "https://cli.github.com/packages/githubcli-archive-keyring.gpg",
                    "fingerprint": "0123456789ABCDEF0123456789ABCDEF01234567"},
                "auth": {"login": "deploy", "password": "repo-secret"},
            });
            let body = json!({"node": "n", "name": "github-cli", "definition": definition});
            (Method::POST, "/api/v1/apt-repositories".into(), Some(body))
        },
        async |_, runs| {
            let sent = of(&runs, action::TOOL_APT_REPOSITORY_ADD);
            assert_eq!(sent.len(), 1);
            assert_eq!(sent[0]["repository"]["auth"]["password"], "repo-secret");
            let repo = tdb::find_repository("n", "github-cli")
                .await
                .unwrap()
                .unwrap();
            assert_eq!(repo.status, "ready");
            assert_operations_hold_none_of(&["repo-secret"]).await;
        },
    );
}

#[test]
fn apt_repository_remove_resumes_and_deletes_the_repository() {
    restart_during(
        async |agent| {
            fleet(agent).await;
            let definition =
                json!({"uris": ["https://cli.github.com/packages"], "suites": ["stable"]});
            let repo = tdb::upsert_repository("n", "github-cli", &definition, None, Utc::now())
                .await
                .unwrap();
            tdb::set_repository_status(repo.id, "ready", None, Utc::now())
                .await
                .unwrap();
            (
                Method::DELETE,
                format!("/api/v1/apt-repositories/{}", repo.id),
                None,
            )
        },
        async |_, runs| {
            assert_eq!(
                of(&runs, action::TOOL_APT_REPOSITORY_REMOVE)[0]["name"],
                "github-cli"
            );
            assert!(
                tdb::find_repository("n", "github-cli")
                    .await
                    .unwrap()
                    .is_none()
            );
        },
    );
}

/// What a node.add across a Gateway restart came to.
struct NodeAdd {
    id: String,
    done: Value,
    runs: Vec<Run>,
    resent: Vec<String>,
    /// The SSH steps both Gateways ran.
    bootstraps: usize,
    /// Each role of `n` with its status, after the Operation.
    roles: Vec<(String, String)>,
    /// The NATS key the SSH step installed, and the one the Gateway holds at the end.
    installed_key: String,
    stored_key: Option<String>,
}

/// The agent of node `n` heartbeats with its seal key, as it does once it runs with node.add's NATS key.
async fn agent_heartbeat(agent: &Agent) {
    db::record_seal_key("n", &agent.seal_key("n"))
        .await
        .unwrap();
    db::record_heartbeat("n", "0.1.0", Utc::now())
        .await
        .unwrap();
}

/// Adds node `n` with `roles` on a Gateway whose agent holds the receipts of `held` and heartbeats when
/// `heartbeat_first` is set; stops that Gateway once `stopped` holds for the Operation, then starts it again on the same
/// file, where the agent heartbeats and answers every order.
fn node_add_across_a_restart(
    roles: &[&str],
    held: Option<&'static str>,
    heartbeat_first: bool,
    stopped: impl AsyncFn(&Agent, uuid::Uuid) -> bool,
) -> NodeAdd {
    let dir = std::env::temp_dir().join(format!("orbit-gateway-resume-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("gateway.db");
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(|kind, params| {
        Ok(match kind {
            action::ROLE_ADD => json!({"role": params["role"]}),
            _ => json!({}),
        })
    });
    let bootstrap = Arc::new(crate::bootstrap::testing::FakeBootstrap::default());
    let app =
        || crate::app::testing_on_with(&path, &key, Arc::clone(&agent), Arc::clone(&bootstrap));

    let first = app();
    let id = laravel::testing::__run(first.scope(async || {
        crate::app::migrate().await.unwrap();
        let state = state(&first).await;
        if let Some(kind) = held {
            agent.hold_kind(kind);
        }
        let body =
            json!({"name": "n", "host": "10.0.0.9", "ssh_host_fingerprint": FP, "roles": roles});
        let (status, res) = call(&state, Method::POST, "/api/v1/nodes", Some(body)).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let id = res["data"]["id"].as_str().unwrap().to_owned();
        let op: uuid::Uuid = id.parse().unwrap();
        let mut beat = false;
        for _ in 0..500 {
            // The agent runs with node.add's key once the Gateway issued it.
            if heartbeat_first
                && !beat
                && db::get_node("n").await.unwrap().unwrap().nats_key.is_some()
            {
                agent_heartbeat(&agent).await;
                beat = true;
            }
            if stopped(&agent, op).await {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(
            stopped(&agent, op).await,
            "the first Gateway never reached the stop"
        );
        let (_, res) = call(
            &state,
            Method::GET,
            &format!("/api/v1/operations/{id}"),
            None,
        )
        .await;
        assert_eq!(res["data"]["status"], "running");
        id
    }));
    // The first Gateway's runtime is gone, and its job with it.
    agent.hold(false);

    let second = app();
    let (done, roles, stored_key) = laravel::testing::__run(second.scope(async || {
        let state = state(&second).await;
        crate::operations::resume(&state).await.unwrap();
        agent_heartbeat(&agent).await;
        let done = finished(&state, &id).await;
        let stored = db::get_node("n").await.unwrap().unwrap().nats_key;
        (done, roles_of_n().await, stored)
    }));
    std::fs::remove_dir_all(&dir).unwrap();
    let mut orders: Vec<_> = agent.runs().iter().map(|r| r.order.clone()).collect();
    orders.sort();
    orders.dedup();
    assert_eq!(
        orders.len(),
        agent.runs().len(),
        "an order ran twice: {:?}",
        agent.runs()
    );
    let bootstraps = bootstrap.targets.lock().unwrap().len();
    let seed = bootstrap.seeds.lock().unwrap()[0].clone();
    let installed_key = nkeys::KeyPair::from_seed(&seed).unwrap().public_key();
    NodeAdd {
        id,
        done,
        runs: agent.runs(),
        resent: agent.resent(),
        bootstraps,
        roles,
        installed_key,
        stored_key,
    }
}

/// The resumed node.add succeeded once: one SSH step, one `node.setup` (with `harden_ssh`), one `role.add` per role,
/// each for its own role, and every role active.
fn assert_added_once(add: &NodeAdd, roles: &[&str]) {
    assert_eq!(add.done["status"], "succeeded", "{}", add.done);
    assert_eq!(
        add.bootstraps, 1,
        "the resumed node.add logged in over SSH again"
    );
    assert_eq!(add.done["result"]["roles_added"], json!(roles));
    // The key the agent runs with is the one the Gateway holds: no second key after the SSH step.
    assert_eq!(add.stored_key.as_deref(), Some(add.installed_key.as_str()));
    let setup = of(&add.runs, action::NODE_SETUP);
    assert_eq!(setup.len(), 1);
    assert_eq!(setup[0]["harden_ssh"], true);
    let added: Vec<_> = of(&add.runs, action::ROLE_ADD)
        .iter()
        .map(|p| p["role"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(added, roles);
    let active: Vec<_> = roles
        .iter()
        .map(|r| (r.to_string(), "active".to_string()))
        .collect();
    assert_eq!(add.roles, active);
    for run in add.runs.iter().filter(|r| r.kind == action::ROLE_ADD) {
        assert_eq!(
            run.order,
            format!(
                "{}.role.add.{}",
                add.id,
                run.params["role"].as_str().unwrap()
            )
        );
    }
}

async fn roles_of_n() -> Vec<(String, String)> {
    db::list_roles("n")
        .await
        .unwrap()
        .into_iter()
        .map(|r| (r.role, r.status))
        .collect()
}

#[test]
fn node_add_resumes_after_its_bootstrap_without_a_second_ssh_step_or_key() {
    let add = node_add_across_a_restart(&["app-dev"], None, false, async |_, op| {
        db::operation_step(op, "bootstrap").await.unwrap().is_some()
    });
    assert_added_once(&add, &["app-dev"]);
}

#[test]
fn node_add_resumes_after_node_setup_closed_root_login() {
    let add =
        node_add_across_a_restart(&["app-dev"], Some(action::ROLE_ADD), true, async |_, op| {
            db::operation_step(op, "setup").await.unwrap().is_some()
        });
    assert_added_once(&add, &["app-dev"]);
    // node.setup finished before the restart: it was not sent again.
    assert!(
        add.resent.iter().all(|o| !o.contains(".node.setup.")),
        "{:?}",
        add.resent
    );
}

/// A node.setup that runs long (apt waits for the dpkg lock on a fresh node) and is still running at the restart is
/// waited for under its own id, not failed and not sent again as a new order.
#[test]
fn node_add_resumes_a_node_setup_in_flight() {
    let add = node_add_across_a_restart(
        &["app-dev"],
        Some(action::NODE_SETUP),
        true,
        async |agent, _| agent.runs().iter().any(|r| r.kind == action::NODE_SETUP),
    );
    assert_added_once(&add, &["app-dev"]);
    assert_eq!(add.resent, [format!("{}.node.setup.0", add.id)]);
}

#[test]
fn node_add_resumes_a_role_install_in_flight_and_sends_the_next_role_under_its_own_id() {
    let add = node_add_across_a_restart(
        &["app-dev", "database"],
        Some(action::ROLE_ADD),
        true,
        async |agent, _| agent.runs().iter().any(|r| r.kind == action::ROLE_ADD),
    );
    assert_added_once(&add, &["app-dev", "database"]);
    // The install in flight was waited for under its own id; database got its own order.
    assert_eq!(add.resent, [format!("{}.role.add.app-dev", add.id)]);
}

/// Finding 5: when `node.add` stops after `role.add` for `websocket` succeeds but before
/// `websocket.registry_apply` finishes, the role is still `pending` (not `active`), so a resumed
/// `node.add` does not skip it and completes `apply_on` before marking `websocket` active.
#[test]
fn node_add_resumes_websocket_registry_apply_without_skipping_role() {
    let dir =
        std::env::temp_dir().join(format!("orbit-gateway-resume-ws-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("gateway.db");
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(answer);
    let bootstrap = Arc::new(crate::bootstrap::testing::FakeBootstrap::default());
    let app =
        || crate::app::testing_on_with(&path, &key, Arc::clone(&agent), Arc::clone(&bootstrap));

    let first = app();
    let id = laravel::testing::__run(first.scope(async || {
        crate::app::migrate().await.unwrap();
        let state = state(&first).await;
        agent.hold_kind(action::WEBSOCKET_REGISTRY_APPLY);
        let body = json!({
            "name": "n",
            "host": "10.0.0.9",
            "ssh_host_fingerprint": FP,
            "roles": ["websocket"],
        });
        let (status, res) = call(&state, Method::POST, "/api/v1/nodes", Some(body)).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let id = res["data"]["id"].as_str().unwrap().to_owned();
        let mut beat = false;
        for _ in 0..500 {
            if !beat && db::get_node("n").await.unwrap().unwrap().nats_key.is_some() {
                agent_heartbeat(&agent).await;
                beat = true;
            }
            if agent
                .runs()
                .iter()
                .any(|r| r.kind == action::WEBSOCKET_REGISTRY_APPLY)
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(
            agent
                .runs()
                .iter()
                .any(|r| r.kind == action::WEBSOCKET_REGISTRY_APPLY),
            "websocket.registry_apply never reached the agent"
        );
        // Because apply_on has not finished yet, websocket must still be `pending`, never `active`.
        assert_eq!(roles_of_n().await, [("websocket".into(), "pending".into())]);
        assert!(wdb::node_records().await.unwrap().is_empty());
        id
    }));
    agent.hold(false);

    let second = app();
    laravel::testing::__run(second.scope(async || {
        let state = state(&second).await;
        crate::operations::resume(&state).await.unwrap();
        agent_heartbeat(&agent).await;
        let done = finished(&state, &id).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert_eq!(roles_of_n().await, [("websocket".into(), "active".into())]);
        let records = wdb::node_records().await.unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].node, "n");
    }));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Finding 1 resume: resumed `node.add` and `node.remove` operations reclaim the per-node lock,
/// refusing concurrent mutations on that node with `409 operation.target_busy`.
#[test]
fn resumed_node_add_and_node_remove_hold_per_node_lock() {
    let dir = std::env::temp_dir().join(format!(
        "orbit-gateway-resume-lock-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("gateway.db");
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(answer);
    let bootstrap = Arc::new(crate::bootstrap::testing::FakeBootstrap::default());
    let app =
        || crate::app::testing_on_with(&path, &key, Arc::clone(&agent), Arc::clone(&bootstrap));

    // 1. Start node.add and stop while node.setup is in flight.
    let first = app();
    let add_id = laravel::testing::__run(first.scope(async || {
        crate::app::migrate().await.unwrap();
        let state = state(&first).await;
        agent.hold_kind(action::NODE_SETUP);
        let body = json!({"name": "n", "host": "10.0.0.9", "ssh_host_fingerprint": FP});
        let (status, res) = call(&state, Method::POST, "/api/v1/nodes", Some(body)).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let id = res["data"]["id"].as_str().unwrap().to_owned();
        let mut beat = false;
        for _ in 0..500 {
            if !beat && db::get_node("n").await.unwrap().unwrap().nats_key.is_some() {
                agent_heartbeat(&agent).await;
                beat = true;
            }
            if agent.runs().iter().any(|r| r.kind == action::NODE_SETUP) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(agent.runs().iter().any(|r| r.kind == action::NODE_SETUP));
        id
    }));

    // Resume node.add while agent still holds node.setup: concurrent remove and role_add refuse 409 operation.target_busy.
    let second = app();
    laravel::testing::__run(second.scope(async || {
        let state = state(&second).await;
        crate::operations::resume(&state).await.unwrap();
        agent_heartbeat(&agent).await;

        let (status, res) = call(
            &state,
            Method::DELETE,
            "/api/v1/nodes/n",
            Some(json!({"force": true})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{res}");
        assert_eq!(res["error"]["code"], "operation.target_busy");

        let (status, res) = call(
            &state,
            Method::POST,
            "/api/v1/nodes/n/roles",
            Some(json!({"role": "database"})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{res}");
        assert_eq!(res["error"]["code"], "operation.target_busy");
    }));

    // Release node.setup and finish node.add on a third Gateway instance, then start a held node.remove.
    agent.hold(false);
    let third = app();
    let remove_id = laravel::testing::__run(third.scope(async || {
        let state = state(&third).await;
        crate::operations::resume(&state).await.unwrap();
        agent_heartbeat(&agent).await;
        let done = finished(&state, &add_id).await;
        assert_eq!(done["status"], "succeeded", "{done}");

        agent.hold_kind(action::NODE_REMOVE);
        let (status, res) = call(
            &state,
            Method::DELETE,
            "/api/v1/nodes/n",
            Some(json!({"force": true})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let remove_id = res["data"]["id"].as_str().unwrap().to_owned();
        for _ in 0..500 {
            if agent.runs().iter().any(|r| r.kind == action::NODE_REMOVE) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(agent.runs().iter().any(|r| r.kind == action::NODE_REMOVE));
        remove_id
    }));

    // Resume node.remove while agent still holds node.remove: role:add gateway refuses 409 operation.target_busy.
    let fourth = app();
    laravel::testing::__run(fourth.scope(async || {
        let state = state(&fourth).await;
        crate::operations::resume(&state).await.unwrap();
        agent_heartbeat(&agent).await;

        let (status, res) = call(
            &state,
            Method::POST,
            "/api/v1/nodes/n/roles",
            Some(json!({"role": "gateway"})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{res}");
        assert_eq!(res["error"]["code"], "operation.target_busy");
        assert!(db::get_role("n", "gateway").await.unwrap().is_none());
    }));

    // Release node.remove and finish on a fifth Gateway instance: node is removed.
    agent.hold(false);
    let fifth = app();
    laravel::testing::__run(fifth.scope(async || {
        let state = state(&fifth).await;
        crate::operations::resume(&state).await.unwrap();
        agent_heartbeat(&agent).await;
        let done = finished(&state, &remove_id).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert!(db::get_node("n").await.unwrap().is_none());
    }));
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn instance_setup_resumes_from_operation_secret_without_plaintext_commands_in_params() {
    let secret = "setup-resume-secret-token-42";
    restart_during(
        async |agent| {
            let id = fleet(agent).await;
            let p = crate::db::projects::get_project("shop")
                .await
                .unwrap()
                .unwrap();
            idb::save_setup_steps(
                p.id,
                &[idb::SetupStep {
                    name: "auth".into(),
                    command: format!("export TOKEN={secret} && composer install"),
                    timeout_seconds: 240,
                    inputs: vec!["composer.lock".into()],
                }],
            )
            .await
            .unwrap();
            (Method::POST, format!("/api/v1/instances/{id}/setup"), None)
        },
        async |done, runs| {
            let sent = of(&runs, action::INSTANCE_SETUP);
            assert_eq!(sent.len(), 1);
            assert_eq!(
                sent[0]["steps"][0]["command"],
                format!("export TOKEN={secret} && composer install")
            );
            assert!(!done.to_string().contains(secret), "{done}");
            assert!(!done.to_string().contains("composer install"), "{done}");
            assert_operations_hold_none_of(&[secret, "composer install"]).await;
        },
    );
}

#[test]
fn instance_setup_refuses_steps_changed_during_gateway_restart() {
    let dir = std::env::temp_dir().join(format!(
        "orbit-gateway-setup-changed-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("gateway.db");
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(answer);

    let first = crate::app::testing_on(&path, &key, Arc::clone(&agent));
    let id = laravel::testing::__run(first.scope(async || {
        crate::app::migrate().await.unwrap();
        let state = state(&first).await;
        let inst = fleet(&agent).await;
        let p = crate::db::projects::get_project("shop")
            .await
            .unwrap()
            .unwrap();
        idb::save_setup_steps(
            p.id,
            &[idb::SetupStep {
                name: "auth".into(),
                command: "echo initial-secret-1".into(),
                timeout_seconds: 240,
                inputs: vec![],
            }],
        )
        .await
        .unwrap();
        agent.hold(true);
        let (st, res) = call(
            &state,
            Method::POST,
            &format!("/api/v1/instances/{inst}/setup"),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::ACCEPTED, "{res}");
        let id = res["data"]["id"].as_str().unwrap().to_owned();
        for _ in 0..200 {
            if agent
                .runs()
                .iter()
                .any(|r| r.kind == action::INSTANCE_SETUP)
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        // Change the Project's setup steps before the second Gateway resumes.
        idb::save_setup_steps(
            p.id,
            &[idb::SetupStep {
                name: "auth".into(),
                command: "echo changed-secret-2".into(),
                timeout_seconds: 240,
                inputs: vec![],
            }],
        )
        .await
        .unwrap();
        id
    }));

    agent.hold(false);
    let second = crate::app::testing_on(&path, &key, Arc::clone(&agent));
    laravel::testing::__run(second.scope(async || {
        let state = state(&second).await;
        operations::resume(&state).await.unwrap();
        let done = finished(&state, &id).await;
        assert_eq!(done["status"], "failed", "{done}");
        assert!(
            done["error"]
                .as_str()
                .unwrap_or_default()
                .starts_with("instance.step_not_admitted:"),
            "{done}"
        );
        assert_operations_hold_none_of(&["initial-secret-1", "changed-secret-2"]).await;
    }));
    std::fs::remove_dir_all(&dir).unwrap();
}

async fn second_shop_instance(name: &str) -> i64 {
    let p = crate::db::projects::get_project("shop")
        .await
        .unwrap()
        .unwrap();
    let now = Utc::now();
    let i = idb::insert(
        &idb::NewInstance {
            project_id: p.id,
            node: "n".into(),
            name: name.into(),
            branch: Some(name.into()),
            root: None,
            domain: None,
            source_instance_id: None,
            environment: serde_json::Map::new(),
        },
        now,
    )
    .await
    .unwrap();
    idb::set_status(i.id, idb::status::ACTIVE, now)
        .await
        .unwrap();
    i.id
}

#[test]
fn websocket_rotate_rollout_answers_each_instance_from_its_own_step_after_restart() {
    let inst1_cell = Arc::new(std::sync::Mutex::new(0i64));
    let inst2_cell = Arc::new(std::sync::Mutex::new(0i64));
    let i1_setup = Arc::clone(&inst1_cell);
    let i2_setup = Arc::clone(&inst2_cell);
    let i1_between = Arc::clone(&inst1_cell);
    let i2_between = Arc::clone(&inst2_cell);
    let i1_check = Arc::clone(&inst1_cell);
    let i2_check = Arc::clone(&inst2_cell);
    restart(
        false,
        Some(action::INSTANCE_CONNECTION_ENVIRONMENT),
        async move |agent, _| {
            let i1 = fleet(agent).await;
            let i2 = second_shop_instance("feat").await;
            *i1_setup.lock().unwrap() = i1;
            *i2_setup.lock().unwrap() = i2;
            let app = wdb::get("chat").await.unwrap().unwrap();
            wdb::set_target(i1, app.id, Utc::now()).await.unwrap();
            (
                Method::POST,
                "/api/v1/websocket-apps/chat/rotate".into(),
                None,
            )
        },
        async move |_| {
            // Simulate live attachment list shifting before resume: i1 leaves and i2 becomes the
            // first item in attached_instance_ids. With counted ids, i2 would get `.0` and receive
            // i1's journaled Ok without ever running on the agent.
            let app = wdb::get("chat").await.unwrap().unwrap();
            let i1 = *i1_between.lock().unwrap();
            let i2 = *i2_between.lock().unwrap();
            wdb::delete_target(i1, app.id).await.unwrap();
            wdb::set_target(i2, app.id, Utc::now()).await.unwrap();
        },
        async move |done, runs| {
            let op_id = done["id"].as_str().unwrap();
            let i1 = *i1_check.lock().unwrap();
            let i2 = *i2_check.lock().unwrap();
            let app = wdb::get("chat").await.unwrap().unwrap();
            let env_runs: Vec<&Run> = runs
                .iter()
                .filter(|r| r.kind == action::INSTANCE_CONNECTION_ENVIRONMENT)
                .collect();
            assert_eq!(env_runs.len(), 2, "both instances must run: {env_runs:?}");
            let r1 = env_runs
                .iter()
                .find(|r| r.params["instance_id"] == i1)
                .expect("instance 1 ran before restart");
            let r2 = env_runs
                .iter()
                .find(|r| r.params["instance_id"] == i2)
                .expect("instance 2 ran after restart");
            assert_eq!(
                r1.order,
                format!("{op_id}.instance.connection-environment.instance-{i1}")
            );
            assert_eq!(
                r2.order,
                format!("{op_id}.instance.connection-environment.instance-{i2}")
            );
            assert_eq!(
                written(&r2.params)["REVERB_APP_SECRET"],
                app.secret.as_str()
            );
        },
    );
}

#[test]
fn conn_pairing_revoke_answers_each_instance_from_its_own_step_after_restart() {
    let dir = std::env::temp_dir().join(format!("orbit-gateway-revoke-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("gateway.db");
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(|kind, params| {
        Ok(match kind {
            action::CONN_SESSION_REVOKE => json!({"revoked": params["subjects"], "absent": []}),
            _ => json!({}),
        })
    });

    let first = crate::app::testing_on(&path, &key, Arc::clone(&agent));
    let (op_id, i1, i2) = laravel::testing::__run(first.scope(async || {
        crate::app::migrate().await.unwrap();
        let state = state(&first).await;
        let i1 = fleet(&agent).await;
        let i2 = second_shop_instance("feat").await;
        let now = Utc::now();
        let h1 = crate::db::conn::insert_issuing(i1, "consumer", "subj-1", now)
            .await
            .unwrap();
        let h2 = crate::db::conn::insert_issuing(i2, "consumer", "subj-2", now)
            .await
            .unwrap();
        crate::db::conn::mark_held_revoking(h1, now).await.unwrap();
        crate::db::conn::mark_held_revoking(h2, now).await.unwrap();

        agent.hold_kind(action::CONN_SESSION_REVOKE);
        let op = operations::start(
            &state,
            "n",
            operations::conn::REVOKE,
            json!({"consumer": "consumer", "serving": "n"}),
            move |st| operations::conn::pairing_revoke(st, "consumer".into(), "n".into()),
        )
        .await
        .unwrap();
        let id = op.id.to_string();
        for _ in 0..200 {
            if agent
                .runs()
                .iter()
                .any(|r| r.kind == action::CONN_SESSION_REVOKE && r.params["instance_id"] == i1)
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(
            agent
                .runs()
                .iter()
                .any(|r| r.kind == action::CONN_SESSION_REVOKE && r.params["instance_id"] == i1),
            "instance 1 revoke never reached the agent"
        );
        // Simulate instance 1's delete_held completing just before the Gateway crashed, so on
        // resume revoking_instances returns only [i2].
        crate::db::conn::delete_held(&[h1]).await.unwrap();
        (id, i1, i2)
    }));

    agent.hold(false);
    let second = crate::app::testing_on(&path, &key, Arc::clone(&agent));
    laravel::testing::__run(second.scope(async || {
        let state = state(&second).await;
        operations::resume(&state).await.unwrap();
        let done = finished(&state, &op_id).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        let revokes: Vec<Run> = agent
            .runs()
            .into_iter()
            .filter(|r| r.kind == action::CONN_SESSION_REVOKE)
            .collect();
        assert_eq!(revokes.len(), 2, "both instances must revoke: {revokes:?}");
        let r1 = revokes
            .iter()
            .find(|r| r.params["instance_id"] == i1)
            .expect("instance 1 revoked");
        let r2 = revokes
            .iter()
            .find(|r| r.params["instance_id"] == i2)
            .expect("instance 2 revoked after restart");
        assert_eq!(
            r1.order,
            format!("{op_id}.conn.session-revoke.instance-{i1}")
        );
        assert_eq!(
            r2.order,
            format!("{op_id}.conn.session-revoke.instance-{i2}")
        );
        assert_eq!(r2.params["subjects"], json!(["subj-2"]));
        assert!(
            crate::db::conn::revoking_instances("consumer", "n")
                .await
                .unwrap()
                .is_empty()
        );
    }));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Seeds online node `n` with the given `(role, status)` entries and the fake agent's seal key.
async fn seed_online_node_with_roles(agent: &Agent, roles: &[(&str, &str)]) {
    let now = Utc::now();
    db::insert_node("n", "10.0.0.7", &[], now).await.unwrap();
    for (role, status) in roles {
        db::set_role("n", role, status, now).await.unwrap();
    }
    db::record_seal_key("n", &agent.seal_key("n"))
        .await
        .unwrap();
    db::record_heartbeat("n", "0.1.0", now).await.unwrap();
}

/// Online forced `node:remove` of a node with active and failed roles sends every non-protected
/// role removal in Orbit's canonical order under `<op>.role.remove.<role>`, and then sends
/// `node.remove` before deleting the node.
#[test]
fn online_node_remove_removes_assigned_roles_including_failed_in_order_before_node_remove() {
    let dir = std::env::temp_dir().join(format!("orbit-node-remove-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("gateway.db");
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(answer);

    let app = crate::app::testing_on(&path, &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let state = state(&app).await;
        // Insert in non-canonical order and include a failed role to verify canonical order and
        // that failed roles are also removed (Orbit's NodeRemovalPlan removes every recorded role).
        seed_online_node_with_roles(
            &agent,
            &[
                ("websocket", "active"),
                ("app-dev", "active"),
                ("database", "failed"),
            ],
        )
        .await;

        let (status, res) = call(
            &state,
            Method::DELETE,
            "/api/v1/nodes/n",
            Some(json!({"force": true})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let id = res["data"]["id"].as_str().unwrap().to_owned();
        let done = finished(&state, &id).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert_eq!(done["result"]["contacted"], true, "{done}");
        assert_eq!(
            done["result"]["roles_removed"],
            json!(["app-dev", "database", "websocket"]),
            "{done}"
        );
        assert!(db::get_node("n").await.unwrap().is_none());
        assert!(db::list_roles("n").await.unwrap().is_empty());

        let runs = agent.runs();
        let summary: Vec<(&str, &str, Value)> = runs
            .iter()
            .map(|r| (r.kind.as_str(), r.order.as_str(), r.params.clone()))
            .collect();
        assert_eq!(
            summary,
            vec![
                (
                    action::ROLE_REMOVE,
                    format!("{id}.role.remove.app-dev").as_str(),
                    json!({"role": "app-dev", "purge": false}),
                ),
                (
                    action::ROLE_REMOVE,
                    format!("{id}.role.remove.database").as_str(),
                    json!({"role": "database", "purge": false}),
                ),
                (
                    action::ROLE_REMOVE,
                    format!("{id}.role.remove.websocket").as_str(),
                    json!({"role": "websocket", "purge": false}),
                ),
                (
                    action::NODE_REMOVE,
                    format!("{id}.node.remove.0").as_str(),
                    json!({}),
                ),
            ],
            "expected all non-protected role removals in Orbit's order before node.remove: {runs:?}"
        );
    }));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// When a role removal refuses (for example `instance.host_busy` from an Incus container still on
/// the host), online `node:remove` fails, never sends later role removals or `node.remove`,
/// releases the removal claim, keeps the node, and marks its unremoved claimed roles `failed`
/// (matching Orbit's `NodeRemovalRecords::fail`).
#[test]
fn online_node_remove_keeps_node_and_records_when_a_role_removal_refuses() {
    fn refuse_app_dev(kind: &str, params: &Value) -> Result<Value, String> {
        if kind == action::ROLE_REMOVE && params["role"] == "app-dev" {
            return Err(
                "instance.host_busy: Incus project orbit-instances still holds Instance containers; destroy the Instances first"
                    .into(),
            );
        }
        answer(kind, params)
    }

    let dir = std::env::temp_dir().join(format!("orbit-node-remove-busy-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("gateway.db");
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(refuse_app_dev);

    let app = crate::app::testing_on(&path, &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let state = state(&app).await;
        seed_online_node_with_roles(&agent, &[("app-dev", "active"), ("websocket", "active")])
            .await;

        let (status, res) = call(
            &state,
            Method::DELETE,
            "/api/v1/nodes/n",
            Some(json!({"force": true})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let id = res["data"]["id"].as_str().unwrap().to_owned();
        let done = finished(&state, &id).await;
        assert_eq!(done["status"], "failed", "{done}");
        assert!(
            done["error"]
                .as_str()
                .unwrap_or("")
                .starts_with("instance.host_busy:"),
            "{done}"
        );

        let runs = agent.runs();
        assert_eq!(runs.len(), 1, "stopped at the refusing role: {runs:?}");
        assert_eq!(runs[0].kind, action::ROLE_REMOVE);
        assert_eq!(runs[0].params["role"], "app-dev");
        assert_eq!(runs[0].order, format!("{id}.role.remove.app-dev"));

        let node = db::get_node("n")
            .await
            .unwrap()
            .expect("node kept on refusal");
        let roles: Vec<(&str, &str)> = node
            .roles
            .iter()
            .map(|r| (r.role.as_str(), r.status.as_str()))
            .collect();
        assert_eq!(roles, [("app-dev", "failed"), ("websocket", "failed")]);
        assert!(
            !db::node_removal::claimed("n").await.unwrap(),
            "removal claim released on failure"
        );
    }));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Resuming `node.remove` after a Gateway restart while a `role.remove` is in flight waits for
/// that role under `<op>.role.remove.<role>`, then removes the remaining roles and sends
/// `node.remove`.
#[test]
fn node_remove_resumes_role_removal_in_flight_and_finishes_remaining_steps() {
    restart(
        false,
        Some(action::ROLE_REMOVE),
        async |agent, _| {
            seed_online_node_with_roles(agent, &[("app-dev", "active"), ("websocket", "active")])
                .await;
            (
                Method::DELETE,
                "/api/v1/nodes/n".into(),
                Some(json!({"force": true})),
            )
        },
        async |_| {},
        async |done, runs| {
            let id = done["id"].as_str().unwrap();
            assert_eq!(done["result"]["contacted"], true, "{done}");
            assert_eq!(
                done["result"]["roles_removed"],
                json!(["app-dev", "websocket"]),
                "{done}"
            );
            assert!(db::get_node("n").await.unwrap().is_none());
            let orders: Vec<&str> = runs.iter().map(|r| r.order.as_str()).collect();
            assert_eq!(
                orders,
                [
                    format!("{id}.role.remove.app-dev"),
                    format!("{id}.role.remove.websocket"),
                    format!("{id}.node.remove.0"),
                ]
            );
        },
    );
}

/// Resuming `node.remove` after all role removals finished skips every recorded role step and
/// continues directly at `node.remove`.
#[test]
fn node_remove_resumes_at_node_remove_after_role_steps_completed() {
    let dir =
        std::env::temp_dir().join(format!("orbit-node-remove-resume-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("gateway.db");
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(answer);

    let first = crate::app::testing_on(&path, &key, Arc::clone(&agent));
    let id = laravel::testing::__run(first.scope(async || {
        crate::app::migrate().await.unwrap();
        let state = state(&first).await;
        seed_online_node_with_roles(&agent, &[("app-dev", "active"), ("websocket", "active")])
            .await;
        agent.hold_kind(action::NODE_REMOVE);
        let (status, res) = call(
            &state,
            Method::DELETE,
            "/api/v1/nodes/n",
            Some(json!({"force": true})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let id = res["data"]["id"].as_str().unwrap().to_owned();
        let reached = || {
            agent
                .runs()
                .iter()
                .any(|r| r.order.starts_with(&id) && r.kind == action::NODE_REMOVE)
        };
        for _ in 0..200 {
            if reached() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(
            reached(),
            "node.remove was never reached: {:?}",
            agent.runs()
        );
        let op_id: uuid::Uuid = id.parse().unwrap();
        assert!(
            db::operation_step(op_id, "role.remove.app-dev")
                .await
                .unwrap()
                .is_some()
        );
        assert!(
            db::operation_step(op_id, "role.remove.websocket")
                .await
                .unwrap()
                .is_some()
        );
        id
    }));
    agent.hold(false);

    let second = crate::app::testing_on(&path, &key, Arc::clone(&agent));
    laravel::testing::__run(second.scope(async || {
        let state = state(&second).await;
        crate::operations::resume(&state).await.unwrap();
        let done = finished(&state, &id).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert_eq!(done["result"]["contacted"], true, "{done}");
        assert_eq!(
            done["result"]["roles_removed"],
            json!(["app-dev", "websocket"]),
            "{done}"
        );
        assert!(db::get_node("n").await.unwrap().is_none());
        // Neither completed role step was sent again after restart; only node.remove was resent.
        assert_eq!(agent.resent(), [format!("{id}.node.remove.0")]);
        let orders: Vec<String> = agent.runs().into_iter().map(|r| r.order).collect();
        assert_eq!(
            orders,
            [
                format!("{id}.role.remove.app-dev"),
                format!("{id}.role.remove.websocket"),
                format!("{id}.node.remove.0"),
            ]
        );
    }));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Resuming `node.remove` when the first role step already completed continues at the second role
/// without resending the first role, then finishes with `node.remove`.
#[test]
fn node_remove_resumes_at_second_role_when_first_role_step_is_recorded() {
    let dir = std::env::temp_dir().join(format!(
        "orbit-node-remove-mid-role-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("gateway.db");
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(answer);

    let app = crate::app::testing_on(&path, &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let state = state(&app).await;
        seed_online_node_with_roles(&agent, &[("app-dev", "active"), ("websocket", "active")])
            .await;

        let op = crate::operations::record(
            "n",
            crate::operations::kind::NODE_REMOVE,
            json!({"offline": false, "force": true}),
        )
        .await
        .unwrap();
        db::node_removal::claim("n", false, Utc::now())
            .await
            .unwrap();
        db::put_operation_step(
            op.id,
            "role.remove.app-dev",
            &json!({"role": "app-dev", "removed": true}),
            Utc::now(),
        )
        .await
        .unwrap();

        crate::operations::resume(&state).await.unwrap();
        let id = op.id.to_string();
        let done = finished(&state, &id).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert_eq!(done["result"]["contacted"], true, "{done}");
        assert_eq!(
            done["result"]["roles_removed"],
            json!(["app-dev", "websocket"]),
            "{done}"
        );
        assert!(db::get_node("n").await.unwrap().is_none());

        let orders: Vec<String> = agent.runs().into_iter().map(|r| r.order).collect();
        assert_eq!(
            orders,
            [
                format!("{id}.role.remove.websocket"),
                format!("{id}.node.remove.0"),
            ]
        );
    }));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Finding 2 regression test: an `instance.transfer` whose rollback is cut short by a Gateway
/// restart finishes the rollback, keeps the Instance on the source node (never sending
/// `instance.destroy` to the source), and reports `failed` — even when the transient failure that
/// triggered the rollback has cleared before the restart.
#[test]
fn instance_transfer_resumed_mid_rollback_finishes_rollback_keeps_source_and_fails() {
    fn transfer_answer(kind: &str, params: &Value) -> Result<Value, String> {
        Ok(match kind {
            action::INSTANCE_TRANSFER_EXPORT => {
                json!({"sha256": "a".repeat(64), "bytes": 4096})
            }
            action::INSTANCE_TRANSFER_IMPORT => {
                json!({"container": "orbit-dst-copy", "address": "10.253.0.99"})
            }
            _ => answer(kind, params)?,
        })
    }

    let dir = std::env::temp_dir().join(format!(
        "orbit-transfer-mid-rollback-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("gateway.db");
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(transfer_answer);

    let first = crate::app::testing_on(&path, &key, Arc::clone(&agent));
    let (op_id, inst_id, blocker_id, route_id) = laravel::testing::__run(first.scope(async || {
        crate::app::migrate().await.unwrap();
        let state = state(&first).await;
        let now = Utc::now();
        for (node, host) in [("src", "10.0.0.11"), ("dst", "10.0.0.12")] {
            db::insert_node(node, host, &[], now).await.unwrap();
            db::set_role(node, "app-dev", "active", now).await.unwrap();
            db::record_seal_key(node, &agent.seal_key(node))
                .await
                .unwrap();
            db::record_heartbeat(node, "0.1.0", now).await.unwrap();
        }
        let inst_id = crate::api::instances::tests::instance_on(
            "src",
            "shop",
            "laravel-app",
            idb::status::ACTIVE,
        )
        .await;
        let pid = idb::get(inst_id).await.unwrap().unwrap().project_id;
        idb::rename(inst_id, None, Some("shop.orbit"), now)
            .await
            .unwrap();
        idb::set_container(
            inst_id,
            "orbit-src-orig",
            "10.253.0.20",
            "main",
            "deadbeef",
            now,
        )
        .await
        .unwrap();
        let route_id = rdb::insert(
            &rdb::NewRoute {
                domain: "shop.orbit".into(),
                publication: "private".into(),
                node: "src".into(),
                instance_id: Some(inst_id),
                web_root: None,
                upstream: None,
            },
            now,
        )
        .await
        .unwrap()
        .unwrap();
        rdb::set_status(route_id, "active", now).await.unwrap();
        crate::db::conn::reserve(inst_id, "src", "10.0.0.11", (3800, 3810), now)
            .await
            .unwrap()
            .unwrap();

        // A second Instance on `dst` occupies port 3800 so `conn::relocate` fails after
        // `idb::move_to(dst)` runs, triggering rollback — and we release this blocker before
        // restart so an unfixed resume would replay forward steps, destroy `src`, and succeed.
        let blocker_id = idb::insert(
            &idb::NewInstance {
                project_id: pid,
                node: "dst".into(),
                name: "other".into(),
                branch: Some("main".into()),
                root: None,
                domain: None,
                source_instance_id: None,
                environment: Map::new(),
            },
            now,
        )
        .await
        .unwrap()
        .id;
        crate::db::conn::reserve(blocker_id, "dst", "10.0.0.12", (3800, 3810), now)
            .await
            .unwrap()
            .unwrap();

        let transfer_id = uuid::Uuid::new_v4().to_string();
        let plan = operations::transfer::Plan {
            instance_id: inst_id,
            source: "src".into(),
            destination: "dst".into(),
            transfer: transfer_id,
            container: "orbit-src-orig".into(),
            address: "10.253.0.20".into(),
            conn_from: Some(3800),
            conn_to: Some(3800),
        };

        // Hold rollback's restore order so the first Gateway stops mid-rollback, AFTER rollback
        // has already destroyed the destination container.
        agent.hold_kind(action::INSTANCE_TRANSFER_RESTORE);
        let op = operations::start(
            &state,
            "src",
            operations::transfer::TRANSFER,
            plan.input(),
            move |s| operations::transfer::transfer(s, plan),
        )
        .await
        .unwrap();
        let op_id = op.id.to_string();

        let reached = || {
            agent
                .runs()
                .iter()
                .any(|r| r.order.starts_with(&op_id) && r.kind == action::INSTANCE_TRANSFER_RESTORE)
        };
        for _ in 0..200 {
            if reached() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(
            reached(),
            "transfer rollback never reached restore: {:?}",
            agent.runs()
        );
        // Rollback start and completed rollback steps are persisted before restart.
        assert!(
            db::operation_step(op.id, "rollback.start")
                .await
                .unwrap()
                .is_some()
        );
        assert!(
            db::operation_step(op.id, "rollback.destroy")
                .await
                .unwrap()
                .is_some()
        );
        // Clear the transient port conflict before restart so unfixed code would falsely succeed.
        idb::delete(blocker_id).await.unwrap();
        (op_id, inst_id, blocker_id, route_id)
    }));
    let _ = blocker_id;
    agent.hold(false);

    let second = crate::app::testing_on(&path, &key, Arc::clone(&agent));
    laravel::testing::__run(second.scope(async || {
        let state = state(&second).await;
        crate::operations::resume(&state).await.unwrap();
        let done = finished(&state, &op_id).await;
        assert_eq!(done["status"], "failed", "{done}");
        assert!(
            done["error"]
                .as_str()
                .unwrap_or_default()
                .contains("conn.port_unavailable"),
            "{done}"
        );

        // Source Instance, Route, and Conn Server remain on `src` with original container/address.
        let inst = idb::get(inst_id).await.unwrap().unwrap();
        assert_eq!(inst.node, "src");
        assert_eq!(inst.container.as_deref(), Some("orbit-src-orig"));
        assert_eq!(inst.address.as_deref(), Some("10.253.0.20"));
        let route = rdb::get(route_id).await.unwrap().unwrap();
        assert_eq!(route.node, "src");
        let conn = crate::db::conn::get(inst_id).await.unwrap().unwrap();
        assert_eq!(conn.node, "src");
        assert_eq!(conn.port, 3800);

        // Source container was NEVER destroyed; only destination container was destroyed by rollback.
        let destroys: Vec<_> = agent
            .runs()
            .into_iter()
            .filter(|r| r.kind == action::INSTANCE_DESTROY)
            .collect();
        assert_eq!(destroys.len(), 1, "{destroys:?}");
        assert_eq!(destroys[0].node, "dst");
        assert_eq!(
            destroys[0].order,
            format!("{op_id}.instance.destroy.rollback-destroy")
        );

        // Rollback finished with restore and wake on `src`.
        let runs = agent.runs();
        assert!(runs.iter().any(|r| {
            r.node == "src"
                && r.kind == action::INSTANCE_TRANSFER_RESTORE
                && r.order == format!("{op_id}.instance.transfer-restore.rollback-restore")
        }));
        assert!(runs.iter().any(|r| {
            r.node == "src"
                && r.kind == action::INSTANCE_WAKE
                && r.order == format!("{op_id}.instance.wake.rollback-wake")
        }));

        // After restart, only the in-flight rollback restore was resent; NO forward step replayed.
        assert_eq!(
            agent.resent(),
            [format!(
                "{op_id}.instance.transfer-restore.rollback-restore"
            )]
        );
        // Finished Operation cleaned up its operation_steps.
        assert!(
            db::operation_step(op_id.parse().unwrap(), "rollback.start")
                .await
                .unwrap()
                .is_none()
        );
    }));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Finding 2 regression test: a `route.update` whose rollback is cut short by a Gateway restart
/// continues the rollback, keeps the previous domain and `APP_URL`, never replays the forward path,
/// and reports `failed`.
#[test]
fn route_update_resumed_mid_rollback_finishes_rollback_restores_route_and_fails() {
    static FAIL_ENV_ONCE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);
    FAIL_ENV_ONCE.store(true, std::sync::atomic::Ordering::SeqCst);

    fn route_update_answer(kind: &str, params: &Value) -> Result<Value, String> {
        if kind == action::INSTANCE_SYNC_ENVIRONMENT
            && FAIL_ENV_ONCE.swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            return Err("env write failed".into());
        }
        answer(kind, params)
    }

    let dir = std::env::temp_dir().join(format!(
        "orbit-route-update-mid-rollback-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("gateway.db");
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(route_update_answer);

    let first = crate::app::testing_on(&path, &key, Arc::clone(&agent));
    let (op_id, inst_id, route_id) = laravel::testing::__run(first.scope(async || {
        crate::app::migrate().await.unwrap();
        let state = state(&first).await;
        let inst_id = fleet(&agent).await;
        let now = Utc::now();
        idb::rename(inst_id, None, Some("old.orbit"), now)
            .await
            .unwrap();
        idb::put_environment(inst_id, "APP_URL", &json!("https://old.orbit"))
            .await
            .unwrap();
        let route_id = rdb::insert(
            &rdb::NewRoute {
                domain: "old.orbit".into(),
                publication: "private".into(),
                node: "n".into(),
                instance_id: Some(inst_id),
                web_root: None,
                upstream: None,
            },
            now,
        )
        .await
        .unwrap()
        .unwrap();
        rdb::set_status(route_id, "active", now).await.unwrap();

        // Hold the 2nd ROUTE_CADDY_CONVERGE (the rollback converge putting old.orbit back).
        agent.hold_nth_kind(action::ROUTE_CADDY_CONVERGE, 2);
        let (status, res) = call(
            &state,
            Method::PATCH,
            &format!("/api/v1/routes/{route_id}"),
            Some(json!({"domain": "new.orbit"})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let op_id = res["data"]["id"].as_str().unwrap().to_owned();

        let reached = || {
            agent
                .runs()
                .iter()
                .filter(|r| r.order.starts_with(&op_id) && r.kind == action::ROUTE_CADDY_CONVERGE)
                .count()
                >= 2
        };
        for _ in 0..200 {
            if reached() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(
            reached(),
            "route.update never reached rollback converge: {:?}",
            agent.runs()
        );
        let uuid: uuid::Uuid = op_id.parse().unwrap();
        assert!(
            db::operation_step(uuid, "rollback.start")
                .await
                .unwrap()
                .is_some()
        );
        assert!(
            db::operation_step(uuid, "rollback.record")
                .await
                .unwrap()
                .is_some()
        );
        (op_id, inst_id, route_id)
    }));
    agent.hold(false);

    let second = crate::app::testing_on(&path, &key, Arc::clone(&agent));
    laravel::testing::__run(second.scope(async || {
        let state = state(&second).await;
        crate::operations::resume(&state).await.unwrap();
        let done = finished(&state, &op_id).await;
        assert_eq!(done["status"], "failed", "{done}");
        assert!(
            done["error"]
                .as_str()
                .unwrap_or_default()
                .contains("route.app_url_failed"),
            "{done}"
        );

        let route = rdb::get(route_id).await.unwrap().unwrap();
        assert_eq!(route.domain, "old.orbit");
        let inst = idb::get(inst_id).await.unwrap().unwrap();
        assert_eq!(inst.domain.as_deref(), Some("old.orbit"));
        assert_eq!(
            inst.environment.get("APP_URL"),
            Some(&json!("https://old.orbit"))
        );

        // Only the rollback converge was resent after restart; forward converge & env sync were not.
        assert_eq!(
            agent.resent(),
            [format!("{op_id}.route.caddy-converge.rollback")]
        );
        let converges: Vec<_> = agent
            .runs()
            .into_iter()
            .filter(|r| r.kind == action::ROUTE_CADDY_CONVERGE)
            .collect();
        assert_eq!(converges.len(), 2, "{converges:?}");
        assert_eq!(
            converges[0].order,
            format!("{op_id}.route.caddy-converge.forward")
        );
        assert_eq!(
            converges[1].order,
            format!("{op_id}.route.caddy-converge.rollback")
        );
        assert_eq!(converges[1].params["sites"][0]["domain"], "old.orbit");
    }));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Resuming `instance.sleep` mid-rollback (during the recovery wake after
/// `instance.container_sleep_incomplete`) finishes the wake without re-sending sleep and fails.
#[test]
fn instance_sleep_resumed_mid_rollback_finishes_wake_and_fails() {
    fn sleep_answer(kind: &str, params: &Value) -> Result<Value, String> {
        if kind == action::INSTANCE_SLEEP {
            return Err("instance.container_sleep_incomplete: freeze failed".into());
        }
        answer(kind, params)
    }

    let dir =
        std::env::temp_dir().join(format!("orbit-sleep-mid-rollback-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("gateway.db");
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(sleep_answer);

    let first = crate::app::testing_on(&path, &key, Arc::clone(&agent));
    let (op_id, inst_id) = laravel::testing::__run(first.scope(async || {
        crate::app::migrate().await.unwrap();
        let state = state(&first).await;
        let inst_id = fleet(&agent).await;
        agent.hold_kind(action::INSTANCE_WAKE);
        let (status, res) = call(
            &state,
            Method::POST,
            &format!("/api/v1/instances/{inst_id}/sleep"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let op_id = res["data"]["id"].as_str().unwrap().to_owned();
        let reached = || {
            agent
                .runs()
                .iter()
                .any(|r| r.order.starts_with(&op_id) && r.kind == action::INSTANCE_WAKE)
        };
        for _ in 0..200 {
            if reached() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(
            reached(),
            "sleep never reached rollback wake: {:?}",
            agent.runs()
        );
        (op_id, inst_id)
    }));
    agent.hold(false);

    let second = crate::app::testing_on(&path, &key, Arc::clone(&agent));
    laravel::testing::__run(second.scope(async || {
        let state = state(&second).await;
        crate::operations::resume(&state).await.unwrap();
        let done = finished(&state, &op_id).await;
        assert_eq!(done["status"], "failed", "{done}");
        assert!(
            done["error"]
                .as_str()
                .unwrap_or_default()
                .contains("instance.container_sleep_incomplete"),
            "{done}"
        );
        let inst = idb::get(inst_id).await.unwrap().unwrap();
        assert_eq!(inst.power, idb::power::AWAKE);
        assert_eq!(
            agent.resent(),
            [format!("{op_id}.instance.wake.rollback-wake")]
        );
    }));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Resuming `conn.session_hold` mid-rollback (while revoking after a failed issue) finishes the
/// revoke without re-running `conn.session_issue` and fails with the original error.
#[test]
fn conn_session_hold_resumed_mid_rollback_finishes_revoke_and_fails() {
    fn hold_answer(kind: &str, params: &Value) -> Result<Value, String> {
        if kind == action::CONN_SESSION_ISSUE {
            return Err("conn.session_failed: server busy".into());
        }
        answer(kind, params)
    }

    let dir = std::env::temp_dir().join(format!(
        "orbit-conn-hold-mid-rollback-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("gateway.db");
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(hold_answer);

    let first = crate::app::testing_on(&path, &key, Arc::clone(&agent));
    let (op_id, held_id) = laravel::testing::__run(first.scope(async || {
        crate::app::migrate().await.unwrap();
        let state = state(&first).await;
        let inst_id = fleet(&agent).await;
        let now = Utc::now();
        let held_id = crate::db::conn::insert_issuing(inst_id, "mac", "orbit-held-test", now)
            .await
            .unwrap();
        agent.hold_kind(action::CONN_SESSION_REVOKE);
        let secret = operations::conn::hold_secret();
        let op = operations::start_with_secret(
            &state,
            "n",
            operations::conn::HOLD,
            json!({"held_id": held_id, "instance_id": inst_id, "consumer": "mac"}),
            &secret,
            move |s, id| operations::conn::hold(s, id, held_id),
        )
        .await
        .unwrap();
        let op_id = op.id.to_string();
        let reached = || {
            agent
                .runs()
                .iter()
                .any(|r| r.order.starts_with(&op_id) && r.kind == action::CONN_SESSION_REVOKE)
        };
        for _ in 0..200 {
            if reached() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(
            reached(),
            "conn hold never reached rollback revoke: {:?}",
            agent.runs()
        );
        (op_id, held_id)
    }));
    agent.hold(false);

    let second = crate::app::testing_on(&path, &key, Arc::clone(&agent));
    laravel::testing::__run(second.scope(async || {
        let state = state(&second).await;
        crate::operations::resume(&state).await.unwrap();
        let done = finished(&state, &op_id).await;
        assert_eq!(done["status"], "failed", "{done}");
        assert!(
            done["error"]
                .as_str()
                .unwrap_or_default()
                .contains("conn.session_failed: server busy"),
            "{done}"
        );
        assert!(crate::db::conn::get_held(held_id).await.unwrap().is_none());
        assert_eq!(
            agent.resent(),
            [format!("{op_id}.conn.session-revoke.after-failure")]
        );
    }));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Resuming `instance.create` after rollback started (status marked `failed`, routes withdrawn)
/// finishes the rollback and reports `failed` instead of re-entering `create_phases` and falsely
/// marking the Instance `active` with a `failed` Route.
#[test]
fn instance_create_resumed_mid_rollback_stays_failed_and_keeps_route_withdrawn() {
    let dir = std::env::temp_dir().join(format!(
        "orbit-create-mid-rollback-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("gateway.db");
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(answer);

    let app = crate::app::testing_on(&path, &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let state = state(&app).await;
        let inst_id = fleet(&agent).await;
        let now = Utc::now();
        idb::set_status(inst_id, idb::status::FAILED, now)
            .await
            .unwrap();
        let route_id = rdb::insert(
            &rdb::NewRoute {
                domain: "broken.orbit".into(),
                publication: "private".into(),
                node: "n".into(),
                instance_id: Some(inst_id),
                web_root: None,
                upstream: None,
            },
            now,
        )
        .await
        .unwrap()
        .unwrap();
        // Route was still pending when Gateway crashed after recording rollback.start & rollback.status.
        let op = operations::record(
            "n",
            operations::instances::CREATE,
            json!({"instance_id": inst_id}),
        )
        .await
        .unwrap();
        db::put_operation_step(
            op.id,
            "rollback.start",
            &json!({"error": "route: caddy reload failed"}),
            now,
        )
        .await
        .unwrap();
        db::put_operation_step(op.id, "rollback.status", &json!({}), now)
            .await
            .unwrap();

        crate::operations::resume(&state).await.unwrap();
        let op_id = op.id.to_string();
        let done = finished(&state, &op_id).await;
        assert_eq!(done["status"], "failed", "{done}");
        assert!(
            done["error"]
                .as_str()
                .unwrap_or_default()
                .contains("route: caddy reload failed"),
            "{done}"
        );
        let inst = idb::get(inst_id).await.unwrap().unwrap();
        assert_eq!(inst.status, idb::status::FAILED);
        let route = rdb::get(route_id).await.unwrap().unwrap();
        assert_eq!(route.status, "failed");
        assert!(
            agent.runs().is_empty(),
            "resumed rollback must not re-run instance.create phases: {:?}",
            agent.runs()
        );
    }));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Finding 1a: when `node:add [app-dev, websocket]` fails partway leaving both roles `failed`,
/// an online `node:remove {"force": true}` sends `role.remove` for both failed roles in canonical
/// order before `node.remove`.
#[test]
fn online_node_remove_removes_all_failed_roles_after_partial_node_add() {
    let dir = std::env::temp_dir().join(format!(
        "orbit-node-remove-failed-1a-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("gateway.db");
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(answer);

    let app = crate::app::testing_on(&path, &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let state = state(&app).await;
        seed_online_node_with_roles(&agent, &[("websocket", "failed"), ("app-dev", "failed")])
            .await;

        let (status, res) = call(
            &state,
            Method::DELETE,
            "/api/v1/nodes/n",
            Some(json!({"force": true})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let id = res["data"]["id"].as_str().unwrap().to_owned();
        let done = finished(&state, &id).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert_eq!(
            done["result"]["roles_removed"],
            json!(["app-dev", "websocket"]),
            "{done}"
        );
        assert!(db::get_node("n").await.unwrap().is_none());

        let orders: Vec<String> = agent.runs().into_iter().map(|r| r.order).collect();
        assert_eq!(
            orders,
            [
                format!("{id}.role.remove.app-dev"),
                format!("{id}.role.remove.websocket"),
                format!("{id}.node.remove.0"),
            ]
        );
    }));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Finding 1c: when `app-dev` is `active` and `websocket` is `failed` (with its role mark on
/// disk), online `node:remove {"force": true}` sends `role.remove` for both `app-dev` and
/// `websocket` in canonical order so shared Caddy/Runtime are also cleaned up before `node.remove`.
#[test]
fn online_node_remove_removes_active_and_failed_roles_together() {
    let dir = std::env::temp_dir().join(format!(
        "orbit-node-remove-mixed-1c-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("gateway.db");
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(answer);

    let app = crate::app::testing_on(&path, &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let state = state(&app).await;
        seed_online_node_with_roles(&agent, &[("app-dev", "active"), ("websocket", "failed")])
            .await;

        let (status, res) = call(
            &state,
            Method::DELETE,
            "/api/v1/nodes/n",
            Some(json!({"force": true})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let id = res["data"]["id"].as_str().unwrap().to_owned();
        let done = finished(&state, &id).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert_eq!(
            done["result"]["roles_removed"],
            json!(["app-dev", "websocket"]),
            "{done}"
        );
        assert!(db::get_node("n").await.unwrap().is_none());

        let runs = agent.runs();
        let summary: Vec<(&str, Value)> = runs
            .iter()
            .map(|r| (r.kind.as_str(), r.params.clone()))
            .collect();
        assert_eq!(
            summary,
            vec![
                (
                    action::ROLE_REMOVE,
                    json!({"role": "app-dev", "purge": false})
                ),
                (
                    action::ROLE_REMOVE,
                    json!({"role": "websocket", "purge": false})
                ),
                (action::NODE_REMOVE, json!({})),
            ]
        );
    }));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Finding 2: when `role.remove` succeeds for `app-dev` and `websocket` and then `node.remove`
/// refuses, both roles and the `websocket_nodes` row are already deleted from SQLite so the
/// Gateway never keeps routing to removed software, while the node stays and its claim is freed.
#[test]
fn online_node_remove_deletes_removed_roles_and_websocket_nodes_when_node_remove_refuses() {
    fn refuse_node_remove(kind: &str, params: &Value) -> Result<Value, String> {
        if kind == action::NODE_REMOVE {
            return Err("node.busy: agent update is running".into());
        }
        answer(kind, params)
    }

    let dir = std::env::temp_dir().join(format!(
        "orbit-node-remove-partial-2-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("gateway.db");
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(refuse_node_remove);

    let app = crate::app::testing_on(&path, &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let state = state(&app).await;
        seed_online_node_with_roles(&agent, &[("app-dev", "active"), ("websocket", "active")])
            .await;
        let v = wdb::version().await.unwrap();
        wdb::record_node(&wdb::NodeRecord {
            node: "n".into(),
            epoch: v.epoch,
            revision: v.revision,
            address: "10.0.0.9".into(),
            bridge_address: None,
            certificate: "cert".into(),
            applied_at: Utc::now(),
        })
        .await
        .unwrap();
        assert_eq!(wdb::node_records().await.unwrap().len(), 1);

        let (status, res) = call(
            &state,
            Method::DELETE,
            "/api/v1/nodes/n",
            Some(json!({"force": true})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let id = res["data"]["id"].as_str().unwrap().to_owned();
        let done = finished(&state, &id).await;
        assert_eq!(done["status"], "failed", "{done}");
        assert!(
            done["error"]
                .as_str()
                .unwrap_or("")
                .starts_with("node.busy:"),
            "{done}"
        );

        let node = db::get_node("n")
            .await
            .unwrap()
            .expect("node kept when node.remove refuses");
        assert!(
            node.roles.is_empty(),
            "already-removed roles must be deleted: {:?}",
            node.roles
        );
        assert!(
            wdb::node_records().await.unwrap().is_empty(),
            "websocket_nodes must be cleared when websocket role.remove succeeds"
        );
        let raw_ws_rows: i64 = db::sql("SELECT COUNT(*) FROM websocket_nodes WHERE node = 'n'")
            .unwrap()
            .scalar()
            .await
            .unwrap()
            .unwrap();
        assert_eq!(raw_ws_rows, 0);
        assert!(!db::node_removal::claimed("n").await.unwrap());
    }));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Finding 2 (mid-role failure): when `app-dev` removal succeeds and `websocket` removal fails,
/// `app-dev` is deleted while `websocket` is marked `failed` (no longer `active`), and the removal
/// claim is released.
#[test]
fn online_node_remove_deletes_first_role_and_fails_remaining_when_second_role_fails() {
    fn refuse_websocket(kind: &str, params: &Value) -> Result<Value, String> {
        if kind == action::ROLE_REMOVE && params["role"] == "websocket" {
            return Err("websocket stop failed".into());
        }
        answer(kind, params)
    }

    let dir = std::env::temp_dir().join(format!(
        "orbit-node-remove-partial-role-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("gateway.db");
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(refuse_websocket);

    let app = crate::app::testing_on(&path, &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let state = state(&app).await;
        seed_online_node_with_roles(&agent, &[("app-dev", "active"), ("websocket", "active")])
            .await;

        let (status, res) = call(
            &state,
            Method::DELETE,
            "/api/v1/nodes/n",
            Some(json!({"force": true})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let id = res["data"]["id"].as_str().unwrap().to_owned();
        let done = finished(&state, &id).await;
        assert_eq!(done["status"], "failed", "{done}");

        let node = db::get_node("n")
            .await
            .unwrap()
            .expect("node kept on mid-role failure");
        let roles: Vec<(&str, &str)> = node
            .roles
            .iter()
            .map(|r| (r.role.as_str(), r.status.as_str()))
            .collect();
        assert_eq!(roles, [("websocket", "failed")]);
        assert!(wdb::role_holders().await.unwrap().is_empty());
        assert!(!db::node_removal::claimed("n").await.unwrap());
    }));
    std::fs::remove_dir_all(&dir).unwrap();
}

fn assert_wire_order_is_sealed(order: &orbit_proto::Order, forbidden: &[&str]) {
    let wire_value = serde_json::to_value(order).unwrap();
    let mut keys: Vec<&str> = wire_value
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        ["expires_at", "id", "kind", "sealed"],
        "wire order for {} must hold only clear header fields and sealed box",
        order.kind
    );
    let wire = serde_json::to_string(order).unwrap();
    for secret in forbidden {
        assert!(
            !wire.contains(secret),
            "wire order for {} leaked unsealed secret material",
            order.kind
        );
    }
    for field in [
        "password",
        "owner_password",
        "root_password",
        "secret",
        "previous_secret",
        "token",
        "github_token",
        "source_token",
        "private_key",
        "auth",
        "environment",
        "command",
        "sql",
    ] {
        assert!(
            !wire.contains(&format!("\"{field}\"")),
            "wire order for {} exposed unsealed field {field}",
            order.kind
        );
    }
}

#[test]
fn database_create_wire_order_seals_owner_password_and_opens_for_the_agent() {
    let dir = std::env::temp_dir().join(format!("orbit-gateway-seal-db-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(answer);
    let app = crate::app::testing_on(&dir.join("gateway.db"), &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let state = state(&app).await;
        fleet(&agent).await;

        let (status, res) = call(
            &state,
            Method::POST,
            "/api/v1/database-connections",
            Some(json!({"slug": "blog", "server": "pg"})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let id = res["data"]["id"].as_str().unwrap().to_owned();
        let done = finished(&state, &id).await;
        assert_eq!(done["status"], "succeeded", "{done}");

        let d = ddb::get_database("blog").await.unwrap().unwrap();
        assert_eq!(d.status, "active");
        assert!(!d.password.is_empty());

        let wire: Vec<_> = agent
            .wire_orders()
            .into_iter()
            .filter(|w| w.order.kind == action::DATABASE_CREATE)
            .collect();
        assert_eq!(wire.len(), 1);
        assert_wire_order_is_sealed(&wire[0].order, &[d.password.as_str(), "admin-secret"]);
        // Another key cannot open the wire order.
        let wrong = orbit_proto::seal::SealKey::generate();
        assert_eq!(
            wire[0].order.open("n", &wrong),
            Err(orbit_proto::seal::SealError::Refused)
        );
        // The agent opened the order with its key and received the exact owner login to create.
        let runs = of(&agent.runs(), action::DATABASE_CREATE);
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0]["address"], "10.0.0.7");
        assert_eq!(runs[0]["root_password"], "admin-secret");
        assert_eq!(runs[0]["database"], "blog");
        assert_eq!(runs[0]["username"], "blog");
        assert_eq!(runs[0]["password"], d.password.as_str());
        assert_eq!(
            runs[0]["attempt"],
            d.create_attempt.as_deref().expect("a create attempt")
        );
        assert_operations_hold_none_of(&[d.password.as_str(), "admin-secret"]).await;
    }));
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn every_order_kind_sent_by_the_gateway_seals_all_secret_fields_on_the_wire() {
    let dir = std::env::temp_dir().join(format!("orbit-gateway-seal-all-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(|_, _| Ok(json!({})));
    let app = crate::app::testing_on(&dir.join("gateway.db"), &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let state = state(&app).await;
        fleet(&agent).await;

        let secret_fields = [
            ("password", "owner-pw-canary-1111"),
            ("owner_password", "owner-alt-canary-2222"),
            ("root_password", "admin-pw-canary-3333"),
            ("secret", "ws-secret-canary-4444"),
            ("previous_secret", "ws-prev-canary-5555"),
            ("token", "gh-token-canary-6666"),
            ("github_token", "gh-inst-canary-6667"),
            ("source_token", "gh-src-canary-6668"),
            ("private_key", "priv-key-canary-7777"),
            ("auth", "apt-auth-canary-8888"),
            ("environment", "env-val-canary-9999"),
            ("command", "cmd-secret-canary-aaaa"),
            ("sql", "sql-secret-canary-bbbb"),
        ];
        let mut params = Map::new();
        for (field, value) in secret_fields {
            params.insert(field.into(), json!(value));
        }
        let params = Value::Object(params);
        let forbidden: Vec<&str> = secret_fields.iter().map(|(_, v)| *v).collect();

        for kind in action::ALL {
            operations::send_action(&state, "n", kind, params.clone())
                .await
                .unwrap_or_else(|e| panic!("send {kind} failed: {e}"));
        }

        let wire = agent.wire_orders();
        assert_eq!(wire.len(), action::ALL.len());
        for w in &wire {
            assert_wire_order_is_sealed(&w.order, &forbidden);
        }
        let runs = agent.runs();
        assert_eq!(runs.len(), action::ALL.len());
        for (kind, run) in action::ALL.iter().zip(runs.iter()) {
            assert_eq!(run.kind, *kind);
            assert_eq!(run.params, params);
        }
    }));
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn secret_bearing_endpoints_emit_no_plain_secrets_on_the_wire() {
    let dir = std::env::temp_dir().join(format!(
        "orbit-gateway-seal-endpoints-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(answer);
    let app = crate::app::testing_on(&dir.join("gateway.db"), &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let state = state(&app).await;
        let instance = fleet(&agent).await;

        let calls: Vec<(Method, String, Option<Value>)> = vec![
            (
                Method::POST,
                "/api/v1/database-servers".into(),
                Some(json!({"slug": "pg2", "node": "db2"})),
            ),
            (
                Method::POST,
                "/api/v1/database-connections".into(),
                Some(json!({"slug": "blog", "server": "pg"})),
            ),
            (
                Method::POST,
                "/api/v1/database-connections/shop/users".into(),
                Some(json!({"username": "reader", "password": "reader-pw-canary"})),
            ),
            (
                Method::GET,
                "/api/v1/database-connections/shop/tables".into(),
                None,
            ),
            (
                Method::POST,
                "/api/v1/database-connections/shop/query".into(),
                Some(json!({"sql": "SELECT 'sql-read-canary'"})),
            ),
            (
                Method::POST,
                "/api/v1/database-connections/shop/query".into(),
                Some(json!({"sql": "UPDATE t SET v = 'sql-write-canary'", "write": true})),
            ),
            (
                Method::POST,
                "/api/v1/websocket-apps".into(),
                Some(json!({"name": "news"})),
            ),
            (
                Method::POST,
                "/api/v1/websocket-apps/chat/rotate".into(),
                None,
            ),
            (
                Method::PUT,
                format!("/api/v1/instances/{instance}/database-connections/shop"),
                None,
            ),
            (
                Method::PUT,
                format!("/api/v1/instances/{instance}/websocket-apps/chat"),
                None,
            ),
            (
                Method::POST,
                "/api/v1/apt-repositories".into(),
                Some(json!({
                    "node": "n",
                    "name": "private-apt",
                    "definition": {
                        "uris": ["https://apt.example/deb"],
                        "suites": ["stable"],
                        "components": ["main"],
                        "signing_key": {
                            "url": "https://apt.example/key.gpg",
                            "fingerprint": "0123456789ABCDEF0123456789ABCDEF01234567"
                        },
                        "auth": {"login": "deploy", "password": "apt-pw-canary"}
                    }
                })),
            ),
        ];

        for (method, uri, body) in calls {
            let (status, res) = call(&state, method, &uri, body).await;
            assert_eq!(status, StatusCode::ACCEPTED, "{uri}: {res}");
            let id = res["data"]["id"].as_str().unwrap();
            let done = finished(&state, id).await;
            assert_eq!(done["status"], "succeeded", "{uri}: {done}");
        }

        let pg2_id = ddb::get_server("pg2").await.unwrap().unwrap().id;
        let pg2_admin = ddb::admin_password(pg2_id).await.unwrap().unwrap();
        let blog_owner = ddb::get_database("blog").await.unwrap().unwrap().password;
        let news_secret = wdb::get("news").await.unwrap().unwrap().secret;
        let rotated_chat = wdb::get("chat").await.unwrap().unwrap().secret;

        let secrets = [
            "admin-secret",
            pg2_admin.as_str(),
            "owner-secret",
            blog_owner.as_str(),
            "reader-pw-canary",
            "sql-read-canary",
            "sql-write-canary",
            "chat-secret",
            news_secret.as_str(),
            rotated_chat.as_str(),
            "apt-pw-canary",
        ];

        let wire = agent.wire_orders();
        assert!(wire.len() >= 11, "expected wire orders for all endpoints");
        for w in &wire {
            assert_wire_order_is_sealed(&w.order, &secrets);
        }
        assert_operations_hold_none_of(&secrets).await;
    }));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Finding A: `instance.destroy` resumed after a Gateway restart while its Routes are already
/// `removing` (mid-withdraw) must still send `route.caddy_converge` before deleting the Routes
/// and destroying the container.
#[test]
fn instance_destroy_resumed_mid_withdraw_converges_before_deleting_routes() {
    restart(
        false,
        Some(action::ROUTE_CADDY_CONVERGE),
        async |agent, _| {
            let i = fleet(agent).await;
            let route = rdb::insert(
                &rdb::NewRoute {
                    domain: "shop.orbit".into(),
                    publication: "private".into(),
                    node: "n".into(),
                    instance_id: Some(i),
                    web_root: None,
                    upstream: None,
                },
                Utc::now(),
            )
            .await
            .unwrap()
            .unwrap();
            rdb::set_status(route, "active", Utc::now()).await.unwrap();
            (Method::DELETE, format!("/api/v1/instances/{i}"), None)
        },
        async |_| {},
        async |done, runs| {
            let i = done["input"]["instance_id"].as_i64().unwrap();
            let converges = of(&runs, action::ROUTE_CADDY_CONVERGE);
            assert_eq!(converges.len(), 1, "{runs:?}");
            assert_eq!(converges[0]["sites"], json!([]));
            let destroyed = of(&runs, action::INSTANCE_DESTROY);
            assert_eq!(destroyed.len(), 1, "{runs:?}");
            assert_eq!(destroyed[0]["instance_id"], i);
            assert!(rdb::for_instance(i).await.unwrap().is_empty());
            assert!(idb::get(i).await.unwrap().is_none());
        },
    );
}

/// Finding A (crash right after marking `removing`, before the agent ever received
/// `route.caddy_converge`): on resume, `instance.destroy` still converges Caddy before deleting
/// the Route rows, and when Caddy converge fails it restores each Route's recorded previous status
/// (never `removing`).
#[test]
fn instance_destroy_resumed_after_removing_status_converges_and_restores_previous_on_error() {
    for converge_fails in [false, true] {
        let dir = std::env::temp_dir().join(format!(
            "orbit-destroy-mid-withdraw-{converge_fails}-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("gateway.db");
        let key = Encrypter::generate_key(Cipher::Aes256Cbc);
        let agent = Agent::new(if converge_fails {
            |kind, params| {
                if kind == action::ROUTE_CADDY_CONVERGE {
                    return Err("caddy reload failed".into());
                }
                answer(kind, params)
            }
        } else {
            answer
        });

        let app = crate::app::testing_on(&path, &key, Arc::clone(&agent));
        laravel::testing::__run(app.scope(async || {
            crate::app::migrate().await.unwrap();
            let state = state(&app).await;
            let inst_id = fleet(&agent).await;
            let now = Utc::now();
            idb::set_status(inst_id, idb::status::DESTROYING, now)
                .await
                .unwrap();
            let active_route = rdb::insert(
                &rdb::NewRoute {
                    domain: "live.orbit".into(),
                    publication: "private".into(),
                    node: "n".into(),
                    instance_id: Some(inst_id),
                    web_root: None,
                    upstream: None,
                },
                now,
            )
            .await
            .unwrap()
            .unwrap();
            let pending_route = rdb::insert(
                &rdb::NewRoute {
                    domain: "pending.orbit".into(),
                    publication: "private".into(),
                    node: "n".into(),
                    instance_id: Some(inst_id),
                    web_root: None,
                    upstream: None,
                },
                now,
            )
            .await
            .unwrap()
            .unwrap();
            // Crash window: withdraw_routes recorded its plan and marked both Routes `removing`
            // before sending `route.caddy_converge` to the agent.
            rdb::set_status(active_route, "removing", now)
                .await
                .unwrap();
            rdb::set_status(pending_route, "removing", now)
                .await
                .unwrap();
            let op = operations::record(
                "n",
                operations::instances::DESTROY,
                json!({"instance_id": inst_id}),
            )
            .await
            .unwrap();
            db::put_operation_step(
                op.id,
                "destroy-withdraw.plan",
                &json!({
                    "contact": true,
                    "previous": [
                        {"id": active_route, "status": "active"},
                        {"id": pending_route, "status": "pending"}
                    ]
                }),
                now,
            )
            .await
            .unwrap();

            crate::operations::resume(&state).await.unwrap();
            let op_id = op.id.to_string();
            let done = finished(&state, &op_id).await;
            let runs = agent.runs();
            let converges = of(&runs, action::ROUTE_CADDY_CONVERGE);
            assert_eq!(
                converges.len(),
                1,
                "must converge Caddy on resume: {runs:?}"
            );
            assert_eq!(converges[0]["sites"], json!([]));

            if converge_fails {
                assert_eq!(done["status"], "failed", "{done}");
                assert!(
                    of(&runs, action::INSTANCE_DESTROY).is_empty(),
                    "must not destroy container when route withdraw fails: {runs:?}"
                );
                assert_eq!(
                    idb::get(inst_id).await.unwrap().unwrap().status,
                    idb::status::FAILED
                );
                assert_eq!(
                    rdb::get(active_route).await.unwrap().unwrap().status,
                    "active"
                );
                assert_eq!(
                    rdb::get(pending_route).await.unwrap().unwrap().status,
                    "pending"
                );
            } else {
                assert_eq!(done["status"], "succeeded", "{done}");
                let kinds: Vec<_> = runs.iter().map(|r| r.kind.as_str()).collect();
                assert_eq!(
                    kinds,
                    vec![action::ROUTE_CADDY_CONVERGE, action::INSTANCE_DESTROY]
                );
                assert!(rdb::for_instance(inst_id).await.unwrap().is_empty());
                assert!(idb::get(inst_id).await.unwrap().is_none());
            }
        }));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

/// Finding B: docker `process:update` does not write the candidate spec to `processes` before the
/// agent confirms it, resumes across a Gateway restart with a stable order id, and commits the new
/// spec (with secrets retired) only on success.
#[test]
fn docker_process_update_resumes_after_restart_and_commits_spec_on_success() {
    let good = format!("redis@sha256:{}", "a".repeat(64));
    let next = format!("redis@sha256:{}", "b".repeat(64));
    let good_for_setup = good.clone();
    let next_for_setup = next.clone();
    let next_for_check = next.clone();
    let process_id_cell = std::sync::Arc::new(std::sync::atomic::AtomicI64::new(0));
    let pid_setup = Arc::clone(&process_id_cell);
    let pid_between = Arc::clone(&process_id_cell);
    let pid_check = Arc::clone(&process_id_cell);

    restart(
        false,
        Some(action::PROCESS_UPDATE),
        async move |agent, _| {
            fleet(agent).await;
            let now = Utc::now();
            let p = db::processes::insert_process(
                &db::processes::NewProcess {
                    node: "n".into(),
                    instance_id: None,
                    project_process_id: None,
                    name: "cache".into(),
                    runtime: "docker".into(),
                    spec: json!({
                        "image": good_for_setup,
                        "environment": {"REDIS_PASSWORD": "old-redis-secret"},
                        "restart_policy": "unless-stopped"
                    })
                    .as_object()
                    .unwrap()
                    .clone(),
                    desired_state: "running".into(),
                },
                now,
            )
            .await
            .unwrap();
            db::processes::set_state(p.id, "active", None, Some("active"), now)
                .await
                .unwrap();
            pid_setup.store(p.id, std::sync::atomic::Ordering::SeqCst);
            (
                Method::PATCH,
                format!("/api/v1/processes/{}", p.id),
                Some(json!({
                    "image": next_for_setup,
                    "environment": {"REDIS_PASSWORD": "new-redis-secret"}
                })),
            )
        },
        async move |_| {
            // Before resume finishes, the Process record still holds the previous spec — never the
            // unconfirmed candidate spec — and Operations hold no plaintext secrets.
            let id = pid_between.load(std::sync::atomic::Ordering::SeqCst);
            let p = db::processes::get_process(id).await.unwrap().unwrap();
            assert_eq!(p.spec["image"], good);
            assert_eq!(p.spec["environment"]["REDIS_PASSWORD"], "old-redis-secret");
            assert_operations_hold_none_of(&["old-redis-secret", "new-redis-secret"]).await;
        },
        async move |_done, runs| {
            let id = pid_check.load(std::sync::atomic::Ordering::SeqCst);
            let updates = of(&runs, action::PROCESS_UPDATE);
            assert_eq!(updates.len(), 1, "{runs:?}");
            assert_eq!(updates[0]["image"], next_for_check);
            assert_eq!(
                updates[0]["environment"]["REDIS_PASSWORD"],
                "new-redis-secret"
            );
            let p = db::processes::get_process(id).await.unwrap().unwrap();
            assert_eq!(p.status, "active");
            assert_eq!(p.spec["image"], next_for_check);
            assert_eq!(p.spec["environment"]["REDIS_PASSWORD"], "new-redis-secret");
            assert_eq!(p.spec["retired_secrets"], json!(["old-redis-secret"]));
            assert_operations_hold_none_of(&["old-redis-secret", "new-redis-secret"]).await;
        },
    );
    assert!(process_id_cell.load(std::sync::atomic::Ordering::SeqCst) > 0);
}

/// Finding B: a docker `process:update` resumed after a Gateway restart keeps the old spec when the
/// agent rolled back (`process.upgrade_rolled_back` → status `active`, old spec) or failed rollback
/// (`process.rollback_failed` → status `failed`, old spec).
#[test]
fn docker_process_update_resumed_after_restart_keeps_old_spec_on_rollback_and_failure() {
    type Handler = fn(&str, &Value) -> Result<Value, String>;
    let cases: [(Handler, &str, &str); 2] = [
        (
            |kind, params| {
                if kind == action::PROCESS_UPDATE {
                    return Err(
                        "process.upgrade_rolled_back: container exited; runs good again".into(),
                    );
                }
                answer(kind, params)
            },
            "process.upgrade_rolled_back: container exited; runs good again",
            "active",
        ),
        (
            |kind, params| {
                if kind == action::PROCESS_UPDATE {
                    return Err("process.rollback_failed: container gone".into());
                }
                answer(kind, params)
            },
            "process.rollback_failed: container gone",
            "failed",
        ),
    ];
    for (handler, agent_err, expected_status) in cases {
        let dir = std::env::temp_dir().join(format!(
            "orbit-process-update-rollback-{expected_status}-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("gateway.db");
        let key = Encrypter::generate_key(Cipher::Aes256Cbc);
        let good = format!("redis@sha256:{}", "a".repeat(64));
        let bad = format!("redis@sha256:{}", "f".repeat(64));
        let agent = Agent::new(handler);

        let first = crate::app::testing_on(&path, &key, Arc::clone(&agent));
        let (op_id, proc_id) = laravel::testing::__run(first.scope(async || {
            crate::app::migrate().await.unwrap();
            let state = state(&first).await;
            fleet(&agent).await;
            let now = Utc::now();
            let p = db::processes::insert_process(
                &db::processes::NewProcess {
                    node: "n".into(),
                    instance_id: None,
                    project_process_id: None,
                    name: "cache".into(),
                    runtime: "docker".into(),
                    spec: json!({
                        "image": good,
                        "environment": {"REDIS_PASSWORD": "good-secret-1111"},
                        "restart_policy": "unless-stopped"
                    })
                    .as_object()
                    .unwrap()
                    .clone(),
                    desired_state: "running".into(),
                },
                now,
            )
            .await
            .unwrap();
            db::processes::set_state(p.id, "active", None, Some("active"), now)
                .await
                .unwrap();

            agent.hold_kind(action::PROCESS_UPDATE);
            let (status, res) = call(
                &state,
                Method::PATCH,
                &format!("/api/v1/processes/{}", p.id),
                Some(json!({
                    "image": bad,
                    "environment": {"REDIS_PASSWORD": "bad-secret-9999"}
                })),
            )
            .await;
            assert_eq!(status, StatusCode::ACCEPTED, "{res}");
            let id = res["data"]["id"].as_str().unwrap().to_owned();
            for _ in 0..200 {
                if agent.runs().iter().any(|r| r.order.starts_with(&id)) {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            assert!(
                agent.runs().iter().any(|r| r.order.starts_with(&id)),
                "agent got no process.update order"
            );
            (id, p.id)
        }));
        agent.hold(false);

        let second = crate::app::testing_on(&path, &key, Arc::clone(&agent));
        laravel::testing::__run(second.scope(async || {
            let state = state(&second).await;
            crate::operations::resume(&state).await.unwrap();
            let done = finished(&state, &op_id).await;
            assert_eq!(done["status"], "failed", "{done}");
            assert!(
                done["error"]
                    .as_str()
                    .unwrap_or_default()
                    .contains(agent_err),
                "{done}"
            );
            assert!(
                !agent.resent().is_empty(),
                "resumed process.update did not resend its order id"
            );
            assert_eq!(
                of(&agent.runs(), action::PROCESS_UPDATE).len(),
                1,
                "process.update ran twice: {:?}",
                agent.runs()
            );
            let p = db::processes::get_process(proc_id).await.unwrap().unwrap();
            assert_eq!(p.status, expected_status);
            assert_eq!(p.spec["image"], good);
            assert_eq!(p.spec["environment"]["REDIS_PASSWORD"], "good-secret-1111");
            assert!(
                db::operation_secret(op_id.parse().unwrap())
                    .await
                    .unwrap()
                    .is_none(),
                "finished process.update kept its secret"
            );
            assert_operations_hold_none_of(&["good-secret-1111", "bad-secret-9999"]).await;
        }));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

/// Finding B: systemd `process:update` resumes across a Gateway restart with a stable order id and
/// commits the new spec only once the agent confirms `process.create`.
#[test]
fn systemd_process_update_resumes_after_restart_and_commits_spec_on_success() {
    let pid_cell = Arc::new(std::sync::atomic::AtomicI64::new(0));
    let pid_setup = Arc::clone(&pid_cell);
    let pid_between = Arc::clone(&pid_cell);
    let pid_check = Arc::clone(&pid_cell);

    restart(
        false,
        Some(action::PROCESS_CREATE),
        async move |agent, _| {
            fleet(agent).await;
            let now = Utc::now();
            let p = db::processes::insert_process(
                &db::processes::NewProcess {
                    node: "n".into(),
                    instance_id: None,
                    project_process_id: None,
                    name: "worker".into(),
                    runtime: "systemd".into(),
                    spec: json!({
                        "command": ["/usr/bin/sleep", "10"],
                        "environment": {"TOKEN": "old-token-1111"}
                    })
                    .as_object()
                    .unwrap()
                    .clone(),
                    desired_state: "running".into(),
                },
                now,
            )
            .await
            .unwrap();
            db::processes::set_state(p.id, "active", None, Some("active"), now)
                .await
                .unwrap();
            pid_setup.store(p.id, std::sync::atomic::Ordering::SeqCst);
            (
                Method::PATCH,
                format!("/api/v1/processes/{}", p.id),
                Some(json!({
                    "command": ["/usr/bin/sleep", "infinity"],
                    "environment": {"TOKEN": "new-token-2222"}
                })),
            )
        },
        async move |_| {
            let id = pid_between.load(std::sync::atomic::Ordering::SeqCst);
            let p = db::processes::get_process(id).await.unwrap().unwrap();
            assert_eq!(p.spec["command"], json!(["/usr/bin/sleep", "10"]));
            assert_eq!(p.spec["environment"]["TOKEN"], "old-token-1111");
            assert_operations_hold_none_of(&["old-token-1111", "new-token-2222"]).await;
        },
        async move |_done, runs| {
            let id = pid_check.load(std::sync::atomic::Ordering::SeqCst);
            let creates = of(&runs, action::PROCESS_CREATE);
            assert_eq!(creates.len(), 1, "{runs:?}");
            assert_eq!(creates[0]["command"], json!(["/usr/bin/sleep", "infinity"]));
            assert_eq!(creates[0]["environment"]["TOKEN"], "new-token-2222");
            let p = db::processes::get_process(id).await.unwrap().unwrap();
            assert_eq!(p.status, "active");
            assert_eq!(p.spec["command"], json!(["/usr/bin/sleep", "infinity"]));
            assert_eq!(p.spec["environment"]["TOKEN"], "new-token-2222");
            assert_eq!(p.spec["retired_secrets"], json!(["old-token-1111"]));
            assert_operations_hold_none_of(&["old-token-1111", "new-token-2222"]).await;
        },
    );
}

/// The attachments travel in the `instance.create` order, which the node carries out before the setup steps: a Gateway
/// that stops while the node attaches resends the same order with the same attachments, and records them once the node
/// answers.
#[test]
fn instance_create_resumes_mid_attach_after_gateway_restart() {
    restart(
        false,
        Some(action::INSTANCE_CREATE),
        async |agent, state| {
            fleet(agent).await;
            let server = ddb::get_server("pg").await.unwrap().unwrap();
            let analytics = ddb::insert_database(
                &ddb::NewDatabase {
                    slug: "analytics",
                    driver: "pgsql",
                    server_id: server.id,
                    database: "analytics",
                    locale: None,
                    username: "analytics",
                    password: "analytics-owner-secret",
                    acl_rules: None,
                },
                Utc::now(),
            )
            .await
            .unwrap()
            .unwrap();
            ddb::set_database_status(analytics, "active", Utc::now())
                .await
                .unwrap();

            let (st, res) = call(
                state,
                Method::POST,
                "/api/v1/projects",
                Some(json!({
                    "slug": "crm",
                    "type": "laravel-app",
                    "repository_url": "https://github.com/acme/crm.git",
                    "root": "public",
                    "default_branch": "main",
                })),
            )
            .await;
            assert_eq!(st, StatusCode::CREATED, "{res}");

            (
                Method::POST,
                "/api/v1/instances".into(),
                Some(json!({
                    "project": "crm",
                    "node": "n",
                    "name": "default",
                    "databases": [
                        "shop",
                        {"slug": "analytics", "prefix": "ANALYTICS_DB"}
                    ]
                })),
            )
        },
        async |_| {
            assert_operations_hold_none_of(&["owner-secret", "analytics-owner-secret"]).await;
        },
        async |done, runs| {
            assert_eq!(done["status"], "succeeded", "{done}");
            assert!(
                of(&runs, action::INSTANCE_CONNECTION_ENVIRONMENT).is_empty(),
                "{runs:?}"
            );
            let creates: Vec<&Run> = runs
                .iter()
                .filter(|r| r.kind == action::INSTANCE_CREATE)
                .collect();
            assert!(!creates.is_empty(), "{runs:?}");
            // A resent order keeps its id and carries the same attachments.
            assert!(creates.iter().all(|r| r.order == creates[0].order));
            for c in &creates {
                let env: Map<String, Value> = c.params["attachments"]["environment"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|kv| (kv["key"].as_str().unwrap().to_owned(), kv["value"].clone()))
                    .collect();
                assert_eq!(env["DB_DATABASE"], "shop");
                assert_eq!(env["DB_PASSWORD"], "owner-secret");
                assert_eq!(env["ANALYTICS_DB_DATABASE"], "analytics");
                assert_eq!(env["ANALYTICS_DB_PASSWORD"], "analytics-owner-secret");
                assert!(
                    !c.params["attachments"]["access"]["endpoints"]
                        .as_array()
                        .unwrap()
                        .is_empty()
                );
            }

            let proj = db::projects::get_project("crm").await.unwrap().unwrap();
            let inst = idb::by_name(proj.id, "default").await.unwrap().unwrap();
            assert_eq!(inst.status, idb::status::ACTIVE);
            let shop_db = ddb::get_database("shop").await.unwrap().unwrap();
            let analytics_db = ddb::get_database("analytics").await.unwrap().unwrap();
            let targets = ddb::targets(inst.id).await.unwrap();
            assert!(
                targets
                    .iter()
                    .any(|t| t.database.id == shop_db.id && t.prefix == "DB")
            );
            assert!(
                targets
                    .iter()
                    .any(|t| t.database.id == analytics_db.id && t.prefix == "ANALYTICS_DB")
            );
            assert_eq!(inst.environment["DB_PASSWORD"], "owner-secret");
            assert_eq!(
                inst.environment["ANALYTICS_DB_PASSWORD"],
                "analytics-owner-secret"
            );
            assert_operations_hold_none_of(&[
                "owner-secret",
                "analytics-owner-secret",
                "admin-secret",
            ])
            .await;
        },
    );
}

#[test]
fn database_register_resumes_with_the_password_its_operation_kept() {
    restart_during(
        async |agent| {
            fleet(agent).await;
            (
                Method::POST,
                "/api/v1/database-connections/register".into(),
                Some(json!({
                    "slug": "existing-crm",
                    "server": "pg",
                    "database": "existing_crm",
                    "username": "existing_crm",
                    "password": "existing-crm-secret"
                })),
            )
        },
        async |_done, runs| {
            let sent = of(&runs, action::DATABASE_REGISTER);
            assert_eq!(sent.len(), 1, "{runs:?}");
            assert_eq!(sent[0]["database"], "existing_crm");
            assert_eq!(sent[0]["username"], "existing_crm");
            assert_eq!(sent[0]["password"], "existing-crm-secret");
            assert_eq!(sent[0]["root_password"], "admin-secret");
            let d = ddb::get_database("existing-crm").await.unwrap().unwrap();
            assert_eq!(d.status, "active");
            assert_eq!(d.password.as_str(), "existing-crm-secret");
            assert_eq!(d.create_attempt.as_deref().map(str::len), Some(32));
            assert_operations_hold_none_of(&["existing-crm-secret", "admin-secret"]).await;
        },
    );
}

#[test]
fn database_test_pool_release_and_cleanup_resume() {
    let lease_cell = Arc::new(std::sync::atomic::AtomicI64::new(0));
    let lease_setup = Arc::clone(&lease_cell);
    let lease_check = Arc::clone(&lease_cell);

    restart_during(
        async move |agent| {
            let inst_id = fleet(agent).await;
            let server = ddb::get_server("pg").await.unwrap().unwrap();
            let id = ddb::insert_database_with_pool(
                &ddb::NewDatabase {
                    slug: "pool-app",
                    driver: "pgsql",
                    server_id: server.id,
                    database: "pool_app",
                    locale: None,
                    username: "pool_owner",
                    password: "pool-owner-secret",
                    acl_rules: None,
                },
                Some(&ddb::PoolSpec {
                    owner_instance_id: inst_id,
                    test_database: "pool_app_test",
                    test_processes: 2,
                    shared_owner: false,
                }),
                Utc::now(),
            )
            .await
            .unwrap()
            .unwrap();
            ddb::set_database_status(id, "active", Utc::now())
                .await
                .unwrap();
            let lease = ddb::acquire_test_lease(
                id,
                "pool_app_test",
                2,
                Some(inst_id),
                "resume-holder",
                300,
                Utc::now(),
            )
            .await
            .unwrap()
            .unwrap();
            lease_setup.store(lease.id, std::sync::atomic::Ordering::SeqCst);
            (
                Method::DELETE,
                format!(
                    "/api/v1/database-connections/pool-app/test-pool/leases/{}",
                    lease.id
                ),
                None,
            )
        },
        async move |_done, runs| {
            let lid = lease_check.load(std::sync::atomic::Ordering::SeqCst);
            let sent = of(&runs, action::DATABASE_TEST_CLEAN);
            assert_eq!(sent.len(), 1, "{runs:?}");
            assert_eq!(sent[0]["databases"], json!(["pool_app_test_test_1"]));
            let d = ddb::get_database("pool-app").await.unwrap().unwrap();
            assert!(ddb::get_test_lease(d.id, lid).await.unwrap().is_none());
            assert_operations_hold_none_of(&["admin-secret", "pool-owner-secret"]).await;
        },
    );

    // Also verify test_pool_cleanup resumes cleanly.
    restart_during(
        async |agent| {
            let inst_id = fleet(agent).await;
            let server = ddb::get_server("pg").await.unwrap().unwrap();
            let id = ddb::insert_database_with_pool(
                &ddb::NewDatabase {
                    slug: "pool-cleanup",
                    driver: "pgsql",
                    server_id: server.id,
                    database: "pool_cleanup",
                    locale: None,
                    username: "pool_cleanup_owner",
                    password: "pool-cleanup-secret",
                    acl_rules: None,
                },
                Some(&ddb::PoolSpec {
                    owner_instance_id: inst_id,
                    test_database: "pool_cleanup_test",
                    test_processes: 2,
                    shared_owner: false,
                }),
                Utc::now(),
            )
            .await
            .unwrap()
            .unwrap();
            ddb::set_database_status(id, "active", Utc::now())
                .await
                .unwrap();
            let lease = ddb::acquire_test_lease(
                id,
                "pool_cleanup_test",
                2,
                Some(inst_id),
                "expired-holder",
                300,
                Utc::now(),
            )
            .await
            .unwrap()
            .unwrap();
            db::sql("UPDATE database_test_leases SET expires_at = ?1 WHERE id = ?2")
                .unwrap()
                .bind("2020-01-01T00:00:00+00:00")
                .bind(lease.id)
                .update()
                .await
                .unwrap();
            (
                Method::POST,
                "/api/v1/database-connections/pool-cleanup/test-pool/cleanup".into(),
                Some(json!({})),
            )
        },
        async |_done, runs| {
            let sent = of(&runs, action::DATABASE_TEST_CLEAN);
            assert_eq!(sent.len(), 1, "{runs:?}");
            assert_eq!(sent[0]["databases"], json!(["pool_cleanup_test_test_1"]));
            let d = ddb::get_database("pool-cleanup").await.unwrap().unwrap();
            assert!(ddb::list_test_leases(d.id).await.unwrap().is_empty());
            assert_operations_hold_none_of(&["admin-secret", "pool-cleanup-secret"]).await;
        },
    );
}

#[test]
fn production_branch_head_deploy_resumes_with_its_recorded_commit_after_a_new_push() {
    let dir = std::env::temp_dir().join(format!("orbit-gateway-resume-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("gateway.db");
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);

    let initial_live = "1".repeat(40);
    let commit_a = "a".repeat(40);
    let commit_b = "b".repeat(40);
    let agent = Agent::new(|kind, params| {
        const GIB: u64 = 1 << 30;
        Ok(match kind {
            action::INSTANCE_CAPACITY_READ => json!({
                "mem_available": 8 * GIB, "swap_free": 0, "swap": false,
                "pool": {"total": 100 * GIB, "used": 85 * GIB},
                "preparation": null, "live": null, "live_build_bytes": null,
            }),
            action::INSTANCE_DEPLOY => json!({
                "action": "deploy", "commit": params["commit"], "phases": {}, "started": [],
            }),
            action::INSTANCE_RELEASE_READ => json!({
                "live": "a".repeat(40), "old": "1".repeat(40),
                "address": "10.253.0.9", "artifact": "sha256:0",
            }),
            _ => json!({}),
        })
    });

    let first = crate::app::testing_on(&path, &key, Arc::clone(&agent));
    let (op_id, instance_id) = laravel::testing::__run(first.scope(async || {
        crate::app::migrate().await.unwrap();
        let s = state(&first).await;
        let now = Utc::now();
        db::insert_node("prod", "h", &[], now).await.unwrap();
        db::set_role("prod", "app-prod", "active", now)
            .await
            .unwrap();
        db::record_seal_key("prod", &agent.seal_key("prod"))
            .await
            .unwrap();
        db::record_heartbeat("prod", "0.1.0", now).await.unwrap();
        let id = crate::api::instances::tests::instance_on(
            "prod",
            "shop",
            "laravel-app",
            idb::status::ACTIVE,
        )
        .await;
        let inst = idb::get(id).await.unwrap().unwrap();
        db::sql(
            "UPDATE projects SET repository_url = 'https://github.com/a/shop', \
             repository_identity = 'github.com/a/shop', source_access = 'github_app' WHERE id = ?1",
        )
        .unwrap()
        .bind(inst.project_id)
        .update()
        .await
        .unwrap();
        idb::set_production(id, id, "main", &initial_live, now)
            .await
            .unwrap();
        idb::set_release(
            id,
            &idb::Release {
                container: Some("instance-1-111111111111"),
                address: Some("10.253.0.9"),
                live: Some(&initial_live),
                old: None,
                artifact: None,
            },
            now,
        )
        .await
        .unwrap();
        let route = rdb::insert(
            &rdb::NewRoute {
                domain: "shop.orbit".into(),
                publication: "private".into(),
                node: "prod".into(),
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

        let _http = laravel::http::client::fake().with(
            "api.github.com/repos/a/shop/git/ref/heads/main",
            json!({"ref": "refs/heads/main", "object": {"type": "commit", "sha": commit_a}}),
        );
        agent.hold_kind(action::INSTANCE_DEPLOY);
        let (status, res) = call(
            &s,
            Method::POST,
            &format!("/api/v1/instances/{id}/deploy"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let op_id = res["data"]["id"].as_str().unwrap().to_owned();
        let reached = || {
            agent
                .runs()
                .iter()
                .any(|r| r.order.starts_with(&op_id) && r.kind == action::INSTANCE_DEPLOY)
        };
        for _ in 0..200 {
            if reached() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(reached(), "first Gateway never sent instance.deploy");
        (op_id, id)
    }));
    // Gateway stops; a new commit `commit_b` is pushed to `main` before the restart.
    agent.hold(false);

    let second = crate::app::testing_on(&path, &key, Arc::clone(&agent));
    laravel::testing::__run(second.scope(async || {
        let s = state(&second).await;
        let http = laravel::http::client::fake().with(
            "api.github.com/repos/a/shop/git/ref/heads/main",
            json!({"ref": "refs/heads/main", "object": {"type": "commit", "sha": commit_b}}),
        );
        operations::resume(&s).await.unwrap();
        let done = finished(&s, &op_id).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        // Resume must use the commit recorded for the Operation, never re-reading branch HEAD.
        http.assert_nothing_sent();
        assert_eq!(done["result"]["commit"], commit_a);
        let history = db::deployments::for_instance(instance_id).await.unwrap();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].commit.as_deref(), Some(commit_a.as_str()));
        let runs = agent.runs();
        let deploy_commits: Vec<&str> = runs
            .iter()
            .filter(|r| r.kind == action::INSTANCE_DEPLOY)
            .map(|r| r.params["commit"].as_str().unwrap())
            .collect();
        assert!(!deploy_commits.is_empty());
        assert!(
            deploy_commits.iter().all(|c| *c == commit_a),
            "resumed deploy switched commits: {deploy_commits:?}"
        );
    }));
    let _ = std::fs::remove_dir_all(&dir);
}
