//! `annotation:create`, `annotation:list`, `annotation:claim`, `annotation:complete`, `annotation:release`,
//! `annotation:update`, `annotation:reassign` and `annotation:delete` through the real router: an Instance environment `env-inst` (served by sabre) and a host environment `env-host` (served by nick),
//! with Project `shop` (on sabre) declaring `shop.example.com` and Project `secret` (on shark) declaring
//! `secret.example.com`. The operator `mac` holds grants to sabre and nick only; `polar` holds none.

use std::net::{IpAddr, Ipv4Addr};

use axum::http::{Method, StatusCode};
use chrono::Utc;
use laravel::Application;
use serde_json::{Value, json};

use crate::api::tests::{HubRequests, record_serving};
use crate::db::{self, conn as cdb, projects::ProjectTarget};

pub(super) const MAC: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 44, 0, 20));
pub(super) const POLAR: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 44, 0, 21));

async fn send(
    app: &Application,
    ip: IpAddr,
    method: Method,
    uri: &str,
    key: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut req = app.request(method, uri).with_ip(ip);
    if let Some(key) = key {
        req = req.header("idempotency-key", key);
    }
    if let Some(body) = body {
        req = req.json(&body);
    }
    let res = req.await;
    (
        res.status(),
        serde_json::from_str(&res.text()).unwrap_or(Value::Null),
    )
}

/// An intake body for `thread` of `env-inst`, captured in `env-inst`.
pub(super) fn capture(thread: &str, capture_id: &str, comment: &str, host: &str) -> Value {
    json!({
        "environment_id": "env-inst",
        "thread_id": thread,
        "capture": {
            "environment_id": "env-inst",
            "capture_id": capture_id,
            "comment": comment,
            "details": {"url": format!("https://{host}/cart"), "selector": "#pay"},
        },
        "target": {"surface": "chrome", "origin": format!("https://{host}")},
    })
}

pub(super) async fn create(
    app: &Application,
    key: Option<&str>,
    body: Value,
) -> (StatusCode, Value) {
    send(
        app,
        MAC,
        Method::POST,
        "/api/v1/annotations",
        key,
        Some(body),
    )
    .await
}

pub(super) async fn list(app: &Application, ip: IpAddr, query: &str) -> (StatusCode, Value) {
    send(
        app,
        ip,
        Method::GET,
        &format!("/api/v1/annotations?{query}"),
        None,
        None,
    )
    .await
}

async fn claim(app: &Application, id: &Value, body: Value) -> (StatusCode, Value) {
    send(
        app,
        MAC,
        Method::POST,
        &format!("/api/v1/annotations/{id}/claim"),
        None,
        Some(body),
    )
    .await
}

/// `POST /annotations/{id}/{action}` for `claim`, `complete` or `release`, as `mac`.
async fn act(app: &Application, id: &Value, action: &str, body: Value) -> (StatusCode, Value) {
    send(
        app,
        MAC,
        Method::POST,
        &format!("/api/v1/annotations/{id}/{action}"),
        None,
        Some(body),
    )
    .await
}

async fn patch(app: &Application, id: &Value, body: Value) -> (StatusCode, Value) {
    send(
        app,
        MAC,
        Method::PATCH,
        &format!("/api/v1/annotations/{id}"),
        None,
        Some(body),
    )
    .await
}

async fn reassign(app: &Application, id: &Value, body: Value) -> (StatusCode, Value) {
    send(
        app,
        MAC,
        Method::POST,
        &format!("/api/v1/annotations/{id}/reassign"),
        None,
        Some(body),
    )
    .await
}

pub(super) async fn remove(app: &Application, id: &Value, thread: &str) -> (StatusCode, Value) {
    let uri = format!("/api/v1/annotations/{id}?environment_id=env-inst&thread_id={thread}");
    send(app, MAC, Method::DELETE, &uri, None, None).await
}

pub(super) async fn project_id(slug: &str) -> i64 {
    db::projects::get_project(slug).await.unwrap().unwrap().id
}

pub(super) async fn fleet() {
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
    for (slug, domain) in [
        ("shop", "shop.example.com"),
        ("secret", "secret.example.com"),
    ] {
        db::projects::set_project_targets(
            project_id(slug).await,
            ProjectTarget::ExternalDomain,
            &[domain.to_owned()],
        )
        .await
        .unwrap();
    }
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

async fn count(table: &'static str) -> i64 {
    let query = match table {
        "annotations" => "SELECT count(*) FROM annotations",
        "annotation_tombstones" => "SELECT count(*) FROM annotation_tombstones",
        _ => "SELECT count(*) FROM annotation_requests",
    };
    db::sql(query).unwrap().scalar().await.unwrap().unwrap()
}

#[laravel::test(app = crate::app::testing)]
async fn intake_resolves_its_target_numbers_and_replays_once(app: Application) {
    fleet().await;
    let shop = project_id("shop").await;
    let registered: Vec<_> = crate::api::catalogue()
        .iter()
        .filter(|op| op.name.starts_with("annotation:") && op.name != "annotation:resolve-target")
        .map(|op| (op.name, op.method.as_str(), op.path.as_str(), op.tool))
        .collect();
    assert_eq!(
        registered,
        [
            ("annotation:create", "POST", "/api/v1/annotations", false),
            ("annotation:list", "GET", "/api/v1/annotations", false),
            (
                "annotation:claim",
                "POST",
                "/api/v1/annotations/{annotation}/claim",
                false
            ),
            (
                "annotation:complete",
                "POST",
                "/api/v1/annotations/{annotation}/complete",
                false
            ),
            (
                "annotation:release",
                "POST",
                "/api/v1/annotations/{annotation}/release",
                false
            ),
            (
                "annotation:update",
                "PATCH",
                "/api/v1/annotations/{annotation}",
                false
            ),
            (
                "annotation:reassign",
                "POST",
                "/api/v1/annotations/{annotation}/reassign",
                false
            ),
            (
                "annotation:delete",
                "DELETE",
                "/api/v1/annotations/{annotation}",
                false
            ),
            (
                "annotation:screenshot:upload",
                "PUT",
                "/api/v1/annotations/{annotation}/screenshot",
                false
            ),
            (
                "annotation:screenshot:download",
                "GET",
                "/api/v1/annotations/{annotation}/screenshot",
                false
            ),
        ]
    );

    let body = capture("t1", "cap-1", "Pay button overlaps", "shop.example.com");
    let (status, first) = create(&app, Some("k-1"), body.clone()).await;
    assert_eq!(status, StatusCode::CREATED, "{first}");
    let a = &first["data"];
    assert_eq!(
        (a["project_id"].as_i64(), a["instance_id"].clone()),
        (Some(shop), Value::Null)
    );
    assert_eq!(
        (a["number"].as_i64(), a["revision"].as_i64()),
        (Some(1), Some(1))
    );
    assert_eq!(a["status"], "todo");
    assert_eq!(
        a["owner"],
        json!({"environment_id": "env-inst", "thread_id": "t1"})
    );
    assert_eq!(a["created_by"], "mac");
    assert_eq!(
        a["capture"],
        json!({"environment_id": "env-inst", "capture_id": "cap-1", "surface": "chrome",
               "origin": "https://shop.example.com",
               "details": {"url": "https://shop.example.com/cart", "selector": "#pay"}})
    );
    assert!(a["claim"].is_null());

    // The same key and request, or the same capture under another key, replay the row as it is now.
    for key in [Some("k-1"), Some("k-2"), None] {
        let (status, again) = create(&app, key, body.clone()).await;
        assert_eq!(status, StatusCode::OK, "{again}");
        assert_eq!(again["meta"]["replayed"], true);
        assert_eq!(again["data"], first["data"]);
    }
    // The same key for another request, and the same capture ID with other content, are conflicts.
    let other = capture("t1", "cap-2", "Another", "shop.example.com");
    let (status, refused) = create(&app, Some("k-1"), other.clone()).await;
    assert_eq!(
        (status, &refused["error"]["code"]),
        (
            StatusCode::CONFLICT,
            &json!("annotation.idempotency_conflict")
        )
    );
    let changed = capture("t1", "cap-1", "Edited", "shop.example.com");
    let (status, refused) = create(&app, Some("k-3"), changed).await;
    assert_eq!(
        (status, &refused["error"]["code"]),
        (StatusCode::CONFLICT, &json!("annotation.capture_conflict"))
    );

    // The destination is the resolver's: a raw Project ID is refused, an unreachable or unknown target is refused
    // with the resolver's outcome alone, and no refusal uses up a number.
    let mut raw = other.clone();
    raw["target_project_id"] = json!(shop);
    let (status, refused) = create(&app, None, raw).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
    for (host, outcome) in [
        ("secret.example.com", "unauthorized"),
        ("nowhere.example.com", "unresolved"),
    ] {
        let (status, refused) = create(&app, None, capture("t1", "cap-9", "x", host)).await;
        assert_eq!(status, StatusCode::CONFLICT, "{refused}");
        assert_eq!(refused["error"]["code"], "annotation.target_unavailable");
        assert_eq!(refused["error"]["details"], json!({"outcome": outcome}));
        assert!(
            !refused
                .to_string()
                .contains(&project_id("secret").await.to_string())
        );
    }
    let mut stale = other.clone();
    stale["target"]["expected_target"] = json!({"project_id": shop + 100});
    let (_, refused) = create(&app, None, stale).await;
    assert_eq!(refused["error"]["details"], json!({"outcome": "stale"}));
    let (status, second) = create(&app, Some("k-4"), other).await;
    assert_eq!(status, StatusCode::CREATED, "{second}");
    assert_eq!(second["data"]["number"], 2);
    assert_eq!(
        (
            count("annotations").await,
            count("annotation_requests").await
        ),
        (2, 3)
    );

    // A caller without the environment's access, an unknown environment, and a bad key, refuse before the store.
    let (status, _) = send(
        &app,
        POLAR,
        Method::POST,
        "/api/v1/annotations",
        None,
        Some(body.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let mut unknown = body.clone();
    unknown["environment_id"] = json!("env-none");
    let (status, refused) = create(&app, None, unknown).await;
    assert_eq!(
        (status, &refused["error"]["code"]),
        (StatusCode::NOT_FOUND, &json!("not_found"))
    );
    let (status, _) = create(&app, Some("bad key"), body).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[laravel::test(app = crate::app::testing)]
async fn sibling_threads_never_see_each_others_annotations(app: Application) {
    fleet().await;
    let (_, mine) = create(
        &app,
        None,
        capture("t1", "cap-1", "One", "shop.example.com"),
    )
    .await;
    create(
        &app,
        None,
        capture("t1", "cap-2", "Two", "shop.example.com"),
    )
    .await;
    let (_, theirs) = create(
        &app,
        None,
        capture("t2", "cap-3", "Three", "shop.example.com"),
    )
    .await;
    let id = &mine["data"]["id"];

    let (status, listed) = list(&app, MAC, "environment_id=env-inst&thread_id=t1").await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    let numbers: Vec<_> = listed["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["number"].clone())
        .collect();
    assert_eq!(numbers, [json!(1), json!(2)]);
    let (_, listed) = list(&app, MAC, "environment_id=env-inst&thread_id=t2").await;
    assert_eq!(listed["data"].as_array().unwrap().len(), 1);
    assert_eq!(listed["data"][0]["id"], theirs["data"]["id"]);
    let (_, listed) = list(&app, MAC, "environment_id=env-host&thread_id=t1").await;
    assert_eq!(listed["data"], json!([]));
    let (_, listed) = list(
        &app,
        MAC,
        "environment_id=env-inst&thread_id=t1&status=in_progress",
    )
    .await;
    assert_eq!(listed["data"], json!([]));

    // t2 acting on t1's annotation is refused exactly as a missing one, with the same body shape.
    let owner = json!({"environment_id": "env-inst", "thread_id": "t2"});
    let (status, sibling) = claim(&app, id, owner.clone()).await;
    let (missing_status, missing) = claim(&app, &json!(9999), owner.clone()).await;
    assert_eq!(
        (status, missing_status),
        (StatusCode::NOT_FOUND, StatusCode::NOT_FOUND)
    );
    assert_eq!(sibling["error"]["code"], missing["error"]["code"]);
    assert!(sibling["error"].get("details").is_none(), "{sibling}");
    let mut moving = owner.clone();
    moving["expected_revision"] = json!(1);
    moving["to"] = owner.clone();
    let (status, _) = reassign(&app, id, moving).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = remove(&app, id, "t2").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    // Sending t1's capture for t2 names no row: it says only that another thread holds it.
    let (status, moved) = create(
        &app,
        None,
        capture("t2", "cap-1", "One", "shop.example.com"),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{moved}");
    assert_eq!(moved["error"]["code"], "annotation.capture_moved");
    assert!(
        moved.get("data").is_none() && moved["error"].get("details").is_none(),
        "{moved}"
    );

    // No environment access, an unknown environment, and a malformed query.
    let (status, _) = list(&app, POLAR, "environment_id=env-inst&thread_id=t1").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = list(&app, MAC, "environment_id=env-none&thread_id=t1").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    for query in [
        "thread_id=t1",
        "environment_id=env-inst&thread_id=t1&status=open",
        "environment_id=env-inst&thread_id=t1&owner=x",
    ] {
        let (status, _) = list(&app, MAC, query).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{query}");
    }
    // A Project the caller no longer reaches drops out of the list and refuses a claim.
    let secret = project_id("secret").await;
    db::sql("UPDATE annotations SET project_id = ?1 WHERE id = ?2")
        .unwrap()
        .bind(secret)
        .bind(id.as_i64().unwrap())
        .statement()
        .await
        .unwrap();
    let (_, listed) = list(&app, MAC, "environment_id=env-inst&thread_id=t1").await;
    assert_eq!(listed["data"].as_array().unwrap().len(), 1);
    let (status, refused) = claim(
        &app,
        id,
        json!({"environment_id": "env-inst", "thread_id": "t1"}),
    )
    .await;
    assert_eq!(
        (status, &refused["error"]["code"]),
        (StatusCode::FORBIDDEN, &json!("node_access.required"))
    );
    let (status, _) = list(
        &app,
        MAC,
        &format!("environment_id=env-inst&thread_id=t1&project_id={secret}"),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[laravel::test(app = crate::app::testing)]
async fn claim_is_atomic_and_reassignment_is_revision_fenced(app: Application) {
    fleet().await;
    let (_, created) = create(
        &app,
        None,
        capture("t1", "cap-1", "One", "shop.example.com"),
    )
    .await;
    let a = created["data"].clone();
    let id = &a["id"];
    let owner = json!({"environment_id": "env-inst", "thread_id": "t1"});

    let mut by = owner.clone();
    by["claimant_thread_id"] = json!("agent-1");
    let (status, claimed) = claim(&app, id, by.clone()).await;
    assert_eq!(status, StatusCode::OK, "{claimed}");
    assert_eq!(claimed["data"]["status"], "in_progress");
    assert_eq!(claimed["data"]["claim"]["thread_id"], "agent-1");
    assert_eq!(claimed["data"]["revision"], 2);
    // The holder's retry answers unchanged; another claimant learns only that someone holds it.
    let (status, again) = claim(&app, id, by).await;
    assert_eq!((status, &again["data"]), (StatusCode::OK, &claimed["data"]));
    let (status, refused) = claim(&app, id, owner.clone()).await;
    assert_eq!(
        (status, &refused["error"]["code"]),
        (StatusCode::CONFLICT, &json!("annotation.claimed"))
    );
    assert!(!refused.to_string().contains("agent-1"), "{refused}");

    // A stale revision moves nothing and answers the current one.
    let to = json!({"environment_id": "env-host", "thread_id": "h1"});
    let mut stale = owner.clone();
    stale["expected_revision"] = json!(1);
    stale["to"] = to.clone();
    let (status, refused) = reassign(&app, id, stale).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["error"]["code"], "annotation.revision_conflict");
    assert_eq!(refused["error"]["details"]["current_revision"], 2);
    // An unknown destination environment is refused before anything moves.
    let mut nowhere = owner.clone();
    nowhere["expected_revision"] = json!(2);
    nowhere["to"] = json!({"environment_id": "env-none", "thread_id": "h1"});
    let (status, _) = reassign(&app, id, nowhere).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let mut current = owner.clone();
    current["expected_revision"] = json!(2);
    current["to"] = to.clone();
    let (status, moved) = reassign(&app, id, current.clone()).await;
    assert_eq!(status, StatusCode::OK, "{moved}");
    let m = &moved["data"];
    assert_eq!(m["owner"], to);
    assert_eq!(
        (
            m["status"].clone(),
            m["claim"].clone(),
            m["revision"].clone()
        ),
        (json!("todo"), Value::Null, json!(3))
    );
    for kept in [
        "id",
        "project_id",
        "number",
        "capture",
        "created_by",
        "created_at",
        "comment",
    ] {
        assert_eq!(m[kept], a[kept], "{kept}");
    }
    let (_, old) = list(&app, MAC, "environment_id=env-inst&thread_id=t1").await;
    assert_eq!(old["data"], json!([]));
    let (_, new) = list(&app, MAC, "environment_id=env-host&thread_id=h1").await;
    assert_eq!(new["data"][0]["id"], *id);
    // The old owner's retry no longer finds it.
    let (status, _) = reassign(&app, id, current).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[laravel::test(app = crate::app::testing)]
async fn removal_keeps_a_tombstone_and_never_reuses_a_number(app: Application) {
    fleet().await;
    let body = capture("t1", "cap-1", "One", "shop.example.com");
    let (_, created) = create(&app, None, body.clone()).await;
    let id = &created["data"]["id"];
    for removed in [true, false] {
        let (status, answer) = remove(&app, id, "t1").await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        assert_eq!(answer["data"]["removed"], removed);
    }
    assert_eq!(
        (
            count("annotations").await,
            count("annotation_tombstones").await
        ),
        (0, 1)
    );
    let (status, refused) = create(&app, None, body).await;
    assert_eq!(
        (status, &refused["error"]["code"]),
        (StatusCode::CONFLICT, &json!("annotation.capture_removed"))
    );
    let (_, next) = create(
        &app,
        None,
        capture("t1", "cap-2", "Two", "shop.example.com"),
    )
    .await;
    assert_eq!(next["data"]["number"], 2);
    assert!(next["data"]["id"].as_i64() > id.as_i64());
    let (status, _) = remove(&app, &json!("nope"), "t1").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[laravel::test(app = crate::app::testing)]
async fn an_attempt_binding_holds_only_while_tasks_has_its_row(app: Application) {
    fleet().await;
    let shop = project_id("shop").await;
    let now = db::ts(Utc::now());
    for statement in [
        "INSERT INTO tasks (id, project_id, number, title, brief, status, created_at, updated_at)
         VALUES (70, ?1, 70, 't', 'b', 'running', ?2, ?2)",
        "INSERT INTO task_agents (id, task_id, scope_id, role, scope, provider, model, effort, state, created_at)
         VALUES (71, 70, 70, 'implementer', 'per_task_group', 'codex', 'm', 'high', 'running', ?2)",
        "INSERT INTO task_agent_conversations (id, agent_id, environment_id, conversation_id, provider, model, accepted_at)
         VALUES (72, 71, 'env-inst', 'c', 'codex', 'm', ?2)",
    ] {
        db::sql(statement).unwrap().bind(shop).bind(&now).statement().await.unwrap();
    }
    let bound = |capture_id: &str, attempt: i64| {
        let mut body = capture("t1", capture_id, "Bound", "shop.example.com");
        body["task_id"] = json!(70);
        body["attempt_id"] = json!(attempt);
        body
    };

    // Tasks disabled: no attempt exists, the Task is kept.
    db::extensions::set("tasks", false).await.unwrap();
    let (status, off) = create(&app, None, bound("cap-1", 72)).await;
    assert_eq!(status, StatusCode::CREATED, "{off}");
    assert_eq!(
        off["data"]["binding"],
        json!({"task_id": 70, "attempt_id": null})
    );

    // Tasks enabled: the existing row binds, a missing row does not.
    db::extensions::set("tasks", true).await.unwrap();
    let (_, on) = create(&app, None, bound("cap-2", 72)).await;
    assert_eq!(
        on["data"]["binding"],
        json!({"task_id": 70, "attempt_id": 72})
    );
    let (_, missing) = create(&app, None, bound("cap-3", 999)).await;
    assert_eq!(
        missing["data"]["binding"],
        json!({"task_id": 70, "attempt_id": null})
    );

    // A row that goes away drops the binding on the next read; turning Tasks off hides it too.
    db::sql("DELETE FROM task_agent_conversations WHERE id = 72")
        .unwrap()
        .statement()
        .await
        .unwrap();
    let (_, listed) = list(&app, MAC, "environment_id=env-inst&thread_id=t1").await;
    assert!(
        listed["data"]
            .as_array()
            .unwrap()
            .iter()
            .all(|a| a["binding"]["attempt_id"].is_null()),
        "{listed}"
    );

    let mut unbound = bound("cap-4", 72);
    unbound.as_object_mut().unwrap().remove("task_id");
    let (status, _) = create(&app, None, unbound).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
}

/// A list read with `cursor`, as its JSON.
async fn refresh(app: &Application, owner: &str, cursor: &str) -> Value {
    let (status, page) = list(app, MAC, &format!("{owner}&cursor={cursor}")).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    page
}

fn ids(page: &Value) -> Vec<i64> {
    page["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["id"].as_i64().unwrap())
        .collect()
}

#[laravel::test(app = crate::app::testing)]
async fn a_cursor_refresh_answers_only_what_changed_in_the_callers_view(app: Application) {
    fleet().await;
    let t1 = "environment_id=env-inst&thread_id=t1";
    let h1 = "environment_id=env-host&thread_id=h1";
    let (_, first) = create(
        &app,
        None,
        capture("t1", "cap-1", "One", "shop.example.com"),
    )
    .await;
    let a = first["data"]["id"].clone();
    let (status, full) = list(&app, MAC, t1).await;
    assert_eq!(status, StatusCode::OK, "{full}");
    assert_eq!(full["meta"]["mode"], "full");
    assert_eq!(full["meta"]["full_refresh_required"], false);
    let start = full["meta"]["cursor"].as_str().unwrap().to_owned();
    let (_, other) = list(&app, MAC, h1).await;
    let h1_start = other["meta"]["cursor"].as_str().unwrap().to_owned();

    // Nothing changed: an empty page and the same cursor.
    let idle = refresh(&app, t1, &start).await;
    assert_eq!(
        (
            &idle["data"],
            &idle["meta"]["removed"],
            &idle["meta"]["mode"]
        ),
        (&json!([]), &json!([]), &json!("changes"))
    );
    assert_eq!(idle["meta"]["cursor"], start.as_str());

    // A creation and a claim come back as the rows are now; a sibling thread's creation does not.
    let (_, second) = create(
        &app,
        None,
        capture("t1", "cap-2", "Two", "shop.example.com"),
    )
    .await;
    let b = second["data"]["id"].clone();
    create(
        &app,
        None,
        capture("t2", "cap-3", "Three", "shop.example.com"),
    )
    .await;
    let (status, _) = claim(
        &app,
        &a,
        json!({"environment_id": "env-inst", "thread_id": "t1"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let changed = refresh(&app, t1, &start).await;
    assert_eq!(ids(&changed), [a.as_i64().unwrap(), b.as_i64().unwrap()]);
    assert_eq!(changed["data"][0]["status"], "in_progress");
    let after_claim = changed["meta"]["cursor"].as_str().unwrap().to_owned();
    // A status filter's cursor is its own; the claimed row leaves a todo view.
    let todo = format!("{t1}&status=todo");
    let (_, todo_full) = list(&app, MAC, &todo).await;
    let todo_cursor = todo_full["meta"]["cursor"].as_str().unwrap().to_owned();
    assert_eq!(
        refresh(&app, &todo, &after_claim).await["meta"]["full_refresh_required"],
        true
    );

    // A reassignment leaves the old owner's view and enters the new one's.
    let (status, moved) = reassign(
        &app,
        &a,
        json!({"environment_id": "env-inst", "thread_id": "t1", "expected_revision": 2,
               "to": {"environment_id": "env-host", "thread_id": "h1"}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{moved}");
    let old = refresh(&app, t1, &after_claim).await;
    assert_eq!((ids(&old), &old["meta"]["removed"]), (vec![], &json!([a])));
    let new = refresh(&app, h1, &h1_start).await;
    assert_eq!(ids(&new), [a.as_i64().unwrap()]);
    assert_eq!(new["data"][0]["owner"]["thread_id"], "h1");
    let todo_moved = refresh(&app, &todo, &todo_cursor).await;
    assert_eq!(todo_moved["meta"]["removed"], json!([a]));

    // A removal is a tombstone in the refresh.
    let after_move = old["meta"]["cursor"].as_str().unwrap().to_owned();
    remove(&app, &b, "t1").await;
    let gone = refresh(&app, t1, &after_move).await;
    assert_eq!(
        (ids(&gone), &gone["meta"]["removed"]),
        (vec![], &json!([b]))
    );

    // A malformed cursor, another owner's, one ahead of the log and one older than the retained window answer the
    // whole list again.
    let head = gone["meta"]["cursor"].as_str().unwrap().to_owned();
    let (seq, fingerprint) = head.split_once('-').unwrap();
    let ahead = format!("{}-{fingerprint}", seq.parse::<i64>().unwrap() + 5);
    for cursor in ["nope", h1_start.as_str(), ahead.as_str()] {
        let page = refresh(&app, t1, cursor).await;
        assert_eq!(
            (
                &page["meta"]["mode"],
                &page["meta"]["full_refresh_required"]
            ),
            (&json!("full"), &json!(true)),
            "{cursor}"
        );
        assert_eq!(page["meta"]["cursor"], head.as_str());
    }
    db::sql("UPDATE annotation_change_cursor SET floor = head")
        .unwrap()
        .statement()
        .await
        .unwrap();
    assert_eq!(
        refresh(&app, t1, &after_move).await["meta"]["full_refresh_required"],
        true
    );
    assert_eq!(refresh(&app, t1, &head).await["meta"]["mode"], "changes");
}

#[laravel::test(app = crate::app::testing)]
async fn a_cursor_read_before_lost_project_access_answers_the_whole_list(app: Application) {
    fleet().await;
    let t1 = "environment_id=env-inst&thread_id=t1";
    let (_, shop) = create(
        &app,
        None,
        capture("t1", "cap-1", "Shop", "shop.example.com"),
    )
    .await;
    let (_, other) = create(
        &app,
        None,
        capture("t1", "cap-2", "Secret", "shop.example.com"),
    )
    .await;
    let (shop, other) = (
        shop["data"]["id"].as_i64().unwrap(),
        other["data"]["id"].as_i64().unwrap(),
    );
    // The second annotation sits in Project secret, on shark, which mac does not reach yet.
    db::sql("UPDATE annotations SET project_id = ?1 WHERE id = ?2")
        .unwrap()
        .bind(project_id("secret").await)
        .bind(other)
        .statement()
        .await
        .unwrap();
    let (_, before) = list(&app, MAC, t1).await;
    assert_eq!(ids(&before), [shop]);
    let cursor = before["meta"]["cursor"].as_str().unwrap().to_owned();
    // A change in the unreached Project names nothing.
    db::annotations::record_owner_change(other, Utc::now())
        .await
        .unwrap();
    let quiet = refresh(&app, t1, &cursor).await;
    assert_eq!(
        (
            &quiet["data"],
            &quiet["meta"]["removed"],
            &quiet["meta"]["mode"]
        ),
        (&json!([]), &json!([]), &json!("changes"))
    );

    // Reaching shark: the earlier cursor answers the whole list, with the row.
    assert!(
        db::access::add_grant("mac", "shark", Utc::now())
            .await
            .unwrap()
    );
    let reached = refresh(&app, t1, &cursor).await;
    assert_eq!(reached["meta"]["full_refresh_required"], true);
    assert_eq!(ids(&reached), [shop, other]);
    // Losing it again does the same, without the row: a revoked Project is never answered from a cursor.
    assert!(db::access::remove_grant("mac", "shark").await.unwrap());
    let revoked = refresh(&app, t1, reached["meta"]["cursor"].as_str().unwrap()).await;
    assert_eq!(revoked["meta"]["full_refresh_required"], true);
    assert_eq!(ids(&revoked), [shop]);

    // A row that left a Project the caller has since lost cannot be named in a change, so the cursor read while the
    // caller held it answers the whole list.
    assert!(
        db::access::add_grant("mac", "shark", Utc::now())
            .await
            .unwrap()
    );
    let (_, held) = list(&app, MAC, t1).await;
    assert_eq!(ids(&held), [shop, other]);
    let owner = |thread: &str| db::annotations::Owner {
        environment_id: "env-inst".into(),
        thread_id: thread.into(),
    };
    let moved = db::annotations::reassign(
        other,
        &owner("t1"),
        1,
        &owner("t9"),
        db::annotations::Binding::default(),
        &db::annotations::NoTasks,
        Utc::now(),
    )
    .await
    .unwrap();
    assert!(matches!(moved, db::annotations::Reassign::Reassigned(_)));
    assert!(db::access::remove_grant("mac", "shark").await.unwrap());
    let ghost = refresh(&app, t1, held["meta"]["cursor"].as_str().unwrap()).await;
    assert_eq!(ghost["meta"]["full_refresh_required"], true);
    assert_eq!(ids(&ghost), [shop]);
}

/// The error code of a refused answer, with its status.
fn refused(answer: &(StatusCode, Value)) -> (StatusCode, &str) {
    (
        answer.0,
        answer.1["error"]["code"].as_str().unwrap_or_default(),
    )
}

/// `body` with `fields` set on it.
fn with(body: &Value, fields: Value) -> Value {
    let mut body = body.clone();
    for (key, value) in fields.as_object().unwrap() {
        body[key] = value.clone();
    }
    body
}

/// The annotation change log's head and the `annotation.invalidated` events queued since the last call.
async fn changes(state: &crate::api::tests::TestState) -> (i64, usize) {
    let head = db::annotations::change_log().await.unwrap().head;
    let mut events = 0;
    crate::realtime::drain(state, |subject, _| {
        if subject == "orbit.events.annotation.invalidated" {
            events += 1;
        }
        std::future::ready(true)
    })
    .await;
    (head, events)
}

/// Completion finishes a claim with its trimmed summary and replays a `done` annotation unchanged; only the named
/// holder may finish it, and the owner without a claimant ends whichever claim it holds. Release gives the claim back
/// with Conn Server's summary and question semantics and replays a `todo` annotation unchanged. Each committed change
/// advances the change log once and queues one `annotation.invalidated`; a replay or refusal does neither.
#[laravel::test(app = crate::app::testing)]
async fn completion_and_release_follow_conn_server_semantics(app: Application) {
    fleet().await;
    let s = crate::api::tests::state(&app).await;
    let (_, created) = create(
        &app,
        None,
        capture("t1", "cap-1", "One", "shop.example.com"),
    )
    .await;
    let id = created["data"]["id"].clone();
    let owner = json!({"environment_id": "env-inst", "thread_id": "t1"});
    let by = |thread: &str| with(&owner, json!({"claimant_thread_id": thread}));
    let (status, claimed) = act(&app, &id, "claim", by("agent-1")).await;
    assert_eq!(status, StatusCode::OK, "{claimed}");
    let (head, _) = changes(&s).await;

    // A todo annotation cannot be completed; another holder cannot finish or release the claim.
    let (status, done) = act(&app, &id, "complete", by("agent-2")).await;
    assert_eq!(
        refused(&(status, done.clone())),
        (StatusCode::CONFLICT, "annotation.claimed")
    );
    assert!(!done.to_string().contains("agent-1"), "{done}");
    let answer = act(&app, &id, "release", by("agent-2")).await;
    assert_eq!(
        refused(&answer),
        (StatusCode::CONFLICT, "annotation.claimed")
    );
    // A sibling thread learns nothing.
    for action in ["complete", "release"] {
        let sibling = json!({"environment_id": "env-inst", "thread_id": "t2", "claimant_thread_id": "agent-1"});
        let answer = act(&app, &id, action, sibling).await;
        assert_eq!(
            refused(&answer),
            (StatusCode::NOT_FOUND, "not_found"),
            "{action}"
        );
    }
    // Strict bodies: unknown fields, a non-string summary, a non-boolean question and a question without its text.
    for (action, body, field) in [
        ("complete", with(&owner, json!({"question": true})), "body"),
        ("complete", with(&owner, json!({"summary": 4})), "summary"),
        (
            "release",
            with(&owner, json!({"question": "yes"})),
            "question",
        ),
        (
            "release",
            with(&owner, json!({"question": true})),
            "summary",
        ),
        (
            "release",
            with(&owner, json!({"question": true, "summary": "  "})),
            "summary",
        ),
    ] {
        let answer = act(&app, &id, action, body).await;
        assert_eq!(
            refused(&answer),
            (StatusCode::UNPROCESSABLE_ENTITY, "validation.failed"),
            "{action} {field}"
        );
        assert!(answer.1.to_string().contains(field), "{}", answer.1);
    }
    assert_eq!(changes(&s).await, (head, 0));

    // A release as a question keeps the question text as summary and goes back to todo.
    let (status, released) = act(
        &app,
        &id,
        "release",
        with(
            &by("agent-1"),
            json!({"summary": "  Which button?  ", "question": true}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{released}");
    let r = &released["data"];
    assert_eq!(
        (
            &r["status"],
            &r["summary"],
            &r["question"],
            &r["claim"],
            &r["revision"]
        ),
        (
            &json!("todo"),
            &json!("Which button?"),
            &json!(true),
            &Value::Null,
            &json!(3)
        )
    );
    assert_eq!(changes(&s).await, (head + 1, 1));
    // Releasing a todo annotation replays it unchanged.
    let (status, again) = act(&app, &id, "release", owner.clone()).await;
    assert_eq!((status, &again["data"]), (StatusCode::OK, r));
    // Completing it is refused: nothing holds a claim.
    let answer = act(&app, &id, "complete", owner.clone()).await;
    assert_eq!(
        refused(&answer),
        (StatusCode::CONFLICT, "annotation.not_claimed")
    );
    assert_eq!(answer.1["error"]["details"]["status"], "todo");
    assert_eq!(changes(&s).await, (head + 1, 0));

    // Claiming a question clears it; a plain release keeps the summary it had.
    act(&app, &id, "claim", by("agent-1")).await;
    let (status, released) = act(&app, &id, "release", by("agent-1")).await;
    assert_eq!(status, StatusCode::OK, "{released}");
    assert_eq!(
        (&released["data"]["summary"], &released["data"]["question"]),
        (&Value::Null, &json!(false))
    );
    act(&app, &id, "claim", by("agent-1")).await;
    let (status, released) = act(
        &app,
        &id,
        "release",
        with(&by("agent-1"), json!({"summary": "Half done"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{released}");
    assert_eq!(released["data"]["summary"], "Half done");
    let (head, _) = changes(&s).await;

    // The owner without a claimant frees a stuck claim; the holder completes with a trimmed summary.
    act(&app, &id, "claim", by("agent-1")).await;
    let (status, freed) = act(&app, &id, "release", owner.clone()).await;
    assert_eq!(status, StatusCode::OK, "{freed}");
    assert_eq!(
        (&freed["data"]["status"], &freed["data"]["summary"]),
        (&json!("todo"), &json!("Half done"))
    );
    act(&app, &id, "claim", by("agent-1")).await;
    let (status, done) = act(
        &app,
        &id,
        "complete",
        with(&by("agent-1"), json!({"summary": " Fixed the overlap "})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{done}");
    let d = &done["data"];
    assert_eq!(
        (&d["status"], &d["summary"], &d["question"], &d["claim"]),
        (
            &json!("done"),
            &json!("Fixed the overlap"),
            &json!(false),
            &Value::Null
        )
    );
    assert!(d["completed_at"].is_string(), "{d}");
    assert_eq!(changes(&s).await, (head + 4, 4));

    // An idempotent replay answers the done annotation unchanged, whoever finishes it and whatever summary it sends.
    for body in [
        by("agent-1"),
        owner.clone(),
        with(&by("agent-9"), json!({"summary": "Other"})),
    ] {
        let (status, again) = act(&app, &id, "complete", body).await;
        assert_eq!((status, &again["data"]), (StatusCode::OK, d));
    }
    // A done annotation is not released.
    let answer = act(&app, &id, "release", owner.clone()).await;
    assert_eq!(
        refused(&answer),
        (StatusCode::CONFLICT, "annotation.not_claimed")
    );
    assert_eq!(answer.1["error"]["details"]["status"], "done");
    assert_eq!(changes(&s).await, (head + 4, 0));
    let (_, listed) = list(&app, MAC, "environment_id=env-inst&thread_id=t1").await;
    assert_eq!(listed["data"][0], *d);
}

/// `PATCH` replaces the comment, trimmed, at the expected revision: a blank comment is refused, a stale revision
/// answers `409` with the annotation as it is now, a done annotation keeps its comment, and another thread's
/// annotation answers as a missing one. Each edit advances the change log once and queues one invalidation.
#[laravel::test(app = crate::app::testing)]
async fn a_comment_edit_is_trimmed_revision_fenced_and_owner_scoped(app: Application) {
    fleet().await;
    let s = crate::api::tests::state(&app).await;
    let (_, created) = create(
        &app,
        None,
        capture("t1", "cap-1", "One", "shop.example.com"),
    )
    .await;
    let a = created["data"].clone();
    let id = &a["id"];
    let owner = json!({"environment_id": "env-inst", "thread_id": "t1"});
    let edit = |revision: i64, comment: &str| {
        with(
            &owner,
            json!({"expected_revision": revision, "comment": comment}),
        )
    };
    let (head, _) = changes(&s).await;

    let (status, edited) = patch(&app, id, edit(1, "  Pay button overlaps the total  ")).await;
    assert_eq!(status, StatusCode::OK, "{edited}");
    let e = &edited["data"];
    assert_eq!(
        (&e["comment"], &e["revision"]),
        (&json!("Pay button overlaps the total"), &json!(2))
    );
    for kept in [
        "id",
        "number",
        "status",
        "capture",
        "owner",
        "created_by",
        "created_at",
    ] {
        assert_eq!(e[kept], a[kept], "{kept}");
    }
    assert_eq!(changes(&s).await, (head + 1, 1));

    // Blank, whitespace-only, missing and oversized comments, a missing revision and unknown fields are refused.
    for body in [
        edit(2, ""),
        edit(2, " \n\t "),
        owner.clone(),
        edit(2, &"x".repeat(10_001)),
        with(&owner, json!({"comment": "Two"})),
        with(&edit(2, "Two"), json!({"status": "done"})),
        with(&edit(2, "Two"), json!({"comment": 7})),
    ] {
        let answer = patch(&app, id, body.clone()).await;
        assert_eq!(
            refused(&answer),
            (StatusCode::UNPROCESSABLE_ENTITY, "validation.failed"),
            "{body}"
        );
    }

    // A stale revision answers the annotation as it is now.
    let answer = patch(&app, id, edit(1, "Stale")).await;
    assert_eq!(
        refused(&answer),
        (StatusCode::CONFLICT, "annotation.revision_conflict")
    );
    let details = &answer.1["error"]["details"];
    assert_eq!(details["current_revision"], 2);
    assert_eq!(details["annotation"], *e);

    // Another owner, in the same or another environment, learns nothing.
    for other in [
        json!({"environment_id": "env-inst", "thread_id": "t2", "expected_revision": 2, "comment": "Mine"}),
        json!({"environment_id": "env-host", "thread_id": "t1", "expected_revision": 2, "comment": "Mine"}),
    ] {
        let answer = patch(&app, id, other).await;
        assert_eq!(refused(&answer), (StatusCode::NOT_FOUND, "not_found"));
    }
    // An unreached environment is refused before the row is read.
    let answer = send(
        &app,
        POLAR,
        Method::PATCH,
        &format!("/api/v1/annotations/{id}"),
        None,
        Some(edit(2, "Mine")),
    )
    .await;
    assert_eq!(answer.0, StatusCode::FORBIDDEN, "{}", answer.1);
    assert_eq!(changes(&s).await, (head + 1, 0));

    // An in-progress annotation's comment still changes; a done one's does not.
    let (_, claimed) = act(&app, id, "claim", owner.clone()).await;
    let (status, edited) = patch(
        &app,
        id,
        edit(claimed["data"]["revision"].as_i64().unwrap(), "Three"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{edited}");
    assert_eq!(edited["data"]["status"], "in_progress");
    let (_, done) = act(&app, id, "complete", owner.clone()).await;
    let revision = done["data"]["revision"].as_i64().unwrap();
    let (head, _) = changes(&s).await;
    let answer = patch(&app, id, edit(revision, "Four")).await;
    assert_eq!(refused(&answer), (StatusCode::CONFLICT, "annotation.done"));
    assert_eq!(answer.1["error"]["details"]["annotation"], done["data"]);
    assert_eq!(changes(&s).await, (head, 0));
}

/// Completion, release and comment edits of an annotation bound to an archived Task answer
/// `409 annotations.task_archived` and change nothing.
#[laravel::test(app = crate::app::testing)]
async fn an_archived_tasks_annotation_takes_no_completion_release_or_edit(app: Application) {
    fleet().await;
    let s = crate::api::tests::state(&app).await;
    let mut body = capture("t1", "cap-1", "One", "shop.example.com");
    body["task_id"] = json!(70);
    let (status, created) = create(&app, None, body).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let id = created["data"]["id"].clone();
    let owner = json!({"environment_id": "env-inst", "thread_id": "t1"});
    let (status, claimed) = act(&app, &id, "claim", owner.clone()).await;
    assert_eq!(status, StatusCode::OK, "{claimed}");
    db::sql("INSERT INTO archived_annotation_tasks (task_id, archived_at) VALUES (70, ?1)")
        .unwrap()
        .bind(db::ts(Utc::now()))
        .statement()
        .await
        .unwrap();
    let (head, _) = changes(&s).await;

    for answer in [
        act(
            &app,
            &id,
            "complete",
            with(&owner, json!({"summary": "Done"})),
        )
        .await,
        act(&app, &id, "release", owner.clone()).await,
        patch(
            &app,
            &id,
            with(&owner, json!({"expected_revision": 2, "comment": "Two"})),
        )
        .await,
    ] {
        assert_eq!(
            refused(&answer),
            (StatusCode::CONFLICT, "annotations.task_archived"),
            "{}",
            answer.1
        );
    }
    assert_eq!(changes(&s).await, (head, 0));
    let (_, listed) = list(&app, MAC, "environment_id=env-inst&thread_id=t1").await;
    assert_eq!(listed["data"][0], claimed["data"]);
}

/// A cursor read after a completion, a release and an edit answers the changed row as it is now.
#[laravel::test(app = crate::app::testing)]
async fn a_cursor_refresh_follows_completion_release_and_edits(app: Application) {
    fleet().await;
    let t1 = "environment_id=env-inst&thread_id=t1";
    let (_, created) = create(
        &app,
        None,
        capture("t1", "cap-1", "One", "shop.example.com"),
    )
    .await;
    let id = created["data"]["id"].clone();
    let owner = json!({"environment_id": "env-inst", "thread_id": "t1"});
    act(&app, &id, "claim", owner.clone()).await;
    let (_, full) = list(&app, MAC, t1).await;
    let mut cursor = full["meta"]["cursor"].as_str().unwrap().to_owned();

    for (action, expect) in [
        ("release", "todo"),
        ("edit", "todo"),
        ("claim", "in_progress"),
        ("complete", "done"),
    ] {
        let (status, answer) = if action == "edit" {
            let (_, now) = list(&app, MAC, t1).await;
            let revision = now["data"][0]["revision"].clone();
            patch(
                &app,
                &id,
                with(
                    &owner,
                    json!({"expected_revision": revision, "comment": "Edited"}),
                ),
            )
            .await
        } else {
            act(&app, &id, action, owner.clone()).await
        };
        assert_eq!(status, StatusCode::OK, "{action}: {answer}");
        let page = refresh(&app, t1, &cursor).await;
        assert_eq!(page["meta"]["mode"], "changes", "{action}");
        assert_eq!(ids(&page), [id.as_i64().unwrap()], "{action}");
        assert_eq!(page["data"][0], answer["data"], "{action}");
        assert_eq!(page["data"][0]["status"], expect, "{action}");
        cursor = page["meta"]["cursor"].as_str().unwrap().to_owned();
    }
    // A replayed completion changes nothing.
    act(&app, &id, "complete", owner.clone()).await;
    let idle = refresh(&app, t1, &cursor).await;
    assert_eq!(idle["data"], json!([]));
}
