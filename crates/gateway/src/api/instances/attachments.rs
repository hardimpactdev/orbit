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
async fn settled_instance(id: &str) -> ApiResult<(Instance, String)> {
    let i = find(id).await?;
    if i.status != status::ACTIVE {
        return Err(ApiError::conflict(
            "env.owner_unavailable",
            format!("instance {} is {}, not active", i.id, i.status),
        ));
    }
    let online = crate::db::get_node(&i.node)
        .await?
        .is_some_and(|n| operations::is_online(n.last_seen, Utc::now()));
    if !online {
        return Err(ApiError::conflict(
            "env.owner_unavailable",
            format!("node {} of instance {} is offline", i.node, i.id),
        ));
    }
    let mut kinds = vec![ops::CREATE, ops::DEPLOY, ops::DESTROY];
    kinds.extend(kind::ALL);
    if idb::busy(i.id, &kinds).await? {
        return Err(ApiError::conflict(
            "instance.lifecycle_busy",
            format!("another change of instance {} is running", i.id),
        ));
    }
    let p = super::project_of(&i).await?;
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
async fn attachable(i: &Instance, slug: &str) -> ApiResult<(Database, Server)> {
    let d = ddb::get_database(slug)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("database {slug} not found")))?;
    if d.status != "active" {
        return Err(ApiError::conflict(
            "operation.target_busy",
            format!("database {slug} is {}", d.status),
        ));
    }
    let server = ddb::get_server_by_id(d.server_id)
        .await?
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
    let (i, application) = settled_instance(&id).await?;
    let (d, server) = attachable(&i, &slug).await?;
    let values = attach::database_values(&prefix, &d, &server);
    let recorded = ddb::targets(i.id)
        .await?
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
        attach::run(s, change, summary, move || async move {
            ddb::set_target(instance_id, &prefix, connection_id, Utc::now()).await
        })
    })
    .await?;
    Ok(accepted(op))
}

async fn database_remove(
    state: Inject<AppState>,
    Path((id, slug)): Path<(String, String)>,
    body: Option<Json<DatabaseRemoveBody>>,
) -> ApiResult<Response> {
    let body = body.map(|Json(b)| b).unwrap_or_default();
    let prefix = prefix(body.prefix.as_deref())?;
    let (i, application) = settled_instance(&id).await?;
    let (d, attached, ports) = {
        let d = ddb::get_database(&slug)
            .await?
            .ok_or_else(|| ApiError::not_found(format!("database {slug} not found")))?;
        let attached = ddb::targets(i.id)
            .await?
            .iter()
            .any(|t| t.prefix == prefix && t.database.id == d.id);
        (d, attached, attach::ports_in_use(i.id).await?)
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
        attach::run(s, change, summary, move || async move {
            ddb::delete_target(instance_id, &prefix, connection_id)
                .await
                .map(|_| ())
        })
    })
    .await?;
    Ok(accepted(op))
}

// ---- websocket apps ----

async fn app(name: &str) -> ApiResult<wdb::App> {
    wdb::get(name)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("websocket app {name} not found")))
}

async fn websocket_add(
    state: Inject<AppState>,
    Path((id, name)): Path<(String, String)>,
) -> ApiResult<Response> {
    let a = app(&name).await?;
    if a.name == GATEWAY_APP {
        return Err(ApiError::conflict(
            "websocket.app_reserved",
            format!("websocket app {name} belongs to the Gateway; create an app for the Instance"),
        ));
    }
    let (i, application) = settled_instance(&id).await?;
    let values = attach::reverb_values(&a, &state.domain_suffix);
    let held = wdb::target(i.id).await?;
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
        attach::run(s, change, summary, move || async move {
            wdb::set_target(instance_id, app_id, Utc::now()).await
        })
    })
    .await?;
    Ok(accepted(op))
}

async fn websocket_remove(
    state: Inject<AppState>,
    Path((id, name)): Path<(String, String)>,
) -> ApiResult<Response> {
    let a = app(&name).await?;
    let (i, application) = settled_instance(&id).await?;
    let held = wdb::target(i.id).await?;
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
        attach::run(s, change, summary, move || async move {
            wdb::delete_target(instance_id, app_id).await.map(|_| ())
        })
    })
    .await?;
    Ok(accepted(op))
}

#[cfg(test)]
mod tests {
    use axum::http::Method;

    use super::*;
    use crate::api::instances::tests::instance_on;
    use crate::api::tests::{call, state};
    use crate::db::{self, databases::NewDatabase};
    use laravel::Application;

    /// Node `dev` (app-dev, database, online) with an active server `pg` on port 5433 and an active database
    /// `shop-dev`; node `far` with server `far-pg` and database `far-db`; an active Instance on `dev`.
    async fn fleet() -> i64 {
        {
            for node in ["dev", "far"] {
                db::insert_node(node, "h", &["database".into()], Utc::now())
                    .await
                    .unwrap();
                db::set_role(node, "database", "active", Utc::now())
                    .await
                    .unwrap();
                db::record_heartbeat(node, "0.1.0", Utc::now())
                    .await
                    .unwrap();
            }
            for (server, node, port, slug) in [
                ("pg", "dev", 5433, "shop-dev"),
                ("far-pg", "far", 5432, "far-db"),
            ] {
                let sid = ddb::upsert_server(server, "pgsql", node, "18", port, Utc::now())
                    .await
                    .unwrap()
                    .unwrap();
                ddb::set_server_status(sid, "active", None, Utc::now())
                    .await
                    .unwrap();
                let name = slug.replace('-', "_");
                let id = ddb::insert_database(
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
                .await
                .unwrap()
                .unwrap();
                ddb::set_database_status(id, "active", Utc::now())
                    .await
                    .unwrap();
            }
        }
        instance_on("dev", "shop", "laravel-app", status::ACTIVE).await
    }

    fn uri(id: i64, rest: &str) -> String {
        format!("/api/v1/instances/{id}/{rest}")
    }

    fn code(v: &Value) -> &str {
        v["error"]["code"].as_str().unwrap_or_default()
    }

    #[laravel::test(app = crate::app::testing)]
    async fn database_add_refuses_what_orbit_refuses(app: Application) {
        let s = state(&app).await;
        let id = fleet().await;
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
        let creating = instance_on("dev", "blog", "laravel-app", status::CREATING).await;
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

    #[laravel::test(app = crate::app::testing)]
    async fn database_add_records_nothing_until_the_node_wrote_env(app: Application) {
        let s = state(&app).await;
        let id = fleet().await;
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
            assert!(ddb::targets(id).await.unwrap().is_empty());
            assert!(
                !idb::get(id)
                    .await
                    .unwrap()
                    .unwrap()
                    .environment
                    .contains_key("DB_HOST")
            );
            assert_eq!(ddb::instance_attachments(1).await.unwrap(), 0);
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

    #[laravel::test(app = crate::app::testing)]
    async fn an_offline_node_refuses_the_change(app: Application) {
        let s = state(&app).await;
        let id = fleet().await;
        db::record_heartbeat("dev", "0.1.0", Utc::now() - chrono::Duration::minutes(5))
            .await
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
    async fn attached(id: i64) {
        let d = ddb::get_database("shop-dev").await.unwrap().unwrap();
        let server = ddb::get_server_by_id(d.server_id).await.unwrap().unwrap();
        ddb::set_target(id, "DB", d.id, Utc::now()).await.unwrap();
        let mut env = idb::get(id).await.unwrap().unwrap().environment;
        env.extend(attach::database_values("DB", &d, &server));
        idb::set_environment(id, &env, Utc::now()).await.unwrap();
    }

    #[laravel::test(app = crate::app::testing)]
    async fn a_repeat_is_skipped_a_change_needs_replace_and_attached_databases_stay(
        app: Application,
    ) {
        let s = state(&app).await;
        let id = fleet().await;
        attached(id).await;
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
            let sid = ddb::get_server("pg").await.unwrap().unwrap().id;
            let other = ddb::insert_database(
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
            .await
            .unwrap()
            .unwrap();
            ddb::set_database_status(other, "active", Utc::now())
                .await
                .unwrap();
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
        let other = instance_on("dev", "blog", "laravel-app", status::ACTIVE).await;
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

    #[laravel::test(app = crate::app::testing)]
    async fn database_remove_needs_the_attachment(app: Application) {
        let s = state(&app).await;
        let id = fleet().await;
        let (status, res) = call(
            &s,
            Method::DELETE,
            &uri(id, "database-connections/shop-dev"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(code(&res), "database.attachment_missing");
        attached(id).await;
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
        assert_eq!(ddb::instance_attachments(1).await.unwrap(), 1);
    }

    #[laravel::test(app = crate::app::testing)]
    async fn websocket_add_and_remove_follow_orbit(app: Application) {
        let s = state(&app).await;
        let id = fleet().await;
        let app = {
            wdb::create("gateway", "gid", "gkey", "gsec", Utc::now())
                .await
                .unwrap()
                .unwrap();
            wdb::create("shop", "sid", "skey", "ssec", Utc::now())
                .await
                .unwrap()
                .unwrap();
            wdb::get("shop").await.unwrap().unwrap()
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
        assert!(wdb::target(id).await.unwrap().is_none());

        // As a finished add leaves another Instance: a repeat is skipped, and the app cannot go.
        let id = instance_on("dev", "blog", "laravel-app", status::ACTIVE).await;
        {
            wdb::set_target(id, app.id, Utc::now()).await.unwrap();
            let mut env = idb::get(id).await.unwrap().unwrap().environment;
            env.extend(attach::reverb_values(&app, "orbit"));
            idb::set_environment(id, &env, Utc::now()).await.unwrap();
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

    #[laravel::test(app = crate::app::testing)]
    async fn attachments_go_with_their_instance_and_node() {
        db::insert_node("dev", "h", &[], Utc::now()).await.unwrap();
        let pid = crate::db::instances::tests::project("shop").await;
        let i = idb::insert(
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
        .await
        .unwrap();
        let sid = ddb::upsert_server("pg", "pgsql", "dev", "18", 5432, Utc::now())
            .await
            .unwrap()
            .unwrap();
        let did = ddb::insert_database(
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
        .await
        .unwrap()
        .unwrap();
        ddb::set_target(i.id, "DB", did, Utc::now()).await.unwrap();
        wdb::create("shop", "sid", "skey", "ssec", Utc::now())
            .await
            .unwrap()
            .unwrap();
        let app = wdb::get("shop").await.unwrap().unwrap();
        wdb::set_target(i.id, app.id, Utc::now()).await.unwrap();
        assert_eq!(ddb::instance_attachments(did).await.unwrap(), 1);
        assert_eq!(wdb::attached_instance_ids(app.id).await.unwrap(), [i.id]);
        // An attached database or app cannot be deleted under the Instance.
        assert!(ddb::delete_database(did).await.is_err());
        assert!(wdb::delete("shop").await.is_err());
        // Removing the node takes the Instance, the server and the attachments along.
        assert!(db::delete_node("dev").await.unwrap());
        assert!(wdb::attached_instance_ids(app.id).await.unwrap().is_empty());
        assert!(wdb::delete("shop").await.unwrap().is_some());
    }
}
