//! Instance callers through the real router, on the fleet of [`super::annotations_tests`]: `sabre` (an `app-dev` node
//! with a registered key) runs Instance `shop` (environment `env-inst`) and Instance `cafe` (environment `env-cafe`);
//! `shark` runs Instance `secret`. `sabre` vouches for its Instances with its forwarding proof and `X-Orbit-Instance`.
//! `mac` is a host caller that reaches `env-inst` and Project `shop`.

use std::net::{IpAddr, Ipv4Addr};

use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use chrono::Utc;
use laravel::Application;
use orbit_ai_forwarder::NODE_PROOF;
use orbit_hub_core::objects::screenshots::header::fixtures;
use serde_json::{Value, json};

use super::annotations_tests::{MAC, capture, create, fleet, list, project_id, remove};
use crate::AppState;
use crate::access::instance_caller::{self, HEADER};
use crate::api::tests::HubRequests as _;
use crate::db::{self, conn as cdb};

const SABRE: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 44, 0, 10));

/// What a call sends besides its route.
#[derive(Default)]
struct Call<'a> {
    instance: Option<String>,
    proof: Option<String>,
    key: Option<&'a str>,
    json: Option<Value>,
    upload: Option<Vec<u8>>,
}

struct Fleet {
    key: nkeys::KeyPair,
    prefix: String,
    /// What the agent on `sabre` signs its proofs as.
    wire: String,
    shop: i64,
    cafe: i64,
    secret: i64,
}

impl Fleet {
    fn proof(&self) -> String {
        orbit_ai_forwarder::node_proof(&self.key, &self.prefix, &self.wire).unwrap()
    }

    /// A call vouched for `instance` with `sabre`'s proof.
    fn vouched<'a>(&self, instance: i64) -> Call<'a> {
        Call {
            instance: Some(instance.to_string()),
            proof: Some(self.proof()),
            ..Call::default()
        }
    }
}

async fn instance_of(slug: &str) -> i64 {
    db::sql("SELECT id FROM instances WHERE project_id = ?1")
        .unwrap()
        .bind(project_id(slug).await)
        .scalar()
        .await
        .unwrap()
        .unwrap()
}

/// [`fleet`] with `sabre` as an `app-dev` forwarder holding one grant, and Instance `cafe` on it.
async fn vouching_fleet(app: &Application) -> Fleet {
    fleet().await;
    let now = Utc::now();
    let key = nkeys::KeyPair::new_user();
    db::set_role("sabre", "app-dev", "active", now)
        .await
        .unwrap();
    db::set_nats_key("sabre", &key.public_key()).await.unwrap();
    // Annotation routes admit a caller with any access; the handlers check the rest.
    assert!(db::access::add_grant("sabre", "nick", now).await.unwrap());
    let cafe = crate::api::tests::instance_on("sabre", "cafe", "laravel-app", "active").await;
    cdb::reserve(cafe, "sabre", "10.44.0.10", (3800, 3999), now)
        .await
        .unwrap()
        .unwrap();
    cdb::set_environment_id(cafe, "env-cafe", now)
        .await
        .unwrap();
    let prefix = app.resolve::<AppState>().await.subject_prefix.to_string();
    Fleet {
        key,
        prefix,
        wire: orbit_hub_core::testing::wire("sabre").await,
        shop: instance_of("shop").await,
        cafe,
        secret: instance_of("secret").await,
    }
}

async fn send(app: &Application, method: Method, uri: &str, call: Call<'_>) -> (StatusCode, Value) {
    let mut req = app.request(method, uri).with_ip(SABRE);
    if let Some(instance) = &call.instance {
        req = req.header(HEADER, instance);
    }
    if let Some(proof) = &call.proof {
        req = req.header(NODE_PROOF, proof);
    }
    if let Some(key) = call.key {
        req = req.header("idempotency-key", key);
    }
    if let Some(body) = &call.json {
        req = req.json(body);
    }
    if let Some(bytes) = call.upload {
        req = req.header("content-type", "image/png").body(bytes);
    }
    let res = req.await;
    (
        res.status(),
        serde_json::from_slice(res.bytes()).unwrap_or(Value::Null),
    )
}

/// An Instance intake without owner or capture environment, captured at `origin`.
fn guest_capture(capture_id: &str, origin: &str) -> Value {
    json!({
        "capture": {"capture_id": capture_id, "comment": "Look", "details": {"selector": "#pay"}},
        "target": {"surface": "chrome", "origin": origin},
    })
}

/// An Instance intake for `thread` of `env-inst`.
fn owned_capture(thread: &str, capture_id: &str) -> Value {
    let mut body = guest_capture(capture_id, "https://shop.example.com");
    body["environment_id"] = json!("env-inst");
    body["thread_id"] = json!(thread);
    body
}

fn refused(answer: &(StatusCode, Value)) {
    assert_eq!(
        (answer.0, &answer.1["error"]["code"]),
        (StatusCode::FORBIDDEN, &json!("instance_caller.refused")),
        "{}",
        answer.1
    );
}

fn code(answer: &(StatusCode, Value)) -> (StatusCode, String) {
    (
        answer.0,
        answer.1["error"]["code"].as_str().unwrap_or("").to_owned(),
    )
}

const T1: &str = "/api/v1/annotations?environment_id=env-inst&thread_id=t1";

/// The IDs of a list answer's rows.
fn ids(page: &Value) -> Vec<i64> {
    page["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["id"].as_i64().unwrap())
        .collect()
}

/// Task 70 of Project `shop` runs on Instance `shop`; its implementer's first conversation is `root` (attempt 72).
async fn active_task(shop_project: i64, instance: i64) {
    let now = db::ts(Utc::now());
    db::sql(
        "INSERT INTO tasks (id, project_id, number, title, brief, status, created_at, updated_at)
         VALUES (70, ?1, 70, 't', 'b', 'running', ?2, ?2)",
    )
    .unwrap()
    .bind(shop_project)
    .bind(&now)
    .statement()
    .await
    .unwrap();
    db::sql("INSERT INTO task_instances (task_id, name, instance_id) VALUES (70, 'task-70', ?1)")
        .unwrap()
        .bind(instance)
        .statement()
        .await
        .unwrap();
    for statement in [
        "INSERT INTO task_agents (id, task_id, scope_id, role, scope, provider, model, effort, state, created_at)
         VALUES (71, 70, 70, 'implementer', 'per_task_group', 'codex', 'm', 'high', 'running', ?1)",
        "INSERT INTO task_agent_conversations (id, agent_id, environment_id, conversation_id, provider, model, accepted_at)
         VALUES (72, 71, 'env-inst', 'root', 'codex', 'm', ?1), (73, 71, 'env-inst', 'later', 'codex', 'm', ?1)",
    ] {
        db::sql(statement)
            .unwrap()
            .bind(&now)
            .statement()
            .await
            .unwrap();
    }
}

#[laravel::test(app = crate::app::testing)]
async fn vouched_intake_defaults_to_the_root_thread(app: Application) {
    let f = vouching_fleet(&app).await;
    let shop = project_id("shop").await;
    db::extensions::set("tasks", true).await.unwrap();
    active_task(shop, f.shop).await;
    // The target names another Project: it is capture context only, the destination is the Instance's own.
    let mut call = f.vouched(f.shop);
    call.json = Some(guest_capture("cap-1", "https://secret.example.com"));
    let (status, created) = send(&app, Method::POST, "/api/v1/annotations", call).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let a = &created["data"];
    assert_eq!(
        a["owner"],
        json!({"environment_id": "env-inst", "thread_id": "root"})
    );
    assert_eq!(a["binding"], json!({"task_id": 70, "attempt_id": 72}));
    assert_eq!(
        (a["project_id"].as_i64(), a["instance_id"].as_i64()),
        (Some(shop), Some(f.shop))
    );
    assert_eq!(a["created_by"], "sabre");
    assert_eq!(a["capture"]["environment_id"], "env-inst");
    assert_eq!(a["capture"]["origin"], "https://secret.example.com");

    // The answer's owner is what the guest sends on its screenshot upload.
    let mut call = f.vouched(f.shop);
    call.upload = Some(fixtures::png(10, 10));
    let uri = format!(
        "/api/v1/annotations/{}/screenshot?environment_id=env-inst&thread_id=root",
        a["id"]
    );
    let (status, uploaded) = send(&app, Method::PUT, &uri, call).await;
    assert_eq!(status, StatusCode::CREATED, "{uploaded}");
}

#[laravel::test(app = crate::app::testing)]
async fn vouched_no_active_task_is_owner_required(app: Application) {
    let f = vouching_fleet(&app).await;
    for tasks in [true, false] {
        db::extensions::set("tasks", tasks).await.unwrap();
        let mut call = f.vouched(f.shop);
        call.json = Some(guest_capture("cap-1", "https://shop.example.com"));
        let answer = send(&app, Method::POST, "/api/v1/annotations", call).await;
        assert_eq!(
            code(&answer),
            (StatusCode::CONFLICT, "annotations.owner_required".into()),
            "tasks enabled: {tasks}"
        );
    }
    // Half an owner is still a validation error.
    let mut body = guest_capture("cap-1", "https://shop.example.com");
    body["thread_id"] = json!("t1");
    let mut call = f.vouched(f.shop);
    call.json = Some(body);
    let answer = send(&app, Method::POST, "/api/v1/annotations", call).await;
    assert_eq!(answer.0, StatusCode::UNPROCESSABLE_ENTITY, "{}", answer.1);
    assert_eq!(count_annotations().await, 0);
}

async fn count_annotations() -> i64 {
    db::sql("SELECT count(*) FROM annotations")
        .unwrap()
        .scalar()
        .await
        .unwrap()
        .unwrap()
}

#[laravel::test(app = crate::app::testing)]
async fn vouched_forged_header_without_proof_is_refused(app: Application) {
    let f = vouching_fleet(&app).await;
    let forger = nkeys::KeyPair::new_user();
    let forged = orbit_ai_forwarder::node_proof(&forger, &f.prefix, &f.wire).unwrap();
    let shark = orbit_hub_core::testing::wire("shark").await;
    let wrong_node = orbit_ai_forwarder::node_proof(&f.key, &f.prefix, &shark).unwrap();
    // The node's name is what people call it, never what its agent signs as.
    let named = orbit_ai_forwarder::node_proof(&f.key, &f.prefix, "sabre").unwrap();
    for proof in [forged, wrong_node, named, "not-a-proof".to_owned()] {
        let call = Call {
            instance: Some(f.shop.to_string()),
            proof: Some(proof),
            ..Call::default()
        };
        refused(&send(&app, Method::GET, T1, call).await);
    }
    // A valid proof from a node that may not forward: its app-dev role is not active.
    db::set_role("sabre", "app-dev", "pending", Utc::now())
        .await
        .unwrap();
    refused(&send(&app, Method::GET, T1, f.vouched(f.shop)).await);
    // From a caller that is no node of the fleet at all.
    let res = app
        .request(Method::GET, T1)
        .with_ip(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1)))
        .header(HEADER, f.shop.to_string())
        .header(NODE_PROOF, f.proof())
        .await;
    assert_eq!(res.status(), StatusCode::FORBIDDEN);
}

/// A node's proof is signed as the one token its agent connects under: the name from before the identities until the
/// cutover starts, nothing during it, and the identity ever after.
#[laravel::test(app = crate::app::testing)]
async fn vouched_proof_is_signed_as_the_nodes_one_wire_token(app: Application) {
    use db::node_wire::{Phase, test_legacy};

    let f = vouching_fleet(&app).await;
    let get = async |signed: &str| {
        let proof = orbit_ai_forwarder::node_proof(&f.key, &f.prefix, signed).unwrap();
        let call = Call {
            instance: Some(f.shop.to_string()),
            proof: Some(proof),
            ..Call::default()
        };
        send(&app, Method::GET, T1, call).await
    };
    assert_eq!(get(&f.wire).await.0, StatusCode::OK);
    refused(&get("sabre").await);
    for phase in [None, Some(Phase::Migrating)] {
        test_legacy("sabre", phase).await;
        assert_eq!(get("sabre").await.0, StatusCode::OK);
        refused(&get(&f.wire).await);
    }
    test_legacy("sabre", Some(Phase::CuttingOver)).await;
    refused(&get("sabre").await);
    refused(&get(&f.wire).await);
}

#[laravel::test(app = crate::app::testing)]
async fn vouched_duplicate_header_is_refused(app: Application) {
    let f = vouching_fleet(&app).await;
    let headers = |instances: &[String]| {
        let mut headers = HeaderMap::new();
        for instance in instances {
            headers.append(HEADER, HeaderValue::from_str(instance).unwrap());
        }
        headers.append(NODE_PROOF, HeaderValue::from_str(&f.proof()).unwrap());
        headers
    };
    let vouch = async |headers: HeaderMap| {
        instance_caller::vouch(&f.prefix, Some("sabre"), Some("annotation:list"), &headers).await
    };
    let one = vouch(headers(&[f.shop.to_string()]))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (one.instance_id, one.environment_id.as_deref()),
        (f.shop, Some("env-inst"))
    );
    for twice in [
        [f.shop.to_string(), f.shop.to_string()],
        [f.shop.to_string(), f.cafe.to_string()],
    ] {
        let err = vouch(headers(&twice)).await.unwrap_err();
        assert_eq!(
            (err.status(), err.code),
            (StatusCode::FORBIDDEN, "instance_caller.refused")
        );
    }
    // Repeated proofs are no single proof either.
    let mut doubled = headers(&[f.shop.to_string()]);
    doubled.append(NODE_PROOF, HeaderValue::from_str(&f.proof()).unwrap());
    assert!(vouch(doubled).await.is_err());
    // Joined into one header line, two Instances are malformed.
    let mut call = f.vouched(f.shop);
    call.instance = Some(format!("{}, {}", f.shop, f.shop));
    refused(&send(&app, Method::GET, T1, call).await);
}

#[laravel::test(app = crate::app::testing)]
async fn vouched_malformed_header_is_refused(app: Application) {
    let f = vouching_fleet(&app).await;
    for bad in [
        "".to_owned(),
        "0".to_owned(),
        "-1".to_owned(),
        "+1".to_owned(),
        format!("0{}", f.shop),
        format!("{} ", f.shop),
        "shop".to_owned(),
        "99999999999999999999".to_owned(),
    ] {
        let mut call = f.vouched(f.shop);
        call.instance = Some(bad.clone());
        let answer = send(&app, Method::GET, T1, call).await;
        assert_eq!(
            code(&answer),
            (StatusCode::FORBIDDEN, "instance_caller.refused".into()),
            "{bad:?}"
        );
    }
    // An Instance that does not exist.
    let mut call = f.vouched(f.shop);
    call.instance = Some("424242".into());
    refused(&send(&app, Method::GET, T1, call).await);
}

#[laravel::test(app = crate::app::testing)]
async fn vouched_direct_linux_container_request_without_proof_is_refused(app: Application) {
    let f = vouching_fleet(&app).await;
    // A container reaches the Hub as its host node and names its Instance, without the node's proof.
    let call = Call {
        instance: Some(f.shop.to_string()),
        json: Some(owned_capture("t1", "cap-1")),
        ..Call::default()
    };
    refused(&send(&app, Method::POST, "/api/v1/annotations", call).await);
    let call = Call {
        instance: Some(f.shop.to_string()),
        ..Call::default()
    };
    refused(&send(&app, Method::GET, T1, call).await);
    assert_eq!(count_annotations().await, 0);
    // Without the header it is its host node, as before (an accepted limit until the door routes it).
    let (status, page) = send(&app, Method::GET, T1, Call::default()).await;
    assert_eq!(status, StatusCode::OK, "{page}");
}

#[laravel::test(app = crate::app::testing)]
async fn vouched_instance_on_another_node_is_refused(app: Application) {
    let f = vouching_fleet(&app).await;
    let mut call = f.vouched(f.secret);
    call.json = Some(guest_capture("cap-1", "https://secret.example.com"));
    refused(&send(&app, Method::POST, "/api/v1/annotations", call).await);
    refused(&send(&app, Method::GET, T1, f.vouched(f.secret)).await);
    assert_eq!(count_annotations().await, 0);
}

#[laravel::test(app = crate::app::testing)]
async fn vouched_non_running_instance_is_refused(app: Application) {
    use db::instances::{self, power, status};

    let f = vouching_fleet(&app).await;
    assert_eq!(
        send(&app, Method::GET, T1, f.vouched(f.shop)).await.0,
        StatusCode::OK
    );
    for (lifecycle, power) in [
        (status::ACTIVE, power::ASLEEP),
        (status::FAILED, power::AWAKE),
        (status::CREATING, power::AWAKE),
        (status::DESTROYING, power::AWAKE),
    ] {
        instances::set_status(f.shop, lifecycle, Utc::now())
            .await
            .unwrap();
        instances::set_power(f.shop, power, Utc::now())
            .await
            .unwrap();
        assert_eq!(
            cdb::get(f.shop)
                .await
                .unwrap()
                .unwrap()
                .environment_id
                .as_deref(),
            Some("env-inst")
        );
        refused(&send(&app, Method::GET, T1, f.vouched(f.shop)).await);
    }
}

#[laravel::test(app = crate::app::testing)]
async fn vouched_independently_authenticated_routes_refuse_instance_headers(app: Application) {
    use crate::hub_release::macos_signing::CONN_SERVER_PROOF_ROUTE;

    let f = vouching_fleet(&app).await;
    for (method, uri, ordinary_error) in [
        (
            Method::GET,
            "/api/v1/github/app/register",
            "github.registration_invalid",
        ),
        (
            Method::GET,
            "/api/v1/github/app/callback",
            "github.registration_invalid",
        ),
        (
            Method::POST,
            "/api/v1/github/webhook",
            "github.webhook_unconfigured",
        ),
        (Method::POST, "/api/v1/ci/runner-lease", "ci.oidc_missing"),
        (
            Method::POST,
            CONN_SERVER_PROOF_ROUTE,
            "peer.identity_unknown",
        ),
    ] {
        let unsigned = Call {
            instance: Some(f.shop.to_string()),
            ..Call::default()
        };
        for call in [unsigned, f.vouched(f.shop)] {
            refused(&send(&app, method.clone(), uri, call).await);
        }
        // A request without the header from a non-fleet address still reaches each route's own checks.
        let res = app
            .request(method, uri)
            .with_ip(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1)))
            .await;
        let answer: Value = serde_json::from_slice(res.bytes()).unwrap();
        assert_eq!(answer["error"]["code"], ordinary_error, "{uri}: {answer}");
    }
}

#[laravel::test(app = crate::app::testing)]
async fn vouched_non_annotation_route_is_refused(app: Application) {
    let f = vouching_fleet(&app).await;
    refused(&send(&app, Method::GET, "/api/v1/nodes", f.vouched(f.shop)).await);
    refused(&send(&app, Method::GET, "/api/v1/projects", f.vouched(f.shop)).await);
    let mut call = f.vouched(f.shop);
    call.json = Some(json!({"surface": "chrome", "origin": "https://shop.example.com"}));
    refused(
        &send(
            &app,
            Method::POST,
            "/api/v1/annotations/resolve-target",
            call,
        )
        .await,
    );
    let mut call = f.vouched(f.shop);
    call.json = Some(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}));
    refused(&send(&app, Method::POST, "/mcp", call).await);
    // A guest cannot run commands, in its own Instance either.
    let mut call = f.vouched(f.shop);
    call.json = Some(json!({"command": "true"}));
    let uri = format!("/api/v1/instances/{}/exec", f.shop);
    refused(&send(&app, Method::POST, &uri, call).await);
    // The same routes without the header answer as before.
    let answer = send(&app, Method::GET, "/api/v1/projects", Call::default()).await;
    assert_ne!(answer.1["error"]["code"], "instance_caller.refused");
}

#[laravel::test(app = crate::app::testing)]
async fn vouched_foreign_environment_answers_not_found(app: Application) {
    let f = vouching_fleet(&app).await;
    let not_found = |answer: (StatusCode, Value)| {
        assert_eq!(
            code(&answer),
            (StatusCode::NOT_FOUND, "not_found".into()),
            "{}",
            answer.1
        );
    };
    // Another Instance's environment on the same node, a host environment, and one that does not exist.
    for environment in ["env-cafe", "env-host", "env-none"] {
        let mut body = owned_capture("t1", "cap-1");
        body["environment_id"] = json!(environment);
        let mut call = f.vouched(f.shop);
        call.json = Some(body);
        not_found(send(&app, Method::POST, "/api/v1/annotations", call).await);

        let mut body = owned_capture("t1", "cap-1");
        body["capture"]["environment_id"] = json!(environment);
        let mut call = f.vouched(f.shop);
        call.json = Some(body);
        not_found(send(&app, Method::POST, "/api/v1/annotations", call).await);

        let uri = format!("/api/v1/annotations?environment_id={environment}&thread_id=t1");
        not_found(send(&app, Method::GET, &uri, f.vouched(f.shop)).await);
    }
    assert_eq!(count_annotations().await, 0);

    // A reassignment's target, and the queries of a removal and a screenshot.
    let mut call = f.vouched(f.shop);
    call.json = Some(owned_capture("t1", "cap-1"));
    let (status, created) = send(&app, Method::POST, "/api/v1/annotations", call).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let id = &created["data"]["id"];
    let mut call = f.vouched(f.shop);
    call.json = Some(json!({
        "environment_id": "env-inst", "thread_id": "t1", "expected_revision": 1,
        "to": {"environment_id": "env-cafe", "thread_id": "t2"},
    }));
    not_found(
        send(
            &app,
            Method::POST,
            &format!("/api/v1/annotations/{id}/reassign"),
            call,
        )
        .await,
    );
    let query = "environment_id=env-cafe&thread_id=t1";
    not_found(
        send(
            &app,
            Method::DELETE,
            &format!("/api/v1/annotations/{id}?{query}"),
            f.vouched(f.shop),
        )
        .await,
    );
    not_found(
        send(
            &app,
            Method::GET,
            &format!("/api/v1/annotations/{id}/screenshot?{query}"),
            f.vouched(f.shop),
        )
        .await,
    );
}

/// An annotation of `t1` in `env-inst` that `mac` files as a host caller: resolved by its target, with no Instance.
async fn host_filed(app: &Application, capture_id: &str) -> Value {
    let (status, created) = create(
        app,
        None,
        capture("t1", capture_id, "Host", "shop.example.com"),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert!(created["data"]["instance_id"].is_null());
    created["data"]["id"].clone()
}

/// An annotation of `t1` in `env-inst` that Instance `shop` files.
async fn guest_filed(app: &Application, f: &Fleet, capture_id: &str) -> Value {
    let mut call = f.vouched(f.shop);
    call.json = Some(owned_capture("t1", capture_id));
    let (status, created) = send(app, Method::POST, "/api/v1/annotations", call).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!(created["data"]["instance_id"], f.shop);
    created["data"]["id"].clone()
}

#[laravel::test(app = crate::app::testing)]
async fn vouched_full_list_shows_only_its_instance(app: Application) {
    let f = vouching_fleet(&app).await;
    let host = host_filed(&app, "cap-host").await;
    let guest = guest_filed(&app, &f, "cap-guest").await;
    let (status, page) = send(&app, Method::GET, T1, f.vouched(f.shop)).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(ids(&page), [guest.as_i64().unwrap()]);
    assert_eq!(page["meta"]["mode"], "full");
    // The host caller sees both, as before.
    let (_, all) = list(&app, MAC, "environment_id=env-inst&thread_id=t1").await;
    assert_eq!(ids(&all), [host.as_i64().unwrap(), guest.as_i64().unwrap()]);
    // Another Instance's call reaches none of the owner's rows, nor a row by its ID.
    let (status, _) = send(&app, Method::GET, T1, f.vouched(f.cafe)).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    for id in [&host, &guest] {
        let mut call = f.vouched(f.shop);
        call.json = Some(json!({"environment_id": "env-inst", "thread_id": "t1"}));
        let uri = format!("/api/v1/annotations/{id}/claim");
        let answer = send(&app, Method::POST, &uri, call).await;
        if id == &host {
            assert_eq!(answer.0, StatusCode::NOT_FOUND, "{}", answer.1);
        } else {
            assert_eq!(answer.0, StatusCode::OK, "{}", answer.1);
        }
    }
    for action in ["complete", "release"] {
        let mut call = f.vouched(f.shop);
        call.json = Some(json!({"environment_id": "env-inst", "thread_id": "t1"}));
        let uri = format!("/api/v1/annotations/{host}/{action}");
        assert_eq!(
            send(&app, Method::POST, &uri, call).await.0,
            StatusCode::NOT_FOUND
        );
    }
    let mut call = f.vouched(f.shop);
    call.json = Some(json!({
        "environment_id": "env-inst", "thread_id": "t1", "expected_revision": 1, "comment": "x",
    }));
    let uri = format!("/api/v1/annotations/{host}");
    assert_eq!(
        send(&app, Method::PATCH, &uri, call).await.0,
        StatusCode::NOT_FOUND
    );
    let mut call = f.vouched(f.shop);
    call.json = Some(json!({
        "environment_id": "env-inst", "thread_id": "t1", "expected_revision": 1,
        "to": {"environment_id": "env-inst", "thread_id": "t2"},
    }));
    let uri = format!("/api/v1/annotations/{host}/reassign");
    assert_eq!(
        send(&app, Method::POST, &uri, call).await.0,
        StatusCode::NOT_FOUND
    );
    let uri = format!("/api/v1/annotations/{host}?environment_id=env-inst&thread_id=t1");
    assert_eq!(
        send(&app, Method::DELETE, &uri, f.vouched(f.shop)).await.0,
        StatusCode::NOT_FOUND
    );
    let (_, all) = list(&app, MAC, "environment_id=env-inst&thread_id=t1").await;
    assert_eq!(all["data"][0]["revision"], 1, "the host row is unchanged");
}

#[laravel::test(app = crate::app::testing)]
async fn vouched_cursor_list_and_removed_ids_stay_in_its_instance(app: Application) {
    let f = vouching_fleet(&app).await;
    let kept_host = host_filed(&app, "cap-host-1").await;
    let gone = guest_filed(&app, &f, "cap-guest-1").await;
    let (_, first) = send(&app, Method::GET, T1, f.vouched(f.shop)).await;
    let cursor = first["meta"]["cursor"].as_str().unwrap().to_owned();

    // After the cursor: the host files and removes one, and changes another; the Instance files one and removes one.
    let removed_host = host_filed(&app, "cap-host-2").await;
    assert_eq!(remove(&app, &removed_host, "t1").await.0, StatusCode::OK);
    let (status, _) = create(
        &app,
        None,
        json!({
            "environment_id": "env-inst", "thread_id": "t1",
            "capture": {"environment_id": "env-inst", "capture_id": "cap-host-3", "comment": "c", "details": {}},
            "target": {"surface": "chrome", "origin": "https://shop.example.com"},
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let added = guest_filed(&app, &f, "cap-guest-2").await;
    let uri = format!("/api/v1/annotations/{gone}?environment_id=env-inst&thread_id=t1");
    let (status, removed) = send(&app, Method::DELETE, &uri, f.vouched(f.shop)).await;
    assert_eq!(
        (status, &removed["data"]["removed"]),
        (StatusCode::OK, &json!(true))
    );

    let uri = format!("{T1}&cursor={cursor}");
    let (status, page) = send(&app, Method::GET, &uri, f.vouched(f.shop)).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page["meta"]["mode"], "changes", "{page}");
    assert_eq!(ids(&page), [added.as_i64().unwrap()]);
    assert_eq!(page["meta"]["removed"], json!([gone]));

    // The host caller's own cursor is unaffected and names every change.
    let (_, host_first) = list(&app, MAC, "environment_id=env-inst&thread_id=t1").await;
    assert!(ids(&host_first).contains(&kept_host.as_i64().unwrap()));
    // A cursor read with the Instance's scope does not resume for the host caller, and the other way round.
    let (_, host_page) = list(
        &app,
        MAC,
        &format!("environment_id=env-inst&thread_id=t1&cursor={cursor}"),
    )
    .await;
    assert_eq!(host_page["meta"]["full_refresh_required"], true);
}

#[laravel::test(app = crate::app::testing)]
async fn vouched_screenshot_upload_and_download_stay_in_its_instance(app: Application) {
    let f = vouching_fleet(&app).await;
    let host = host_filed(&app, "cap-host").await;
    let guest = guest_filed(&app, &f, "cap-guest").await;
    let uri = |id: &Value| {
        format!("/api/v1/annotations/{id}/screenshot?environment_id=env-inst&thread_id=t1")
    };
    // The host caller uploads to its row; the Instance can neither read nor add to it.
    let res = app
        .request(Method::PUT, uri(&host))
        .with_ip(MAC)
        .header("content-type", "image/png")
        .body(fixtures::png(10, 10))
        .await;
    assert_eq!(res.status(), StatusCode::CREATED);
    let mut call = f.vouched(f.shop);
    call.upload = Some(fixtures::png(12, 12));
    let answer = send(&app, Method::PUT, &uri(&host), call).await;
    assert_eq!(code(&answer), (StatusCode::NOT_FOUND, "not_found".into()));
    let answer = send(&app, Method::GET, &uri(&host), f.vouched(f.shop)).await;
    assert_eq!(code(&answer), (StatusCode::NOT_FOUND, "not_found".into()));

    // Its own row takes and serves a screenshot.
    let png = fixtures::png(20, 20);
    let mut call = f.vouched(f.shop);
    call.upload = Some(png.clone());
    let (status, uploaded) = send(&app, Method::PUT, &uri(&guest), call).await;
    assert_eq!(status, StatusCode::CREATED, "{uploaded}");
    let res = app
        .request(Method::GET, uri(&guest))
        .with_ip(SABRE)
        .header(HEADER, f.shop.to_string())
        .header(NODE_PROOF, f.proof())
        .await;
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(res.bytes(), png.as_slice());
    // Another Instance on the same node reaches neither.
    let answer = send(&app, Method::GET, &uri(&guest), f.vouched(f.cafe)).await;
    assert_eq!(answer.0, StatusCode::NOT_FOUND);
    // A removed row of another Instance answers as one that never existed, not as removed.
    assert_eq!(remove(&app, &host, "t1").await.0, StatusCode::OK);
    let answer = send(&app, Method::GET, &uri(&host), f.vouched(f.shop)).await;
    assert_eq!(code(&answer), (StatusCode::NOT_FOUND, "not_found".into()));
}

#[laravel::test(app = crate::app::testing)]
async fn vouched_idempotent_replay_is_scoped_per_instance(app: Application) {
    let f = vouching_fleet(&app).await;
    let intake = |instance: i64, environment: &str, capture_id: &str| {
        let mut call = f.vouched(instance);
        call.key = Some("k-1");
        call.json = Some(json!({
            "environment_id": environment, "thread_id": "t1",
            "capture": {"capture_id": capture_id, "comment": "c", "details": {}},
            "target": {"surface": "chrome", "origin": "https://shop.example.com"},
        }));
        call
    };
    // One key in two Instances on one node: two requests, never a conflict.
    let (status, shop) = send(
        &app,
        Method::POST,
        "/api/v1/annotations",
        intake(f.shop, "env-inst", "cap-1"),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{shop}");
    let (status, cafe) = send(
        &app,
        Method::POST,
        "/api/v1/annotations",
        intake(f.cafe, "env-cafe", "cap-2"),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{cafe}");
    assert_eq!(cafe["data"]["instance_id"], f.cafe);
    // Each replays its own.
    let (status, again) = send(
        &app,
        Method::POST,
        "/api/v1/annotations",
        intake(f.shop, "env-inst", "cap-1"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{again}");
    assert_eq!(again["data"]["id"], shop["data"]["id"]);
    // The node without the header has its own scope, as before.
    let mut host = intake(f.shop, "env-inst", "cap-3");
    host.instance = None;
    host.proof = None;
    let mut body = host.json.take().unwrap();
    body["capture"]["environment_id"] = json!("env-inst");
    host.json = Some(body);
    let (status, node) = send(&app, Method::POST, "/api/v1/annotations", host).await;
    assert_eq!(status, StatusCode::CREATED, "{node}");

    // A capture the host filed without an Instance is not replayed to the Instance, even with equal content.
    let (status, _) = create(
        &app,
        None,
        json!({
            "environment_id": "env-inst", "thread_id": "t1",
            "capture": {"environment_id": "env-inst", "capture_id": "cap-4", "comment": "c", "details": {}},
            "target": {"surface": "chrome", "origin": "https://shop.example.com"},
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let mut call = intake(f.shop, "env-inst", "cap-4");
    call.key = None;
    let answer = send(&app, Method::POST, "/api/v1/annotations", call).await;
    assert_eq!(
        code(&answer),
        (StatusCode::CONFLICT, "annotation.capture_moved".into()),
        "{}",
        answer.1
    );
}

#[laravel::test(app = crate::app::testing)]
async fn vouched_project_access_still_applies(app: Application) {
    let f = vouching_fleet(&app).await;
    let now = Utc::now();
    // Instance `dock` runs on sabre, but its Conn environment is served by shark, which sabre has no grant to.
    let dock = crate::api::tests::instance_on("sabre", "dock", "laravel-app", "active").await;
    cdb::reserve(dock, "shark", "10.44.0.11", (3800, 3999), now)
        .await
        .unwrap()
        .unwrap();
    cdb::set_environment_id(dock, "env-dock", now)
        .await
        .unwrap();
    let uri = "/api/v1/annotations?environment_id=env-dock&thread_id=t1";
    let answer = send(&app, Method::GET, uri, f.vouched(dock)).await;
    assert_eq!(
        code(&answer),
        (StatusCode::FORBIDDEN, "node_access.required".into()),
        "{}",
        answer.1
    );
    // Without any grant, admission refuses the node before its Instance is considered.
    db::access::remove_grant("sabre", "nick").await.unwrap();
    let answer = send(&app, Method::GET, T1, f.vouched(f.shop)).await;
    assert_eq!(
        code(&answer),
        (StatusCode::FORBIDDEN, "node_access.required".into()),
        "{}",
        answer.1
    );
}

#[laravel::test(app = crate::app::testing)]
async fn vouched_without_header_behaves_as_before(app: Application) {
    let f = vouching_fleet(&app).await;
    // The node files as a host caller: its target is resolved, the owner and capture environment are required.
    let call = Call {
        json: Some(guest_capture("cap-1", "https://shop.example.com")),
        ..Call::default()
    };
    let answer = send(&app, Method::POST, "/api/v1/annotations", call).await;
    assert_eq!(answer.0, StatusCode::UNPROCESSABLE_ENTITY, "{}", answer.1);
    let details = &answer.1["error"]["details"];
    for field in ["environment_id", "thread_id", "capture.environment_id"] {
        assert!(details[field].is_array(), "{field}: {details}");
    }
    // A proof alone, without the header, changes nothing.
    let call = Call {
        proof: Some(f.proof()),
        json: Some(capture("t1", "cap-1", "Look", "shop.example.com")),
        ..Call::default()
    };
    let (status, created) = send(&app, Method::POST, "/api/v1/annotations", call).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert!(created["data"]["instance_id"].is_null());
    assert_eq!(created["data"]["created_by"], "sabre");
    // It reaches every row of the owner, the Instance's included.
    let guest = guest_filed(&app, &f, "cap-2").await;
    let (_, page) = send(&app, Method::GET, T1, Call::default()).await;
    assert_eq!(
        ids(&page),
        [
            created["data"]["id"].as_i64().unwrap(),
            guest.as_i64().unwrap()
        ]
    );
    assert_eq!(count_annotations().await, 2);
}

mod delivery {
    use super::*;
    use crate::bus::{Bus, fake::Agent};
    use tokio::sync::mpsc;

    struct Calls(mpsc::UnboundedReceiver<(String, Value)>);

    impl Calls {
        async fn next(&mut self) -> (String, Value) {
            tokio::time::timeout(std::time::Duration::from_secs(10), self.0.recv())
                .await
                .expect("no delivery call")
                .unwrap()
        }
    }

    fn hub() -> (Application, Calls) {
        let (tx, rx) = mpsc::unbounded_channel();
        let agent = Agent::new_with_node(move |node, kind, params| {
            assert_eq!(kind, "annotation.deliver");
            tx.send((node.to_owned(), params.clone())).unwrap();
            if params["thread_id"] == "offline" {
                return Err(orbit_proto::ActionError::coded(
                    "rpc.unsupported",
                    "unknown call",
                ));
            }
            Ok(json!({"posted": true}))
        });
        let app = crate::app::testing_builder(move |state| {
            state.bus = Bus::new(state.nats.clone(), &state.subject_prefix)
                .with_agent(agent.clone())
                .into();
        })
        .create();
        (app, Calls(rx))
    }

    async fn keys(app: &Application) {
        let state = app.resolve::<AppState>().await;
        for node in ["nick", "sabre"] {
            db::record_seal_key(node, &state.bus.agent().unwrap().seal_key(node))
                .await
                .unwrap();
        }
    }

    fn intake(thread: &str) -> Value {
        let mut body = capture(thread, "cap", "Private", "shop.example.com");
        body["notify_owner"] = json!(true);
        body
    }

    async fn state() -> Option<String> {
        db::sql("SELECT state FROM annotation_deliveries")
            .unwrap()
            .scalar()
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn annotation_delivery_vouched_intake_sends_after_commit() {
        let (app, mut calls) = hub();
        app.scope(async || {
            let f = vouching_fleet(&app).await;
            keys(&app).await;
            let mut call = f.vouched(f.shop);
            call.json = Some(owned_capture("guest", "cap"));
            let (status, body) = send(&app, Method::POST, "/api/v1/annotations", call).await;
            assert_eq!(status, StatusCode::CREATED, "{body}");
            assert_eq!(
                calls.next().await,
                (
                    "sabre".into(),
                    json!({
                        "environment_id":"env-inst", "thread_id":"guest", "instance_id":f.shop,
                        "annotation_id":body["data"]["id"], "revision":1
                    })
                )
            );
        })
        .await;
    }

    #[tokio::test]
    async fn annotation_delivery_notify_owner_sends() {
        let (app, mut calls) = hub();
        app.scope(async || {
            fleet().await;
            keys(&app).await;
            let mut body = intake("host");
            body["environment_id"] = json!("env-host");
            let (status, answer) = create(&app, None, body).await;
            assert_eq!(status, StatusCode::CREATED, "{answer}");
            assert_eq!(
                calls.next().await,
                (
                    "nick".into(),
                    json!({
                        "environment_id":"env-host", "thread_id":"host",
                        "annotation_id":answer["data"]["id"], "revision":1
                    })
                )
            );
        })
        .await;
    }

    #[tokio::test]
    async fn annotation_delivery_plain_intake_sends_nothing() {
        let (app, mut calls) = hub();
        app.scope(async || {
            fleet().await;
            keys(&app).await;
            let (status, answer) = create(
                &app,
                None,
                capture("t", "cap", "Private", "shop.example.com"),
            )
            .await;
            assert_eq!(status, StatusCode::CREATED);
            assert_eq!(answer["data"]["screenshot_state"], "none");
            assert_eq!(state().await, None);
            assert!(calls.0.try_recv().is_err());
        })
        .await;
    }

    #[tokio::test]
    async fn annotation_delivery_replay_sends_once() {
        let (app, mut calls) = hub();
        app.scope(async || {
            fleet().await;
            keys(&app).await;
            assert_eq!(
                create(&app, Some("k"), intake("t")).await.0,
                StatusCode::CREATED
            );
            calls.next().await;
            assert_eq!(create(&app, Some("k"), intake("t")).await.0, StatusCode::OK);
            assert!(calls.0.try_recv().is_err());
        })
        .await;
    }

    #[laravel::test(app = crate::app::testing)]
    async fn annotation_delivery_pre_upgrade_instance_key_replays_without_delivery(
        app: Application,
    ) {
        let f = vouching_fleet(&app).await;
        let intake = || {
            let mut call = f.vouched(f.shop);
            call.key = Some("before-upgrade");
            call.json = Some(owned_capture("guest", "cap"));
            call
        };
        let uri = "/api/v1/annotations";
        let (status, created) = send(&app, Method::POST, uri, intake()).await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        let id = created["data"]["id"].as_i64().unwrap();

        // Keep the authenticated caller scope and restore the receipt as it was before
        // delivery existed. The migration leaves these fingerprints untouched.
        db::sql("DELETE FROM annotation_deliveries WHERE annotation_id = ?1")
            .unwrap()
            .bind(id)
            .delete()
            .await
            .unwrap();
        let updated =
            db::sql("UPDATE annotation_requests SET fingerprint = ?1 WHERE key = 'before-upgrade'")
                .unwrap()
                .bind("25cccb3a08fc2b62c24261aab6cb13aac7e4613833eac03ed3e98e7bea686bd9")
                .update()
                .await
                .unwrap();
        assert_eq!(updated, 1);

        let (status, replay) = send(&app, Method::POST, uri, intake()).await;
        assert_eq!(status, StatusCode::OK, "{replay}");
        assert_eq!(replay["meta"]["replayed"], true);
        assert_eq!(replay["data"]["id"], id);
        assert_eq!(state().await, None);

        let mut changed = intake();
        changed.json.as_mut().unwrap()["notify_owner"] = json!(true);
        let answer = send(&app, Method::POST, uri, changed).await;
        assert_eq!(
            code(&answer),
            (
                StatusCode::CONFLICT,
                "annotation.idempotency_conflict".into()
            )
        );
    }

    async fn waiting(app: &Application) -> Value {
        fleet().await;
        keys(app).await;
        let mut body = intake("t");
        body["screenshot"] = json!("expected");
        let (status, answer) = create(app, None, body).await;
        assert_eq!(status, StatusCode::CREATED, "{answer}");
        assert_eq!(answer["data"]["screenshot_state"], "expected");
        assert_eq!(state().await.as_deref(), Some("waiting_screenshot"));
        answer["data"]["id"].clone()
    }

    #[tokio::test]
    async fn annotation_delivery_expected_screenshot_waits_for_upload() {
        let (app, mut calls) = hub();
        app.scope(async || {
            let id = waiting(&app).await;
            assert!(calls.0.try_recv().is_err());
            let uri =
                format!("/api/v1/annotations/{id}/screenshot?environment_id=env-inst&thread_id=t");
            let res = app
                .request(Method::PUT, &uri)
                .with_ip(MAC)
                .header("content-type", "image/png")
                .body(fixtures::png(4, 3))
                .await;
            assert_eq!(res.status(), StatusCode::CREATED);
            assert_eq!(calls.next().await.1["annotation_id"], id);
            let (_, rows) = list(&app, MAC, "environment_id=env-inst&thread_id=t").await;
            assert_eq!(rows["data"][0]["screenshot_state"], "stored");
        })
        .await;
    }

    #[tokio::test]
    async fn annotation_delivery_missing_screenshot_sends_text() {
        let (app, mut calls) = hub();
        app.scope(async || {
            let id = waiting(&app).await;
            let uri = format!("/api/v1/annotations/{id}");
            let res = app
                .request(Method::PATCH, &uri)
                .with_ip(MAC)
                .json(json!({
                    "environment_id":"env-inst","thread_id":"t","screenshot":"missing"
                }))
                .await;
            assert_eq!(res.status(), StatusCode::OK);
            let answer: Value = serde_json::from_slice(res.bytes()).unwrap();
            assert_eq!(answer["data"]["screenshot_state"], "missing");
            assert_eq!(calls.next().await.1["annotation_id"], id);
        })
        .await;
    }

    #[tokio::test]
    async fn annotation_delivery_send_failure_never_fails_the_request() {
        let (app, mut calls) = hub();
        app.scope(async || {
            fleet().await;
            keys(&app).await;
            assert_eq!(
                create(&app, None, intake("offline")).await.0,
                StatusCode::CREATED
            );
            assert_eq!(calls.next().await.1["thread_id"], "offline");
            assert_eq!(state().await.as_deref(), Some("ready"));
        })
        .await;
    }
}

const DEVICE_NODES: &str = "/api/v1/devices/nodes";

fn token_of(node: &str, scope: &str) -> String {
    format!("/api/v1/nodes/{node}/devices/token?scope={scope}")
}

/// An online Mac at `ip` with these device switches.
async fn mac(name: &str, ip: &str, devices: Option<bool>, agents: Option<bool>) {
    db::insert_node(name, ip, &[], Utc::now()).await.unwrap();
    db::node_settings::set_platform(name, "macos")
        .await
        .unwrap();
    db::access::set_address(name, Some(ip)).await.unwrap();
    switches(name, devices, agents).await;
    crate::presence::test_heartbeat(name, Utc::now())
        .await
        .unwrap();
}

async fn switches(name: &str, devices: Option<bool>, agents: Option<bool>) {
    let settings = orbit_proto::RoleSettings {
        devices,
        devices_allow_agents: agents,
        ..Default::default()
    };
    db::node_settings::set_settings(name, &settings)
        .await
        .unwrap();
}

/// [`vouching_fleet`] with `mini`, a Mac `sabre` has a grant to and whose devices agents may use.
async fn device_fleet(app: &Application) -> Fleet {
    let f = vouching_fleet(app).await;
    mac("mini", "10.44.0.9", Some(true), Some(true)).await;
    let now = Utc::now();
    assert!(db::access::add_grant("sabre", "mini", now).await.unwrap());
    f
}

/// The answer is the documented refusal `expected`, read as the host's door reads it.
fn device_refused(answer: &(StatusCode, Value), expected: &orbit_hub_shared_operations::ErrorCode) {
    use orbit_hub_operations::node_devices_token as token_op;
    use orbit_hub_shared_operations::Reply;

    let body = answer.1.to_string();
    let Ok(Reply::Refusal(code, _)) = token_op::decode(answer.0.as_u16(), body.as_bytes()) else {
        panic!("expected {}: {} {body}", expected.code, answer.0);
    };
    assert_eq!(code, expected, "{body}");
}

#[laravel::test(app = crate::app::testing)]
async fn devices_vouch_discovery_names_only_the_macs_agents_may_use(app: Application) {
    let f = device_fleet(&app).await;
    let now = Utc::now();
    for (name, ip, devices, agents) in [
        ("agents-off", "10.44.0.61", Some(true), Some(false)),
        ("agents-unset", "10.44.0.62", Some(true), None),
        ("simulators-off", "10.44.0.63", Some(false), Some(true)),
        ("offline", "10.44.0.64", Some(true), Some(true)),
    ] {
        mac(name, ip, devices, agents).await;
        assert!(db::access::add_grant("sabre", name, now).await.unwrap());
    }
    mac("ungranted", "10.44.0.65", Some(true), Some(true)).await;
    // Hub authority reaches every node as the host, and adds nothing for an Instance.
    let serving = crate::api::tests::SERVING_NODE;
    assert!(db::access::add_grant("sabre", serving, now).await.unwrap());
    let state = app.resolve::<AppState>().await;
    let report = serde_json::from_value(json!({
        "node": "mini", "observed_at": now, "roles": {}, "tools": {}, "settings": "",
        "reboot_required": false, "devices": {"ios": "ready", "android": "android_sdk_missing"},
    }))
    .unwrap();
    assert!(state.node_states.record(report, now));
    crate::presence::test_go_offline(&state, "offline", Utc::now()).await;

    let (status, answer) = send(&app, Method::GET, DEVICE_NODES, f.vouched(f.shop)).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(
        answer,
        json!({"data": {"nodes": [
            {"name": "mini", "platforms": {"ios": "ready", "android": "android_sdk_missing"}},
            {"name": "offline", "platforms": {"ios": "offline", "android": "offline"}},
        ]}})
    );
    // A caller that is no Instance gets no list here, whatever it may read elsewhere.
    let host = send(&app, Method::GET, DEVICE_NODES, Call::default()).await;
    assert_eq!(
        code(&host),
        (StatusCode::FORBIDDEN, "devices.agent_refused".into())
    );
}

#[laravel::test(app = crate::app::testing)]
async fn devices_vouch_signs_an_agent_token_for_the_host_address_only(app: Application) {
    use orbit_proto::remote_control::{DeviceScope, verify_device};

    let f = device_fleet(&app).await;
    let uri = token_of("mini", "agent");
    let (status, answer) = send(&app, Method::POST, &uri, f.vouched(f.shop)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(answer["data"]["url"], "http://10.44.0.9:3790");
    let public = app
        .resolve::<AppState>()
        .await
        .nats_keys
        .remote_control_public_key();
    let token = answer["data"]["token"].as_str().unwrap();
    let claims = verify_device(token, &public, "mini", Utc::now().timestamp()).unwrap();
    assert_eq!(claims.scope, DeviceScope::Agent);
    assert_eq!(
        (claims.node.as_str(), claims.wireguard_ip.as_str()),
        ("sabre", "10.44.0.10")
    );
    assert_eq!(claims.exp - claims.iat, 60);

    // An Instance gets no scope of a person, and the host gets none of an agent.
    for scope in ["read", "operate"] {
        refused(
            &send(
                &app,
                Method::POST,
                &token_of("mini", scope),
                f.vouched(f.shop),
            )
            .await,
        );
    }
    let host = send(&app, Method::POST, &uri, Call::default()).await;
    device_refused(
        &host,
        &orbit_hub_operations::node_devices_token::AGENT_REFUSED,
    );
    let operate = token_of("mini", "operate");
    let host = send(&app, Method::POST, &operate, Call::default()).await;
    assert_eq!(host.0, StatusCode::OK, "a person on the host keeps access");
}

/// Every operation asks again, so each change below ends access at the next one.
#[laravel::test(app = crate::app::testing)]
async fn devices_vouch_rechecks_the_grant_and_the_switches(app: Application) {
    use orbit_hub_operations::node_devices_token as token_op;
    use orbit_hub_shared_operations::NODE_ACCESS_REQUIRED;

    let f = device_fleet(&app).await;
    let ask = async |node: &str| {
        send(
            &app,
            Method::POST,
            &token_of(node, "agent"),
            f.vouched(f.shop),
        )
        .await
    };
    assert_eq!(ask("mini").await.0, StatusCode::OK);
    switches("mini", Some(true), Some(false)).await;
    device_refused(&ask("mini").await, &token_op::AGENTS_NOT_ALLOWED);
    switches("mini", Some(false), Some(true)).await;
    device_refused(&ask("mini").await, &token_op::UNAVAILABLE);
    switches("mini", Some(true), Some(true)).await;
    assert_eq!(ask("mini").await.0, StatusCode::OK);

    let now = Utc::now();
    let serving = crate::api::tests::SERVING_NODE;
    assert!(db::access::add_grant("sabre", serving, now).await.unwrap());
    assert!(db::access::remove_grant("sabre", "mini").await.unwrap());
    device_refused(&ask("mini").await, &NODE_ACCESS_REQUIRED);
    // Hub authority admits the host, so only the Instance's own check stands here. It does not tell the two apart.
    device_refused(&ask("no-such-mac").await, &NODE_ACCESS_REQUIRED);
    assert!(db::access::add_grant("sabre", "mini", now).await.unwrap());

    let state = app.resolve::<AppState>().await;
    crate::presence::test_go_offline(&state, "mini", Utc::now()).await;
    device_refused(&ask("mini").await, &token_op::OFFLINE);
}

#[laravel::test(app = crate::app::testing)]
async fn devices_vouch_refuses_an_instance_its_host_cannot_vouch_for(app: Application) {
    use db::instances::{self, power, status};

    let f = device_fleet(&app).await;
    let token = token_of("mini", "agent");
    let routes = [(Method::GET, DEVICE_NODES), (Method::POST, token.as_str())];
    let forged =
        orbit_ai_forwarder::node_proof(&nkeys::KeyPair::new_user(), &f.prefix, &f.wire).unwrap();
    for (method, uri) in &routes {
        for proof in [None, Some(forged.clone())] {
            let call = Call {
                instance: Some(f.shop.to_string()),
                proof,
                ..Call::default()
            };
            refused(&send(&app, method.clone(), uri, call).await);
        }
        // `secret` runs on `shark`.
        refused(&send(&app, method.clone(), uri, f.vouched(f.secret)).await);
    }

    // The Instance moves to another host, then back.
    let place = async |node: &str| {
        db::sql("UPDATE instances SET node = (SELECT id FROM nodes WHERE name = ?2) WHERE id = ?1")
            .unwrap()
            .bind(f.shop)
            .bind(node)
            .update()
            .await
            .unwrap();
    };
    place("shark").await;
    for (method, uri) in &routes {
        refused(&send(&app, method.clone(), uri, f.vouched(f.shop)).await);
    }
    place("sabre").await;
    for (method, uri) in &routes {
        let answer = send(&app, method.clone(), uri, f.vouched(f.shop)).await;
        assert_eq!(answer.0, StatusCode::OK);
    }
    instances::set_power(f.shop, power::ASLEEP, Utc::now())
        .await
        .unwrap();
    for (method, uri) in &routes {
        refused(&send(&app, method.clone(), uri, f.vouched(f.shop)).await);
    }
    instances::set_power(f.shop, power::AWAKE, Utc::now())
        .await
        .unwrap();
    instances::set_status(f.shop, status::DESTROYING, Utc::now())
        .await
        .unwrap();
    for (method, uri) in &routes {
        refused(&send(&app, method.clone(), uri, f.vouched(f.shop)).await);
    }
}

/// A Mac vouches for its VMs' annotations, not for devices. Its VMs do not use this route.
#[laravel::test(app = crate::app::testing)]
async fn devices_vouch_admits_a_linux_host_only(app: Application) {
    let f = device_fleet(&app).await;
    db::sql("DELETE FROM node_roles WHERE node = (SELECT id FROM nodes WHERE name = 'sabre')")
        .unwrap()
        .statement()
        .await
        .unwrap();
    db::node_settings::set_platform("sabre", "macos")
        .await
        .unwrap();
    let annotations = send(&app, Method::GET, T1, f.vouched(f.shop)).await;
    assert_eq!(annotations.0, StatusCode::OK, "{}", annotations.1);
    refused(&send(&app, Method::GET, DEVICE_NODES, f.vouched(f.shop)).await);
    let token = token_of("mini", "agent");
    refused(&send(&app, Method::POST, &token, f.vouched(f.shop)).await);
}
