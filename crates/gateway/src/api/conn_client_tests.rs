//! Conn's Omega flow through the HTTP router, with a fake agent for node actions.

use std::{sync::Arc, time::Duration};

use axum::http::{Method, StatusCode, header};
use chrono::{DateTime, Utc};
use laravel::{
    crypt::{Cipher, Encrypter},
    http::client,
    testing::MakesHttpRequests,
};
use orbit_gateway_test_support::{
    github::{TEST_KEY, store_app},
    instance_on,
};
use orbit_proto::action;
use serde_json::{Value, json};

use crate::{
    api::tests::{SERVING_IP, SERVING_NODE, TestState, state},
    bus::fake::Agent,
    db::{self, conn, instances},
};

const DEV: &str = "dev";
const HOST: &str = "10.44.0.5";
const CLIENT: [u8; 4] = [10, 44, 0, 13];
const SESSION: &str = "/api/v1/conn/environments/env-default/session";
const REALTIME_URL: &str = "wss://gateway.omega.test:4223";
const SESSION_ID: &str = "34b47148-e42d-4eb9-ba80-136a207be51f";

fn answer(kind: &str, params: &Value) -> Result<Value, orbit_proto::ActionError> {
    match kind {
        action::CONN_SESSION_ISSUE => {
            let sealed = orbit_proto::seal::seal(
                params["seal_to"]
                    .as_str()
                    .expect("the hold carries a seal key"),
                br#"{"token":"fixture-held-token"}"#,
            )
            .expect("seal the held token");
            Ok(json!({"session_id": SESSION_ID, "sealed": sealed}))
        }
        action::CONN_SESSION_REVOKE => {
            let subjects = params["subjects"]
                .as_array()
                .expect("revoked Conn subjects");
            assert_eq!(subjects.len(), 1);
            assert!(subjects[0].as_str().unwrap().starts_with("orbit-held-"));
            Ok(json!({"revoked": subjects, "absent": []}))
        }
        action::INSTANCE_CREATE => Ok(json!({
            "container": "instance-feature", "address": "10.253.0.21",
            "branch": params["branch"], "commit": "abc4567",
            "conn": {"environment_id": "env-feature"}, "phases": {},
        })),
        action::SCHEDULE_INSTALL_INSTANCE_DEFINITIONS => Ok(json!({"installed": 0})),
        _ => Err(format!("unexpected fixture action {kind}").into()),
    }
}

async fn seed(agent: &Agent) -> i64 {
    let now = Utc::now();
    db::insert_node(DEV, HOST, &[], now).await.unwrap();
    db::access::set_address(DEV, Some(HOST)).await.unwrap();
    db::access::insert_operator_node("phone", "10.44.0.13", "ipados", now)
        .await
        .unwrap();
    db::set_role(DEV, "app-dev", "active", now).await.unwrap();
    db::record_seal_key(DEV, &agent.seal_key(DEV))
        .await
        .unwrap();
    crate::presence::test_seen(DEV, "0.1.0", now).await.unwrap();
    db::access::add_grant("phone", SERVING_NODE, now)
        .await
        .unwrap();

    let id = instance_on(DEV, "conn-client-fixture", "laravel-app", "active").await;
    instances::set_seed(id, "seed-abc1234", "abc1234", now)
        .await
        .unwrap();
    conn::reserve(id, DEV, HOST, (3800, 3999), now)
        .await
        .unwrap()
        .expect("default Conn port");
    conn::set_environment_id(id, "env-default", now)
        .await
        .unwrap();
    let default = instances::get(id).await.unwrap().expect("default Instance");
    let taken = instances::insert(
        &instances::NewInstance {
            project_id: default.project_id,
            node: DEV.into(),
            worker_node: None,
            name: "checkout".into(),
            branch: Some("feature/other".into()),
            root: None,
            domain: None,
            source_instance_id: Some(id),
            environment: Default::default(),
        },
        now,
    )
    .await
    .unwrap();
    instances::set_status(taken.id, "active", now)
        .await
        .unwrap();
    id
}

async fn call(
    s: &TestState,
    method: Method,
    path: &str,
    body: Option<Value>,
    expected: StatusCode,
) -> Value {
    let mut request = s.app.request(method.clone(), path).with_ip(CLIENT);
    if let Some(body) = body {
        request = request.json(body);
    }
    let response = request.await;
    assert_eq!(response.status(), expected, "{method} {path}");
    serde_json::from_str(&response.text()).expect("JSON response")
}

fn operation_id(body: &Value, kind: &str, input: Value) -> String {
    let op = &body["data"];
    let id = op["id"].as_str().expect("Operation id");
    uuid::Uuid::parse_str(id).expect("Operation UUID");
    let created = op["created_at"].as_str().expect("Operation timestamp");
    DateTime::parse_from_rfc3339(created).expect("RFC 3339 Operation timestamp");
    assert_eq!(
        *body,
        json!({"data": {
            "id": id, "kind": kind, "node": DEV, "input": input, "status": "running",
            "result": null, "error": null, "error_code": null, "created_at": created, "finished_at": null,
            "poll_after_seconds": 2,
        }})
    );
    id.to_owned()
}

async fn complete(s: &TestState, agent: &Agent, id: &str, started: &Value) -> Value {
    let path = format!("/api/v1/operations/{id}");
    let show = call(s, Method::GET, &path, None, StatusCode::OK).await;
    let mut expected = started.clone();
    expected["data"]["progress"] = json!([]);
    assert_eq!(show, expected, "running operation:show");

    // Observe the Gateway's commit notifications to keep the test independent of wall-clock polling.
    let mut changes = s.locks.releases(Some(Duration::from_secs(10)));
    agent.hold(false);
    s.bus.release_held();
    loop {
        let show = call(s, Method::GET, &path, None, StatusCode::OK).await;
        let op = &show["data"];
        if op["status"] != "running" {
            assert_eq!(op["status"], "succeeded", "{show}");
            let finished_at = op["finished_at"].as_str().expect("Operation finish time");
            DateTime::parse_from_rfc3339(finished_at).expect("RFC 3339 Operation finish time");
            expected["data"]["status"] = json!("succeeded");
            expected["data"]["poll_after_seconds"] = Value::Null;
            expected["data"]["finished_at"] = json!(finished_at);
            expected["data"]["result"] = op["result"].clone();
            assert_eq!(show, expected, "finished operation:show");
            return op["result"].clone();
        }
        assert!(changes.next().await, "Operation {id} did not finish");
    }
}

#[test]
fn openapi_describes_the_held_session_contract() {
    let openapi: Value =
        serde_json::from_str(include_str!("../../../../docs/openapi.json")).unwrap();
    let schemas = &openapi["components"]["schemas"];
    let held = &schemas["ConnHeldSession"];
    assert!(
        !held["required"]
            .as_array()
            .unwrap()
            .contains(&json!("pairing_id"))
    );
    assert_eq!(
        held["properties"]["expires_at"]["type"],
        json!(["string", "null"])
    );
    let instance = &schemas["Instance"]["properties"]["conn"]["oneOf"][0];
    assert_eq!(
        instance["properties"]["environment_id"]["type"],
        json!(["string", "null"])
    );
    let conflict = openapi["paths"]["/api/v1/conn/environments/{environment}/session"]["get"]
        ["responses"]["409"]["description"].as_str().unwrap();
    let codes: Vec<_> = conflict.split('`').skip(1).step_by(2).collect();
    assert_eq!(
        codes,
        ["conn.environment_unavailable", "conn.session_pending"]
    );
}

#[test]
fn conn_client_flow() {
    let dir = tempfile::tempdir().unwrap();
    let agent = Agent::new(answer);
    let app = crate::app::testing_on_changed(
        &dir.path().join("gateway.db"),
        &Encrypter::generate_key(Cipher::Aes256Cbc),
        Arc::clone(&agent),
        Arc::default(),
        |state| state.realtime_url = Some(REALTIME_URL.into()),
    );
    let flow = async || {
        crate::app::migrate().await.unwrap();
        let s = state(&app).await;
        let default_id = seed(&agent).await;

        let list = call(
            &s,
            Method::GET,
            "/api/v1/instances?project=conn-client-fixture",
            None,
            StatusCode::OK,
        )
        .await;
        let [default, taken] = list["data"].as_array().expect("Instance page").as_slice() else {
            panic!("expected the default Instance and the existing branch Instance");
        };
        assert_eq!(list["meta"], json!({"next_cursor": null}));
        assert_eq!(taken["name"], "checkout");
        assert_eq!(taken.get("conn"), Some(&Value::Null));
        let default_conn = json!({"environment_id": "env-default", "url": "http://10.44.0.5:3800"});
        assert_eq!(default["id"], default_id);
        assert_eq!(default["name"], "default");
        assert_eq!(default["node"], DEV);
        assert_eq!(default["project"], "conn-client-fixture");
        assert_eq!(default["status"], "active");
        assert_eq!(default["conn"], default_conn);
        let shown = call(
            &s,
            Method::GET,
            &format!("/api/v1/instances/{default_id}"),
            None,
            StatusCode::OK,
        )
        .await;
        assert_eq!(shown, json!({"data": default}));

        let refused = app.get(SESSION).with_ip([10, 44, 0, 99]).await;
        assert_eq!(refused.status(), StatusCode::FORBIDDEN);
        assert_eq!(
            serde_json::from_str::<Value>(&refused.text()).unwrap()["error"]["code"],
            "peer.identity_unknown"
        );
        let refused = call(&s, Method::GET, SESSION, None, StatusCode::FORBIDDEN).await;
        assert_eq!(refused["error"]["code"], "node_access.required");
        assert_eq!(
            refused["error"]["details"],
            json!({"consumer_node": {"name": "phone"}, "serving_node": {"name": DEV}})
        );
        db::access::add_grant("phone", DEV, Utc::now())
            .await
            .unwrap();

        assert!(
            db::access::remove_grant("phone", SERVING_NODE)
                .await
                .unwrap()
        );
        agent.hold_kind(action::CONN_SESSION_ISSUE);
        let started = call(&s, Method::GET, SESSION, None, StatusCode::ACCEPTED).await;
        agent.wait_for_held_receipt().await;
        let held_id = started["data"]["input"]["held_id"]
            .as_i64()
            .expect("held session row id");
        let id = operation_id(
            &started,
            "conn.session_hold",
            json!({
                "held_id": held_id, "instance_id": default_id, "consumer": "phone",
            }),
        );
        let pending = call(&s, Method::GET, SESSION, None, StatusCode::ACCEPTED).await;
        assert_eq!(pending, started, "repeated GET must follow the same hold");
        assert_eq!(
            complete(&s, &agent, &id, &started).await,
            json!({"instance_id": default_id, "consumer": "phone", "session_id": SESSION_ID})
        );
        let outsider = "10.44.0.14";
        db::access::insert_operator_node("other-phone", outsider, "ipados", Utc::now())
            .await
            .unwrap();
        db::access::add_grant("other-phone", DEV, Utc::now())
            .await
            .unwrap();
        let another_hold = app
            .get(format!("/api/v1/operations/{id}"))
            .with_ip([10, 44, 0, 14])
            .await;
        assert_eq!(another_hold.status(), StatusCode::FORBIDDEN);
        assert!(
            db::access::add_grant("phone", SERVING_NODE, Utc::now())
                .await
                .unwrap()
        );
        let held = app.get(SESSION).with_ip(CLIENT).await;
        assert_eq!(held.status(), StatusCode::OK);
        assert_eq!(held.headers()[header::CACHE_CONTROL], "no-store");
        let held: Value = serde_json::from_str(&held.text()).unwrap();
        assert_eq!(
            held,
            json!({"data": {
                "environment_id": "env-default", "url": "http://10.44.0.5:3800",
                "access_token": "fixture-held-token", "token_type": "Bearer", "expires_at": null,
            }})
        );

        let refused = call(
            &s,
            Method::GET,
            "/api/v1/github/token?project=conn-client-fixture",
            None,
            StatusCode::SERVICE_UNAVAILABLE,
        )
        .await;
        assert_eq!(
            refused,
            json!({"error": {
                "code": "github_token.unconfigured", "message": "no GitHub App is recorded on the Gateway",
            }})
        );

        let projects = call(&s, Method::GET, "/api/v1/projects", None, StatusCode::OK).await;
        assert_eq!(projects["meta"], json!({"next_cursor": null}));
        let [project] = projects["data"]
            .as_array()
            .expect("Project page")
            .as_slice()
        else {
            panic!("expected the fixture Project");
        };
        assert_eq!(project["id"], default["project_id"]);
        assert_eq!(project["slug"], "conn-client-fixture");
        assert_eq!(project["type"], "laravel-app");
        assert_eq!(project["default_branch"], "main");
        assert_eq!(project["source_access"], "github_app");
        assert_eq!(
            project["repository_url"],
            "https://github.com/a/conn-client-fixture"
        );

        let mut create = json!({
            "project": project["slug"], "node": default["node"], "name": "checkout", "branch": "feature/checkout",
        });
        let mut bad_branch = create.clone();
        bad_branch["branch"] = json!("invalid..branch");
        let invalid = call(
            &s,
            Method::POST,
            "/api/v1/instances",
            Some(bad_branch),
            StatusCode::UNPROCESSABLE_ENTITY,
        )
        .await;
        assert!(
            invalid["error"]["details"]["branch"].is_array(),
            "{invalid}"
        );
        assert!(invalid["error"]["details"].get("default_branch").is_none());
        let refused = call(
            &s,
            Method::POST,
            "/api/v1/instances",
            Some(create.clone()),
            StatusCode::CONFLICT,
        )
        .await;
        assert_eq!(refused["error"]["code"], "instance.placement_conflict");
        create["name"] = json!("checkout-2");
        agent.hold_kind(action::INSTANCE_CREATE);
        let started = call(
            &s,
            Method::POST,
            "/api/v1/instances",
            Some(create),
            StatusCode::ACCEPTED,
        )
        .await;
        agent.wait_for_held_receipt().await;
        let id = started["data"]["input"]["instance_id"]
            .as_i64()
            .expect("new Instance id");
        assert_ne!(id, default_id);
        let op = operation_id(
            &started,
            "instance.create",
            json!({
                "instance_id": id, "project": "conn-client-fixture", "name": "checkout-2", "seed_archive": null,
                "seed_instance_id": default_id,
            }),
        );
        let result = complete(&s, &agent, &op, &started).await;
        assert_eq!(result["instance_id"], id);
        assert_eq!(result["branch"], "feature/checkout");
        let shown = call(
            &s,
            Method::GET,
            &format!("/api/v1/instances/{id}"),
            None,
            StatusCode::OK,
        )
        .await;
        let created = &shown["data"];
        assert_eq!(created["id"], id);
        assert_eq!(created["status"], "active");
        assert_eq!(created["name"], "checkout-2");
        assert_eq!(created["branch"], "feature/checkout");
        assert_eq!(created["source_instance_id"], default_id);
        assert_eq!(
            created["conn"],
            json!({"environment_id": "env-feature", "url": "http://10.44.0.5:3801"})
        );

        store_app(TEST_KEY).await;
        let expires_at = (Utc::now() + chrono::TimeDelta::minutes(59)).to_rfc3339();
        let _github = client::fake()
            .with(
                "api.github.com/repos/a/conn-client-fixture/installation",
                json!({"id": 5, "permissions": {"contents": "write", "pull_requests": "write"}}),
            )
            .with(
                "api.github.com/app/installations/5/access_tokens",
                json!({
                    "token": "ghs_conn_fixture", "expires_at": expires_at,
                    "permissions": {"contents": "read", "pull_requests": "read"},
                }),
            )
            .prevent_stray_requests();
        let mint = app
            .get("/api/v1/github/token?project=conn-client-fixture")
            .with_ip(CLIENT)
            .await;
        assert_eq!(mint.status(), StatusCode::OK, "{}", mint.text());
        assert_eq!(mint.headers()[header::CACHE_CONTROL], "no-store");
        let minted: Value = serde_json::from_str(&mint.text()).unwrap();
        assert_eq!(minted["data"]["token"], "ghs_conn_fixture");
        assert_eq!(minted["data"]["repository"], "a/conn-client-fixture");

        let realtime = call(&s, Method::GET, "/api/v1/realtime", None, StatusCode::OK).await;
        assert_eq!(realtime["data"]["url"], REALTIME_URL);
        assert_eq!(realtime["data"]["subject"], "orbit.events.>");
        let events = realtime["data"]["events"].as_array().expect("event types");
        for event in ["instance.updated", "operation.updated"] {
            assert!(events.contains(&json!(event)), "{event} missing");
        }
        let before = Utc::now().timestamp();
        let grant = app.post("/api/v1/realtime/auth").with_ip(CLIENT).await;
        let after = Utc::now().timestamp();
        assert_eq!(grant.status(), StatusCode::OK);
        assert_eq!(grant.headers()[header::CACHE_CONTROL], "no-store");
        let grant: Value = serde_json::from_str(&grant.text()).unwrap();
        let token = grant["data"]["token"].as_str().expect("NATS token");
        assert!(!token.is_empty());
        let expiry = grant["data"]["expires_at"].as_i64().expect("Unix expiry");
        assert!((before + 900..=after + 900).contains(&expiry));
        assert!(
            grant == json!({"data": {"token": token, "expires_at": expiry}}),
            "unexpected realtime grant fields"
        );
        let peer = std::net::Ipv4Addr::from(CLIENT).into();
        assert!(crate::nats_auth::test_realtime_grant(&s, token, peer, "phone", expiry).await);
        assert!(
            !crate::nats_auth::test_realtime_grant(&s, token, SERVING_IP.into(), "phone", expiry)
                .await
        );

        assert!(
            db::access::remove_grant("phone", SERVING_NODE)
                .await
                .unwrap()
        );
        assert!(!crate::nats_auth::test_realtime_grant(&s, token, peer, "phone", expiry).await);
        let refused = call(
            &s,
            Method::GET,
            &format!("/api/v1/operations/{op}"),
            None,
            StatusCode::FORBIDDEN,
        )
        .await;
        assert_eq!(refused["error"]["code"], "node_access.required");

        let removed = app
            .delete("/api/v1/nodes/dev/access/phone")
            .with_ip(SERVING_IP)
            .await;
        assert_eq!(removed.status(), StatusCode::OK, "{}", removed.text());
        assert!(conn::get_held(held_id).await.unwrap().is_none());
        let refused = call(&s, Method::GET, SESSION, None, StatusCode::FORBIDDEN).await;
        assert_eq!(refused["error"]["code"], "node_access.required");
    };
    laravel::testing::__run(app.scope(flow));
}
