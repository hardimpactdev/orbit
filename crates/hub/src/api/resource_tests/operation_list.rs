//! `operation:list`: what a row says of its Operation, who finds it, and how the list is narrowed, sorted, paged and counted.

use std::net::Ipv4Addr;
use std::sync::{Arc, Mutex};

use axum::http::{Method, StatusCode};
use chrono::{DateTime, SubsecRound, TimeDelta, Utc};
use laravel::Application;
use laravel::testing::MakesHttpRequests;
use serde_json::{Value, json};
use uuid::Uuid;

use super::node_access::{from, grant, operator};
use crate::api::tests::{SERVING_IP, SERVING_NODE};
use crate::db::operation_list::{self, Filter, Order};
use crate::db::{self, Status};
use crate::operations;

const SECRET: &str = "synthetic-hunter2";
const MINI: Ipv4Addr = Ipv4Addr::new(10, 44, 0, 9);

/// The answer to `peer`, which holds no input or result.
async fn read(app: &Application, peer: Ipv4Addr, query: &str) -> Value {
    let uri = format!("/api/v1/operations{query}");
    let (status, body) = from(app, peer, Method::GET, &uri).await;
    assert_eq!(status, StatusCode::OK, "{uri}: {body}");
    assert!(!body.to_string().contains(SECRET), "{uri}: {body}");
    for row in body["data"].as_array().unwrap() {
        for key in ["input", "result", "progress"] {
            assert!(row.get(key).is_none(), "{uri}: {row}");
        }
    }
    body
}

/// What `cursor` holds.
fn held(cursor: &str) -> String {
    let bytes = (0..cursor.len()).step_by(2);
    bytes
        .map(|at| char::from(u8::from_str_radix(&cursor[at..at + 2], 16).unwrap()))
        .collect()
}

fn ids(body: &Value) -> Vec<Uuid> {
    let rows = body["data"].as_array().unwrap().iter();
    rows.map(|row| row["id"].as_str().unwrap().parse().unwrap())
        .collect()
}

/// Records an Operation with a secret in its input.
async fn start(node: &str, kind: &str, mut input: Value) -> Uuid {
    input["password"] = json!(SECRET);
    operations::record(node, kind, input).await.unwrap().id
}

async fn end(id: Uuid, code: Option<&str>) {
    let mut op = db::get_operation(id).await.unwrap().unwrap();
    op.status = code.map_or(Status::Succeeded, |_| Status::Failed);
    op.result = Some(json!({"token": SECRET}));
    op.error = code.map(|code| format!("{code}: it failed"));
    op.error_code = code.map(str::to_owned);
    op.finished_at = Some(Utc::now());
    db::finish_operation(&op).await.unwrap();
}

async fn phase(node: &str, id: Uuid, phase: &str, state: &str) {
    let report = orbit_proto::Progress {
        order: format!("{id}.0"),
        phase: phase.into(),
        state: state.into(),
        seconds: None,
        detail: None,
    };
    assert!(operations::progress::record(node, &report).await.unwrap());
}

async fn route(node: &str, domain: &str) -> i64 {
    let route = db::routes::NewRoute {
        domain: domain.into(),
        publication: "private".into(),
        node: node.into(),
        instance_id: None,
        web_root: None,
        upstream: Some("http://127.0.0.1:3000".into()),
    };
    let id = db::routes::insert(&route, Utc::now()).await.unwrap();
    id.unwrap()
}

/// Two nodes, `sabre` with an Instance, and the caller `mini`, which reaches `sabre` alone.
async fn fleet(app: &Application) -> i64 {
    operator(app, "mini", &MINI.to_string(), "macos").await;
    for (node, host) in [("sabre", "10.44.0.10"), ("shark", "10.44.0.11")] {
        db::insert_node(node, host, &[], Utc::now()).await.unwrap();
    }
    grant(app, "sabre", "mini").await;
    let status = db::instances::status::ACTIVE;
    orbit_hub_test_support::instance_on("sabre", "shop", "laravel-app", status).await
}

/// An Operation as the history has it: `age` seconds old, and ended after `took` milliseconds if it did.
async fn past(node: &str, kind: &str, status: &str, age: i64, took: Option<i64>) -> Uuid {
    let id = Uuid::new_v4();
    // Whole milliseconds: SQLite cuts a fraction above .999 and rounds others, so of two Operations that took equally long to
    // the nanosecond one may sort a millisecond off.
    let created = (Utc::now() - TimeDelta::seconds(age)).trunc_subsecs(3);
    past_as(id, node, kind, status, created, took).await;
    id
}

/// [`past`] with the ID and the time of creation given.
async fn past_as(
    id: Uuid,
    node: &str,
    kind: &str,
    status: &str,
    created: DateTime<Utc>,
    took: Option<i64>,
) {
    db::sql(
        "INSERT INTO operations (id, node, kind, params, status, error_code, created_at, finished_at, end_recorded)
         VALUES (?1, COALESCE((SELECT id FROM nodes WHERE name = ?2), ?2), ?3, json_object('password', ?4), ?5,
             CASE ?5 WHEN 'failed' THEN 'synthetic.failed' END, ?6, ?7,
             CASE WHEN ?7 IS NOT NULL THEN (SELECT COALESCE(MAX(end_recorded), 0) + 1 FROM operations) END)",
    )
    .unwrap()
    .bind(id.to_string())
    .bind(node)
    .bind(kind)
    .bind(SECRET)
    .bind(status)
    .bind(db::ts(created))
    .bind(took.map(|took| db::ts(created + TimeDelta::milliseconds(took))))
    .statement()
    .await
    .unwrap();
}

/// Ends the running Operation `id` at `finished`.
async fn succeed(id: Uuid, finished: DateTime<Utc>) {
    let mut op = db::get_operation(id).await.unwrap().unwrap();
    op.status = Status::Succeeded;
    op.finished_at = Some(finished);
    db::finish_operation(&op).await.unwrap();
}

/// Each way to record an end puts it after all that were recorded, whatever time it gives, and what has no end has no place.
#[laravel::test(app = crate::app::testing)]
async fn each_recorded_end_takes_the_next_place(app: Application) {
    fleet(&app).await;
    let [first, second, third] = [90, 80, 70].map(|age| Utc::now() - TimeDelta::seconds(age));
    let running = start("sabre", "node.action", json!({})).await;
    let restored = start("sabre", "node.action", json!({})).await;
    let mut op = db::get_operation(running).await.unwrap().unwrap();
    op.id = Uuid::new_v4();
    op.status = Status::Succeeded;
    op.finished_at = Some(third);
    db::insert_operation(&op).await.unwrap();
    succeed(running, second).await;
    // It ends twice, and the first one counts.
    for at in [first, third] {
        db::mark_restored_operation_released(restored, at)
            .await
            .unwrap();
    }
    start("sabre", "node.action", json!({})).await;
    let rows = db::sql("SELECT id, end_recorded FROM operations ORDER BY end_recorded").unwrap();
    let rows = rows.select().await.unwrap();
    let places: Vec<(String, Option<i64>)> = rows
        .iter()
        .map(|row| (row.try_get(0).unwrap(), row.try_get(1).unwrap()))
        .collect();
    assert_eq!(places.len(), 4);
    assert_eq!(places[0].1, None);
    for (at, id) in (1..).zip([op.id, running, restored]) {
        assert_eq!(places[at], (id.to_string(), Some(at as i64)));
    }
}

#[laravel::test(app = crate::app::testing)]
async fn a_row_names_its_target_step_and_error_code(app: Application) {
    let instance = fleet(&app).await;
    let project = db::instances::get(instance).await.unwrap().unwrap();
    let project = project.project_id;
    let shop = route("sabre", "shop.test").await;
    let gone = route("sabre", "gone.test").await;
    let node = db::node_ids::find("sabre").await.unwrap().unwrap();
    let converge = start("sabre", "node.converge", json!({"roles": ["app-dev"]})).await;
    phase("sabre", converge, "packages", "done").await;
    phase("sabre", converge, "firewall", "failed").await;
    end(converge, Some("firewall.apply_failed")).await;
    let create = start(
        "sabre",
        "route.create",
        json!({"route_id": shop, "domain": "shop.test", "instance_id": instance}),
    )
    .await;
    phase("sabre", create, "caddy", "running").await;
    end(create, None).await;
    let detect = start("sabre", "project.detect", json!({"project_id": project})).await;
    let deploy = start("sabre", "instance.deploy", json!({"instance_id": instance})).await;
    phase("sabre", deploy, "checkout", "done").await;
    phase("sabre", deploy, "build", "running").await;
    let many = start(
        "*",
        "node.converge",
        json!({"nodes": ["sabre", "shark"], "roles": []}),
    )
    .await;
    end(many, None).await;
    let destroy = start("sabre", "route.destroy", json!({"route_id": gone})).await;
    db::routes::delete(gone).await.unwrap();
    end(destroy, None).await;
    // The next Route has an ID of its own, and that Operation stays about the one that is gone.
    assert_ne!(route("sabre", "next.test").await, gone);

    let body = read(&app, SERVING_IP, "").await;
    let sabre = json!({"type": "node", "id": node.to_string(), "name": "sabre"});
    let expected = [
        (
            destroy,
            json!({"type": "route", "id": gone, "name": null}),
            "succeeded",
            Value::Null,
            Value::Null,
        ),
        (
            many,
            json!({"type": "node", "id": "*", "name": null}),
            "succeeded",
            Value::Null,
            Value::Null,
        ),
        (
            deploy,
            json!({"type": "instance", "id": instance, "name": db::instances::get(instance).await.unwrap().unwrap().name}),
            "running",
            json!("build"),
            Value::Null,
        ),
        (
            detect,
            json!({"type": "project", "id": project, "name": "shop"}),
            "running",
            Value::Null,
            Value::Null,
        ),
        (
            create,
            json!({"type": "route", "id": shop, "name": "shop.test"}),
            "succeeded",
            json!("caddy"),
            Value::Null,
        ),
        (
            converge,
            sabre,
            "failed",
            json!("firewall"),
            json!("firewall.apply_failed"),
        ),
    ];
    assert_eq!(body["data"].as_array().unwrap().len(), expected.len());
    for (row, (id, target, status, step, code)) in
        body["data"].as_array().unwrap().iter().zip(expected)
    {
        assert_eq!(row["id"], json!(id));
        assert_eq!(row["target"], target, "{row}");
        assert_eq!(row["status"], status, "{row}");
        assert_eq!(row["step"], step, "{row}");
        assert_eq!(row["error_code"], code, "{row}");
        // What a row says of its target finds it again.
        let id = &target["id"];
        let id = id.as_str().map_or_else(|| id.to_string(), str::to_owned);
        let query = format!(
            "?target_type={}&target_id={id}",
            target["type"].as_str().unwrap()
        );
        assert!(
            ids(&read(&app, SERVING_IP, &query).await)
                .contains(&row["id"].as_str().unwrap().parse().unwrap())
        );
    }
    assert_eq!(body["meta"]["total"], 6);
    assert_eq!(body["meta"]["total_capped"], false);
}

/// Each family of kinds names the record it changes in its own way, and some name others beside it.
#[laravel::test(app = crate::app::testing)]
async fn each_family_of_kinds_has_its_target(app: Application) {
    let instance = fleet(&app).await;
    for (kind, input, target, id, name) in [
        (
            "process.create",
            json!({"process": 7, "instance_id": instance}),
            "process",
            json!(7),
            Value::Null,
        ),
        (
            "process.restart",
            json!({"process": 7, "instance_id": null}),
            "process",
            json!(7),
            Value::Null,
        ),
        (
            "schedule.run",
            json!({"schedule_id": "s-1", "instance_id": instance}),
            "schedule",
            json!("s-1"),
            Value::Null,
        ),
        (
            "firewall.allow",
            json!({"rule_id": 3, "port": "22"}),
            "firewall_rule",
            json!(3),
            Value::Null,
        ),
        (
            "tool.update",
            json!({"tool_id": 4}),
            "tool",
            json!(4),
            Value::Null,
        ),
        (
            "cluster.activate",
            json!({"cluster_id": 5}),
            "cluster",
            json!(5),
            Value::Null,
        ),
        (
            "tasks.check",
            json!({"task_id": 6}),
            "task",
            json!(6),
            Value::Null,
        ),
        (
            "database_server.create",
            json!({"server_id": 1, "slug": "pg"}),
            "database_server",
            json!("pg"),
            Value::Null,
        ),
        (
            "database.create",
            json!({"server_id": 1, "slug": "8", "server": "pg"}),
            "database_connection",
            json!("8"),
            Value::Null,
        ),
        (
            "database_user.create",
            json!({"server_id": 1, "database": "shop"}),
            "database_connection",
            json!("shop"),
            Value::Null,
        ),
        (
            "websocket.app_rotate",
            json!({"name": "chat", "app_id": "a"}),
            "websocket_app",
            json!("chat"),
            Value::Null,
        ),
        (
            "instance.replica",
            json!({"source_instance_id": instance}),
            "instance",
            json!(instance),
            json!("feat"),
        ),
        (
            "instance.database_add",
            json!({"instance_id": instance, "slug": "db"}),
            "instance",
            json!(instance),
            json!("feat"),
        ),
        (
            "conn.session_hold",
            json!({"held_id": 1, "instance_id": instance}),
            "instance",
            json!(instance),
            json!("feat"),
        ),
    ] {
        let id_of = start("sabre", kind, input).await;
        let row = read(&app, SERVING_IP, "?limit=1").await["data"][0].clone();
        assert_eq!(row["id"], json!(id_of));
        let name = if name == "feat" {
            json!(db::instances::get(instance).await.unwrap().unwrap().name)
        } else {
            name
        };
        assert_eq!(
            row["target"],
            json!({"type": target, "id": id, "name": name}),
            "{kind}"
        );
        // Each can end, whatever its input holds.
        end(id_of, None).await;
    }
    // An input that is no object, or no JSON at all, names no record.
    for params in ["[1]", "not json"] {
        let id = past("sabre", "node.action", "running", 0, None).await;
        db::sql("UPDATE operations SET params = ?2 WHERE id = ?1")
            .unwrap()
            .bind(id.to_string())
            .bind(params)
            .update()
            .await
            .unwrap();
        let row = read(&app, SERVING_IP, "?limit=1").await["data"][0].clone();
        assert_eq!(row["target"]["name"], "sabre");
    }
}

/// Whoever reaches one node learns nothing of what is done elsewhere, whatever they ask for.
#[laravel::test(app = crate::app::testing)]
async fn a_limited_reader_learns_nothing_of_other_operations(app: Application) {
    let instance = fleet(&app).await;
    let hidden = route("shark", "hidden.test").await;
    let own = start("sabre", "instance.deploy", json!({"instance_id": instance})).await;
    end(own, Some("deploy.failed")).await;
    let other = start("shark", "route.create", json!({"route_id": hidden})).await;
    end(other, Some("deploy.failed")).await;
    let many = start("*", "node.converge", json!({"nodes": ["sabre", "shark"]})).await;
    let shark = db::node_ids::find("shark").await.unwrap().unwrap();
    start(SERVING_NODE, "tasks.check", json!({"task_id": 6})).await;

    let span = "finished_from=2020-01-01T00:00:00Z&finished_before=2099-01-01T00:00:00Z";
    for (query, found) in [
        (String::new(), true),
        ("?sort=-duration".into(), true),
        (format!("?{span}"), true),
        ("?error_code=deploy.failed".into(), true),
        ("?error_code=deploy.failed&sort=-duration".into(), true),
        (format!("?error_code=deploy.failed&{span}"), true),
        ("?node=sabre".into(), true),
        ("?node=shark".into(), false),
        ("?node=*".into(), false),
        (format!("?target_type=route&target_id={hidden}"), false),
        (
            format!("?target_type=route&target_id={hidden}&sort=-duration"),
            false,
        ),
        (
            format!("?target_type=route&target_id={hidden}&{span}"),
            false,
        ),
        (format!("?target_type=node&target_id={shark}"), false),
        ("?target_type=node&target_id=*".into(), false),
        ("?target_type=task&target_id=6".into(), false),
        ("?kind=route.create".into(), false),
    ] {
        let body = read(&app, MINI, &query).await;
        let expected = if found { vec![own] } else { Vec::new() };
        assert_eq!(ids(&body), expected, "{query}");
        assert_eq!(body["meta"]["total"], expected.len(), "{query}");
        assert_eq!(body["meta"]["next_cursor"], Value::Null, "{query}");
        for secret in [
            "hidden.test",
            "shark",
            &shark.to_string(),
            &other.to_string(),
            &many.to_string(),
        ] {
            assert!(!body.to_string().contains(secret), "{query}: {body}");
        }
    }
    assert_eq!(read(&app, SERVING_IP, "").await["meta"]["total"], 4);
}

#[laravel::test(app = crate::app::testing)]
async fn each_filter_narrows_alone_and_with_the_others(app: Application) {
    let instance = fleet(&app).await;
    let mut all = Vec::new();
    for (node, kind, input, code) in [
        (
            "sabre",
            "instance.deploy",
            json!({"instance_id": instance}),
            Some("deploy.failed"),
        ),
        (
            "sabre",
            "instance.deploy",
            json!({"instance_id": instance}),
            None,
        ),
        (
            "sabre",
            "instance.wake",
            json!({"instance_id": instance}),
            Some("deploy.failed"),
        ),
        (
            "shark",
            "instance.deploy",
            json!({"instance_id": instance + 1}),
            Some("deploy.failed"),
        ),
        (
            "shark",
            "instance.deploy",
            json!({"instance_id": instance}),
            Some("other.failed"),
        ),
    ] {
        let id = start(node, kind, input).await;
        end(id, code).await;
        all.push(id);
    }
    let old = past("sabre", "instance.deploy", "failed", 86_400, Some(5)).await;
    all.push(old);
    let open = start("sabre", "instance.deploy", json!({"instance_id": instance})).await;
    all.push(open);
    let now = Utc::now();
    let time = |at: chrono::DateTime<Utc>| at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let recent = format!(
        "finished_from={}&finished_before={}",
        time(now - TimeDelta::hours(1)),
        time(now + TimeDelta::hours(1))
    );
    let target = format!("target_type=instance&target_id={instance}");
    for (query, found) in [
        (target.clone(), vec![0, 1, 2, 4, 6]),
        ("error_code=deploy.failed".into(), vec![0, 2, 3]),
        ("error_code=synthetic.failed".into(), vec![5]),
        ("error_code=nothing".into(), vec![]),
        (recent.clone(), vec![0, 1, 2, 3, 4]),
        ("sort=-duration".into(), vec![0, 1, 2, 3, 4, 5, 6]),
        (format!("{target}&error_code=deploy.failed"), vec![0, 2]),
        (format!("{target}&{recent}"), vec![0, 1, 2, 4]),
        (format!("{target}&status=running"), vec![6]),
        (format!("error_code=deploy.failed&{recent}"), vec![0, 2, 3]),
        (format!("{recent}&status=succeeded"), vec![1]),
        (format!("{recent}&status=failed&node=sabre"), vec![0, 2]),
        (
            format!(
                "{target}&error_code=deploy.failed&{recent}&status=failed&node=sabre&kind=instance.deploy"
            ),
            vec![0],
        ),
    ] {
        let mut expected: Vec<Uuid> = found.iter().map(|at: &usize| all[*at]).collect();
        expected.sort();
        for sort in ["", "&sort=-duration"] {
            if query.contains("sort") && !sort.is_empty() {
                continue;
            }
            let body = read(&app, SERVING_IP, &format!("?{query}{sort}")).await;
            assert_eq!(body["meta"]["total"], expected.len(), "{query}{sort}");
            let mut rows = ids(&body);
            rows.sort();
            assert_eq!(rows, expected, "{query}{sort}");
        }
    }

    let first = read(&app, SERVING_IP, "?sort=-duration&limit=1").await;
    let longest = first["meta"]["next_cursor"].as_str().unwrap();
    let first = read(&app, SERVING_IP, "?limit=1").await;
    let newest = first["meta"]["next_cursor"].as_str().unwrap();
    for (query, parameter) in [
        ("target_type=instance".to_owned(), "target_id"),
        ("target_id=1".into(), "target_type"),
        ("target_type=secret&target_id=1".into(), "target_type"),
        ("sort=duration".into(), "sort"),
        ("sort=-node".into(), "sort"),
        (format!("finished_from={}", time(now)), "finished_before"),
        (format!("finished_before={}", time(now)), "finished_from"),
        (format!("{recent}&status=queued"), "status"),
        // A cursor belongs to the order it came from.
        (format!("cursor={longest}"), "cursor"),
        (format!("{recent}&cursor={longest}"), "cursor"),
        (format!("sort=-duration&cursor={newest}"), "cursor"),
    ] {
        let uri = format!("/api/v1/operations?{query}");
        let (status, body) = from(&app, SERVING_IP, Method::GET, &uri).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{query}: {body}");
        assert!(
            body["error"]["details"][parameter].is_array(),
            "{query}: {body}"
        );
    }
}

/// While somebody reads on, Operations begin, end and go. What was there and stays is there once.
#[laravel::test(app = crate::app::testing)]
async fn pages_by_duration_stay_while_operations_come_and_go(app: Application) {
    fleet(&app).await;
    let mut open = Vec::new();
    for age in [90, 80, 70] {
        open.push(past("sabre", "node.action", "running", age, None).await);
    }
    open.reverse();
    let longest = past("sabre", "node.action", "succeeded", 9000, Some(60_000)).await;
    let mut equal = Vec::new();
    for at in 0..6 {
        let node = if at % 2 == 0 { "sabre" } else { "shark" };
        equal.push(past(node, "node.action", "failed", 8000 - at * 100, Some(1500)).await);
    }
    equal.sort();
    equal.reverse();
    let shortest = past("sabre", "node.action", "succeeded", 7000, Some(1499)).await;
    let all: Vec<Uuid> = open
        .iter()
        .chain([&longest])
        .chain(&equal)
        .chain([&shortest])
        .copied()
        .collect();
    assert_eq!(ids(&read(&app, SERVING_IP, "?sort=-duration").await), all);

    // The first page ends among those that run, and the third among those that took equally long.
    let mut found = Vec::new();
    let mut cursor = String::new();
    for page in 0.. {
        let body = read(
            &app,
            SERVING_IP,
            &format!("?sort=-duration&limit=2{cursor}"),
        )
        .await;
        found.extend(ids(&body));
        let Some(next) = body["meta"]["next_cursor"].as_str() else {
            break;
        };
        cursor = format!("&cursor={next}");
        // One more begins, one more took as long as others, and one that was read or is still to be read ends.
        past("sabre", "node.action", "running", 0, None).await;
        past("shark", "node.action", "succeeded", -1, Some(1500)).await;
        if let Some(id) = open.get(page) {
            // After the first page was read, also when the clock is set back meanwhile.
            succeed(*id, Utc::now() + TimeDelta::seconds(2)).await;
        }
    }
    assert_eq!(found, all);

    // One that goes takes its place with it, and the others keep theirs.
    let first = read(&app, SERVING_IP, "?sort=-duration&status=failed&limit=3").await;
    assert_eq!(ids(&first), equal[..3]);
    db::sql("DELETE FROM operations WHERE id = ?1")
        .unwrap()
        .bind(equal[2].to_string())
        .delete()
        .await
        .unwrap();
    let next = first["meta"]["next_cursor"].as_str().unwrap();
    let query = format!("?sort=-duration&status=failed&limit=3&cursor={next}");
    assert_eq!(ids(&read(&app, SERVING_IP, &query).await), equal[3..]);
}

/// An end is recorded a moment after the time it gives. One that gives a time from before the first page, and is recorded after the
/// page that showed it as running, is not shown again among those that ended.
#[laravel::test(app = crate::app::testing)]
async fn pages_by_duration_show_an_operation_once_when_its_end_is_recorded_late(app: Application) {
    fleet(&app).await;
    for (reader, limit) in [SERVING_IP, MINI]
        .into_iter()
        .flat_map(|reader| (1..=5).map(move |limit| (reader, limit)))
    {
        db::sql("DELETE FROM operations")
            .unwrap()
            .delete()
            .await
            .unwrap();
        let mut all = Vec::new();
        for age in [90, 80, 70] {
            all.push(past("sabre", "node.action", "running", age, None).await);
        }
        all.reverse();
        // What each that runs takes is between the first and the second of these.
        for took in [600_000, 60_000, 50_000] {
            all.push(past("sabre", "node.action", "succeeded", 9000, Some(took)).await);
        }
        // The longest ended before the order of ends was recorded.
        db::sql("UPDATE operations SET end_recorded = NULL WHERE id = ?1")
            .unwrap()
            .bind(all[3].to_string())
            .update()
            .await
            .unwrap();
        let mut ending = Vec::new();
        for id in &all[..3] {
            let mut op = db::get_operation(*id).await.unwrap().unwrap();
            operations::conclude(&mut op, Ok(Value::Null));
            ending.push(op);
        }

        let mut found = Vec::new();
        let mut cursor = String::new();
        loop {
            let uri = format!("?sort=-duration&limit={limit}{cursor}");
            let body = read(&app, reader, &uri).await;
            found.extend(ids(&body));
            // Others end on another node meanwhile.
            past("shark", "node.action", "succeeded", 9000, Some(55_000)).await;
            // One for each page, so that some are recorded while those that ended are read.
            if let Some(at) = ending.iter().position(|op| found.contains(&op.id)) {
                db::finish_operation(&ending.remove(at)).await.unwrap();
            }
            let Some(next) = body["meta"]["next_cursor"].as_str() else {
                break;
            };
            cursor = format!("&cursor={next}");
        }
        assert_eq!(found, all, "{reader}, limit {limit}");
    }
}

/// However many wait behind busy nodes, the cursor stays as short as it was, and a reader reaches what ended, by HTTP and by MCP.
#[laravel::test(app = crate::app::testing_mcp)]
async fn pages_by_duration_pass_a_long_backlog(app: Application) {
    fleet(&app).await;
    let ended = past("sabre", "node.action", "succeeded", 9000, Some(600_000)).await;
    db::sql(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 1000)
         INSERT INTO operations (id, node, kind, params, status, created_at)
         SELECT printf('%08x-0000-4000-8000-000000000000', i), (SELECT id FROM nodes WHERE name = 'sabre'), 'node.action',
             '{}', iif(i % 10, 'queued', 'running'), ?1 FROM n",
    )
    .unwrap()
    .bind(db::ts(Utc::now() - TimeDelta::seconds(90)))
    .statement()
    .await
    .unwrap();
    let mut all: Vec<Uuid> = (1..=1000_u128)
        .rev()
        .map(|at| Uuid::from_u128((at << 96) | 0x4000_8000_0000_0000_0000))
        .collect();
    all.push(ended);

    for reader in ["hub", "mini", "mcp"] {
        let (mut found, mut lengths) = (Vec::new(), Vec::new());
        let mut cursor: Option<String> = None;
        loop {
            let query = cursor.iter().map(|cursor| format!("&cursor={cursor}"));
            let uri = format!("?sort=-duration&limit=200{}", query.collect::<String>());
            let body = match reader {
                "hub" => read(&app, SERVING_IP, &uri).await,
                "mini" => read(&app, MINI, &uri).await,
                _ => {
                    let mut input = json!({"sort": "-duration", "limit": 200});
                    if let Some(cursor) = &cursor {
                        input["cursor"] = json!(cursor);
                    }
                    let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                        "params": {"name": "operation-list", "arguments": input}});
                    let reply = app.post("/mcp").with_ip(SERVING_IP).json(call).await;
                    let reply: Value = serde_json::from_str(&reply.text()).unwrap();
                    let result = &reply["result"];
                    assert_ne!(result["isError"], true, "{result}");
                    serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap()
                }
            };
            found.extend(ids(&body));
            cursor = body["meta"]["next_cursor"].as_str().map(str::to_owned);
            let Some(next) = &cursor else {
                break;
            };
            lengths.push(next.len());
        }
        assert_eq!(found, all, "{reader}");
        assert_eq!(lengths, [lengths[0]; 5], "{reader}");
    }
}

/// The cursor stands at each place once, and new Operations with IDs on both sides of every tie, and ends that took as long as what
/// is still to be read, move nothing.
#[laravel::test(app = crate::app::testing)]
async fn pages_by_duration_hold_at_every_tie_and_end(app: Application) {
    fleet(&app).await;
    let tie = |at: u128| Uuid::from_u128(at << 64);
    let past_hour = (Utc::now() - TimeDelta::hours(1)).trunc_subsecs(3);
    // What starts here ends after the first page was read, whatever it takes and however slow the test is.
    let next_hour = past_hour + TimeDelta::hours(2);
    for (limit, ties) in (1..=5).flat_map(|limit| {
        [[1, 2, 3, 4, 5, 6], [6, 5, 4, 3, 2, 1], [4, 1, 6, 3, 2, 5]].map(|ties| (limit, ties))
    }) {
        let case = format!("limit {limit}, ties {ties:?}");
        db::sql("DELETE FROM operations")
            .unwrap()
            .delete()
            .await
            .unwrap();
        // They end among the ties, before them and after them.
        let open = [(tie(3).as_u128() + 1000, 1500), (1, 60_000), (2, 1499)]
            .map(|(id, took)| (Uuid::from_u128(id), took));
        for (id, _) in open {
            past_as(id, "sabre", "node.action", "running", next_hour, None).await;
        }
        let (longest, shortest) = (Uuid::from_u128(3), tie(9));
        for (id, took) in [(shortest, 1499), (longest, 60_000)]
            .into_iter()
            .chain(ties.map(|at| (tie(at), 1500)))
        {
            past_as(
                id,
                "sabre",
                "node.action",
                "succeeded",
                past_hour,
                Some(took),
            )
            .await;
        }
        let all: Vec<Uuid> = open
            .iter()
            .rev()
            .map(|(id, _)| *id)
            .chain([longest])
            .chain((1..=6).rev().map(tie))
            .chain([shortest])
            .collect();

        let mut found = Vec::new();
        let mut cursor = String::new();
        for page in 0.. {
            let uri = format!("?sort=-duration&limit={limit}{cursor}");
            let body = read(&app, SERVING_IP, &uri).await;
            found.extend(ids(&body));
            let Some(next) = body["meta"]["next_cursor"].as_str() else {
                break;
            };
            cursor = format!("&cursor={next}");
            if page == 0 {
                for (id, took) in open {
                    succeed(id, next_hour + TimeDelta::milliseconds(took)).await;
                }
            }
            for at in 0..=6 {
                let id = Uuid::from_u128(tie(at).as_u128() + 10 + page);
                past_as(
                    id,
                    "shark",
                    "node.action",
                    "succeeded",
                    next_hour,
                    Some(1500),
                )
                .await;
            }
        }
        assert_eq!(found, all, "{case}");
    }
}

/// Times with parts of a millisecond can make the stored duration one off. Pages follow what is stored, so they still agree with the
/// whole list.
#[laravel::test(app = crate::app::testing)]
async fn pages_by_duration_agree_with_the_list_on_parts_of_a_millisecond(app: Application) {
    fleet(&app).await;
    let times = [
        "2026-12-02T01:12:08.499928260Z",
        "2026-12-01T00:41:07.999879347Z",
        "2026-12-01T10:40:00.003500Z",
        "2026-12-01T10:40:00.250Z",
        "2026-12-01T19:23:24.499840322Z",
        "2026-12-02T09:27:54.999807109Z",
    ];
    for (at, created) in (1..).zip(times) {
        let (id, created) = (Uuid::from_u128(at), created.parse().unwrap());
        past_as(id, "sabre", "node.action", "succeeded", created, Some(1500)).await;
    }
    let mut stored: Vec<(i64, Uuid)> = Vec::new();
    for row in db::sql("SELECT duration_ms, id FROM operations")
        .unwrap()
        .select()
        .await
        .unwrap()
    {
        let (ms, id): (i64, String) = (row.try_get(0).unwrap(), row.try_get(1).unwrap());
        assert!((1499..=1501).contains(&ms), "{id} took {ms} ms");
        stored.push((ms, id.parse().unwrap()));
    }
    stored.sort();
    let all: Vec<Uuid> = stored.iter().rev().map(|(_, id)| *id).collect();
    assert_eq!(all.len(), times.len());
    assert_eq!(ids(&read(&app, SERVING_IP, "?sort=-duration").await), all);

    for limit in 1..times.len() {
        let mut found = Vec::new();
        let mut cursor = String::new();
        loop {
            let uri = format!("?sort=-duration&limit={limit}{cursor}");
            let body = read(&app, SERVING_IP, &uri).await;
            found.extend(ids(&body));
            let Some(next) = body["meta"]["next_cursor"].as_str() else {
                break;
            };
            cursor = format!("&cursor={next}");
        }
        assert_eq!(found, all, "limit {limit}");
    }
}

/// The steps by which SQLite answers `statement`.
async fn plan(statement: &str) -> Vec<String> {
    let explain = format!("EXPLAIN QUERY PLAN {statement}").into_boxed_str();
    let mut query = db::sql(Box::leak(explain)).unwrap();
    for _ in (1..=12).filter(|at| statement.contains(&format!("?{at}"))) {
        query = query.bind(None::<String>);
    }
    let steps = query.select().await.unwrap();
    steps.iter().map(|row| row.try_get(3).unwrap()).collect()
}

/// A node on which little happens, in a fleet where much does: the pages of its reader look for the ends recorded after the first
/// page on that node alone, and not through all that ended on others since its last one.
#[laravel::test(app = crate::app::testing)]
async fn pages_by_duration_of_a_quiet_node_read_no_ends_of_others(app: Application) {
    fleet(&app).await;
    let statements = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&statements);
    laravel::db::listen(move |query| seen.lock().unwrap().push(query.sql.clone()));
    for (reader, filter) in [(MINI, ""), (SERVING_IP, "&node=sabre")] {
        db::sql("DELETE FROM operations")
            .unwrap()
            .delete()
            .await
            .unwrap();
        let ended = past("sabre", "node.action", "succeeded", 9000, Some(600_000)).await;
        db::sql(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 100000)
             INSERT INTO operations (id, node, kind, params, status, created_at, finished_at, end_recorded)
             SELECT printf('%08x-0000-4000-8000-000000000000', i), (SELECT id FROM nodes WHERE name = 'shark'), 'node.action',
                 '{}', 'succeeded', '2026-12-01 00:00:00.000+00:00', '2026-12-01 00:00:01.500+00:00', i + 1 FROM n",
        )
        .unwrap()
        .statement()
        .await
        .unwrap();
        let mut all = vec![ended];
        for age in [90, 80] {
            all.push(past("sabre", "node.action", "running", age, None).await);
        }
        all.reverse();
        let finished = Utc::now();

        statements.lock().unwrap().clear();
        let (mut found, mut cursor) = (Vec::new(), String::new());
        loop {
            let uri = format!("?sort=-duration&limit=1{filter}{cursor}");
            let body = read(&app, reader, &uri).await;
            found.extend(ids(&body));
            let Some(next) = body["meta"]["next_cursor"].as_str() else {
                break;
            };
            cursor = format!("&cursor={next}");
            // The end of each that runs is recorded late.
            let shown = found.last().unwrap();
            if *shown != ended {
                succeed(*shown, finished).await;
            }
        }
        assert_eq!(found, all, "{reader}");

        let searches = std::mem::take(&mut *statements.lock().unwrap());
        for group in ["ORDER BY rowid DESC", "ORDER BY duration_ms DESC"] {
            let searches: Vec<&String> = searches
                .iter()
                .filter(|one| one.contains("end_recorded >") && one.contains(group))
                .collect();
            assert!(!searches.is_empty(), "{reader}: {group}");
            for search in searches {
                let steps = plan(search).await;
                let on_node = "operations_node_end_recorded (node=? AND end_recorded>?)";
                assert!(
                    steps.iter().any(|step| step.contains(on_node))
                        && !steps
                            .iter()
                            .any(|step| step.contains(" operations_end_recorded")),
                    "{reader}: {group}: {steps:#?}"
                );
            }
        }
    }
}

/// A long history is neither read nor counted to its end, and an index leads to each page and each count.
#[laravel::test(app = crate::app::testing)]
async fn a_long_history_is_searched_by_index_and_counted_to_a_bound(app: Application) {
    fleet(&app).await;
    db::sql(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 100000)
         INSERT INTO operations (id, node, kind, params, status, error_code, created_at, finished_at, end_recorded)
         SELECT printf('%08x-0000-4000-8000-000000000000', i), (SELECT id FROM nodes WHERE name = iif(i % 50, 'shark', 'sabre')),
             'instance.deploy', json_object('instance_id', i % 500), iif(i % 20, 'succeeded', 'failed'),
             iif(i % 20, NULL, 'synthetic.' || (i % 7)), '2026-12-01 00:00:00+00:00',
             strftime('%Y-%m-%d %H:%M:%f+00:00', 1796083200 + i % 9000, 'unixepoch'), i FROM n",
    )
    .unwrap()
    .statement()
    .await
    .unwrap();
    // The failures of six minutes, and all that ended in the first of the two and a half hours.
    let failures =
        "&status=failed&finished_from=2026-12-01T00:00:00Z&finished_before=2026-12-01T00:06:00Z";
    let first_hour = "finished_from=2026-12-01T00:00:00Z&finished_before=2026-12-01T01:00:00Z";
    for (peer, query, total, capped) in [
        (SERVING_IP, "", 1000, true),
        (SERVING_IP, "&status=failed", 1000, true),
        (SERVING_IP, "&target_type=instance&target_id=7", 200, false),
        (MINI, "", 1000, true),
        (MINI, "&error_code=synthetic.1", 143, false),
        (SERVING_IP, "&status=running", 0, false),
        (SERVING_IP, failures, 215, false),
        (MINI, failures, 47, false),
        (MINI, &format!("&{first_hour}"), 812, false),
    ] {
        let body = read(&app, peer, &format!("?limit=200{query}")).await;
        assert_eq!(body["meta"]["total"], total, "{query}");
        assert_eq!(body["meta"]["total_capped"], capped, "{query}");
    }

    let statements = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&statements);
    laravel::db::listen(move |query| seen.lock().unwrap().push(query.sql.clone()));
    let sabre = db::node_ids::find("sabre")
        .await
        .unwrap()
        .unwrap()
        .to_string();
    let some = || Some(vec![sabre.clone()]);
    let window =
        || Some("2026-12-01T00:00:00Z".parse().unwrap().."2026-12-02T00:00:00Z".parse().unwrap());
    let target = Some(("instance", "50"));
    let code = Some("synthetic.1");
    for (filter, order, paged, counted) in [
        (
            Filter {
                nodes: some(),
                ..Filter::default()
            },
            Order::Newest(None),
            "operations_node_accepted (node=?",
            "operations_node_accepted (node=?",
        ),
        (
            Filter {
                target,
                nodes: some(),
                ..Filter::default()
            },
            Order::Newest(None),
            "operations_target (target_type=? AND target_id=?",
            "operations_target (target_type=? AND target_id=?",
        ),
        (
            Filter {
                error_code: code,
                ..Filter::default()
            },
            Order::Newest(None),
            "operations_error (error_code=?",
            "operations_error (error_code=?",
        ),
        (
            Filter {
                status: Some(Status::Running),
                ..Filter::default()
            },
            Order::Newest(None),
            "operations_status (status=?",
            "operations_finished (status=?",
        ),
        (
            Filter {
                window: window(),
                ..Filter::default()
            },
            Order::Finished(None),
            "operations_finished (status=? AND finished_at>? AND finished_at<?",
            "operations_finished (status=? AND finished_at>? AND finished_at<?",
        ),
        (
            Filter {
                window: window(),
                nodes: some(),
                ..Filter::default()
            },
            Order::Finished(None),
            "operations_node_finished (node=? AND status=? AND finished_at>? AND finished_at<?",
            "operations_node_finished (node=? AND status=? AND finished_at>? AND finished_at<?",
        ),
        (
            Filter {
                window: window(),
                target,
                ..Filter::default()
            },
            Order::Finished(None),
            "operations_target (target_type=? AND target_id=?",
            "operations_target (target_type=? AND target_id=?",
        ),
        (
            Filter::default(),
            Order::longest(None).await.unwrap(),
            "operations_duration (duration_ms>?",
            "SCAN operations USING COVERING INDEX operations_duration",
        ),
        (
            Filter {
                nodes: some(),
                kind: Some("instance.deploy"),
                ..Filter::default()
            },
            Order::longest(some().as_deref()).await.unwrap(),
            "operations_duration (duration_ms>?",
            "operations_node_accepted (node=?",
        ),
        (
            Filter {
                status: Some(Status::Failed),
                window: window(),
                ..Filter::default()
            },
            Order::Finished(None),
            "operations_finished (status=? AND finished_at>? AND finished_at<?",
            "operations_finished (status=? AND finished_at>? AND finished_at<?",
        ),
        (
            Filter {
                status: Some(Status::Failed),
                window: window(),
                nodes: some(),
                ..Filter::default()
            },
            Order::Finished(None),
            "operations_node_finished (node=? AND status=? AND finished_at>? AND finished_at<?",
            "operations_node_finished (node=? AND status=? AND finished_at>? AND finished_at<?",
        ),
        (
            Filter {
                status: Some(Status::Running),
                nodes: some(),
                ..Filter::default()
            },
            Order::Newest(None),
            "operations_node_accepted (node=?",
            "operations_node_finished (node=? AND status=?",
        ),
    ] {
        statements.lock().unwrap().clear();
        let rows = operation_list::list(&filter, &order, 201).await.unwrap();
        let open = filter.status == Some(Status::Running);
        assert!(!rows.is_empty() || open, "{filter:?}");
        let page = std::mem::take(&mut *statements.lock().unwrap());
        operation_list::total(&filter).await.unwrap();
        let count = std::mem::take(&mut *statements.lock().unwrap());
        assert_eq!(count.len(), 1);
        // Each on its own: a page that seeks says nothing of its count.
        for (statements, index) in [(&page, paged), (&count, counted)] {
            let mut plans = Vec::new();
            for statement in statements {
                plans.extend(plan(statement).await);
            }
            assert!(
                plans.iter().any(|step| step.contains(index)),
                "{filter:?} {order:?} by {index}: {plans:#?}"
            );
            // Only the count of everything walks an index, and it stops at its bound.
            let walks = |step: &String| step.starts_with("SCAN operations") || step == "SCAN o";
            assert!(
                index.starts_with("SCAN") || !plans.iter().any(walks),
                "{filter:?} {order:?}: {plans:#?}"
            );
        }
        // What is long is in the order of its index: nothing sorts all of it.
        if matches!(order, Order::Longest { .. }) {
            let statement = page.iter().find(|one| one.contains("duration_ms DESC"));
            let statement = statement.unwrap();
            assert!(
                statement.contains("INDEXED BY operations_duration"),
                "{statement}"
            );
        }
    }
}

/// Ends are recorded in one order for all nodes. However many on others come before one that a limited reader finds, at the
/// same time too, its cursors hold only what it can read.
#[laravel::test(app = crate::app::testing)]
async fn a_cursor_tells_nothing_of_how_many_ended_on_other_nodes(app: Application) {
    fleet(&app).await;
    for (hidden, visible) in [(2, 1), (0, 1), (1, 1), (7, 1), (2, 2), (3, 0)] {
        let case = format!("{hidden} hidden ends, {visible} visible");
        db::sql("DELETE FROM operations")
            .unwrap()
            .delete()
            .await
            .unwrap();
        let mut running = Vec::new();
        for _ in 0..2 {
            running.push(past("sabre", "node.action", "running", 10, None).await);
        }
        // All give the same time, and the hidden ends are recorded first.
        let created = (Utc::now() - TimeDelta::hours(1)).trunc_subsecs(3);
        for at in 1..=hidden + visible {
            let id = Uuid::from_u128(((at as u128) << 96) | 0x4000_8000_0000_0000_0000);
            let node = if at <= hidden { "shark" } else { "sabre" };
            past_as(id, node, "node.action", "running", created, None).await;
            succeed(id, created + TimeDelta::milliseconds(1500)).await;
        }
        let spread = "SELECT MAX(end_recorded) - MIN(end_recorded) FROM operations";
        let spread = db::sql(spread).unwrap().scalar::<i64>().await.unwrap();
        assert_eq!(
            spread,
            Some(hidden + visible - 1),
            "{case}: one after the other"
        );

        let ended: Vec<Uuid> = (hidden + 1..=hidden + visible)
            .map(|at| Uuid::from_u128(((at as u128) << 96) | 0x4000_8000_0000_0000_0000))
            .collect();
        let last = ended.last().map(Uuid::to_string).unwrap_or_default();
        let (mut found, mut cursor) = (Vec::new(), String::new());
        loop {
            let body = read(&app, MINI, &format!("?limit=1&sort=-duration{cursor}")).await;
            found.extend(ids(&body));
            let Some(next) = body["meta"]["next_cursor"].as_str() else {
                break;
            };
            let shown = found.last().unwrap().to_string();
            let mut holds = vec!["longest", &last];
            if found.len() > running.len() {
                holds.push("1500");
            }
            holds.push(&shown);
            assert_eq!(held(next), holds.join("|"), "{case}");
            cursor = format!("&cursor={next}");
        }
        let all: Vec<Uuid> = running.iter().chain(&ended).rev().copied().collect();
        let (ended, running) = all.split_at(ended.len());
        assert_eq!(found, [running, ended].concat(), "{case}");
    }
}

/// Between the Operations that a limited reader finds are others. Its cursors name what it was shown, and never how many came
/// between.
#[laravel::test(app = crate::app::testing)]
async fn a_cursor_tells_nothing_of_hidden_operations(app: Application) {
    fleet(&app).await;
    let mut own = Vec::new();
    let mut hidden = Uuid::nil();
    for between in [0, 2, 1, 3] {
        for _ in 0..between {
            hidden = past("shark", "node.action", "running", 10, None).await;
        }
        own.push(past("sabre", "node.action", "running", 10, None).await);
    }
    own.reverse();
    for sort in ["", "&sort=-duration"] {
        let (mut found, mut cursor) = (Vec::new(), String::new());
        loop {
            let body = read(&app, MINI, &format!("?limit=1{sort}{cursor}")).await;
            assert_eq!(body["meta"]["total"], 4);
            found.extend(ids(&body));
            let Some(next) = body["meta"]["next_cursor"].as_str() else {
                break;
            };
            let held = held(next);
            let held: Vec<&str> = held.split('|').collect();
            let last = found.last().unwrap().to_string();
            match held[..] {
                [id] if sort.is_empty() => assert_eq!(id, last),
                ["longest", _, id] if !sort.is_empty() => assert_eq!(id, last),
                _ => panic!("{sort}: {held:?}"),
            }
            cursor = format!("&cursor={next}");
        }
        assert_eq!(found, own, "{sort}");
    }
    // An end that it does not see changes nothing of its cursor, and one that it sees does.
    let mut cursors = Vec::new();
    for node in ["sabre", "shark", "sabre"] {
        past(node, "node.action", "succeeded", 10, Some(1500)).await;
        let body = read(&app, MINI, "?limit=1&sort=-duration").await;
        cursors.push(body["meta"]["next_cursor"].clone());
    }
    assert_eq!(cursors[0], cursors[1]);
    assert_ne!(cursors[1], cursors[2]);
    // One that it was not shown is no place in its list, and neither is a cursor from before.
    let hidden_end = past("shark", "node.action", "succeeded", 10, Some(1500)).await;
    for place in [hidden, hidden_end, Uuid::new_v4()]
        .map(|id| id.to_string())
        .into_iter()
        .chain(["3".into()])
    {
        for (sort, place) in [
            ("", place.clone()),
            ("&sort=-duration", format!("longest||{place}")),
            ("&sort=-duration", format!("longest|{place}|{}", own[0])),
            (
                "&sort=-duration",
                format!("longest|{place}|1500|{}", own[0]),
            ),
        ] {
            let cursor: String = place.bytes().map(|byte| format!("{byte:02x}")).collect();
            let uri = format!("/api/v1/operations?limit=1{sort}&cursor={cursor}");
            let (status, body) = from(&app, MINI, Method::GET, &uri).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{place}: {body}");
            assert!(body["error"]["details"]["cursor"].is_array(), "{body}");
        }
    }
}
