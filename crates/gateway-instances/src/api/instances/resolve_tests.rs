//! `instance:resolve` over HTTP against the Instance routes and an in-memory database: the one safe match, every
//! refusal, the resolved Instance's own access rule, and no side effects. Only HTTP and records, so the same file runs
//! against a tree without the operation. The admission middleware, MCP and Activity are proven
//! through the Gateway's full router in `orbit-gateway` (`resolve_tests.rs`).

use axum::http::{Method, StatusCode};
use chrono::Utc;
use laravel::Application;
use serde_json::{Value, json};

use crate::api::tests::{GatewayRequests, call, instance_on, operation_count, state};
use crate::db::{
    self,
    instances::{self as idb, power, status},
    routes::{self as rdb, NewRoute},
};

const PEER_IP: [u8; 4] = [10, 44, 0, 21];
const PEER: &str = "peer";

fn uri(domain: &str) -> String {
    format!("/api/v1/instances/resolve?domain={domain}")
}

async fn get(app: &Application, uri: &str, ip: Option<[u8; 4]>) -> (StatusCode, Value) {
    let mut request = app.get(uri);
    if let Some(ip) = ip {
        request = request.with_ip(ip);
    }
    let response = request.await;
    let text = response.text();
    (
        response.status(),
        serde_json::from_str(&text).unwrap_or_else(|_| panic!("JSON body: {text}")),
    )
}

/// An Instance's Route, made `status`. `upstream` makes it a custom proxy.
async fn route_to(
    domain: &str,
    node: &str,
    instance: Option<i64>,
    upstream: Option<&str>,
    state: &str,
) -> i64 {
    let id = rdb::insert(
        &NewRoute {
            domain: domain.into(),
            publication: "private".into(),
            node: node.into(),
            instance_id: instance,
            web_root: None,
            upstream: upstream.map(str::to_owned),
        },
        Utc::now(),
    )
    .await
    .unwrap()
    .unwrap();
    rdb::set_status(id, state, Utc::now()).await.unwrap();
    id
}

async fn fleet() {
    orbit_gateway_test_support::record_serving().await;
    for (node, host) in [
        ("dev", "10.0.0.9"),
        ("work", "10.0.0.10"),
        ("other", "10.0.0.11"),
    ] {
        db::insert_node(node, host, &["app-dev".into()], Utc::now())
            .await
            .unwrap();
    }
}

/// An active `laravel-app` Instance on `dev` served by `domain`.
async fn served_instance(slug: &str, domain: &str) -> i64 {
    let id = instance_on("dev", slug, "laravel-app", status::ACTIVE).await;
    route_to(domain, "dev", Some(id), None, "active").await;
    id
}

async fn peer(grants: &[&str]) {
    assert!(
        db::access::insert_operator_node(PEER, "10.44.0.21", "macos", Utc::now())
            .await
            .unwrap()
    );
    for grant in grants {
        assert!(
            db::access::add_grant(PEER, grant, Utc::now())
                .await
                .unwrap()
        );
    }
}

fn found(body: &Value) {
    assert_eq!(body["error"]["code"], "not_found", "{body}");
}

/// The answer Conn Desktop's toolbar reads, as plain JSON: `data.instance_id` and nothing else.
#[laravel::test(app = crate::app::testing)]
async fn an_active_route_resolves_to_only_its_instance_id(app: Application) {
    fleet().await;
    let id = served_instance("ludix", "ludix.test").await;
    for asked in ["ludix.test", "LUDIX.Test", "%20ludix.test%20"] {
        let (code, body) = get(&app, &uri(asked), None).await;
        assert_eq!(code, StatusCode::OK, "{asked}: {body}");
        assert_eq!(body, json!({"data": {"instance_id": id}}), "{asked}");
    }
    // Exactly the host: no parent, suffix, child or Instance-name guess.
    for miss in [
        "test.ludix",
        "ludix.test.other",
        "www.ludix.test",
        "ludix.tes",
        "default.ludix.test",
    ] {
        let (code, body) = get(&app, &uri(miss), None).await;
        assert_eq!(code, StatusCode::NOT_FOUND, "{miss}: {body}");
        found(&body);
    }
}

/// The Route decides: a Route renamed away from the Instance's create domain resolves by its new name only.
#[laravel::test(app = crate::app::testing)]
async fn an_explicit_alternate_binding_resolves_and_the_instance_domain_alone_never_does(
    app: Application,
) {
    fleet().await;
    let id = served_instance("treadmill", "treadmill-website.test").await;
    db::sql("UPDATE instances SET domain = 'treadmill.test' WHERE id = ?1")
        .unwrap()
        .bind(id)
        .update()
        .await
        .unwrap();
    let (code, body) = get(&app, &uri("treadmill-website.test"), None).await;
    assert_eq!(
        (code, body),
        (StatusCode::OK, json!({"data": {"instance_id": id}}))
    );
    let (code, body) = get(&app, &uri("treadmill.test"), None).await;
    assert_eq!(code, StatusCode::NOT_FOUND, "{body}");
}

/// The lookup reads the Route by its domain, not a page of a list: the oldest of many Routes resolves.
#[laravel::test(app = crate::app::testing)]
async fn a_route_beyond_the_first_list_page_resolves(app: Application) {
    fleet().await;
    let first = served_instance("first", "first.test").await;
    for n in 0..120 {
        let other = rdb::insert(
            &NewRoute {
                domain: format!("filler-{n}.test"),
                publication: "private".into(),
                node: "dev".into(),
                instance_id: None,
                web_root: None,
                upstream: Some("http://10.0.0.9:9000".into()),
            },
            Utc::now(),
        )
        .await
        .unwrap();
        assert!(other.is_some());
    }
    let (code, body) = get(&app, &uri("first.test"), None).await;
    assert_eq!(
        (code, body),
        (StatusCode::OK, json!({"data": {"instance_id": first}}))
    );
}

/// A sleeping Instance answers with its ID and stays asleep: no Operation, no Instance or Route write.
#[laravel::test(app = crate::app::testing)]
async fn a_sleeping_instance_resolves_and_stays_asleep(app: Application) {
    fleet().await;
    let id = served_instance("nap", "nap.test").await;
    idb::set_power(id, power::ASLEEP, Utc::now()).await.unwrap();
    let before_instance = idb::get(id).await.unwrap().unwrap();
    let before_route = rdb::by_domain("nap.test").await.unwrap().unwrap();
    let before_ops = operation_count().await;
    let (code, body) = get(&app, &uri("nap.test"), None).await;
    assert_eq!(
        (code, body),
        (StatusCode::OK, json!({"data": {"instance_id": id}}))
    );
    let after = idb::get(id).await.unwrap().unwrap();
    assert_eq!(after.power, power::ASLEEP);
    assert_eq!(after, before_instance, "the Instance is unchanged");
    assert_eq!(
        rdb::by_domain("nap.test").await.unwrap().unwrap(),
        before_route
    );
    assert_eq!(operation_count().await, before_ops, "no Operation started");
}

/// Every unsafe match answers the same 404 as no match.
#[laravel::test(app = crate::app::testing)]
async fn unsafe_matches_answer_the_same_not_found(app: Application) {
    fleet().await;
    let mut cases = Vec::new();
    for state in ["pending", "failed", "removing"] {
        let id = instance_on("dev", &format!("r{state}"), "laravel-app", status::ACTIVE).await;
        route_to(&format!("route-{state}.test"), "dev", Some(id), None, state).await;
        cases.push(format!("route-{state}.test"));
    }
    for state in [status::CREATING, status::FAILED, status::DESTROYING] {
        let id = instance_on("dev", &format!("i{state}"), "laravel-app", state).await;
        route_to(
            &format!("instance-{state}.test"),
            "dev",
            Some(id),
            None,
            "active",
        )
        .await;
        cases.push(format!("instance-{state}.test"));
    }
    // A custom proxy, and a Route naming an Instance but forwarding to its own upstream.
    route_to(
        "proxy.test",
        "dev",
        None,
        Some("http://10.0.0.9:9000"),
        "active",
    )
    .await;
    let upstream = instance_on("dev", "upstream", "laravel-app", status::ACTIVE).await;
    route_to(
        "upstream.test",
        "dev",
        Some(upstream),
        Some("http://10.0.0.9:9000"),
        "active",
    )
    .await;
    // A Route on another node than its Instance.
    let moved = instance_on("dev", "moved", "laravel-app", status::ACTIVE).await;
    route_to("moved.test", "other", Some(moved), None, "active").await;
    // A Project that serves no web pages.
    let package = instance_on("dev", "package", "laravel-package", status::ACTIVE).await;
    route_to("package.test", "dev", Some(package), None, "active").await;
    cases.extend(
        [
            "proxy.test",
            "upstream.test",
            "moved.test",
            "package.test",
            "absent.test",
        ]
        .map(String::from),
    );
    let (_, absent) = get(&app, &uri("absent.test"), None).await;
    for case in &cases {
        let (code, body) = get(&app, &uri(case), None).await;
        assert_eq!(code, StatusCode::NOT_FOUND, "{case}: {body}");
        assert_eq!(body, absent, "{case}: the same reply as no match");
        assert!(
            !body.to_string().contains(case.as_str()),
            "{case}: the reply names no host"
        );
    }
    assert_eq!(operation_count().await, 0);
}

/// Malformed input is `422 validation.failed`, and the refusal never repeats the host.
#[laravel::test(app = crate::app::testing)]
async fn malformed_input_is_refused_without_echoing_it(app: Application) {
    fleet().await;
    for bad in [
        "/api/v1/instances/resolve",
        "/api/v1/instances/resolve?domain=",
        "/api/v1/instances/resolve?domain=secret-host",
        "/api/v1/instances/resolve?domain=https%3A%2F%2Fsecret-host.test",
        "/api/v1/instances/resolve?domain=secret-host.test%3A8080",
        "/api/v1/instances/resolve?domain=a.test&domain=secret-host.test",
        "/api/v1/instances/resolve?domain=%2A.secret-host.test",
    ] {
        let (code, body) = get(&app, bad, None).await;
        assert_eq!(code, StatusCode::UNPROCESSABLE_ENTITY, "{bad}: {body}");
        assert_eq!(body["error"]["code"], "validation.failed", "{bad}");
        assert!(
            body["error"]["details"]["domain"].is_array(),
            "{bad}: {body}"
        );
        assert!(!body.to_string().contains("secret-host"), "{bad}: {body}");
    }
}

/// The resolved Instance's own scope decides, on every read: a grant to its node, and to its worker node when it has
/// one. An unrelated grant never helps, and a revoked grant ends the answer at the next read.
#[laravel::test(app = crate::app::testing)]
async fn access_follows_the_resolved_instances_nodes_now(app: Application) {
    fleet().await;
    let web = served_instance("web", "web.test").await;
    let split = served_instance("split", "split.test").await;
    idb::set_worker_node(split, Some("work"), Utc::now())
        .await
        .unwrap();
    peer(&["other", "dev"]).await;

    let (code, body) = get(&app, &uri("web.test"), Some(PEER_IP)).await;
    assert_eq!(
        (code, body),
        (StatusCode::OK, json!({"data": {"instance_id": web}}))
    );
    // No grant to the split Instance's worker node: denied, alike to no match.
    let (code, denied) = get(&app, &uri("split.test"), Some(PEER_IP)).await;
    assert_eq!(code, StatusCode::NOT_FOUND, "{denied}");
    let (_, absent) = get(&app, &uri("absent.test"), Some(PEER_IP)).await;
    assert_eq!(denied, absent);
    db::access::add_grant(PEER, "work", Utc::now())
        .await
        .unwrap();
    let (code, body) = get(&app, &uri("split.test"), Some(PEER_IP)).await;
    assert_eq!(
        (code, body),
        (StatusCode::OK, json!({"data": {"instance_id": split}}))
    );

    // The grant to the web node ends while the unrelated grant to `other` remains.
    assert!(db::access::remove_grant(PEER, "dev").await.unwrap());
    for host in ["web.test", "split.test"] {
        let (code, body) = get(&app, &uri(host), Some(PEER_IP)).await;
        assert_eq!(code, StatusCode::NOT_FOUND, "{host}: {body}");
        assert_eq!(body, absent, "{host}");
    }
    assert_eq!(operation_count().await, 0);
}

/// The literal path never reaches `instance:show`, and numeric Instance reads are unchanged.
#[laravel::test(app = crate::app::testing)]
async fn numeric_instance_show_is_unchanged(app: Application) {
    fleet().await;
    let id = served_instance("shown", "shown.test").await;
    let s = state(&app).await;
    let (code, body) = call(&s, Method::GET, &format!("/api/v1/instances/{id}"), None).await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["id"], id);
    assert_eq!(body["data"]["project"], "shown");
    let (code, body) = call(&s, Method::GET, "/api/v1/instances/999999", None).await;
    assert_eq!(code, StatusCode::NOT_FOUND, "{body}");
    // Without `domain` the literal path is a validation refusal, not a show of an Instance named `resolve`.
    let (code, body) = call(&s, Method::GET, "/api/v1/instances/resolve", None).await;
    assert_eq!(code, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
}
