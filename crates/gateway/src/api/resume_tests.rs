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

use crate::api::tests::{TestState, assert_operations_hold_none_of, call, finished, state};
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
        action::INSTANCE_CONNECTION_ENVIRONMENT => {
            json!({"environment": {"status": "changed"}, "access": {"changed": true}})
        }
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
    restart(false, setup, between, check);
}

fn restart(
    gap: bool,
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
        agent.hold(true);
        let (status, res) = call(&state, method, &uri, body).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let id = res["data"]["id"].as_str().unwrap().to_owned();
        for _ in 0..200 {
            if agent.runs().iter().any(|r| r.order.starts_with(&id)) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(!agent.runs().is_empty(), "the agent got no order");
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
            assert_eq!(sent[0]["password"], "reader-secret");
            let d = ddb::get_database("shop").await.unwrap().unwrap();
            let users = ddb::list_users(d.id).await.unwrap();
            assert_eq!(users[0].username, "reader");
            assert_eq!(users[0].password.as_str(), "reader-secret");
            assert_operations_hold_none_of(&["reader-secret"]).await;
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
            assert_eq!(sent[0]["password"], d.password.as_str());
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
            assert_eq!(
                of(&runs, action::DATABASE_DESTROY)[0]["users"],
                json!(["shop"])
            );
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
                json!({"driver": "pgsql"})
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
            let sites = &of(&runs, action::ROUTE_CADDY_CONVERGE)[0]["sites"];
            assert!(
                sites[0]["upstream"]
                    .as_str()
                    .unwrap()
                    .contains("10.253.0.21")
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
            (Method::DELETE, "/api/v1/nodes/n/roles/vpn".into(), None)
        },
        async |_, runs| {
            assert_eq!(of(&runs, action::ROLE_REMOVE)[0]["role"], "vpn");
            assert!(db::get_role("n", "vpn").await.unwrap().is_none());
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
            (Method::DELETE, "/api/v1/nodes/lone/roles/vpn".into(), None)
        },
        async |_, runs| {
            assert_eq!(of(&runs, action::ROLE_REMOVE)[0]["role"], "vpn");
            assert!(db::get_role("lone", "vpn").await.unwrap().is_none());
        },
    );
}

#[test]
fn node_remove_resumed_after_a_long_gap_contacts_the_live_agent() {
    restart_after_gap_during(
        async |agent| {
            lone(agent).await;
            (Method::DELETE, "/api/v1/nodes/lone".into(), None)
        },
        async |done, runs| {
            assert_eq!(done["result"]["contacted"], true, "{done}");
            assert_eq!(of(&runs, action::NODE_REMOVE).len(), 1);
            assert!(db::get_node("lone").await.unwrap().is_none());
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

    let out = operations::node_remove(live, "lone".into()).await.unwrap();
    assert_eq!(out["contacted"], false);
    assert!(db::get_node("lone").await.unwrap().is_none());
}

/// Node `n` reports its roles in sync and the apt packages `installed`, now.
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
    restart_during(
        async |agent| {
            fleet(agent).await;
            let body = json!({"nodes": ["n", "db2"]});
            (Method::POST, "/api/v1/nodes/converge".into(), Some(body))
        },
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

// ---- node:role:relocate & role_remove resume and failure tests ----

fn relocate_hooks(
    watch: impl Fn(&[String], &str) -> Result<Value, String> + Send + Sync + 'static,
) -> Arc<operations::relocate::TestHooks> {
    Arc::new(operations::relocate::TestHooks {
        watch: Box::new(watch),
        websocket_grace: std::time::Duration::from_millis(20),
    })
}

async fn setup_node_with_key(agent: &Agent, name: &str, host: &str, roles: &[&str]) {
    let role_list: Vec<String> = roles.iter().map(|r| (*r).to_owned()).collect();
    db::insert_node(name, host, &role_list, Utc::now())
        .await
        .unwrap();
    for r in roles {
        db::set_role(name, r, "active", Utc::now()).await.unwrap();
    }
    db::record_heartbeat(name, "0.1.0", Utc::now())
        .await
        .unwrap();
    db::record_seal_key(name, &agent.seal_key(name))
        .await
        .unwrap();
}

#[test]
fn websocket_role_remove_deletes_websocket_nodes_row() {
    let dir = std::env::temp_dir().join(format!("orbit-ws-rm-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("gateway.db");
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(answer);
    let app = crate::app::testing_on(&path, &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let state = state(&app).await;
        setup_node_with_key(&agent, "ws-a", "10.0.0.1", &["websocket"]).await;
        wdb::record_node(&wdb::NodeRecord {
            node: "ws-a".into(),
            epoch: "e1".into(),
            revision: 2,
            address: "10.0.0.1".into(),
            bridge_address: Some("10.253.0.1".into()),
            certificate: "CERT-A".into(),
            applied_at: Utc::now(),
        })
        .await
        .unwrap();
        let (status, res) = call(
            &state,
            Method::DELETE,
            "/api/v1/nodes/ws-a/roles/websocket",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let done = finished(&state, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert!(db::get_role("ws-a", "websocket").await.unwrap().is_none());
        assert!(wdb::node_records().await.unwrap().is_empty());
    }));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn websocket_relocate_switches_instances_deletes_source_listener_and_resumes_at_every_step() {
    for suffix in [".role-add", ".registry", ".instance.1", ".role-remove"] {
        let dir = std::env::temp_dir().join(format!("orbit-ws-reloc-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("gateway.db");
        let key = Encrypter::generate_key(Cipher::Aes256Cbc);
        let agent = Agent::with_handler(|node, kind, params| {
            if kind == action::WEBSOCKET_REGISTRY_APPLY {
                return Ok(json!({
                    "epoch": params["snapshot"]["epoch"],
                    "revision": params["snapshot"]["revision"],
                    "listener": {
                        "bridge_address": if node == "ws-b" { "10.253.0.2" } else { "10.253.0.1" },
                        "certificate": format!("CERT-{node}"),
                    },
                }));
            }
            answer(kind, params)
        });
        let hooks = relocate_hooks(|_, _| Ok(json!({})));

        let first =
            crate::app::testing_on_with(&path, &key, Arc::clone(&agent), Some(hooks.clone()));
        let op_id = laravel::testing::__run(first.scope(async || {
            crate::app::migrate().await.unwrap();
            let state = state(&first).await;
            setup_node_with_key(&agent, "ws-a", "10.0.0.1", &["websocket"]).await;
            setup_node_with_key(&agent, "ws-b", "10.0.0.2", &[]).await;
            setup_node_with_key(&agent, "dev", "10.0.0.3", &["app-dev"]).await;
            wdb::create("chat", "id1", "key1", "sec1", Utc::now())
                .await
                .unwrap()
                .unwrap();
            let app_row = wdb::get("chat").await.unwrap().unwrap();
            wdb::record_node(&wdb::NodeRecord {
                node: "ws-a".into(),
                epoch: "e1".into(),
                revision: 2,
                address: "10.0.0.1".into(),
                bridge_address: Some("10.253.0.1".into()),
                certificate: "CERT-ws-a".into(),
                applied_at: Utc::now(),
            })
            .await
            .unwrap();
            let inst_id = crate::api::instances::tests::instance_on(
                "dev",
                "shop",
                "laravel-app",
                idb::status::ACTIVE,
            )
            .await;
            assert_eq!(inst_id, 1);
            wdb::set_target(inst_id, app_row.id, Utc::now())
                .await
                .unwrap();

            agent.hold_on_suffix(Some(suffix));
            let (status, res) = call(
                &state,
                Method::POST,
                "/api/v1/nodes/ws-b/roles/websocket/relocate",
                Some(json!({"force": true})),
            )
            .await;
            assert_eq!(status, StatusCode::ACCEPTED, "{suffix}: {res}");
            let id = res["data"]["id"].as_str().unwrap().to_owned();
            for _ in 0..300 {
                if agent.runs().iter().any(|r| r.order.ends_with(suffix)) {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            assert!(
                agent.runs().iter().any(|r| r.order.ends_with(suffix)),
                "step {suffix} never ran: {:?}",
                agent.runs()
            );
            id
        }));

        agent.hold_on_suffix(None);
        agent.hold(false);

        let second = crate::app::testing_on_with(&path, &key, Arc::clone(&agent), Some(hooks));
        laravel::testing::__run(second.scope(async || {
            let state = state(&second).await;
            let live = (*state).clone();
            operations::resume(&live).await.unwrap();
            let done = finished(&state, &op_id).await;
            assert_eq!(done["status"], "succeeded", "{suffix}: {done}");

            // ws-b holds websocket active; ws-a has neither the role nor a websocket_nodes row.
            assert_eq!(
                db::get_role("ws-b", "websocket")
                    .await
                    .unwrap()
                    .unwrap()
                    .status,
                "active"
            );
            assert!(db::get_role("ws-a", "websocket").await.unwrap().is_none());
            let records = wdb::node_records().await.unwrap();
            assert_eq!(records.len(), 1, "{suffix}: {records:?}");
            assert_eq!(records[0].node, "ws-b");
            assert_eq!(
                operations::attach::listener_for("dev", &records)
                    .unwrap()
                    .node,
                "ws-b"
            );

            // The attached Instance received instance.connection_environment pointing at ws-b before ws-a's role.remove.
            let runs = agent.runs();
            let mut order_ids: Vec<_> = runs.iter().map(|r| r.order.clone()).collect();
            let unique: std::collections::BTreeSet<_> = order_ids.iter().cloned().collect();
            assert_eq!(order_ids.len(), unique.len(), "{suffix}: duplicate runs");
            let switch_pos = runs
                .iter()
                .position(|r| r.kind == action::INSTANCE_CONNECTION_ENVIRONMENT)
                .expect("instance switched");
            let remove_pos = runs
                .iter()
                .position(|r| r.kind == action::ROLE_REMOVE)
                .expect("source removed");
            assert!(
                switch_pos < remove_pos,
                "{suffix}: switch must precede remove"
            );
            let switch_run = &runs[switch_pos];
            assert_eq!(switch_run.node, "dev");
            assert_eq!(
                switch_run.params["access"]["hosts"],
                json!([{"address": "10.0.0.2", "name": "reverb.orbit"}])
            );
            assert_eq!(
                switch_run.params["access"]["trust"],
                json!([{"name": "reverb", "certificate": "CERT-ws-b"}])
            );
            assert_eq!(
                switch_run.params["access"]["endpoints"],
                json!([{"address": "10.0.0.2", "port": 8443}])
            );
            order_ids.clear();
        }));
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn websocket_relocate_failure_after_role_add_marks_target_failed_and_allows_retry() {
    let dir = std::env::temp_dir().join(format!("orbit-ws-fail-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("gateway.db");
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let fail_registry = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let flag = Arc::clone(&fail_registry);
    let agent = Agent::with_handler(move |node, kind, params| {
        if kind == action::WEBSOCKET_REGISTRY_APPLY
            && flag.load(std::sync::atomic::Ordering::SeqCst)
        {
            return Err("reverb not ready".into());
        }
        if kind == action::WEBSOCKET_REGISTRY_APPLY {
            return Ok(json!({
                "epoch": params["snapshot"]["epoch"],
                "revision": params["snapshot"]["revision"],
                "listener": {"bridge_address": null, "certificate": format!("CERT-{node}")},
            }));
        }
        answer(kind, params)
    });
    let hooks = relocate_hooks(|_, _| Ok(json!({})));
    let app = crate::app::testing_on_with(&path, &key, Arc::clone(&agent), Some(hooks));
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let state = state(&app).await;
        setup_node_with_key(&agent, "ws-a", "10.0.0.1", &["websocket"]).await;
        setup_node_with_key(&agent, "ws-b", "10.0.0.2", &[]).await;
        wdb::create("chat", "id1", "key1", "sec1", Utc::now())
            .await
            .unwrap()
            .unwrap();

        let (status, res) = call(
            &state,
            Method::POST,
            "/api/v1/nodes/ws-b/roles/websocket/relocate",
            Some(json!({"force": true})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let done = finished(&state, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "failed", "{done}");
        // Target role is failed (NOT active), source stays active.
        assert_eq!(
            db::get_role("ws-b", "websocket")
                .await
                .unwrap()
                .unwrap()
                .status,
            "failed"
        );
        assert_eq!(
            db::get_role("ws-a", "websocket")
                .await
                .unwrap()
                .unwrap()
                .status,
            "active"
        );

        // Retry after fixing Reverb succeeds (NOT 409 role.exists).
        fail_registry.store(false, std::sync::atomic::Ordering::SeqCst);
        let (status, res) = call(
            &state,
            Method::POST,
            "/api/v1/nodes/ws-b/roles/websocket/relocate",
            Some(json!({"force": true})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let done = finished(&state, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert_eq!(
            db::get_role("ws-b", "websocket")
                .await
                .unwrap()
                .unwrap()
                .status,
            "active"
        );
        assert!(db::get_role("ws-a", "websocket").await.unwrap().is_none());
    }));
    let _ = std::fs::remove_dir_all(&dir);
}

fn adopted_ingress_sites() -> Value {
    json!([
        {
            "name": "route-389",
            "hosts": ["nckrtl.com"],
            "upstreams": ["https://10.0.0.4"],
            "text": "# orbit: ingress route-389\nnckrtl.com {\n    bind 0.0.0.0 10.44.0.16 10.0.0.8\n    tls force_automate\n    reverse_proxy https://10.0.0.4 {\n        header_up Host nckrtl.com\n    }\n}\n"
        },
        {
            "name": "route-277",
            "hosts": ["sync.mealou.app"],
            "upstreams": ["http://10.0.0.6:8095"],
            "text": "# orbit: ingress route-277\nsync.mealou.app {\n    bind 0.0.0.0 10.44.0.16 10.0.0.8\n    tls force_automate\n    reverse_proxy http://10.0.0.6:8095\n}\n"
        }
    ])
}

async fn setup_adopted_ingress(agent: &Agent) {
    setup_node_with_key(agent, "ing-a", "10.0.0.8", &["ingress"]).await;
    setup_node_with_key(agent, "ing-b", "10.0.0.9", &[]).await;
    db::caddy::record_adopted(
        "ing-a",
        &json!({
            "unit": "caddy.service",
            "caddyfile": "/etc/caddy/Caddyfile",
            "sha256": "ab",
            "backup": "20261207T100000Z",
            "backup_path": "/var/lib/orbit/b",
            "sites": adopted_ingress_sites(),
            "certificates": [],
        }),
        &json!({"storage": "/var/lib/caddy", "https_port": 443, "preamble": "{\n}\n", "sha256": "cd"}),
        Utc::now(),
    )
    .await
    .unwrap();
}

#[test]
fn ingress_relocate_strips_binds_probes_and_resumes_at_every_step_without_wiping_or_hanging() {
    for suffix in [
        ".role-add",
        ".probe",
        ".mark",
        ".publish",
        ".withdraw",
        ".role-remove",
    ] {
        let dir = std::env::temp_dir().join(format!("orbit-ing-reloc-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("gateway.db");
        let key = Encrypter::generate_key(Cipher::Aes256Cbc);

        let target_mark = Arc::new(std::sync::Mutex::new(None::<String>));
        let mark_for_agent = Arc::clone(&target_mark);
        let agent = Agent::with_handler(move |node, kind, params| {
            if kind == action::CADDY_ADOPTED_PUBLISH && node == "ing-b" {
                for site in params["sites"].as_array().into_iter().flatten() {
                    let text = site["text"].as_str().unwrap_or_default();
                    assert!(
                        !text.contains("bind 0.0.0.0") && !text.contains("10.44.0.16"),
                        "source bind leaked to target: {text}"
                    );
                }
                *mark_for_agent.lock().unwrap() = params["mark"].as_str().map(str::to_owned);
            }
            if kind == action::HTTP_PROBE {
                return Ok(
                    json!({"probed": params["probes"].as_array().map(|a| a.len()).unwrap_or(0)}),
                );
            }
            answer(kind, params)
        });
        let watch_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mark_for_watch = Arc::clone(&target_mark);
        let calls_for_watch = Arc::clone(&watch_calls);
        let hooks = relocate_hooks(move |names, to| {
            calls_for_watch.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            // If a resumed relocate re-enters watch after `publish` removed the mark, fail as real DNS would!
            let live_mark = mark_for_watch.lock().unwrap().clone();
            if live_mark.as_deref() != Some(to) {
                return Err(format!(
                    "ingress.dns_unchanged: live mark is {live_mark:?}, expected Some({to:?})"
                ));
            }
            Ok(json!({"names": names, "rounds": 1, "ttl_waited_seconds": 0}))
        });

        let first =
            crate::app::testing_on_with(&path, &key, Arc::clone(&agent), Some(hooks.clone()));
        let op_id = laravel::testing::__run(first.scope(async || {
            crate::app::migrate().await.unwrap();
            let state = state(&first).await;
            setup_adopted_ingress(&agent).await;

            agent.hold_on_suffix(Some(suffix));
            let (status, res) = call(
                &state,
                Method::POST,
                "/api/v1/nodes/ing-b/roles/ingress/relocate",
                Some(json!({"force": true})),
            )
            .await;
            assert_eq!(status, StatusCode::ACCEPTED, "{suffix}: {res}");
            let id = res["data"]["id"].as_str().unwrap().to_owned();
            for _ in 0..300 {
                if agent.runs().iter().any(|r| r.order.ends_with(suffix)) {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            assert!(
                agent.runs().iter().any(|r| r.order.ends_with(suffix)),
                "step {suffix} never ran: {:?}",
                agent.runs()
            );
            id
        }));

        agent.hold_on_suffix(None);
        agent.hold(false);

        let second = crate::app::testing_on_with(&path, &key, Arc::clone(&agent), Some(hooks));
        laravel::testing::__run(second.scope(async || {
            let state = state(&second).await;
            let live = (*state).clone();
            operations::resume(&live).await.unwrap();
            let done = finished(&state, &op_id).await;
            assert_eq!(done["status"], "succeeded", "{suffix}: {done}");

            // Target has active ingress and BOTH relocated sites intact (with source binds stripped).
            assert_eq!(
                db::get_role("ing-b", "ingress")
                    .await
                    .unwrap()
                    .unwrap()
                    .status,
                "active"
            );
            assert!(db::get_role("ing-a", "ingress").await.unwrap().is_none());
            let target_adoption = db::caddy::get("ing-b").await.unwrap().unwrap();
            assert_eq!(target_adoption.status, db::caddy::status::RELOCATED);
            let target_sites = target_adoption.sites.as_array().unwrap();
            assert_eq!(target_sites.len(), 2, "{suffix}: target sites wiped!");
            assert!(
                !target_sites[0]["text"]
                    .as_str()
                    .unwrap()
                    .contains("bind 0.0.0.0")
            );
            assert_eq!(
                db::caddy::get("ing-a").await.unwrap().unwrap().sites,
                json!([])
            );

            // Watch ran exactly once, never re-entered after `publish` removed the mark.
            assert_eq!(
                watch_calls.load(std::sync::atomic::Ordering::SeqCst),
                1,
                "{suffix}: watch ran more than once"
            );

            // Activation HEAD probe ran before `mark`.
            let runs = agent.runs();
            let probe_pos = runs
                .iter()
                .position(|r| r.kind == action::HTTP_PROBE)
                .expect("probe ran");
            let mark_pos = runs
                .iter()
                .position(|r| r.order.ends_with(".mark"))
                .expect("mark ran");
            assert!(probe_pos < mark_pos, "{suffix}: probe must precede mark");
            assert_eq!(runs[probe_pos].node, "ing-b");
            assert_eq!(
                runs[probe_pos].params["probes"].as_array().unwrap().len(),
                2
            );
        }));
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn ingress_relocate_failure_cases_fail_target_before_switch_and_restore_source_on_withdraw_error() {
    // 1. Activation HEAD probe failure -> target failed, source active, no publish on target.
    {
        let dir =
            std::env::temp_dir().join(format!("orbit-ing-probe-fail-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("gateway.db");
        let key = Encrypter::generate_key(Cipher::Aes256Cbc);
        let agent = Agent::with_handler(|_node, kind, params| {
            if kind == action::HTTP_PROBE {
                return Err("http.probe_unmet: connection refused".into());
            }
            answer(kind, params)
        });
        let hooks = relocate_hooks(|_, _| Ok(json!({})));
        let app = crate::app::testing_on_with(&path, &key, Arc::clone(&agent), Some(hooks));
        laravel::testing::__run(app.scope(async || {
            crate::app::migrate().await.unwrap();
            let state = state(&app).await;
            setup_adopted_ingress(&agent).await;
            let (status, res) = call(
                &state,
                Method::POST,
                "/api/v1/nodes/ing-b/roles/ingress/relocate",
                Some(json!({"force": true})),
            )
            .await;
            assert_eq!(status, StatusCode::ACCEPTED, "{res}");
            let done = finished(&state, res["data"]["id"].as_str().unwrap()).await;
            assert_eq!(done["status"], "failed", "{done}");
            assert_eq!(
                db::get_role("ing-b", "ingress")
                    .await
                    .unwrap()
                    .unwrap()
                    .status,
                "failed"
            );
            assert_eq!(
                db::get_role("ing-a", "ingress")
                    .await
                    .unwrap()
                    .unwrap()
                    .status,
                "active"
            );
            assert!(
                !agent
                    .runs()
                    .iter()
                    .any(|r| r.kind == action::CADDY_ADOPTED_PUBLISH),
                "no site should be published when the activation probe fails"
            );
        }));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // 2. DNS watch timeout -> target failed, source active.
    {
        let dir =
            std::env::temp_dir().join(format!("orbit-ing-watch-fail-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("gateway.db");
        let key = Encrypter::generate_key(Cipher::Aes256Cbc);
        let agent = Agent::with_handler(|_node, kind, params| {
            if kind == action::HTTP_PROBE {
                return Ok(json!({"probed": 2}));
            }
            answer(kind, params)
        });
        let hooks = relocate_hooks(|_, _| Err("ingress.dns_unchanged: timed out".into()));
        let app = crate::app::testing_on_with(&path, &key, Arc::clone(&agent), Some(hooks));
        laravel::testing::__run(app.scope(async || {
            crate::app::migrate().await.unwrap();
            let state = state(&app).await;
            setup_adopted_ingress(&agent).await;
            let (status, res) = call(
                &state,
                Method::POST,
                "/api/v1/nodes/ing-b/roles/ingress/relocate",
                Some(json!({"force": true})),
            )
            .await;
            assert_eq!(status, StatusCode::ACCEPTED, "{res}");
            let done = finished(&state, res["data"]["id"].as_str().unwrap()).await;
            assert_eq!(done["status"], "failed", "{done}");
            assert_eq!(
                db::get_role("ing-b", "ingress")
                    .await
                    .unwrap()
                    .unwrap()
                    .status,
                "failed"
            );
            assert_eq!(
                db::get_role("ing-a", "ingress")
                    .await
                    .unwrap()
                    .unwrap()
                    .status,
                "active"
            );
        }));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // 3. Withdraw failure on source -> target stays active, source is restored to active (not wedged in removing).
    {
        let dir =
            std::env::temp_dir().join(format!("orbit-ing-withdraw-fail-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("gateway.db");
        let key = Encrypter::generate_key(Cipher::Aes256Cbc);
        let agent = Agent::with_handler(|node, kind, params| {
            if kind == action::CADDY_ADOPTED_PUBLISH && node == "ing-a" {
                return Err("caddy.publish_failed: reload error".into());
            }
            if kind == action::HTTP_PROBE {
                return Ok(json!({"probed": 2}));
            }
            answer(kind, params)
        });
        let hooks = relocate_hooks(|names, _| {
            Ok(json!({"names": names, "rounds": 1, "ttl_waited_seconds": 0}))
        });
        let app = crate::app::testing_on_with(&path, &key, Arc::clone(&agent), Some(hooks));
        laravel::testing::__run(app.scope(async || {
            crate::app::migrate().await.unwrap();
            let state = state(&app).await;
            setup_adopted_ingress(&agent).await;
            let (status, res) = call(
                &state,
                Method::POST,
                "/api/v1/nodes/ing-b/roles/ingress/relocate",
                Some(json!({"force": true})),
            )
            .await;
            assert_eq!(status, StatusCode::ACCEPTED, "{res}");
            let done = finished(&state, res["data"]["id"].as_str().unwrap()).await;
            assert_eq!(done["status"], "failed", "{done}");
            // Target is active and holds the sites; source is restored to active so it can be retried/removed.
            assert_eq!(
                db::get_role("ing-b", "ingress")
                    .await
                    .unwrap()
                    .unwrap()
                    .status,
                "active"
            );
            assert_eq!(
                db::get_role("ing-a", "ingress")
                    .await
                    .unwrap()
                    .unwrap()
                    .status,
                "active"
            );
            assert_eq!(
                db::caddy::get("ing-b")
                    .await
                    .unwrap()
                    .unwrap()
                    .sites
                    .as_array()
                    .unwrap()
                    .len(),
                2
            );
            let (status, res) = call(
                &state,
                Method::DELETE,
                "/api/v1/nodes/ing-a/roles/ingress",
                None,
            )
            .await;
            assert_eq!(
                status,
                StatusCode::ACCEPTED,
                "source must not be wedged: {res}"
            );
        }));
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn resumed_relocate_holds_node_locks_until_finished() {
    let dir = std::env::temp_dir().join(format!("orbit-reloc-locks-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("gateway.db");
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(answer);

    let first = crate::app::testing_on(&path, &key, Arc::clone(&agent));
    let op_id = laravel::testing::__run(first.scope(async || {
        crate::app::migrate().await.unwrap();
        let state = state(&first).await;
        setup_node_with_key(&agent, "gw-a", "10.0.0.1", &["gateway"]).await;
        setup_node_with_key(&agent, "gw-b", "10.0.0.2", &[]).await;
        agent.hold(true);
        let (status, res) = call(
            &state,
            Method::POST,
            "/api/v1/nodes/gw-b/roles/gateway/relocate",
            Some(json!({"force": true})),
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
        id
    }));

    // Keep holding receipts on the second Gateway so the resumed relocate stays in flight while we check locks.
    let second = crate::app::testing_on(&path, &key, Arc::clone(&agent));
    laravel::testing::__run(second.scope(async || {
        let state = state(&second).await;
        let live = (*state).clone();
        operations::resume(&live).await.unwrap();
        for busy in ["gw-a", "gw-b"] {
            let (status, res) = call(
                &state,
                Method::POST,
                &format!("/api/v1/nodes/{busy}/converge"),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::CONFLICT, "{busy}: {res}");
            assert_eq!(res["error"]["code"], "node.busy", "{busy}: {res}");
        }
    }));

    // Release receipts and resume on a fresh Gateway: the relocate finishes and frees both locks.
    agent.hold(false);
    let third = crate::app::testing_on(&path, &key, Arc::clone(&agent));
    laravel::testing::__run(third.scope(async || {
        let state = state(&third).await;
        let live = (*state).clone();
        operations::resume(&live).await.unwrap();
        let done = finished(&state, &op_id).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert!(
            state
                .node_locks
                .claim(&["gw-a".into(), "gw-b".into()])
                .is_ok()
        );
    }));
    let _ = std::fs::remove_dir_all(&dir);
}
