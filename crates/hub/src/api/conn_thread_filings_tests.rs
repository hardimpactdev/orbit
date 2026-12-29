//! `conn:thread-filing:list`, `conn:thread-filing:put` and `conn:thread-filing:delete` on an Instance's Conn Server
//! (`env-inst`, on sabre) and a host Node's (`env-host`, on nick).

use std::net::{IpAddr, Ipv4Addr};

use axum::http::{Method, StatusCode};
use chrono::Utc;
use laravel::Application;
use serde_json::{Value, json};

use crate::api::tests::{HubRequests, SERVING_NODE, call, record_serving, state};
use crate::db::{self, conn as cdb, thread_filings as fdb};

const MAC: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 44, 0, 20));
const POLAR: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 44, 0, 21));
const NICK: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 44, 0, 6));

fn filings(environment: &str) -> String {
    format!("/api/v1/conn/environments/{environment}/thread-filings")
}

fn filing(environment: &str, thread: &str) -> String {
    format!("/api/v1/conn/environments/{environment}/thread-filings/{thread}")
}

async fn send(
    app: &Application,
    ip: IpAddr,
    method: Method,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut req = app.request(method, uri).with_ip(ip);
    if let Some(body) = body {
        req = req.json(&body);
    }
    let res = req.await;
    (
        res.status(),
        serde_json::from_str(&res.text()).unwrap_or(Value::Null),
    )
}

async fn file(
    app: &Application,
    ip: IpAddr,
    environment: &str,
    thread: &str,
    project: i64,
) -> (StatusCode, Value) {
    send(
        app,
        ip,
        Method::PUT,
        &filing(environment, thread),
        Some(json!({"project_id": project})),
    )
    .await
}

async fn project_id(slug: &str) -> i64 {
    db::projects::get_project(slug).await.unwrap().unwrap().id
}

/// The fleet: sabre serves Instance environment `env-inst` (Project `shop`), nick serves host environment `env-host`,
/// shark hosts Project `secret`, and Project `notes` is about nick. The operator `mac` holds grants to sabre and nick
/// only; `polar` holds none.
async fn fleet() {
    record_serving().await;
    let now = Utc::now();
    for (node, ip) in [
        ("sabre", "10.44.0.10"),
        ("shark", "10.44.0.11"),
        ("nick", "10.44.0.6"),
    ] {
        db::insert_node(node, ip, &[], now).await.unwrap();
        db::access::set_address(node, Some(ip)).await.unwrap();
    }
    for (node, ip) in [("mac", MAC), ("polar", POLAR)] {
        assert!(
            db::access::insert_operator_node(node, &ip.to_string(), "macos", now)
                .await
                .unwrap()
        );
    }
    for serving in ["sabre", "nick"] {
        assert!(db::access::add_grant("mac", serving, now).await.unwrap());
    }
    let shop = crate::api::tests::instance_on("sabre", "shop", "laravel-app", "active").await;
    cdb::reserve(shop, "sabre", "10.44.0.10", (3800, 3999), now)
        .await
        .unwrap()
        .unwrap();
    cdb::set_environment_id(shop, "env-inst", now)
        .await
        .unwrap();
    crate::api::tests::instance_on("shark", "secret", "laravel-app", "active").await;
    db::sql(
        "INSERT INTO projects (name, slug, code, type, source_access, node, created_at, updated_at)
         VALUES ('Notes', 'notes', 'NOT', 'generic', 'github_app', COALESCE((SELECT id FROM nodes WHERE name = 'nick'), 'nick'), ?1, ?1)",
    )
    .unwrap()
    .bind(db::ts(now))
    .statement()
    .await
    .unwrap();
    cdb::upsert_node_env(
        "nick",
        "env-host",
        "nick",
        "http://10.44.0.6:3773",
        "admin",
        None,
        None,
        now,
    )
    .await
    .unwrap();
}

/// What a filing must never change: Instances (their Project, node and branch), grants, Conn Server records and held
/// sessions.
async fn untouched_state() -> Vec<String> {
    let mut out = Vec::new();
    for query in [
        "SELECT group_concat(id || ':' || project_id || ':' || node || ':' || coalesce(branch, ''), ',') FROM instances",
        "SELECT group_concat(consumer || '>' || serving, ',') FROM node_access",
        "SELECT group_concat(instance_id || ':' || node || ':' || url || ':' || coalesce(environment_id, ''), ',') FROM conn_environments",
        "SELECT group_concat(node || ':' || environment_id, ',') FROM conn_node_environments",
        "SELECT count(*) || '/' || (SELECT count(*) FROM conn_node_held_sessions) FROM conn_held_sessions",
        "SELECT group_concat(id || ':' || slug || ':' || coalesce(node, ''), ',') FROM projects",
    ] {
        let row: Option<String> = db::sql(query).unwrap().scalar().await.unwrap();
        out.push(row.unwrap_or_default());
    }
    out
}

#[laravel::test(app = crate::app::testing)]
async fn thread_filing_files_moves_and_unfiles_per_environment(app: Application) {
    fleet().await;
    let before = untouched_state().await;
    let (shop, notes) = (project_id("shop").await, project_id("notes").await);

    // The same thread id in an Instance environment and a host environment are two filings.
    let (status, body) = file(&app, MAC, "env-inst", "t1", shop).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["environment_id"], "env-inst");
    assert_eq!(body["data"]["thread_id"], "t1");
    assert_eq!(body["data"]["project"], json!({"id": shop, "slug": "shop"}));
    let (status, body) = file(&app, MAC, "env-host", "t1", notes).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["data"]["project"],
        json!({"id": notes, "slug": "notes"})
    );

    let (status, body) = send(&app, MAC, Method::GET, &filings("env-inst"), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let listed = body["data"].as_array().unwrap();
    assert_eq!(listed.len(), 1, "{body}");
    assert_eq!(listed[0]["project"]["slug"], "shop");
    let (_, body) = send(&app, MAC, Method::GET, &filings("env-host"), None).await;
    assert_eq!(body["data"][0]["project"]["slug"], "notes", "{body}");

    // Moving replaces the filing in its own environment only.
    let (status, body) = file(&app, MAC, "env-inst", "t1", notes).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["project"]["slug"], "notes");
    assert_eq!(fdb::list("env-inst").await.unwrap().len(), 1);
    assert_eq!(
        fdb::get("env-host", "t1")
            .await
            .unwrap()
            .unwrap()
            .project
            .id,
        notes
    );

    // Unfiling is idempotent and leaves the other environment's filing.
    for removed in [true, false] {
        let (status, body) = send(&app, MAC, Method::DELETE, &filing("env-inst", "t1"), None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["data"]["removed"], removed);
    }
    assert!(fdb::get("env-inst", "t1").await.unwrap().is_none());
    assert!(fdb::get("env-host", "t1").await.unwrap().is_some());

    assert_eq!(untouched_state().await, before);
}

#[laravel::test(app = crate::app::testing)]
async fn thread_filing_refuses_callers_without_environment_or_project_access(app: Application) {
    fleet().await;
    let (shop, secret) = (project_id("shop").await, project_id("secret").await);
    file(&app, MAC, "env-inst", "t1", shop).await;

    // polar holds no grant to either serving node: no read, filing or unfiling.
    for environment in ["env-inst", "env-host"] {
        let (status, body) = send(&app, POLAR, Method::GET, &filings(environment), None).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["error"]["code"], "node_access.required");
        let (status, body) = file(&app, POLAR, environment, "t1", shop).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        let (status, body) = send(
            &app,
            POLAR,
            Method::DELETE,
            &filing(environment, "t1"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    }
    assert_eq!(
        fdb::get("env-inst", "t1")
            .await
            .unwrap()
            .unwrap()
            .project
            .id,
        shop
    );

    // mac reaches the environment but not Project secret, whose only Instance is on shark.
    let (status, body) = file(&app, MAC, "env-inst", "t1", secret).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"]["code"], "node_access.required");
    assert_eq!(
        fdb::get("env-inst", "t1")
            .await
            .unwrap()
            .unwrap()
            .project
            .id,
        shop
    );
    // A Project that does not exist looks the same to a caller without Hub authority.
    let (status, body) = file(&app, MAC, "env-inst", "t1", 9999).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    // The serving host itself is nick: a host environment's own node reaches it without a grant.
    let (status, body) = send(&app, NICK, Method::GET, &filings("env-host"), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // A thread whose old Project became unreachable can still move out of it and be unfiled.
    db::access::add_grant("mac", "shark", Utc::now())
        .await
        .unwrap();
    let (status, body) = file(&app, MAC, "env-inst", "t2", secret).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    db::access::remove_grant("mac", "shark").await.unwrap();
    let (status, body) = file(&app, MAC, "env-inst", "t2", shop).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = send(&app, MAC, Method::DELETE, &filing("env-inst", "t2"), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["removed"], true);
}

#[laravel::test(app = crate::app::testing)]
async fn thread_filing_refuses_a_nonexistent_environment_for_every_caller(app: Application) {
    fleet().await;
    let s = state(&app).await;
    let shop = project_id("shop").await;
    // The serving host has Hub authority; the environment still does not exist.
    for (method, uri, body) in [
        (Method::GET, filings("env-none"), None),
        (
            Method::PUT,
            filing("env-none", "t1"),
            Some(json!({"project_id": shop})),
        ),
        (Method::DELETE, filing("env-none", "t1"), None),
    ] {
        let (status, reply) = call(&s, method.clone(), &uri, body.clone()).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{method} {uri}: {reply}");
        let (status, reply) = send(&app, MAC, method.clone(), &uri, body).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {uri}: {reply}");
    }
    let rows: Option<i64> = db::sql("SELECT count(*) FROM project_thread_filings")
        .unwrap()
        .scalar()
        .await
        .unwrap();
    assert_eq!(rows, Some(0));
    assert!(db::get_node(SERVING_NODE).await.unwrap().is_some());
}

#[laravel::test(app = crate::app::testing)]
async fn thread_filing_follows_a_project_rename_and_its_deletion(app: Application) {
    fleet().await;
    let notes = project_id("notes").await;
    file(&app, MAC, "env-inst", "t1", notes).await;
    file(&app, MAC, "env-host", "t1", notes).await;

    db::sql("UPDATE projects SET slug = 'journal' WHERE id = ?1")
        .unwrap()
        .bind(notes)
        .update()
        .await
        .unwrap();
    let (_, body) = send(&app, MAC, Method::GET, &filings("env-host"), None).await;
    assert_eq!(
        body["data"][0]["project"],
        json!({"id": notes, "slug": "journal"})
    );
    let (status, body) = file(&app, MAC, "env-inst", "t1", notes).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["project"]["slug"], "journal");

    db::projects::delete_project(notes).await.unwrap();
    for environment in ["env-inst", "env-host"] {
        let (status, body) = send(&app, MAC, Method::GET, &filings(environment), None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["data"], json!([]), "{environment}");
    }
}

#[laravel::test(app = crate::app::testing)]
async fn thread_filing_rows_go_with_their_environment(app: Application) {
    fleet().await;
    let s = state(&app).await;
    let shop = project_id("shop").await;
    file(&app, MAC, "env-inst", "t1", shop).await;
    file(&app, MAC, "env-host", "t1", shop).await;

    // A forced unregistration (Hub authority) drops the host environment's filings and nothing else.
    let (status, body) = call(
        &s,
        Method::DELETE,
        "/api/v1/conn/environments/env-host",
        Some(json!({"force": true})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["removed"], true);
    assert!(fdb::list("env-host").await.unwrap().is_empty());
    assert_eq!(fdb::list("env-inst").await.unwrap().len(), 1);

    // A host server re-registered under a new id is another environment: no filing carries over.
    cdb::upsert_node_env(
        "nick",
        "env-host",
        "nick",
        "http://10.44.0.6:3773",
        "admin",
        None,
        None,
        Utc::now(),
    )
    .await
    .unwrap();
    fdb::put("env-host", "t1", shop, Utc::now()).await.unwrap();
    cdb::upsert_node_env(
        "nick",
        "env-host-2",
        "nick",
        "http://10.44.0.6:3773",
        "admin",
        None,
        None,
        Utc::now(),
    )
    .await
    .unwrap();
    assert!(fdb::list("env-host").await.unwrap().is_empty());

    // Destroying the Instance record drops its Conn Server and with it the Instance environment's filings.
    db::sql("DELETE FROM conn_environments WHERE environment_id = 'env-inst'")
        .unwrap()
        .statement()
        .await
        .unwrap();
    assert!(fdb::list("env-inst").await.unwrap().is_empty());
}
