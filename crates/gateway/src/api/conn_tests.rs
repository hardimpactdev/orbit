//! `conn:environment:session` and the held session's revoke, against a Gateway whose agent is the fake one
//! ([`crate::bus::fake::Agent`]): it carries out each order once and answers it.

use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;

use axum::http::{Method, StatusCode, header};
use chrono::Utc;
use laravel::crypt::{Cipher, Encrypter};
use laravel::testing::MakesHttpRequests;
use orbit_proto::action;
use serde_json::{Value, json};

use crate::api::tests::{TestState, assert_operations_hold_none_of, finished, state};
use crate::bus::fake::{Agent, Answer, Run};
use crate::db::{self, conn as cdb, instances as idb};
use crate::operations::conn as ops;

const SABRE: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 44, 0, 10));
const SHARK: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 44, 0, 11));
const SESSION: &str = "/api/v1/conn/environments/env-1/session";

/// The node's answers: a session issue seals `tok-<subject>` to the order's key; a revoke revokes every subject.
fn answer(kind: &str, params: &Value) -> Result<Value, String> {
    match kind {
        action::CONN_SESSION_ISSUE => {
            let token = format!("tok-{}", params["subject"].as_str().unwrap());
            let sealed = orbit_proto::seal::seal(
                params["seal_to"].as_str().unwrap(),
                json!({"token": token}).to_string().as_bytes(),
            )
            .unwrap();
            Ok(json!({"session_id": "34b47148-e42d-4eb9-ba80-136a207be51f", "sealed": sealed}))
        }
        action::CONN_SESSION_REVOKE => Ok(json!({"revoked": params["subjects"], "absent": []})),
        _ => Ok(json!({})),
    }
}

/// The node issues no session.
fn refusing(kind: &str, params: &Value) -> Result<Value, String> {
    match kind {
        action::CONN_SESSION_ISSUE => Err("conn.environment_asleep: instance 1 is frozen".into()),
        _ => answer(kind, params),
    }
}

/// Runs `test` on a Gateway with a file database and the fake agent answering with `answer`.
fn with_agent(answer: Answer, test: impl AsyncFnOnce(TestState, Arc<Agent>)) {
    let dir = std::env::temp_dir().join(format!("orbit-gateway-conn-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let agent = Agent::new(answer);
    let app = crate::app::testing_on(
        &dir.join("gateway.db"),
        &Encrypter::generate_key(Cipher::Aes256Cbc),
        Arc::clone(&agent),
    );
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let s = state(&app).await;
        test(s, agent).await;
    }));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Nodes `sabre` (app-dev, online, with the agent's seal key) and `shark`, and an active Instance on sabre whose Conn
/// Server reported environment `env-1`. Answers the Instance's id.
async fn fleet(agent: &Agent) -> i64 {
    let now = Utc::now();
    for (node, host) in [("sabre", "10.44.0.10"), ("shark", "10.44.0.11")] {
        db::insert_node(node, host, &[], now).await.unwrap();
        db::access::set_address(node, Some(host)).await.unwrap();
        db::set_role(node, "app-dev", "active", now).await.unwrap();
        db::record_seal_key(node, &agent.seal_key(node))
            .await
            .unwrap();
        crate::presence::test_seen(node, "0.1.0", now)
            .await
            .unwrap();
    }
    db::access::add_grant("sabre", crate::api::tests::SERVING_NODE, now)
        .await
        .unwrap();
    let id = crate::api::instances::tests::instance_on(
        "sabre",
        "shop",
        "laravel-app",
        idb::status::ACTIVE,
    )
    .await;
    cdb::reserve(id, "sabre", "10.44.0.10", (3800, 3999), now)
        .await
        .unwrap()
        .unwrap();
    cdb::set_environment_id(id, "env-1", now).await.unwrap();
    id
}

async fn get(s: &TestState, from: IpAddr) -> (StatusCode, Value, Option<String>) {
    let res = s.app.request(Method::GET, SESSION).with_ip(from).await;
    let cache = res
        .headers()
        .get(header::CACHE_CONTROL)
        .map(|v| v.to_str().unwrap().to_owned());
    (
        res.status(),
        serde_json::from_str(&res.text()).unwrap_or(Value::Null),
        cache,
    )
}

fn of(runs: &[Run], kind: &str) -> Vec<Value> {
    runs.iter()
        .filter(|r| r.kind == kind)
        .map(|r| r.params.clone())
        .collect()
}

#[test]
fn a_held_session_is_issued_once_and_read_again_by_its_caller() {
    with_agent(answer, async |s, agent| {
        let id = fleet(&agent).await;
        let (status, body, _) = get(&s, SABRE).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        assert_eq!(body["data"]["kind"], ops::HOLD);
        let done = finished(&s, body["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");

        let (status, body, cache) = get(&s, SABRE).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(cache.as_deref(), Some("no-store"));
        let token = body["data"]["access_token"].as_str().unwrap().to_owned();
        assert!(token.starts_with("tok-orbit-held-"), "{token}");
        assert_eq!(
            body["data"],
            json!({"environment_id": "env-1", "url": "http://10.44.0.10:3800", "token_type": "Bearer",
                "access_token": token, "expires_at": null})
        );
        // Read again: the same session, and the node issues no second one.
        let (_, again, _) = get(&s, SABRE).await;
        assert_eq!(again["data"]["access_token"], token);
        let issued = of(&agent.runs(), action::CONN_SESSION_ISSUE);
        assert_eq!(issued.len(), 1);
        assert_eq!(issued[0]["instance_id"], id);
        assert_eq!(issued[0]["label"], "sabre via Orbit");
        // The token is stored encrypted and never in an Operation.
        assert_operations_hold_none_of(&[&token]).await;
        let stored: String = db::sql("SELECT token FROM conn_held_sessions")
            .unwrap()
            .scalar()
            .await
            .unwrap()
            .unwrap();
        assert!(!stored.contains(&token));
    });
}

#[test]
fn only_a_known_node_with_access_reads_a_held_session() {
    with_agent(answer, async |s, agent| {
        fleet(&agent).await;
        let (status, body, _) = get(&s, IpAddr::V4(Ipv4Addr::new(10, 44, 0, 99))).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body["error"]["code"], "peer.identity_unknown");
        let (status, body, _) = get(&s, SHARK).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body["error"]["code"], "node_access.required");
        let res = s
            .app
            .request(Method::GET, "/api/v1/conn/environments/env-9/session")
            .with_ip(SABRE)
            .await;
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
        assert!(agent.runs().is_empty(), "a refused caller started nothing");
    });
}

#[test]
fn removing_access_revokes_the_held_session_at_once() {
    with_agent(answer, async |s, agent| {
        let id = fleet(&agent).await;
        let (_, body, _) = get(&s, SABRE).await;
        finished(&s, body["data"]["id"].as_str().unwrap()).await;
        let (_, held, _) = get(&s, SABRE).await;
        let token = held["data"]["access_token"].as_str().unwrap().to_owned();
        let subject = token.strip_prefix("tok-").unwrap().to_owned();

        crate::api::transaction(async || Ok(ops::access_removed("sabre", "sabre").await?))
            .await
            .unwrap();
        // From here on the Gateway never hands the token out again.
        let row = cdb::open(id, "sabre").await.unwrap();
        assert!(row.is_none(), "{row:?}");
        ops::revoke_access(&s, "sabre", "sabre").await.unwrap();
        let revoked = of(&agent.runs(), action::CONN_SESSION_REVOKE);
        assert_eq!(revoked, [json!({"instance_id": id, "subjects": [subject]})]);
        let (_, ops_list) = crate::api::tests::call(
            &s,
            Method::GET,
            "/api/v1/operations?kind=conn.pairing_revoke",
            None,
        )
        .await;
        assert_eq!(ops_list["data"][0]["status"], "succeeded", "{ops_list}");
        let left: i64 = db::sql("SELECT COUNT(*) FROM conn_held_sessions")
            .unwrap()
            .scalar()
            .await
            .unwrap()
            .unwrap();
        assert_eq!(left, 0);
        // Nothing left to revoke: a second removal starts nothing.
        ops::revoke_access(&s, "sabre", "sabre").await.unwrap();
        assert_eq!(of(&agent.runs(), action::CONN_SESSION_REVOKE).len(), 1);
        // A new read issues a new session, not the revoked one.
        let (status, _, _) = get(&s, SABRE).await;
        assert_eq!(status, StatusCode::ACCEPTED);
    });
}

#[test]
fn a_failed_issue_leaves_nothing_held() {
    with_agent(refusing, async |s, agent| {
        let id = fleet(&agent).await;
        let (_, body, _) = get(&s, SABRE).await;
        let done = finished(&s, body["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "failed");
        assert!(
            done["error"]
                .as_str()
                .unwrap()
                .starts_with("conn.environment_asleep"),
            "{done}"
        );
        // Whatever the node may have issued under the subject goes.
        let issued = of(&agent.runs(), action::CONN_SESSION_ISSUE);
        let revoked = of(&agent.runs(), action::CONN_SESSION_REVOKE);
        assert_eq!(
            revoked,
            [json!({"instance_id": id, "subjects": [issued[0]["subject"]]})]
        );
        assert!(cdb::open(id, "sabre").await.unwrap().is_none());
        let (status, body, _) = get(&s, SABRE).await;
        assert_eq!(
            status,
            StatusCode::ACCEPTED,
            "a new read starts a new hold: {body}"
        );
    });
}
