//! `project:sync` over HTTP against the Project routes and an in-memory database: what each caller's reach holds, icons
//! and filings as the snapshot sees them after changes, the row caps, and the slug route left alone. MCP parity runs
//! through the Hub's full router in `orbit-hub` (`mcp_tests.rs`).

use axum::http::StatusCode;
use chrono::Utc;
use laravel::Application;
use serde_json::{Value, json};

use super::sync::{MAX_FILINGS, MAX_PROJECTS};
use crate::api::tests::{HubRequests, instance_on, operation_count, record_serving};
use crate::db::{
    self, conn as cdb,
    projects::{self as pdb, ProjectIcon, ProjectIconColor},
    thread_filings as fdb,
};

const SYNC: &str = "/api/v1/project-sync";
const MAC: [u8; 4] = [10, 44, 0, 20];
const POLAR: [u8; 4] = [10, 44, 0, 21];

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

async fn snapshot(app: &Application, ip: Option<[u8; 4]>) -> Value {
    let (status, body) = get(app, SYNC, ip).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["data"].clone()
}

fn slugs(snapshot: &Value) -> Vec<&str> {
    snapshot["projects"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["slug"].as_str().unwrap())
        .collect()
}

fn filed(snapshot: &Value) -> Vec<(String, String, i64)> {
    snapshot["filings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| {
            (
                f["environment_id"].as_str().unwrap().to_owned(),
                f["thread_id"].as_str().unwrap().to_owned(),
                f["project_id"].as_i64().unwrap(),
            )
        })
        .collect()
}

async fn id(slug: &str) -> i64 {
    pdb::get_project(slug).await.unwrap().unwrap().id
}

/// sabre serves Instance environment `env-inst` (Project `shop`), nick serves host environment `env-host` and is the
/// node of Project `notes`, and shark hosts Projects `secret` and `vault` and serves `env-shark`. The operator `mac`
/// holds grants to sabre and nick; `polar` holds none.
async fn fleet() {
    record_serving().await;
    let now = Utc::now();
    for (node, ip) in [
        ("sabre", "10.44.0.10"),
        ("shark", "10.44.0.11"),
        ("nick", "10.44.0.6"),
    ] {
        db::insert_node(node, ip, &[], now).await.unwrap();
    }
    for (node, ip) in [("mac", "10.44.0.20"), ("polar", "10.44.0.21")] {
        assert!(
            db::access::insert_operator_node(node, ip, "macos", now)
                .await
                .unwrap()
        );
    }
    for serving in ["sabre", "nick"] {
        assert!(db::access::add_grant("mac", serving, now).await.unwrap());
    }
    for (node, slug, environment) in [
        ("sabre", "shop", Some("env-inst")),
        ("shark", "secret", Some("env-shark")),
        ("shark", "vault", None),
    ] {
        let instance = instance_on(node, slug, "laravel-app", "active").await;
        if let Some(environment) = environment {
            cdb::reserve(instance, node, "10.44.0.10", (3800, 3999), now)
                .await
                .unwrap()
                .unwrap();
            cdb::set_environment_id(instance, environment, now)
                .await
                .unwrap();
        }
    }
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

/// Each caller's snapshot holds its own reach only: the environments it is or holds a direct grant to the serving
/// node of, the Projects it reaches plus those filed there, and their filings. Hub authority reaches every
/// Project but no other node's threads. The read starts nothing, and `/projects/sync` stays a Project slug.
#[laravel::test(app = crate::app::testing)]
async fn sync_snapshot_holds_only_the_callers_reach(app: Application) {
    fleet().await;
    let (shop, secret, notes) = (id("shop").await, id("secret").await, id("notes").await);
    let now = Utc::now();
    fdb::put("env-inst", "t1", shop, now).await.unwrap();
    // Filed in a reached environment, so `secret` joins mac's snapshot though mac reaches no node of it.
    fdb::put("env-inst", "t2", secret, now).await.unwrap();
    fdb::put("env-host", "t1", notes, now).await.unwrap();
    fdb::put("env-shark", "t9", secret, now).await.unwrap();
    let operations = operation_count().await;

    let mac = snapshot(&app, Some(MAC)).await;
    assert_eq!(
        mac["environments"],
        json!(["env-host", "env-inst"]),
        "{mac}"
    );
    assert_eq!(slugs(&mac), ["shop", "secret", "notes"], "{mac}");
    assert_eq!(
        filed(&mac),
        [
            ("env-host".into(), "t1".into(), notes),
            ("env-inst".into(), "t1".into(), shop),
            ("env-inst".into(), "t2".into(), secret),
        ]
    );
    assert_eq!(
        mac["limits"],
        json!({"projects": MAX_PROJECTS, "filings": MAX_FILINGS})
    );
    assert_eq!(
        mac["projects"][0],
        json!({"id": shop, "slug": "shop", "name": "shop", "icon": null, "icon_revision": 0})
    );
    assert!(mac["filings"][0]["updated_at"].is_string(), "{mac}");

    let polar = snapshot(&app, Some(POLAR)).await;
    assert_eq!(
        polar,
        json!({"environments": [], "projects": [], "filings": [],
               "limits": {"projects": MAX_PROJECTS, "filings": MAX_FILINGS}})
    );

    // The local caller holds Hub authority: every Project, and no environment it does not serve.
    let local = snapshot(&app, None).await;
    assert_eq!(
        slugs(&local),
        ["shop", "secret", "vault", "notes"],
        "{local}"
    );
    assert_eq!(local["environments"], json!([]), "{local}");
    assert_eq!(local["filings"], json!([]), "{local}");

    // A grant gained shows up in the next snapshot, and a grant lost leaves it.
    assert!(db::access::add_grant("polar", "shark", now).await.unwrap());
    let polar = snapshot(&app, Some(POLAR)).await;
    assert_eq!(polar["environments"], json!(["env-shark"]), "{polar}");
    assert_eq!(slugs(&polar), ["secret", "vault"], "{polar}");
    assert_eq!(filed(&polar), [("env-shark".into(), "t9".into(), secret)]);
    assert!(db::access::remove_grant("mac", "sabre").await.unwrap());
    let mac = snapshot(&app, Some(MAC)).await;
    assert_eq!(mac["environments"], json!(["env-host"]), "{mac}");
    assert_eq!(slugs(&mac), ["notes"], "{mac}");

    // `/projects/sync` is the show route for a Project slugged `sync`.
    let (status, body) = get(&app, "/api/v1/projects/sync", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(operation_count().await, operations);
}

/// A snapshot after changes carries the current icon and revision (a cleared icon as explicit `null`), the moved
/// filing under its new Project, and no row for the unfiled thread.
#[laravel::test(app = crate::app::testing)]
async fn sync_snapshot_reflects_icons_reassignments_and_unfilings(app: Application) {
    fleet().await;
    let (shop, notes) = (id("shop").await, id("notes").await);
    let now = Utc::now();
    fdb::put("env-inst", "t1", shop, now).await.unwrap();
    fdb::put("env-inst", "t2", shop, now).await.unwrap();
    let rocket = ProjectIcon::Lucide {
        name: "rocket".into(),
        color: ProjectIconColor::Sky,
    };
    assert!(
        pdb::set_project_icon(shop, 0, Some(&rocket), now)
            .await
            .unwrap()
    );
    let before = snapshot(&app, Some(MAC)).await;
    assert_eq!(
        before["projects"][0]["icon"],
        json!({"kind": "lucide", "name": "rocket", "color": "sky"})
    );
    assert_eq!(before["projects"][0]["icon_revision"], 1);

    fdb::put("env-inst", "t1", notes, now).await.unwrap();
    assert!(fdb::delete("env-inst", "t2").await.unwrap());
    assert!(pdb::set_project_icon(shop, 1, None, now).await.unwrap());
    let after = snapshot(&app, Some(MAC)).await;
    let shop_row = &after["projects"][0];
    assert_eq!(shop_row["slug"], "shop");
    assert!(shop_row.as_object().unwrap().contains_key("icon"));
    assert_eq!(shop_row["icon"], Value::Null);
    assert_eq!(shop_row["icon_revision"], 2);
    assert_eq!(filed(&after), [("env-inst".into(), "t1".into(), notes)]);
}

/// One row past either cap refuses the whole snapshot with `422 project_sync.too_large`; it is never truncated.
#[laravel::test(app = crate::app::testing)]
async fn sync_refuses_an_oversized_snapshot_without_truncating(app: Application) {
    fleet().await;
    let shop = id("shop").await;
    db::sql(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < ?2)
         INSERT INTO project_thread_filings (environment_id, thread_id, project_id, updated_at)
         SELECT 'env-inst', 't' || i, ?1, '2026-12-18 00:00:00+00:00' FROM n",
    )
    .unwrap()
    .bind(shop)
    .bind(i64::try_from(MAX_FILINGS).unwrap())
    .statement()
    .await
    .unwrap();
    assert_eq!(
        snapshot(&app, Some(MAC)).await["filings"]
            .as_array()
            .unwrap()
            .len(),
        MAX_FILINGS
    );
    fdb::put("env-inst", "one-more", shop, Utc::now())
        .await
        .unwrap();
    let (status, body) = get(&app, SYNC, Some(MAC)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["code"], "project_sync.too_large", "{body}");
    assert_eq!(
        body["error"]["details"],
        json!({"kind": "filings", "limit": MAX_FILINGS})
    );

    // The fleet holds 4 Projects; fill to one past the cap.
    db::sql(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < ?1)
         INSERT INTO projects (name, slug, code, type, source_access, created_at, updated_at)
         SELECT 'p' || i, 'p-' || i, 'C' || i, 'generic', 'github_app',
                '2026-12-18 00:00:00+00:00', '2026-12-18 00:00:00+00:00' FROM n",
    )
    .unwrap()
    .bind(i64::try_from(MAX_PROJECTS - 3).unwrap())
    .statement()
    .await
    .unwrap();
    let (status, body) = get(&app, SYNC, None).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(
        body["error"]["details"],
        json!({"kind": "projects", "limit": MAX_PROJECTS})
    );
}
