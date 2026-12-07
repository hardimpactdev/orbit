//! Attach routes: `instance:database:add`, `instance:database:remove`, `instance:websocket:add` and
//! `instance:websocket:remove`, at Orbit's paths and with its refusal codes.
//!
//! As in Orbit, an add that would change stored keys needs `replace` (databases), an add that changes nothing is skipped
//! (`changed: false`, no Operation), and a remove of something not attached is `*.attachment_missing`. Unlike Orbit, a
//! change writes `.env` at once (slice 2): it answers 202 with a short Operation, and records the attachment only after
//! the node wrote the file. Left out: `network` (no LAN addresses), `shared` (copies take no attachment along) and
//! `public` (no public Reverb paths).

use axum::{
    Json,
    extract::Path,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use chrono::Utc;
use laravel::{container::Inject, routing::Router};
use serde::Deserialize;
use serde_json::{Value, json};

use super::find;
use crate::{
    AppState,
    api::{ApiError, ApiResult, accepted, data, websockets::GATEWAY_APP},
    db::{
        databases::{self as ddb, Database, Server},
        instances::{self as idb, Instance, status},
        websockets as wdb,
    },
    operations::{
        self,
        attach::{self, Change, kind},
        instances::{self as ops, application},
    },
};

pub fn routes(route: &mut Router) {
    route.put(
        "/instances/{instance}/database-connections/{database}",
        database_add,
    );
    route.delete(
        "/instances/{instance}/database-connections/{database}",
        database_remove,
    );
    route.put("/instances/{instance}/websocket-apps/{app}", websocket_add);
    route.delete(
        "/instances/{instance}/websocket-apps/{app}",
        websocket_remove,
    );
}

/// The Instance must be active on an online node, with no other lifecycle or attach Operation running (Orbit's
/// `env.owner_unavailable` and `instance.lifecycle_busy`).
fn settled_instance(state: &AppState, id: &str) -> ApiResult<(Instance, String)> {
    let conn = state.db.lock().unwrap();
    let i = find(&conn, id)?;
    if i.status != status::ACTIVE {
        return Err(ApiError::conflict(
            "env.owner_unavailable",
            format!("instance {} is {}, not active", i.id, i.status),
        ));
    }
    let online = crate::db::get_node(&conn, &i.node)?
        .is_some_and(|n| operations::is_online(n.last_seen, Utc::now()));
    if !online {
        return Err(ApiError::conflict(
            "env.owner_unavailable",
            format!("node {} of instance {} is offline", i.node, i.id),
        ));
    }
    let mut kinds = vec![ops::CREATE, ops::DESTROY];
    kinds.extend(kind::ALL);
    if idb::busy(&conn, i.id, &kinds)? {
        return Err(ApiError::conflict(
            "instance.lifecycle_busy",
            format!("another change of instance {} is running", i.id),
        ));
    }
    let p = super::project_of(&conn, &i)?;
    let app = application(&i, &p);
    Ok((i, app))
}

/// A skipped add: nothing to change.
fn unchanged(mut summary: Value, i: &Instance) -> Response {
    summary["changed"] = json!(false);
    summary["key_count"] = json!(i.environment.len());
    (StatusCode::OK, data(summary)).into_response()
}

// ---- databases ----

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct DatabaseAddBody {
    prefix: Option<String>,
    #[serde(default)]
    replace: bool,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct DatabaseRemoveBody {
    prefix: Option<String>,
}

fn prefix(p: Option<&str>) -> ApiResult<String> {
    let p = p.unwrap_or(attach::DEFAULT_PREFIX);
    if !attach::valid_prefix(p) {
        return Err(ApiError::validation(
            "prefix must be an uppercase name of at most 32 characters that starts with a letter",
        ));
    }
    Ok(p.to_owned())
}

/// The database and its server. The database must be active, and its server on the Instance's node: Omega's PostgreSQL
/// listens on its node's loopback only (deviation from Orbit, which reaches the server over WireGuard).
fn attachable(state: &AppState, i: &Instance, slug: &str) -> ApiResult<(Database, Server)> {
    let conn = state.db.lock().unwrap();
    let d = ddb::get_database(&conn, slug)?
        .ok_or_else(|| ApiError::not_found(format!("database {slug} not found")))?;
    if d.status != "active" {
        return Err(ApiError::conflict(
            "operation.target_busy",
            format!("database {slug} is {}", d.status),
        ));
    }
    let server = ddb::get_server_by_id(&conn, d.server_id)?
        .ok_or_else(|| ApiError::not_found(format!("database {slug} has no server")))?;
    if server.node != i.node {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "database.network_unavailable",
            format!(
                "database server {} listens on node {}'s loopback only; instance {} runs on node {}",
                server.slug, server.node, i.id, i.node
            ),
        ));
    }
    Ok((d, server))
}

async fn database_add(
    state: Inject<AppState>,
    Path((id, slug)): Path<(String, String)>,
    body: Option<Json<DatabaseAddBody>>,
) -> ApiResult<Response> {
    let body = body.map(|Json(b)| b).unwrap_or_default();
    let prefix = prefix(body.prefix.as_deref())?;
    let (i, application) = settled_instance(&state, &id)?;
    let (d, server) = attachable(&state, &i, &slug)?;
    let values = attach::database_values(&prefix, &d, &server);
    let recorded = ddb::targets(&state.db.lock().unwrap(), i.id)?
        .into_iter()
        .find(|t| t.prefix == prefix);
    let summary = json!({
        "instance_id": i.id, "slug": d.slug, "prefix": prefix, "keys": attach::database_keys(&prefix),
        "host": "127.0.0.1", "port": server.port, "operation": "attach",
    });
    if recorded.as_ref().is_some_and(|t| t.database.id == d.id)
        && attach::stored(&i.environment, &values)
    {
        let mut s = summary;
        s["code"] = json!("database.attachment_unchanged");
        return Ok(unchanged(s, &i));
    }
    let conflicts = attach::conflicts(&i.environment, &values);
    if !body.replace && !conflicts.is_empty() {
        return Err(ApiError::conflict(
            "database.environment_conflict",
            format!(
                "the attachment would change the stored keys {}; set replace to true to allow it",
                conflicts.join(", ")
            ),
        ));
    }
    let change = Change {
        instance_id: i.id,
        node: i.node.clone(),
        application,
        set: values,
        forget: Vec::new(),
        paths: vec![attach::database_path(&server, true)],
    };
    let input = json!({"instance_id": i.id, "slug": d.slug, "prefix": prefix});
    let (instance_id, connection_id) = (i.id, d.id);
    let op = operations::start(&state, &i.node, kind::DATABASE_ADD, input, move |s| {
        attach::run(s, change, summary, move |conn| {
            ddb::set_target(conn, instance_id, &prefix, connection_id, Utc::now())
        })
    })?;
    Ok(accepted(op))
}

async fn database_remove(
    state: Inject<AppState>,
    Path((id, slug)): Path<(String, String)>,
    body: Option<Json<DatabaseRemoveBody>>,
) -> ApiResult<Response> {
    let body = body.map(|Json(b)| b).unwrap_or_default();
    let prefix = prefix(body.prefix.as_deref())?;
    let (i, application) = settled_instance(&state, &id)?;
    let (d, attached, ports) = {
        let conn = state.db.lock().unwrap();
        let d = ddb::get_database(&conn, &slug)?
            .ok_or_else(|| ApiError::not_found(format!("database {slug} not found")))?;
        let attached = ddb::targets(&conn, i.id)?
            .iter()
            .any(|t| t.prefix == prefix && t.database.id == d.id);
        (d, attached, attach::ports_in_use(&conn, i.id)?)
    };
    let Some(port) = ports.get(&prefix).copied().filter(|_| attached) else {
        return Err(ApiError::new(
            StatusCode::NOT_FOUND,
            "database.attachment_missing",
            format!(
                "database {slug} is not attached to instance {} with prefix {prefix}",
                i.id
            ),
        ));
    };
    // The path stays while another attachment of the Instance uses the same server port.
    let shared = ports
        .iter()
        .any(|(p, other)| *p != prefix && *other == port);
    let keys = attach::database_keys(&prefix);
    let change = Change {
        instance_id: i.id,
        node: i.node.clone(),
        application,
        set: Default::default(),
        forget: keys.clone(),
        paths: vec![json!({"name": format!("database-{port}"), "port": port, "present": shared})],
    };
    let summary = json!({
        "instance_id": i.id, "slug": d.slug, "prefix": prefix, "keys": keys,
        "host": null, "port": null, "operation": "detach",
    });
    let input = json!({"instance_id": i.id, "slug": d.slug, "prefix": prefix});
    let (instance_id, connection_id) = (i.id, d.id);
    let op = operations::start(&state, &i.node, kind::DATABASE_REMOVE, input, move |s| {
        attach::run(s, change, summary, move |conn| {
            ddb::delete_target(conn, instance_id, &prefix, connection_id).map(|_| ())
        })
    })?;
    Ok(accepted(op))
}

// ---- websocket apps ----

fn app(state: &AppState, name: &str) -> ApiResult<wdb::App> {
    wdb::get(&state.db.lock().unwrap(), name)?
        .ok_or_else(|| ApiError::not_found(format!("websocket app {name} not found")))
}

async fn websocket_add(
    state: Inject<AppState>,
    Path((id, name)): Path<(String, String)>,
) -> ApiResult<Response> {
    let a = app(&state, &name)?;
    if a.name == GATEWAY_APP {
        return Err(ApiError::conflict(
            "websocket.app_reserved",
            format!("websocket app {name} belongs to the Gateway; create an app for the Instance"),
        ));
    }
    let (i, application) = settled_instance(&state, &id)?;
    let values = attach::reverb_values(&a, &state.domain_suffix);
    let held = wdb::target(&state.db.lock().unwrap(), i.id)?;
    let summary = json!({
        "instance_id": i.id, "name": a.name, "keys": attach::REVERB_KEYS, "operation": "attach",
    });
    if held.as_ref().is_some_and(|h| h.id == a.id) && attach::stored(&i.environment, &values) {
        let mut s = summary;
        s["code"] = json!("websocket.attachment_unchanged");
        return Ok(unchanged(s, &i));
    }
    let change = Change {
        instance_id: i.id,
        node: i.node.clone(),
        application,
        set: values,
        forget: Vec::new(),
        paths: Vec::new(),
    };
    let input = json!({"instance_id": i.id, "name": a.name});
    let (instance_id, app_id) = (i.id, a.id);
    let op = operations::start(&state, &i.node, kind::WEBSOCKET_ADD, input, move |s| {
        attach::run(s, change, summary, move |conn| {
            wdb::set_target(conn, instance_id, app_id, Utc::now())
        })
    })?;
    Ok(accepted(op))
}

async fn websocket_remove(
    state: Inject<AppState>,
    Path((id, name)): Path<(String, String)>,
) -> ApiResult<Response> {
    let a = app(&state, &name)?;
    let (i, application) = settled_instance(&state, &id)?;
    let held = wdb::target(&state.db.lock().unwrap(), i.id)?;
    if !held.is_some_and(|h| h.id == a.id) {
        return Err(ApiError::new(
            StatusCode::NOT_FOUND,
            "websocket.attachment_missing",
            format!("websocket app {name} is not on instance {}", i.id),
        ));
    }
    let change = Change {
        instance_id: i.id,
        node: i.node.clone(),
        application,
        set: Default::default(),
        forget: attach::REVERB_KEYS.map(str::to_owned).to_vec(),
        paths: Vec::new(),
    };
    let summary = json!({
        "instance_id": i.id, "name": a.name, "keys": attach::REVERB_KEYS, "operation": "detach",
    });
    let input = json!({"instance_id": i.id, "name": a.name});
    let (instance_id, app_id) = (i.id, a.id);
    let op = operations::start(&state, &i.node, kind::WEBSOCKET_REMOVE, input, move |s| {
        attach::run(s, change, summary, move |conn| {
            wdb::delete_target(conn, instance_id, app_id).map(|_| ())
        })
    })?;
    Ok(accepted(op))
}

#[cfg(test)]
mod tests {
    use axum::http::Method;

    use super::*;
    use crate::api::instances::tests::instance_on;
    use crate::api::tests::{call, state};
    use crate::db::{self, databases::NewDatabase};

    /// Node `dev` (app-dev, database, online) with an active server `pg` on port 5433 and an active database
    /// `shop-dev`; node `far` with server `far-pg` and database `far-db`; an active Instance on `dev`.
    fn fleet(s: &AppState) -> i64 {
        {
            let conn = s.db.lock().unwrap();
            for node in ["dev", "far"] {
                db::insert_node(&conn, node, "h", &["database".into()], Utc::now()).unwrap();
                db::set_role(&conn, node, "database", "active", Utc::now()).unwrap();
                db::record_heartbeat(&conn, node, "0.1.0", Utc::now()).unwrap();
            }
            for (server, node, port, slug) in [
                ("pg", "dev", 5433, "shop-dev"),
                ("far-pg", "far", 5432, "far-db"),
            ] {
                let sid = ddb::upsert_server(&conn, server, "pgsql", node, "18", port, Utc::now())
                    .unwrap()
                    .unwrap();
                ddb::set_server_status(&conn, sid, "active", None, Utc::now()).unwrap();
                let name = slug.replace('-', "_");
                let id = ddb::insert_database(
                    &conn,
                    &NewDatabase {
                        slug,
                        driver: "pgsql",
                        server_id: sid,
                        database: &name,
                        locale: None,
                        username: &name,
                        password: "pw-secret",
                    },
                    Utc::now(),
                )
                .unwrap()
                .unwrap();
                ddb::set_database_status(&conn, id, "active", Utc::now()).unwrap();
            }
        }
        instance_on(s, "dev", "shop", "laravel-app", status::ACTIVE)
    }

    fn uri(id: i64, rest: &str) -> String {
        format!("/api/v1/instances/{id}/{rest}")
    }

    fn code(v: &Value) -> &str {
        v["error"]["code"].as_str().unwrap_or_default()
    }

    #[tokio::test]
    async fn database_add_refuses_what_orbit_refuses() {
        let s = state().await;
        let id = fleet(&s);
        let path = uri(id, "database-connections/shop-dev");
        let (status, res) =
            call(&s, Method::PUT, &uri(id, "database-connections/nope"), None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{res}");
        let (status, res) = call(
            &s,
            Method::PUT,
            &uri(id, "database-connections/far-db"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{res}");
        assert_eq!(code(&res), "database.network_unavailable");
        let (status, _) = call(&s, Method::PUT, &path, Some(json!({"prefix": "db"}))).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        let (status, _) = call(&s, Method::PUT, &path, Some(json!({"network": "lan"}))).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        let (status, _) = call(
            &s,
            Method::PUT,
            &uri(99, "database-connections/shop-dev"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let creating = instance_on(&s, "dev", "blog", "laravel-app", status::CREATING);
        let (status, res) = call(
            &s,
            Method::PUT,
            &uri(creating, "database-connections/shop-dev"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(code(&res), "env.owner_unavailable");
    }

    #[tokio::test]
    async fn database_add_records_nothing_until_the_node_wrote_env() {
        let s = state().await;
        let id = fleet(&s);
        let (status, res) = call(
            &s,
            Method::PUT,
            &uri(id, "database-connections/shop-dev"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        assert_eq!(res["data"]["kind"], "instance.database_add");
        assert_eq!(
            res["data"]["input"],
            json!({"instance_id": id, "slug": "shop-dev", "prefix": "DB"})
        );
        assert!(!res.to_string().contains("pw-secret"));
        // NATS is down here, so the node never answers: until it wrote `.env`, nothing is recorded.
        {
            let conn = s.db.lock().unwrap();
            assert!(ddb::targets(&conn, id).unwrap().is_empty());
            assert!(
                !idb::get(&conn, id)
                    .unwrap()
                    .unwrap()
                    .environment
                    .contains_key("DB_HOST")
            );
            assert_eq!(ddb::instance_attachments(&conn, 1).unwrap(), 0);
        }
        // A second change waits for the first.
        let (status, busy) = call(
            &s,
            Method::PUT,
            &uri(id, "database-connections/shop-dev"),
            Some(json!({"prefix": "OTHER"})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{busy}");
        assert_eq!(code(&busy), "instance.lifecycle_busy");
    }

    #[tokio::test]
    async fn an_offline_node_refuses_the_change() {
        let s = state().await;
        let id = fleet(&s);
        db::record_heartbeat(
            &s.db.lock().unwrap(),
            "dev",
            "0.1.0",
            Utc::now() - chrono::Duration::minutes(5),
        )
        .unwrap();
        let (status, res) = call(
            &s,
            Method::PUT,
            &uri(id, "database-connections/shop-dev"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{res}");
        assert_eq!(code(&res), "env.owner_unavailable");
    }

    /// Records `shop-dev` under `DB` as a finished add leaves it.
    fn attached(s: &AppState, id: i64) {
        let conn = s.db.lock().unwrap();
        let d = ddb::get_database(&conn, "shop-dev").unwrap().unwrap();
        let server = ddb::get_server_by_id(&conn, d.server_id).unwrap().unwrap();
        ddb::set_target(&conn, id, "DB", d.id, Utc::now()).unwrap();
        let mut env = idb::get(&conn, id).unwrap().unwrap().environment;
        env.extend(attach::database_values("DB", &d, &server));
        idb::set_environment(&conn, id, &env, Utc::now()).unwrap();
    }

    #[tokio::test]
    async fn a_repeat_is_skipped_a_change_needs_replace_and_attached_databases_stay() {
        let s = state().await;
        let id = fleet(&s);
        attached(&s, id);
        let (status, res) = call(
            &s,
            Method::PUT,
            &uri(id, "database-connections/shop-dev"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{res}");
        assert_eq!(res["data"]["changed"], false);
        assert_eq!(res["data"]["code"], "database.attachment_unchanged");
        assert_eq!(res["data"]["key_count"], 7);
        assert!(!res.to_string().contains("pw-secret"));

        // Another database under DB would change the stored keys.
        {
            let conn = s.db.lock().unwrap();
            let sid = ddb::get_server(&conn, "pg").unwrap().unwrap().id;
            let other = ddb::insert_database(
                &conn,
                &NewDatabase {
                    slug: "shop-two",
                    driver: "pgsql",
                    server_id: sid,
                    database: "shop_two",
                    locale: None,
                    username: "shop_two",
                    password: "pw2",
                },
                Utc::now(),
            )
            .unwrap()
            .unwrap();
            ddb::set_database_status(&conn, other, "active", Utc::now()).unwrap();
        }
        let (status, res) = call(
            &s,
            Method::PUT,
            &uri(id, "database-connections/shop-two"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(code(&res), "database.environment_conflict");
        assert!(
            res["error"]["message"]
                .as_str()
                .unwrap()
                .contains("DB_PASSWORD")
        );
        let (status, res) = call(
            &s,
            Method::PUT,
            &uri(id, "database-connections/shop-two"),
            Some(json!({"replace": true})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        // Another prefix holds no stored keys, so it needs no replace; on another Instance it runs at once.
        let other = instance_on(&s, "dev", "blog", "laravel-app", status::ACTIVE);
        let (status, res) = call(
            &s,
            Method::PUT,
            &uri(other, "database-connections/shop-two"),
            Some(json!({"prefix": "REPORTING"})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");

        // An attached database cannot go.
        let (status, res) = call(
            &s,
            Method::DELETE,
            "/api/v1/database-connections/shop-dev",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(code(&res), "database.connection_attached");
    }

    #[tokio::test]
    async fn database_remove_needs_the_attachment() {
        let s = state().await;
        let id = fleet(&s);
        let (status, res) = call(
            &s,
            Method::DELETE,
            &uri(id, "database-connections/shop-dev"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(code(&res), "database.attachment_missing");
        attached(&s, id);
        let (status, res) = call(
            &s,
            Method::DELETE,
            &uri(id, "database-connections/shop-dev"),
            Some(json!({"prefix": "OTHER"})),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{res}");
        let (status, res) = call(
            &s,
            Method::DELETE,
            &uri(id, "database-connections/shop-dev"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        assert_eq!(res["data"]["kind"], "instance.database_remove");
        // The Instance cannot go while the change runs.
        let (status, busy) =
            call(&s, Method::DELETE, &format!("/api/v1/instances/{id}"), None).await;
        assert_eq!(status, StatusCode::CONFLICT, "{busy}");
        assert_eq!(code(&busy), "operation.target_busy");
        // The node has not answered: the attachment stays.
        assert_eq!(
            ddb::instance_attachments(&s.db.lock().unwrap(), 1).unwrap(),
            1
        );
    }

    #[tokio::test]
    async fn websocket_add_and_remove_follow_orbit() {
        let s = state().await;
        let id = fleet(&s);
        let app = {
            let conn = s.db.lock().unwrap();
            wdb::create(&conn, "gateway", "gid", "gkey", "gsec", Utc::now())
                .unwrap()
                .unwrap();
            wdb::create(&conn, "shop", "sid", "skey", "ssec", Utc::now())
                .unwrap()
                .unwrap();
            wdb::get(&conn, "shop").unwrap().unwrap()
        };
        let (status, res) = call(&s, Method::PUT, &uri(id, "websocket-apps/gateway"), None).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(code(&res), "websocket.app_reserved");
        let (status, res) = call(&s, Method::DELETE, &uri(id, "websocket-apps/shop"), None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(code(&res), "websocket.attachment_missing");

        let (status, res) = call(&s, Method::PUT, &uri(id, "websocket-apps/shop"), None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        assert_eq!(res["data"]["kind"], "instance.websocket_add");
        assert!(wdb::target(&s.db.lock().unwrap(), id).unwrap().is_none());

        // As a finished add leaves another Instance: a repeat is skipped, and the app cannot go.
        let id = instance_on(&s, "dev", "blog", "laravel-app", status::ACTIVE);
        {
            let conn = s.db.lock().unwrap();
            wdb::set_target(&conn, id, app.id, Utc::now()).unwrap();
            let mut env = idb::get(&conn, id).unwrap().unwrap().environment;
            env.extend(attach::reverb_values(&app, "orbit"));
            idb::set_environment(&conn, id, &env, Utc::now()).unwrap();
        }
        let (status, res) = call(&s, Method::PUT, &uri(id, "websocket-apps/shop"), None).await;
        assert_eq!(status, StatusCode::OK, "{res}");
        assert_eq!(res["data"]["code"], "websocket.attachment_unchanged");
        assert!(!res.to_string().contains("ssec"));
        let (_, shown) = call(&s, Method::GET, "/api/v1/websocket-apps/shop", None).await;
        assert_eq!(shown["data"]["instance_ids"], json!([id]));
        let (status, res) = call(&s, Method::DELETE, "/api/v1/websocket-apps/shop", None).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(code(&res), "websocket.app_in_use");
        let (status, res) = call(&s, Method::DELETE, &uri(id, "websocket-apps/shop"), None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        assert_eq!(res["data"]["kind"], "instance.websocket_remove");
    }

    #[test]
    fn attachments_go_with_their_instance_and_node() {
        let conn = db::open(":memory:").unwrap();
        db::insert_node(&conn, "dev", "h", &[], Utc::now()).unwrap();
        let pid = crate::db::instances::tests::project(&conn, "shop");
        let i = idb::insert(
            &conn,
            &idb::NewInstance {
                project_id: pid,
                node: "dev".into(),
                name: "default".into(),
                branch: None,
                root: None,
                domain: None,
                source_instance_id: None,
                environment: Default::default(),
            },
            Utc::now(),
        )
        .unwrap();
        let sid = ddb::upsert_server(&conn, "pg", "pgsql", "dev", "18", 5432, Utc::now())
            .unwrap()
            .unwrap();
        let did = ddb::insert_database(
            &conn,
            &NewDatabase {
                slug: "shop-dev",
                driver: "pgsql",
                server_id: sid,
                database: "shop_dev",
                locale: None,
                username: "shop_dev",
                password: "pw",
            },
            Utc::now(),
        )
        .unwrap()
        .unwrap();
        ddb::set_target(&conn, i.id, "DB", did, Utc::now()).unwrap();
        wdb::create(&conn, "shop", "sid", "skey", "ssec", Utc::now())
            .unwrap()
            .unwrap();
        let app = wdb::get(&conn, "shop").unwrap().unwrap();
        wdb::set_target(&conn, i.id, app.id, Utc::now()).unwrap();
        assert_eq!(ddb::instance_attachments(&conn, did).unwrap(), 1);
        assert_eq!(wdb::attached_instance_ids(&conn, app.id).unwrap(), [i.id]);
        // An attached database or app cannot be deleted under the Instance.
        assert!(ddb::delete_database(&conn, did).is_err());
        assert!(wdb::delete(&conn, "shop").is_err());
        // Removing the node takes the Instance, the server and the attachments along.
        assert!(db::delete_node(&conn, "dev").unwrap());
        assert!(
            wdb::attached_instance_ids(&conn, app.id)
                .unwrap()
                .is_empty()
        );
        assert!(wdb::delete(&conn, "shop").unwrap().is_some());
    }
}
