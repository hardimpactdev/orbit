//! Conn's Orbit flow through the HTTP router, with a fake agent for node actions.

use std::{sync::Arc, time::Duration};

use axum::http::{Method, StatusCode, header};
use base64::Engine as _;
use chrono::{DateTime, Utc};
use laravel::{
    crypt::{Cipher, Encrypter},
    http::client,
    testing::MakesHttpRequests,
};
use orbit_bus_client::client::{Delivery, Event};
use orbit_hub_test_support::{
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
const HOST_IP: [u8; 4] = [10, 44, 0, 5];
const CLIENT: [u8; 4] = [10, 44, 0, 13];
const SESSION: &str = "/api/v1/conn/environments/env-default/session";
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

    // Observe the Hub's commit notifications to keep the test independent of wall-clock polling.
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
    let operation = &schemas["Operation"];
    assert!(
        operation["required"]
            .as_array()
            .unwrap()
            .contains(&json!("error_code")),
        "every Operation answer carries error_code"
    );
    assert_eq!(
        operation["properties"]["error_code"]["type"],
        json!(["string", "null"])
    );

    // Each error status names exactly the codes its handler answers with (`conn.rs`, `Locks::claim_revoking`). The
    // held-session read's codes come from its shared definition instead (`defined_operations_are_the_published_ones`).
    let codes = |path: &str, method: &str, status: &str| -> Vec<String> {
        let description = openapi["paths"][path][method]["responses"][status]["description"]
            .as_str()
            .unwrap_or_else(|| panic!("{method} {path} documents {status}"));
        description
            .split('`')
            .skip(1)
            .step_by(2)
            .map(str::to_owned)
            .collect()
    };
    let register = "/api/v1/conn/environments";
    let unregister = "/api/v1/conn/environments/{environment}";
    for (path, method, status, expected) in [
        (
            unregister,
            "delete",
            "409",
            &[
                "conn.environment_is_instance",
                "conn.session_pending",
                "node.busy",
            ][..],
        ),
        (unregister, "delete", "502", &["conn.revoke_failed"]),
        (
            register,
            "post",
            "409",
            &["conn.environment_conflict", "node.busy"],
        ),
        (
            register,
            "post",
            "502",
            &["conn.host_unreachable", "conn.revoke_failed"],
        ),
    ] {
        assert_eq!(
            codes(path, method, status),
            expected,
            "{method} {path} {status}"
        );
    }
}

/// Each operation the Hub registers from `orbit-hub-shared-operations` is the one `docs/openapi.json` publishes: the
/// same `operationId`, method and path, the same statuses, and each fixed header. The Hub registers it under that
/// method and path, and offers it as an MCP tool exactly when the definition allows one.
#[laravel::test(app = crate::app::testing)]
async fn defined_operations_are_the_published_ones(_app: laravel::Application) {
    let openapi: Value =
        serde_json::from_str(include_str!("../../../../docs/openapi.json")).unwrap();
    for defined in orbit_hub_shared_operations::OPERATIONS {
        let published = &openapi["paths"][defined.path][defined.method.openapi_key()];
        assert_eq!(
            published["operationId"], defined.operation_id,
            "{}",
            defined.name
        );
        let statuses: Vec<String> = defined
            .responses
            .iter()
            .map(|r| r.status.to_string())
            .collect();
        let documented: Vec<String> = published["responses"]
            .as_object()
            .expect("responses")
            .keys()
            .cloned()
            .collect();
        assert_eq!(documented, statuses, "{} statuses", defined.name);
        for response in defined.responses {
            for fixed in response.headers {
                let header =
                    &published["responses"][response.status.to_string()]["headers"][fixed.name];
                assert!(
                    header.is_object(),
                    "{} {} publishes {}",
                    defined.name,
                    response.status,
                    fixed.name
                );
            }
        }

        let registered = crate::api::catalogue()
            .iter()
            .find(|op| op.name == defined.name)
            .unwrap_or_else(|| panic!("{} is registered", defined.name));
        assert_eq!(
            (registered.method.as_str(), registered.path.as_str()),
            (defined.method.as_str(), defined.path),
            "{}",
            defined.name
        );
        assert_eq!(
            registered.tool, !defined.auth.http_only,
            "{} is an MCP tool exactly when its definition allows one",
            defined.name
        );
    }
}

/// The document's examples are the shared fixture's answers, so a reader of the document sees what Conn decodes.
#[test]
fn openapi_examples_are_the_shared_session_contract() {
    let openapi: Value =
        serde_json::from_str(include_str!("../../../../docs/openapi.json")).unwrap();
    let contract = session_contract();
    let paths = &openapi["paths"];
    let session = &paths["/api/v1/conn/environments/{environment}/session"]["get"]["responses"];
    let unregister = &paths["/api/v1/conn/environments/{environment}"]["delete"]["responses"];
    let show = &paths["/api/v1/operations/{id}"]["get"]["responses"];
    for (responses, status, example, case) in [
        (session, "200", "held", "held"),
        (session, "202", "pending", "pending"),
        (session, "409", "session_pending", "session_pending"),
        (
            session,
            "409",
            "environment_unavailable",
            "environment_unavailable",
        ),
        (
            session,
            "409",
            "admin_session_expired",
            "admin_session_expired",
        ),
        (session, "502", "session_failed", "session_failed"),
        (show, "200", "conn_session_hold_succeeded", "succeeded"),
        (show, "200", "conn_session_hold_failed", "failed"),
        (
            unregister,
            "409",
            "session_pending",
            "unregister_session_pending",
        ),
        (
            unregister,
            "502",
            "revoke_failed",
            "unregister_revoke_failed",
        ),
    ] {
        assert_eq!(
            contract[case]["status"].as_u64().map(|s| s.to_string()),
            Some(status.to_owned()),
            "{case}"
        );
        assert_eq!(
            responses[status]["content"]["application/json"]["examples"][example]["value"],
            contract[case]["answer"],
            "{status} example {example} is contracts/conn-session.json {case}"
        );
    }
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
        |_| {},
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
                "code": "github_token.unconfigured", "message": "no GitHub App is recorded on the Hub",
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
        assert_eq!(realtime["data"]["subject"], "conn.events");
        assert_eq!(realtime["data"]["auth_endpoint"], "/api/v1/realtime/auth");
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
        let ticket = grant["data"]["ticket"].as_str().expect("a ticket");
        let expiry = grant["data"]["expires_at"].as_i64().expect("Unix expiry");
        assert!((before + 900..=after + 900).contains(&expiry));
        assert!(
            grant == json!({"data": {"ticket": ticket, "expires_at": expiry}}),
            "unexpected realtime grant fields"
        );
        // The app hears of a change with its ticket, until the grant it stands for ends.
        let bus = crate::live_bus::LiveBus::start(&s).await;
        let credentials = || {
            let ticket = base64::engine::general_purpose::URL_SAFE_NO_PAD
                .decode(ticket)
                .unwrap();
            orbit_bus_client::Credentials::Ticket(ticket)
        };
        let phone = bus.dial(credentials());
        let mut heard = phone.subscribe("conn.events").await.unwrap();
        s.bus
            .tell_apps(&json!({"type": "instance.updated", "id": id}))
            .await;
        let limit = Duration::from_secs(10);
        let first = tokio::time::timeout(limit, heard.next()).await.unwrap();
        let Event::Item(Delivery::Message { payload, .. }) = first.unwrap() else {
            panic!("the app hears the notice");
        };
        let notice: Value = serde_json::from_slice(&payload).unwrap();
        assert_eq!(notice, json!({"type": "instance.updated", "id": id}));

        assert!(
            db::access::remove_grant("phone", SERVING_NODE)
                .await
                .unwrap()
        );
        orbit_hub_core::bus_link::sync(&s).await.unwrap();
        assert!(phone.status().borrow().connected.is_none(), "it is cut off");
        let again = bus.dial(credentials());
        let connected = tokio::time::timeout(Duration::from_millis(500), again.connected());
        assert!(connected.await.is_err(), "its ticket lets it in no more");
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

/// `contracts/conn-session.json`: the answers of `conn:environment:session`, `conn:environment:unregister` and the
/// `conn.session_hold` Operation that Conn's clients decode.
fn session_contract() -> Value {
    serde_json::from_str(include_str!("../../../../contracts/conn-session.json"))
        .expect("the contract is JSON")
}

/// The CONN_SESSION_ISSUE answers of [`contract_answer`]: `false` seals `fixture-token`, `true` refuses with
/// `conn.environment_asleep`.
static REFUSE_ISSUE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn contract_answer(
    host: &Host,
    kind: &str,
    params: &Value,
) -> Result<Value, orbit_proto::ActionError> {
    match kind {
        action::CONN_SESSION_ISSUE if REFUSE_ISSUE.load(std::sync::atomic::Ordering::SeqCst) => {
            Err(orbit_proto::ActionError::coded(
                "conn.environment_asleep",
                "instance 1 is asleep",
            ))
        }
        action::CONN_SESSION_ISSUE => {
            let sealed = orbit_proto::seal::seal(
                params["seal_to"]
                    .as_str()
                    .expect("the hold carries a seal key"),
                br#"{"token":"fixture-token"}"#,
            )
            .expect("seal the held token");
            Ok(json!({"session_id": "00000000-0000-4000-8000-000000000002", "sealed": sealed}))
        }
        // The host Node's Orbit Agent issues through its installed Conn Server's CLI.
        action::CONN_HOST_SESSION_ISSUE => {
            let mut h = host.lock().unwrap();
            if let Some(code) = h.refuse_issue {
                return Err(orbit_proto::ActionError::coded(code, "the CLI failed"));
            }
            let subject = params["subject"].as_str().expect("subject").to_owned();
            h.subjects.retain(|s| *s != subject);
            h.subjects.push(subject);
            let sealed = orbit_proto::seal::seal(
                params["seal_to"]
                    .as_str()
                    .expect("the issue carries a seal key"),
                br#"{"token":"fixture-token"}"#,
            )
            .expect("seal the held token");
            Ok(json!({"session_id": "fixture-host-session", "sealed": sealed}))
        }
        _ => answer(kind, params),
    }
}

/// What the scripted host Conn Server answers, and what its node's Orbit Agent issues. Every value is synthetic.
#[derive(Default)]
struct HostScript {
    /// The status of `GET /api/auth/clients`, which the Hub's admin session must pass before an issue; 0 is 200.
    clients: u16,
    /// The status of `POST /api/auth/clients/revoke`; 0 is 200.
    revoke: u16,
    /// Set: the node's Orbit Agent refuses to issue with this code.
    refuse_issue: Option<&'static str>,
    /// Subjects of the sessions it holds, listed by `GET /api/auth/clients`.
    subjects: Vec<String>,
    /// Requests to routes it does not serve, such as `/api/auth/pairing-token` and `/oauth/token`.
    unserved: Vec<String>,
    /// Set: the next revoke signals `entered` and waits for `resume` before it answers.
    pause: Option<(
        futures::channel::oneshot::Sender<()>,
        futures::channel::oneshot::Receiver<()>,
    )>,
}

type Host = Arc<std::sync::Mutex<HostScript>>;

/// Serves `host` on a local port.
async fn scripted_host(host: &Host) -> String {
    use axum::{
        Json, Router,
        extract::State,
        routing::{get, post},
    };
    let status = |code: u16| {
        StatusCode::from_u16(if code == 0 { 200 } else { code }).expect("scripted status")
    };
    let app = Router::new()
        .route(
            "/api/auth/clients",
            get(move |State(h): State<Host>| async move {
                let h = h.lock().unwrap();
                let rows: Vec<Value> = h
                    .subjects
                    .iter()
                    .map(|subject| json!({"sessionId": "fixture-host-session", "subject": subject, "client": {"label": "fixture"}}))
                    .collect();
                (status(h.clients), Json(Value::Array(rows)))
            }),
        )
        .route(
            "/api/auth/clients/revoke",
            post(move |State(h): State<Host>| async move {
                let pause = h.lock().unwrap().pause.take();
                if let Some((entered, resume)) = pause {
                    let _ = entered.send(());
                    let _ = resume.await;
                }
                let mut h = h.lock().unwrap();
                if h.revoke == 0 {
                    h.subjects.clear();
                }
                (status(h.revoke), Json(json!({})))
            }),
        )
        .route("/api/auth/logout", post(|| async { Json(json!({})) }))
        .fallback(|State(h): State<Host>, method: Method, uri: axum::http::Uri| async move {
            h.lock().unwrap().unserved.push(format!("{method} {uri}"));
            (StatusCode::NOT_FOUND, Json(json!({"error": "not served"})))
        })
        .with_state(Arc::clone(host));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://127.0.0.1:{port}")
}

/// The handler's answer is one its shared definition documents: Conn's own decoder reads it as a documented success or
/// a documented refusal with the code the body names, and a success carries each fixed header its status documents.
fn assert_defined_answer(path: &str, status: StatusCode, headers: &header::HeaderMap, body: &[u8]) {
    use orbit_hub_shared_operations::{Reply, conn_environment_session as session, operation_show};

    fn erase<T>(reply: Reply<T>) -> Reply<()> {
        match reply {
            Reply::Answer(_) => Reply::Answer(()),
            Reply::Refusal(code, error) => Reply::Refusal(code, error),
        }
    }

    let (defined, reply) = if path.starts_with("/api/v1/operations/") {
        let reply =
            operation_show::decode(status.as_u16(), body).unwrap_or_else(|e| panic!("{path}: {e}"));
        (&operation_show::OPERATION, erase(reply))
    } else {
        let reply = session::Answer::decode(status.as_u16(), body)
            .unwrap_or_else(|e| panic!("{path}: {e}"));
        if let Reply::Answer(answer) = &reply {
            assert_eq!(answer.status(), status.as_u16(), "{path}");
        }
        (&session::OPERATION, erase(reply))
    };
    match reply {
        Reply::Answer(()) => {
            let documented = defined
                .response(status.as_u16())
                .expect("documented status");
            for fixed in documented.headers {
                assert_eq!(
                    headers.get(fixed.name).and_then(|v| v.to_str().ok()),
                    Some(fixed.value),
                    "{path} {status}: {}",
                    fixed.name
                );
            }
        }
        Reply::Refusal(code, error) => {
            assert_eq!(code.status, status.as_u16(), "{path}");
            assert_eq!(code.code, error.error.code, "{path}");
        }
    }
}

/// `actual` is `expected` once the values minted per run are taken from `expected`: an Operation's id, timestamps
/// and row ids (each checked for its form first), and an error's message (checked to be text). Everything else, the
/// status and every key included, must be the contract's.
fn assert_contract(case: &str, status: StatusCode, actual: &Value, expected: &Value) {
    assert_eq!(
        status.as_u16(),
        expected["status"].as_u64().expect("contract status") as u16,
        "{case}: {actual}"
    );
    let expected = &expected["answer"];
    let mut actual = actual.clone();
    if let Some(error) = actual.get_mut("error") {
        assert!(
            error["message"].as_str().is_some_and(|m| !m.is_empty()),
            "{case}: an error says what failed: {error}"
        );
        error["message"] = expected["error"]["message"].clone();
    } else {
        let op = &mut actual["data"];
        if op.get("kind").is_some() {
            uuid::Uuid::parse_str(op["id"].as_str().expect("Operation id"))
                .expect("Operation UUID");
            DateTime::parse_from_rfc3339(op["created_at"].as_str().expect("created_at"))
                .expect("RFC 3339 created_at");
            if let Some(at) = op["finished_at"].as_str() {
                DateTime::parse_from_rfc3339(at).expect("RFC 3339 finished_at");
            }
            for pointer in [
                "/id",
                "/created_at",
                "/finished_at",
                "/input/held_id",
                "/input/instance_id",
                "/result/instance_id",
            ] {
                if let Some(value) = op.pointer_mut(pointer) {
                    assert!(
                        value.is_string() || value.is_i64() || value.is_null(),
                        "{case}: {pointer} is {value}"
                    );
                    *value = expected["data"]
                        .pointer(pointer)
                        .cloned()
                        .unwrap_or(Value::Null);
                }
            }
            if let Some(error) = op["error"].as_str() {
                assert!(!error.is_empty(), "{case}: a failed Operation says why");
                op["error"] = expected["data"]["error"].clone();
            }
        } else {
            for field in ["environment_id", "url"] {
                assert!(op[field].is_string(), "{case}: {field}");
                op[field] = expected["data"][field].clone();
            }
        }
    }
    assert_eq!(actual, *expected, "{case}");
}

/// The answers Conn's clients branch on, from the real handlers of both kinds of Conn Server (an Instance's, which
/// issues in a `conn.session_hold` Operation, and a host Node's, whose Orbit Agent issues during the request), match
/// `contracts/conn-session.json`, and each documented status and code is in `docs/openapi.json`.
#[test]
fn held_session_answers_match_the_shared_contract_fixture() {
    let dir = tempfile::tempdir().unwrap();
    let host = Host::default();
    let agent = Agent::new({
        let host = Arc::clone(&host);
        move |kind, params| contract_answer(&host, kind, params)
    });
    let app = crate::app::testing_on_changed(
        &dir.path().join("gateway.db"),
        &Encrypter::generate_key(Cipher::Aes256Cbc),
        Arc::clone(&agent),
        Arc::default(),
        |_| {},
    );
    let flow = async || {
        crate::app::migrate().await.unwrap();
        let s = state(&app).await;
        let contract = session_contract();
        let default_id = seed(&agent).await;
        let now = Utc::now();
        db::access::add_grant("phone", DEV, now).await.unwrap();
        // A second consumer, so a failure is shown before it holds a session.
        db::access::insert_operator_node("tablet", "10.44.0.14", "ipados", now)
            .await
            .unwrap();
        db::access::add_grant("tablet", DEV, now).await.unwrap();
        const TABLET: [u8; 4] = [10, 44, 0, 14];
        let get_as = async |ip: [u8; 4], path: &str| {
            let response = app.get(path).with_ip(ip).await;
            let text = response.text();
            assert_defined_answer(path, response.status(), response.headers(), text.as_bytes());
            let body: Value = serde_json::from_str(&text).expect("JSON");
            (response.status(), body)
        };
        let access_changing = || {
            s.locks
                .try_claim([crate::locks::Locks::node_access_key(DEV)])
                .expect("no claim on the serving node")
        };

        // Instance Conn Server: pending, then the succeeded Operation, then the held session.
        agent.hold_kind(action::CONN_SESSION_ISSUE);
        let (status, pending) = get_as(CLIENT, SESSION).await;
        agent.wait_for_held_receipt().await;
        assert_contract("instance pending", status, &pending, &contract["pending"]);
        let id = pending["data"]["id"]
            .as_str()
            .expect("Operation id")
            .to_owned();
        complete(&s, &agent, &id, &pending).await;
        let (status, done) = get_as(CLIENT, &format!("/api/v1/operations/{id}")).await;
        assert_contract("instance succeeded", status, &done, &contract["succeeded"]);
        let (status, held) = get_as(CLIENT, SESSION).await;
        assert_contract("instance held", status, &held, &contract["held"]);

        let claim = access_changing();
        let (status, body) = get_as(CLIENT, SESSION).await;
        assert_contract(
            "instance session_pending",
            status,
            &body,
            &contract["session_pending"],
        );
        drop(claim);

        instances::set_status(default_id, instances::status::DESTROYING, now)
            .await
            .unwrap();
        let (status, body) = get_as(CLIENT, SESSION).await;
        assert_contract(
            "instance environment_unavailable",
            status,
            &body,
            &contract["environment_unavailable"],
        );
        instances::set_status(default_id, instances::status::ACTIVE, now)
            .await
            .unwrap();

        // A refused issue fails the Operation with the node's code.
        REFUSE_ISSUE.store(true, std::sync::atomic::Ordering::SeqCst);
        let (status, started) = get_as(TABLET, SESSION).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{started}");
        let id = started["data"]["id"]
            .as_str()
            .expect("Operation id")
            .to_owned();
        crate::api::tests::finished(&s, &id).await;
        let (status, failed) = get_as(TABLET, &format!("/api/v1/operations/{id}")).await;
        assert_contract("instance failed", status, &failed, &contract["failed"]);
        REFUSE_ISSUE.store(false, std::sync::atomic::Ordering::SeqCst);

        // Host Node Conn Server on `dev`: issued by dev's Orbit Agent during the request.
        let url = scripted_host(&host).await;
        let host_session = "/api/v1/conn/environments/env-host/session";
        let register = async |url: &str| {
            conn::upsert_node_env(
                DEV,
                "env-host",
                "dev",
                url,
                "fixture-admin",
                None,
                None,
                now,
            )
            .await
            .unwrap();
        };
        register(&url).await;
        let (status, held) = get_as(CLIENT, host_session).await;
        assert_contract("host held", status, &held, &contract["held"]);
        assert_eq!(held["data"]["environment_id"], "env-host");
        assert_eq!(held["data"]["url"], url.as_str());

        let claim = access_changing();
        let (status, body) = get_as(CLIENT, host_session).await;
        assert_contract(
            "host session_pending",
            status,
            &body,
            &contract["session_pending"],
        );
        drop(claim);

        // The admin session that would revoke it is refused, so nothing is issued.
        host.lock().unwrap().clients = 401;
        let (status, body) = get_as(TABLET, host_session).await;
        assert_contract(
            "host admin_session_expired",
            status,
            &body,
            &contract["admin_session_expired"],
        );
        host.lock().unwrap().clients = 0;
        host.lock().unwrap().refuse_issue = Some("conn.session_failed");
        let (status, body) = get_as(TABLET, host_session).await;
        assert_contract(
            "host session_failed",
            status,
            &body,
            &contract["session_failed"],
        );
        host.lock().unwrap().refuse_issue = None;

        let closed = {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port())
        };
        register(&closed).await;
        let (status, body) = get_as(TABLET, host_session).await;
        assert_contract(
            "host environment_unavailable",
            status,
            &body,
            &contract["environment_unavailable"],
        );
        register(&url).await;

        // Unregistration: the server does not confirm the revoke, then a session appears while it revokes.
        let environment = "/api/v1/conn/environments/env-host";
        let delete = async || {
            let response = app.delete(environment).with_ip(HOST_IP).await;
            let body: Value = serde_json::from_str(&response.text()).expect("JSON");
            (response.status(), body)
        };
        host.lock().unwrap().revoke = 500;
        let (status, body) = delete().await;
        assert_contract(
            "unregister revoke_failed",
            status,
            &body,
            &contract["unregister_revoke_failed"],
        );
        host.lock().unwrap().revoke = 0;

        // Issuing waits on the node access claim the unregistration holds, so no request can land in this window;
        // the row is written directly, as an issue that raced the revoke would leave it.
        let (entered, entered_rx) = futures::channel::oneshot::channel();
        let (resume_tx, resume) = futures::channel::oneshot::channel();
        host.lock().unwrap().pause = Some((entered, resume));
        let ((status, body), ()) = futures::join!(delete(), async {
            entered_rx.await.expect("the revoke reached the server");
            conn::insert_node_issuing(
                DEV,
                "tablet",
                "fixture-late",
                "orbit-held-0123456789abcdef0123456789abcdef",
                Utc::now(),
            )
            .await
            .unwrap();
            resume_tx.send(()).expect("the revoke waits");
        });
        assert_contract(
            "unregister session_pending",
            status,
            &body,
            &contract["unregister_session_pending"],
        );
        assert!(
            conn::node_env(DEV).await.unwrap().is_some(),
            "the record stays"
        );
        let (status, body) = delete().await;
        assert_eq!(
            (status, &body),
            (StatusCode::OK, &json!({"data": {"removed": true}}))
        );
        assert_eq!(
            host.lock().unwrap().unserved,
            Vec::<String>::new(),
            "nothing minted over HTTP"
        );
    };
    laravel::testing::__run(app.scope(flow));
}
