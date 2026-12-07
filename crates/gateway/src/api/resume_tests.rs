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

use crate::api::tests::{assert_operations_hold_none_of, call, finished, state};
use crate::bus::fake::{Agent, Run};
use crate::db::{self, databases as ddb, instances as idb, routes as rdb, websockets as wdb};
use crate::heartbeats::Agents;
use crate::operations;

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
    restart(false, setup, check);
}

/// [`restart_during`] with a Gateway that stays down longer than the online window: every node's `last_seen` is from
/// before the gap, the second Gateway's heartbeat intake has just begun, and each node's next heartbeat comes a moment
/// after the jobs resume.
fn restart_after_gap_during(
    setup: impl AsyncFnOnce(&Agent) -> (Method, String, Option<Value>),
    check: impl AsyncFnOnce(Value, Vec<Run>),
) {
    restart(true, setup, check);
}

fn restart(
    gap: bool,
    setup: impl AsyncFnOnce(&Agent) -> (Method, String, Option<Value>),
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
        let (method, uri, body) = setup(&agent).await;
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
    wdb::record_node(&wdb::NodeRecord {
        node: "n".into(),
        epoch: "e0".into(),
        revision: 1,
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
